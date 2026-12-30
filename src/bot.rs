use crate::{
    Result,
    display::{format_duration, progress_bar, safe_text},
    media::Library,
    radio::{Radio, Source, Track},
    stream, wait_for_state,
};
use discordrs::{
    AllowedMentions, ChannelId, Client, Context, CreateMessage, EventHandler, GuildId, Message,
    MessageId, ReadyPayload, UserId, VoiceConnectionStatus, VoiceRuntimeHandle, gateway_intents,
    request::{EditMessage, Embed, EmbedFooter, EmbedImage},
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc, watch},
    task::JoinHandle,
    time,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    prefix: String,
    stations: Vec<Station>,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Station {
    pub guild: GuildId,
    pub channel: ChannelId,
    pub library: Library,
    pub commercial_interval: usize,
}

fn config() -> Result<Config> {
    let config: Config = serde_json::from_str(&fs::read_to_string("radio.json")?)?;
    if config.stations.is_empty() || config.prefix.trim().is_empty() {
        return Err("Set a nonempty prefix and at least one station in radio.json.".into());
    }
    for (i, station) in config.stations.iter().enumerate() {
        if config.stations[..i]
            .iter()
            .any(|s| s.guild == station.guild)
        {
            return Err("Configure only one command channel per server.".into());
        }
    }
    Ok(config)
}

pub async fn check() -> Result<()> {
    for station in config()?.stations {
        let (tracks, ads) = station.library.load().await?;
        println!(
            "Server {} • channel {} • {} tracks • {} commercials",
            station.guild,
            station.channel,
            tracks.len(),
            ads.len()
        );
        for track in tracks.iter().take(10) {
            println!("{}", safe_text(&track.title, 100));
        }
    }
    Ok(())
}

struct Handler {
    config: Config,
    me: OnceLock<UserId>,
    mentions_only: bool,
    workers: Mutex<HashMap<GuildId, mpsc::Sender<Request>>>,
}

pub struct Request {
    pub user: UserId,
    pub id: MessageId,
    pub command: String,
    pub args: String,
}

fn parse(
    content: &str,
    prefix: &str,
    bot: UserId,
    mentions_only: bool,
) -> Option<(String, String)> {
    let body = content
        .strip_prefix(&format!("<@{bot}>"))
        .or_else(|| content.strip_prefix(&format!("<@!{bot}>")))
        .or_else(|| {
            if mentions_only {
                None
            } else {
                content.strip_prefix(prefix)
            }
        })?
        .trim();
    let (cmd, args) = body
        .split_once(|c: char| c.is_whitespace() || c == ',')
        .unwrap_or((body, ""));
    if cmd.is_empty() {
        return None;
    }
    Some((cmd.to_ascii_lowercase(), args.trim().to_owned()))
}

impl EventHandler for Handler {
    async fn ready(&self, _: Context, ready: &ReadyPayload) {
        let _ = self.me.set(ready.user.id);
        let mode = if self.mentions_only {
            "mention only"
        } else {
            &self.config.prefix
        };
        println!("Ready as {} • commands via {mode}", ready.user.username);
    }

    async fn message_create(&self, ctx: Context, msg: Arc<Message>) {
        let (Some(&me), Some(author), Some(guild)) =
            (self.me.get(), msg.author.as_ref(), msg.guild_id)
        else {
            return;
        };
        if author.bot.unwrap_or(false) || author.id == me || msg.webhook_id.is_some() {
            return;
        }
        let Some(station) = self
            .config
            .stations
            .iter()
            .find(|s| s.guild == guild && s.channel == msg.channel_id)
        else {
            return;
        };
        let Some((command, args)) =
            parse(&msg.content, &self.config.prefix, me, self.mentions_only)
        else {
            return;
        };
        let request = Request {
            user: author.id,
            id: msg.id,
            command,
            args,
        };
        let mut workers = self.workers.lock().await;
        let tx = workers.entry(guild).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(32);
            let player = Player::new(ctx, me, station.clone());
            tokio::spawn(player.run(rx));
            tx
        });
        if let Err(err) = tx.try_send(request) {
            eprintln!("Command dropped in {guild}: {err}");
            if tx.is_closed() {
                workers.remove(&guild);
            }
        }
    }
}

