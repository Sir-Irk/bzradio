//! Run the station, validate its library, or play a single WAV for diagnostics.

// The bot can outlive its SSH terminal. A failed log write must never panic
// a player task or prevent a successful cache load from reaching the caller.
macro_rules! log_info {
    ($($args:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout().lock(), $($args)*);
    }};
}

macro_rules! log_error {
    ($($args:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($args)*);
    }};
}

mod audio;
mod bot;
mod commands;
mod display;
mod media;
mod radio;
mod stream;
// Compiled now, constructed only when a catalog adapter opts in.
#[cfg_attr(not(test), allow(dead_code))]
mod youtube;

use std::{env, error::Error, fs, path::Path, time::Duration};

use discordrs::{
    ChannelId, Client, Context, EventHandler, GuildId, ReadyPayload, UserId, VoiceConnectionStatus,
    VoiceOpusFrame, VoiceRuntimeHandle, VoiceSpeakingFlags, gateway_intents,
};
use display::format_duration;
use tokio::{sync::mpsc, time};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

// Pass the first READY to main. Reconnects must never replay the clip.
struct Bot(mpsc::Sender<(Context, UserId)>);

impl EventHandler for Bot {
    async fn ready(&self, ctx: Context, ready: &ReadyPayload) {
        let _ = self.0.try_send((ctx, ready.user.id));
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["check"] {
        return bot::check(media::CachePolicy::PreferCache).await;
    }
    if args == ["check", "--force"] {
        return bot::check(media::CachePolicy::Fetch).await;
    }
    // The TypeScript bot and its credentials are independent.
    let token = fs::read_to_string(".discord-token").map_err(|_| "cannot read .discord-token")?;
    if token.trim().is_empty() {
        return Err("empty .discord-token".into());
    }
    if args == ["serve"] || args == ["serve", "--mentions"] {
        return bot::serve(token.trim(), args.len() == 2).await;
    }
    let [server, channel, path] = args.as_slice() else {
        return Err(
            "usage: bzradio check [--force] | serve [--mentions] | SERVER_ID VOICE_CHANNEL_ID CLIP.wav"
                .into(),
        );
    };
    let guild: GuildId = server.parse()?;
    let channel: ChannelId = channel.parse()?;
    let frames = audio::load(Path::new(path))?;
    log_info!("Prepared {} Opus frames from {path}", frames.len());
    let (tx, mut rx) = mpsc::channel(1);
    let intents = gateway_intents::GUILDS | gateway_intents::GUILD_VOICE_STATES;
    let client = Client::builder(token.trim(), intents).event_handler(Bot(tx));

    let test = async {
        let (ctx, bot) = time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .map_err(|_| "timed out waiting for Discord login")?
            .ok_or("gateway closed before READY")?;
        log_info!("Bot {bot} requesting voice channel {channel} in {guild}");
        ctx.join_voice(guild, channel, false, true).await?;

        // Save the outcome so even a failed test requests a disconnect.
        let result = time::timeout(
            Duration::from_secs(60),
            run(&ctx, guild, channel, bot, &frames),
        )
        .await;
        ctx.leave_voice(guild, false, true).await?;
        wait_for_state(&ctx, guild, VoiceConnectionStatus::Disconnected).await?;
        log_info!("Left voice");
        result.map_err(|_| "voice test timed out")?
    };

    // Keep Discord's gateway running while the one-shot test uses it.
    tokio::select! {
        stopped = client.start() => {
            stopped?;
            Err("gateway stopped before the test finished".into())
        }
        result = test => result,
    }
}

// Discord sends session and server details separately, in either order.
// Check the library's local state, without sending repeated requests to Discord.
async fn wait_for_state(
    ctx: &Context,
    guild: GuildId,
    wanted: VoiceConnectionStatus,
) -> Result<ChannelId> {
    let voice = ctx.voice();
    time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(call) = voice.read().await.connection(guild)
                && call.status == wanted
            {
                return call.channel_id;
            }
            time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| format!("timed out waiting for {wanted:?}, check IDs and permissions").into())
}

async fn run(
    ctx: &Context,
    guild: GuildId,
    channel: ChannelId,
    bot: UserId,
    frames: &[VoiceOpusFrame],
) -> Result<()> {
    if wait_for_state(ctx, guild, VoiceConnectionStatus::Connected).await? != channel {
        return Err("joined an unexpected channel, refusing playback".into());
    }
    let voice = ctx.connect_voice_runtime_with_dave(guild, bot).await?;
    let result = play(&voice, frames).await;
    let closed = voice.close().await;
    result?;
    closed?;
    Ok(())
}

async fn play(voice: &VoiceRuntimeHandle, frames: &[VoiceOpusFrame]) -> Result<()> {
    let version = voice.dave_status().protocol_version;
    if version == 0 {
        return Err("no DAVE negotiated, refusing playback".into());
    }
    log_info!(
        "Joined with {:?} and DAVE v{version}. Waiting for a listener.",
        voice.state().selected_mode
    );
    time::timeout(Duration::from_secs(30), voice.wait_until_playable())
        .await
        .map_err(|_| "DAVE keys not ready: join the channel and retry")??;

    // Count the audio we send, excluding time spent waiting for Discord.
    let total: Duration = frames.iter().map(|frame| frame.duration).sum();
    let total_text = format_duration(total);
    let mut elapsed = Duration::ZERO;
    log_info!("{} / {total_text}", format_duration(elapsed));
    voice.set_speaking(VoiceSpeakingFlags::MICROPHONE, 0)?;
    let period = Duration::from_millis(20);
    let mut clock = time::interval(period);
    clock.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    for frame in frames {
        clock.tick().await;
        let status = voice.dave_status();
        if status.protocol_version == 0 || !status.ready || !status.can_send_audio() {
            return Err("lost DAVE session during playback".into());
        }
        voice.send_opus_frame(&frame.bytes, period).await?;
        let previous_second = elapsed.as_secs();
        elapsed += frame.duration;
        if elapsed.as_secs() != previous_second {
            log_info!("{} / {total_text}", format_duration(elapsed));
        }
    }
    // Discord specifies five silent Opus frames before speaking stops.
    for _ in 0..5 {
        clock.tick().await;
        voice.send_opus_frame(&[0xf8, 0xff, 0xfe], period).await?;
    }
    voice.set_speaking(VoiceSpeakingFlags::default(), 0)?;
    log_info!(
        "Sent {} audio frames. Confirm the sound in Discord.",
        frames.len()
    );
    Ok(())
}