pub async fn serve(token: &str, mentions_only: bool) -> Result<()> {
    let config = config()?;
    let mut intents = gateway_intents::GUILDS
        | gateway_intents::GUILD_MESSAGES
        | gateway_intents::GUILD_VOICE_STATES;
    if !mentions_only {
        intents |= gateway_intents::MESSAGE_CONTENT;
    }
    let client = Client::builder(token, intents)
        .default_allowed_mentions(AllowedMentions::default())
        .event_handler(Handler {
            config,
            me: OnceLock::new(),
            mentions_only,
            workers: Mutex::default(),
        });
    tokio::select! {
        result = client.start() => result?,
        result = tokio::signal::ctrl_c() => result?,
    }
    Ok(())
}

struct Playback {
    task: JoinHandle<Result<()>>,
    pause: watch::Sender<bool>,
    position: watch::Receiver<Duration>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PanelUpdate {
    TrackStart,
    Refresh,
    Repost,
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct Player {
    pub ctx: Context,
    pub station: Station,
    pub radio: Radio,
    pub marker: String,
    me: UserId,
    voice: Option<(ChannelId, Arc<VoiceRuntimeHandle>)>,
    active: Option<Playback>,
    panel: Option<MessageId>,
    failed: usize,
    stopped_at: Duration,
}

impl Player {
    fn new(ctx: Context, me: UserId, station: Station) -> Self {
        let mut radio = Radio::default();
        radio.set_rate(station.commercial_interval);
        Self {
            ctx,
            station,
            radio,
            me,
            marker: "⚪".into(),
            voice: None,
            active: None,
            panel: None,
            failed: 0,
            stopped_at: Duration::ZERO,
        }
    }

    pub async fn reply(&self, text: &str) {
        let body = CreateMessage::new().content(text.replace('@', "＠"));
        if let Err(err) = self
            .ctx
            .http
            .create_message(self.station.channel, &body)
            .await
        {
            eprintln!("Could not send reply: {err}");
        }
    }

    pub fn playing(&self) -> bool {
        self.active.is_some()
    }

    pub fn pause(&self, paused: bool) -> bool {
        if let Some(active) = &self.active {
            active.pause.send_replace(paused);
            return true;
        }
        false
    }

    pub async fn user_channel(&self, user: UserId) -> Result<ChannelId> {
        let channel = self
            .ctx
            .http
            .get_user_voice_state(self.station.guild, user)
            .await
            .ok()
            .and_then(|s| s.channel_id)
            .ok_or("Join a voice channel first.")?;
        if let Some((current, _)) = &self.voice
            && *current != channel
        {
            return Err("Join the bot’s voice channel to control playback.".into());
        }
        Ok(channel)
    }

    pub async fn join(&mut self, channel: ChannelId) -> Result<()> {
        if self.voice.is_some() {
            return Ok(());
        }
        let guild = self.station.guild;
        self.ctx.join_voice(guild, channel, false, true).await?;
        let connect = async {
            if wait_for_state(&self.ctx, guild, VoiceConnectionStatus::Connected).await? != channel
            {
                return Err("Unexpected voice channel.".into());
            }
            let voice = self
                .ctx
                .connect_voice_runtime_with_dave(guild, self.me)
                .await?;
            if voice.dave_status().protocol_version == 0 {
                voice.close().await?;
                return Err("Use a regular voice channel with DAVE enabled.".into());
            }
            println!(
                "Joined {channel} with DAVE v{}",
                voice.dave_status().protocol_version
            );
            Ok(voice)
        };
        let result: Result<_> = time::timeout(Duration::from_secs(25), connect)
            .await
            .unwrap_or_else(|_| Err("Voice connection timed out.".into()));
        match result {
            Ok(voice) => {
                self.voice = Some((channel, Arc::new(voice)));
                Ok(())
            }
            Err(err) => {
                let _ = self.ctx.leave_voice(guild, false, true).await;
                Err(err)
            }
        }
    }

    async fn stop_track(&mut self) {
        if let Some(mut active) = self.active.take() {
            self.stopped_at = *active.position.borrow();
            active.task.abort();
            let _ = (&mut active.task).await;
            if let Some((_, voice)) = &self.voice {
                let _ = stream::silence(voice).await;
            }
        }
    }

    pub async fn leave(&mut self) {
        self.stop_track().await;
        if let Some((_, voice)) = self.voice.take() {
            if let Ok(voice) = Arc::try_unwrap(voice) {
                let _ = time::timeout(Duration::from_secs(3), voice.close()).await;
            }
            let _ = self.ctx.leave_voice(self.station.guild, false, true).await;
            let _ = time::timeout(
                Duration::from_secs(3),
                wait_for_state(
                    &self.ctx,
                    self.station.guild,
                    VoiceConnectionStatus::Disconnected,
                ),
            )
            .await;
        }
        self.failed = 0;
        self.radio.continuous = false;
        self.radio.looping = false;
        if self.panel.is_some() {
            self.show(PanelUpdate::Refresh).await;
        }
        self.panel = None;
    }

    pub async fn start(&mut self, track: Track) {
        self.stop_track().await;
        let Some((_, voice)) = &self.voice else {
            return;
        };
        let (pause, paused) = watch::channel(false);
        let (position_tx, position) = watch::channel(Duration::ZERO);
        let task = tokio::spawn(stream::play(
            Arc::clone(voice),
            track.clone(),
            paused,
            position_tx,
        ));
        self.active = Some(Playback {
            task,
            pause,
            position,
        });
        self.radio.last = Some(track);
        self.show(PanelUpdate::TrackStart).await;
    }

    async fn panel_to_edit(&self, update: PanelUpdate) -> Option<MessageId> {
        let id = self.panel?;
        match update {
            PanelUpdate::Refresh => Some(id),
            PanelUpdate::Repost => None,
            // Check once per track. This also counts ordinary chat, bot replies
            // and commands, without fetching anyone's message contents.
            PanelUpdate::TrackStart => {
                match self.ctx.http.get_channel(self.station.channel).await {
                    Ok(channel) if channel.last_message_id.is_some_and(|last| last != id) => None,
                    Ok(_) => Some(id),
                    Err(err) => {
                        eprintln!("Could not check the latest message, reusing player: {err}");
                        Some(id)
                    }
                }
            }
        }
    }

    pub async fn show(&mut self, update: PanelUpdate) {
        let Some(track) = self.radio.last.clone() else {
            return;
        };
        let target = self.panel_to_edit(update).await;
        let (state, elapsed) = match &self.active {
            Some(active) => {
                let t = *active.position.borrow();
                (
                    if *active.pause.borrow() {
                        "Paused"
                    } else if t.is_zero() {
                        "Loading"
                    } else {
                        "Playing"
                    },
                    t,
                )
            }
            None => ("Stopped", self.stopped_at),
        };
        let total = track
            .duration
            .map(format_duration)
            .unwrap_or_else(|| "--:--".into());
        let bar = progress_bar(elapsed, track.duration.unwrap_or_default(), &self.marker);
        let content = format!("**{state}**  {bar}  {} / {total}", format_duration(elapsed));
        let title = safe_text(&track.title, 220);
        let next = self
            .active
            .as_ref()
            .and_then(|_| self.radio.preview())
            .map(|s| format!("Up next • {}", safe_text(&s.title, 150)));
        let mut embed = Embed::new();
        embed.title = Some(title);
        embed.url = track.link();
        embed.color = Some(0xe5a020);
        embed.description = (!track.artist.is_empty()).then(|| safe_text(&track.artist, 200));
        embed.footer = next.map(EmbedFooter::new);
        if let Source::Youtube(id) = &track.source {
            embed.thumbnail = Some(EmbedImage::new(format!(
                "https://i.ytimg.com/vi/{id}/hqdefault.jpg"
            )));
        }
        let channel = self.station.channel;
        let http = &self.ctx.http;
        if let Some(id) = target {
            let body = EditMessage::new()
                .content(&content)
                .embeds(vec![embed.clone()]);
            match http.edit_message(channel, id, &body).await {
                Ok(_) => return,
                Err(err) if err.discord_code() == Some(10008) => {
                    // The player was deleted. Replace it at the next track boundary.
                    self.panel = None;
                    if update != PanelUpdate::TrackStart {
                        return;
                    }
                }
                Err(err) => {
                    eprintln!("Player update failed: {err}");
                    return;
                }
            }
        }
        let body = CreateMessage::new().content(content).embeds(vec![embed]);
        match http.create_message(channel, &body).await {
            Ok(msg) => {
                if let Some(old) = self.panel.replace(msg.id) {
                    // Don't leave two messages claiming to be playing.
                    let label = if update == PanelUpdate::Repost {
                        "Player moved below"
                    } else {
                        "Previously played"
                    };
                    let archived = EditMessage::new().content(label);
                    if let Err(err) = http.edit_message(channel, old, &archived).await {
                        eprintln!("Could not retire the previous player: {err}");
                    }
                }
            }
            Err(err) => eprintln!("Player message failed: {err}"),
        }
    }

    async fn finished(&mut self, outcome: Result<()>) {
        if let Some(active) = self.active.take() {
            self.stopped_at = *active.position.borrow();
        }
        if let Err(err) = outcome {
            eprintln!("Playback failed: {err}");
            self.failed += 1;
            if self.failed >= 3
                || (!self.radio.continuous && self.radio.queue.is_empty())
                || self.voice.as_ref().is_none_or(|(_, v)| !v.is_playable())
            {
                let message = err.downcast_ref::<stream::PlaybackError>().map_or(
                    "Playback stopped. Check the source and voice connection.",
                    |e| e.0,
                );
                self.reply(message).await;
                self.leave().await;
                return;
            }
            if self.failed == 1 {
                self.reply("Could not play that track. Skipping it.").await;
            }
        } else {
            self.failed = 0;
        }
        if let Some(next) = self.radio.advance(self.failed > 0) {
            self.start(next).await;
        } else {
            self.leave().await;
        }
    }

    async fn run(mut self, mut requests: mpsc::Receiver<Request>) {
        let mut update = time::interval(Duration::from_secs(3));
        update.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                msg = requests.recv() => {
                    let Some(req) = msg else {self.leave().await;break};
                    match self.command(req).await {
                        Ok(text) if !text.is_empty() => self.reply(&text).await,
                        Err(err) => {
                            let text=err.to_string();
                            if err.is::<discordrs::DiscordError>() {
                                eprintln!("Discord command error: {err}");
                                self.reply("Discord could not complete that command. Check permissions.").await;
                            } else { self.reply(&text).await; }
                        }
                        _=>{}
                    }
                }
                done = async { (&mut self.active.as_mut().unwrap().task).await }, if self.active.is_some() => {
                    self.finished(done.unwrap_or_else(|_|Err("Audio task stopped.".into()))).await;
                }
                _ = update.tick() => {
                    if let Some((channel,_))=&self.voice {
                        let connected = self.ctx.voice().read().await.connection(self.station.guild)
                            .is_some_and(|s|s.status==VoiceConnectionStatus::Connected && s.channel_id==*channel);
                        if !connected {self.leave().await;}
                        else if self.active.is_some() && self.panel.is_some() { self.show(PanelUpdate::Refresh).await; }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefix_and_mention_routes_are_distinct() {
        let bot = "42".parse().unwrap();
        assert_eq!(
            parse(".P  A Song", ".", bot, false),
            Some(("p".into(), "A Song".into()))
        );
        assert!(parse(".p", ".", bot, true).is_none());
        assert_eq!(parse("<@42> play", ".", bot, true).unwrap().0, "play");
        assert!(parse("<@421> play", ".", bot, true).is_none());
        assert!(parse("chat .play", ".", bot, false).is_none());
    }

    fn request(command: &str, args: &str) -> Request {
        Request {
            user: "123".parse().unwrap(),
            id: "456".parse().unwrap(),
            command: command.into(),
            args: args.into(),
        }
    }

    #[tokio::test]
    async fn commands_use_the_configured_library_without_logging_in() -> Result<()> {
        let mut config: Config = serde_json::from_str(include_str!("../radio.example.json"))?;
        let mut station = config.stations.remove(0);
        station.library.youtube = false;
        let http = Client::builder("test", gateway_intents::GUILDS).rest_only();
        let ctx = Context::new(http, Default::default());
        let mut player = Player::new(ctx, "42".parse()?, station);
        let track = Track {
            source: Source::File("station.wav".into()),
            title: "A Song".into(),
            artist: "Someone".into(),
            duration: Some(Duration::from_secs(65)),
        };
        player.radio.add(vec![track]);
        assert!(
            player
                .command(request("find", "some"))
                .await?
                .contains("01:05")
        );
        player.command(request("q", "A SONG")).await?;
        player.command(request("queue", "1")).await?;
        assert_eq!(player.radio.queue.len(), 2);
        assert!(
            player
                .command(request("listq", ""))
                .await?
                .contains("2 queued")
        );
        assert!(player.command(request("comrate", "-1")).await.is_err());
        assert!(
            player
                .command(request("add", "https://youtu.be/abcdefghijk"))
                .await
                .is_err()
        );
        player.command(request("setps", "🎧")).await?;
        assert_eq!(player.marker, "🎧");
        player.command(request("clearp", "")).await?;
        assert!(player.radio.songs.is_empty());
        assert_eq!(player.radio.queue.len(), 2);
        player.command(request("clearq", "")).await?;
        assert!(player.radio.queue.is_empty());
        Ok(())
    }
}
