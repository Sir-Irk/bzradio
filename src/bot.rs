pub(crate) mod list;
mod worker;

use worker::{Worker, Workers};

use crate::{
    Result,
    display::{format_duration, progress_bar, safe_text},
    media::{CachePolicy, Library, SourceError},
    radio::{Radio, Selection, Source, Track},
    stream, wait_for_state,
};
use discordrs::{
    AllowedMentions, ChannelId, Client, Context, CreateMessage, Emoji, EventHandler, GuildId,
    Interaction, Message, MessageId, ReadyPayload, UserId, VoiceConnectionStatus,
    VoiceRuntimeHandle, VoiceState, gateway_intents,
    model::GuildCreatePayload,
    request::{EditMessage, Embed, EmbedFooter, EmbedImage},
};
use serde::Deserialize;
use std::{
    collections::VecDeque,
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
    // Discord supplies the server's emojis at login. Share the result with its worker.
    #[serde(skip)]
    loading_emoji: Arc<OnceLock<String>>,
    // Shared with the gateway handler. A voice server going offline can
    // stop the audio runtime without removing the bot from the channel.
    #[serde(skip)]
    presence: watch::Sender<Presence>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Presence {
    #[default]
    Disconnected,
    Joining,
    Joined(ChannelId),
}

fn loading_emoji(emojis: &[Emoji]) -> Option<String> {
    let emoji = emojis
        .iter()
        .find(|e| e.name.as_deref() == Some("loading") && e.id.is_some())?;
    let prefix = if emoji.animated == Some(true) {
        "a"
    } else {
        ""
    };
    Some(format!("<{prefix}:loading:{}>", emoji.id?))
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

impl Station {
    async fn disconnect(
        &self,
        request: impl Future<Output = std::result::Result<(), discordrs::DiscordError>>,
    ) -> Result<bool> {
        let mut state = self.presence.subscribe();
        if *state.borrow() == Presence::Disconnected {
            return Ok(false);
        }
        request.await.map_err(|err| {
            log_error!(
                "Could not request voice disconnect in {}: {err}",
                self.guild
            );
            "Playback stopped, but the disconnect request failed. Try leave again."
        })?;
        let left = state.wait_for(|s| *s == Presence::Disconnected);
        if !matches!(time::timeout(Duration::from_secs(3), left).await, Ok(Ok(_))) {
            return Err(
                "Playback stopped, but Discord did not confirm the disconnect. Try leave again."
                    .into(),
            );
        }
        Ok(true)
    }

    fn loading_symbol(&self) -> &str {
        self.loading_emoji.get().map_or("⏳", String::as_str)
    }

    fn playback_label(&self, elapsed: Duration, paused: bool) -> &str {
        // U+FE0E requests text presentation for the playback symbols.
        if paused {
            "⏸\u{fe0e}"
        } else if elapsed.is_zero() {
            self.loading_symbol()
        } else {
            "▶\u{fe0e}"
        }
    }

    fn cache_dir(&self) -> std::path::PathBuf {
        #[cfg(test)]
        if let Some(root) = self.library.fixture_dir() {
            return root.join(".playlist-cache");
        }
        ".playlist-cache".into()
    }

    pub(crate) async fn prepare(&self, policy: CachePolicy) -> Result<crate::media::Loaded> {
        self.library
            .load(&self.cache_dir(), self.guild.get(), policy)
            .await
    }

    pub async fn load(&self, policy: CachePolicy) -> Result<(Vec<Track>, Vec<Track>)> {
        let loaded = self.prepare(policy).await?;
        if loaded.warning {
            log_error!("{}", LOCAL_WARNING);
        }
        Ok((loaded.songs, loaded.spots))
    }
}

pub(crate) const LOCAL_WARNING: &str =
    "YouTube playlists unavailable. Using local audio. Try update later.";

pub async fn check(policy: CachePolicy) -> Result<()> {
    for station in config()?.stations {
        let (tracks, ads) = station.load(policy).await?;
        log_info!(
            "Server {} • channel {} • {} tracks • {} commercials",
            station.guild,
            station.channel,
            tracks.len(),
            ads.len()
        );
        for track in tracks.iter().filter(|t| t.api_fetched.is_none()).take(10) {
            log_info!("{}", safe_text(&track.title, 100));
        }
    }
    Ok(())
}

struct Handler {
    config: Config,
    me: OnceLock<UserId>,
    mentions_only: bool,
    workers: Arc<Mutex<Workers>>,
}

enum Input {
    Command(Request),
    List(list::Control),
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
    async fn voice_state_update(&self, _: Context, state: &VoiceState) {
        if let (Some(&me), Some(guild)) = (self.me.get(), state.guild_id)
            && state.user_id == Some(me)
            && let Some(station) = self.config.stations.iter().find(|s| s.guild == guild)
        {
            station.presence.send_replace(
                state
                    .channel_id
                    .map_or(Presence::Disconnected, Presence::Joined),
            );
        }
    }

    async fn interaction_create(&self, ctx: Context, event: &Interaction) {
        if let Interaction::Component(click) = event {
            self.list_click(&ctx, click).await;
        }
    }

    async fn guild_create(&self, ctx: Context, payload: &GuildCreatePayload) {
        let Some(guild) = payload.available() else {
            return;
        };
        let Some(station) = self.config.stations.iter().find(|s| s.guild == guild.id()) else {
            return;
        };
        if let Some(symbol) = loading_emoji(&guild.emojis)
            && station.loading_emoji.set(symbol.clone()).is_ok()
        {
            log_info!("Server {} • loading emoji {symbol}", station.guild);
        }
        // Login and reconnect snapshots can be the only evidence that we
        // were already in voice or that a previous leave succeeded.
        if let Some(&me) = self.me.get() {
            let channel = guild
                .voice_states
                .iter()
                .find(|s| s.user_id == Some(me))
                .and_then(|s| s.channel_id);
            if let Some(channel) = channel {
                station.presence.send_replace(Presence::Joined(channel));
            } else if matches!(*station.presence.borrow(), Presence::Joined(_)) {
                // Forget the old local session. A pending join can still be
                // awaiting its first voice update, so leave Joining alone.
                ctx.disconnect_voice(station.guild).await;
                station.presence.send_replace(Presence::Disconnected);
            }
        }
    }

    async fn ready(&self, _: Context, ready: &ReadyPayload) {
        let _ = self.me.set(ready.user.id);
        let mode = if self.mentions_only {
            "mention only"
        } else {
            &self.config.prefix
        };
        log_info!("Ready as {} • commands via {mode}", ready.user.username);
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
        let Some(tx) = workers.sender(&ctx, me, station) else {
            return;
        };
        if let Err(err) = tx.try_send(Input::Command(request)) {
            log_error!("Command dropped in {guild}: {err}");
            drop(workers);
            let busy = CreateMessage::new().content("The player is busy. Try again shortly.");
            if let Err(err) = ctx.http.create_message(station.channel, &busy).await {
                log_error!("Could not send busy response: {err}");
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
    let workers = Arc::new(Mutex::new(Workers::default()));
    let client = Client::builder(token, intents)
        .default_allowed_mentions(AllowedMentions::default())
        .event_handler(Handler {
            config,
            me: OnceLock::new(),
            mentions_only,
            workers: workers.clone(),
        });
    // Keep the gateway servicing voice updates while all stations leave.
    let mut gateway = tokio::spawn(client.start());
    let result: Result<()> = tokio::select! {
        stopped = &mut gateway => match stopped {
            Ok(result) => result.map_err(Into::into),
            Err(err) => Err(err.into()),
        },
        signal = tokio::signal::ctrl_c() => signal.map_err(Into::into),
    };
    Workers::shutdown(&workers).await;
    gateway.abort();
    result
}

struct Playback {
    stop: watch::Sender<bool>,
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

#[derive(Default)]
struct PlaybackFailures {
    consecutive: u32,
    internal: u8,
}

impl PlaybackFailures {
    // None ends playback. A bad source never counts toward the safety stop
    // for a broken audio runtime or repeated voice send failures.
    fn skip_delay(
        &mut self,
        source: Option<&SourceError>,
        radio: &Radio,
        connected: bool,
    ) -> Option<Duration> {
        if !connected || (!radio.continuous && radio.queue.is_empty()) {
            return None;
        }
        self.consecutive = self.consecutive.saturating_add(1);
        if source.is_some() {
            self.internal = 0;
        } else {
            self.internal += 1;
            if self.internal >= 3 {
                return None;
            }
        }

        // Skip isolated failures immediately. Slow down if the entire
        // playlist is unavailable, including a one-song rotation.
        let seconds = if matches!(source, Some(SourceError::RateLimited)) {
            30
        } else if self.consecutive >= 3 {
            (2_u64 << (self.consecutive - 3).min(4)).min(30)
        } else {
            0
        };
        Some(Duration::from_secs(seconds))
    }
}

pub struct Player {
    pub ctx: Context,
    pub station: Station,
    pub radio: Radio,
    pub marker: String,
    me: UserId,
    worker: Worker,
    shutdown: watch::Sender<bool>,
    voice: Option<(ChannelId, Arc<VoiceRuntimeHandle>)>,
    #[cfg(test)]
    offline_voice: Option<Box<dyn Fn(crate::radio::Track) -> Playback + Send + Sync>>,
    #[cfg(test)]
    generated: Option<(Arc<stream::feed::Feed>, Arc<stream::probe::Probe>)>,
    active: Option<Playback>,
    panel: Option<MessageId>,
    // The injected catalog has no Discord publication path. Its message
    // sink validates outgoing payloads and retains only synthetic IDs.
    offline_messages: std::sync::atomic::AtomicU64,
    lists: VecDeque<list::Listing>,
    queue_views: VecDeque<MessageId>,
    failures: PlaybackFailures,
    stopped_at: Duration,
}

impl Player {
    fn new(
        ctx: Context,
        me: UserId,
        station: Station,
        shutdown: watch::Sender<bool>,
    ) -> (Self, mpsc::Sender<Input>) {
        let mut radio = Radio::default();
        radio.set_rate(station.commercial_interval);
        let (worker, tx) = Worker::new();
        let player = Self {
            worker,
            shutdown,
            ctx,
            station,
            radio,
            me,
            marker: "⚪".into(),
            voice: None,
            #[cfg(test)]
            offline_voice: None,
            #[cfg(test)]
            generated: None,
            active: None,
            panel: None,
            offline_messages: Default::default(),
            lists: VecDeque::new(),
            queue_views: VecDeque::new(),
            failures: PlaybackFailures::default(),
            stopped_at: Duration::ZERO,
        };
        (player, tx)
    }

    fn offline_message(&self, body: CreateMessage) -> Result<MessageId> {
        body.validate()?;
        let id = self
            .offline_messages
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        Ok(id.to_string().parse()?)
    }

    pub async fn reply(&self, text: &str) {
        if self.station.library.uses_api() {
            let _ = self.offline_message(CreateMessage::new().content(text));
            return;
        }
        #[cfg(test)]
        if self.offline_voice.is_some() || self.generated.is_some() {
            return;
        }
        let body = CreateMessage::new().content(text.replace('@', "＠"));
        if let Err(err) = self
            .ctx
            .http
            .create_message(self.station.channel, &body)
            .await
        {
            log_error!("Could not send reply: {err}");
        }
    }

    /// Only show a temporary message when the work takes a noticeable amount of time.
    async fn while_loading<T>(
        ctx: &Context,
        station: &Station,
        label: &str,
        shutdown: watch::Receiver<bool>,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let http = &ctx.http;
        let channel = station.channel;
        let post = async {
            let emoji = station.loading_symbol();
            let body = CreateMessage::new().content(format!("{emoji} {label}"));
            match http.create_message(channel, &body).await {
                Ok(message) => Some(message.id),
                Err(err) => {
                    log_error!("Could not post loading message: {err}");
                    None
                }
            }
        };
        let remove = async |id| {
            if let Err(err) = http.delete_message(channel, id).await
                && err.discord_code() != Some(10008)
            {
                log_error!("Could not remove loading message: {err}");
            }
        };
        Self::with_notice(shutdown, work, post, remove).await
    }

    async fn with_notice<T>(
        mut shutdown: watch::Receiver<bool>,
        work: impl Future<Output = Result<T>>,
        post: impl Future<Output = Option<MessageId>>,
        remove: impl AsyncFnOnce(MessageId),
    ) -> Result<T> {
        // Cancel only the lookup or voice handshake. If the status POST is
        // in flight, still collect its ID and finish the matching DELETE.
        let work = async {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => Err("Player stopped.".into()),
                result = work => result,
            }
        };
        tokio::pin!(work);
        tokio::select! {
            biased;
            result = &mut work => return result,
            _ = time::sleep(Duration::from_secs(1)) => {}
        }

        let (result, sent) = tokio::join!(work, post);
        if let Some(id) = sent {
            remove(id).await;
        }
        result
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
        #[cfg(test)]
        if self.offline_voice.is_some() || self.generated.is_some() {
            return Ok(self.station.channel);
        }
        let channel = self
            .ctx
            .http
            .get_user_voice_state(self.station.guild, user)
            .await
            .ok()
            .and_then(|s| s.channel_id)
            .ok_or("Join a voice channel first.")?;
        let current = match *self.station.presence.borrow() {
            Presence::Joined(current) => Some(current),
            _ => self.voice.as_ref().map(|(id, _)| *id),
        };
        if current.is_some_and(|current| current != channel) {
            return Err("Join the bot’s voice channel to control playback.".into());
        }
        Ok(channel)
    }

    pub async fn join(&mut self, channel: ChannelId) -> Result<()> {
        if *self.shutdown.borrow() {
            return Err("Player stopped.".into());
        }
        #[cfg(test)]
        if self.generated.is_some() {
            return Ok(());
        }
        if self.voice.is_some() {
            return Ok(());
        }
        let guild = self.station.guild;
        // A previous leave may have closed the runtime but failed to leave
        // Discord. Don't reuse the old session as a new join confirmation.
        if matches!(*self.station.presence.borrow(), Presence::Joined(_)) {
            return Err("Still connected to voice. Use leave before starting again.".into());
        }
        let previous = self.station.presence.send_replace(Presence::Joining);
        if let Err(err) = self.ctx.join_voice(guild, channel, false, true).await {
            self.station.presence.send_if_modified(|state| {
                if *state != Presence::Joining {
                    return false;
                }
                *state = previous;
                true
            });
            return Err(err.into());
        }
        // The voice handshake is large. Keep it off the worker stack so
        // every command doesn't reserve that space, including offline ones.
        let connect = Box::pin(async {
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
            log_info!(
                "Joined {channel} with DAVE v{}",
                voice.dave_status().protocol_version
            );
            Ok(voice)
        });
        let result: Result<_> = Self::while_loading(
            &self.ctx,
            &self.station,
            "Joining voice…",
            self.shutdown.subscribe(),
            async {
                time::timeout(Duration::from_secs(25), connect)
                    .await
                    .map_err(|_| "Voice connection timed out.")?
            },
        )
        .await;
        match result {
            Ok(voice) => {
                self.voice = Some((channel, Arc::new(voice)));
                Ok(())
            }
            Err(err) => {
                self.leave_quietly().await;
                Err(err)
            }
        }
    }

    async fn stop_track(&mut self) {
        if let Some(mut active) = self.active.take() {
            if active.stop.send(true).is_err() {
                // Already finished or a test double with no cancellation listener.
                active.task.abort();
            }
            let _ = (&mut active.task).await;
            self.stopped_at = *active.position.borrow();
            self.radio.finish(self.stopped_at);
            if let Some((_, voice)) = &self.voice {
                let _ = stream::silence(voice.as_ref()).await;
            }
        }
    }

    async fn leave_quietly(&mut self) {
        if let Err(err) = self.leave().await {
            log_error!("Voice cleanup in {}: {err}", self.station.guild);
        }
    }

    pub async fn leave(&mut self) -> Result<bool> {
        self.stop_track().await;
        if let Some((_, voice)) = self.voice.take()
            && let Ok(voice) = Arc::try_unwrap(voice)
        {
            match time::timeout(Duration::from_secs(3), voice.close()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => log_error!("Voice runtime close failed: {err}"),
                Err(_) => log_error!("Voice runtime close timed out"),
            }
        }
        // Closing the audio runtime consumes it. Keep the gateway state
        // until a bot voice update confirms the leave, even across retries.
        let result = self
            .station
            .disconnect(self.ctx.leave_voice(self.station.guild, false, true))
            .await;
        self.failures = PlaybackFailures::default();
        self.radio.continuous = false;
        self.radio.looping = false;
        if self.panel.is_some() {
            self.show(PanelUpdate::Refresh).await;
        }
        self.panel = None;
        result
    }

    pub async fn start(&mut self, selection: Selection) {
        self.failures = PlaybackFailures::default();
        self.start_after(selection, Duration::ZERO).await;
    }

    async fn start_after(&mut self, selection: Selection, delay: Duration) {
        self.stop_track().await;
        if *self.shutdown.borrow() {
            return;
        }
        #[cfg(test)]
        if let Some(start) = &self.offline_voice {
            self.active = Some(start(self.radio.begin(selection)));
            return;
        }
        let library = &self.station.library;
        let (pause, paused) = watch::channel(false);
        let (position_tx, position) = watch::channel(Duration::ZERO);
        let (stop, stopping) = watch::channel(false);
        let controls = stream::Controls {
            paused,
            position: position_tx,
            stop: stopping,
            shutdown: self.shutdown.subscribe(),
        };
        let voice = self.voice.as_ref().map(|(_, handle)| handle.clone());
        #[cfg(test)]
        let generated = self.generated.clone();
        #[cfg(test)]
        let injected = generated.is_some();
        #[cfg(not(test))]
        let injected = false;
        if voice.is_none() && !injected {
            return;
        }
        let track = self.radio.begin(selection);
        if track.api_fetched.is_some() && !injected {
            log_error!("Offline catalog entries have no playback provider.");
            return;
        }
        let provider = library.youtube.then_some(library.provider);
        let task = tokio::spawn(async move {
            #[cfg(test)]
            if let Some((feed, sink)) = generated {
                if provider.is_none() && matches!(track.source, Source::Youtube(_)) {
                    return Err("YouTube is disabled for this station.".into());
                }
                return stream::play(
                    sink.as_ref(),
                    track,
                    stream::Input::Generated(feed),
                    controls,
                    delay,
                )
                .await;
            }
            stream::play(
                voice.unwrap().as_ref(),
                track,
                stream::Input::Station(provider),
                controls,
                delay,
            )
            .await
        });
        self.active = Some(Playback {
            task,
            pause,
            position,
            stop,
        });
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
                        log_error!("Could not check the latest message, reusing player: {err}");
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
        let offline = self.station.library.uses_api();
        let target = if offline {
            None
        } else {
            self.panel_to_edit(update).await
        };
        let (state, elapsed) = match &self.active {
            Some(active) => {
                let t = *active.position.borrow();
                (self.station.playback_label(t, *active.pause.borrow()), t)
            }
            None => ("**Stopped**", self.stopped_at),
        };
        let total = track
            .duration
            .map(format_duration)
            .unwrap_or_else(|| "--:--".into());
        let bar = progress_bar(elapsed, track.duration.unwrap_or_default(), &self.marker);
        let content = format!("{state}  {bar}  {} / {total}", format_duration(elapsed));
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
        if offline {
            let message = CreateMessage::new().content(content).embeds(vec![embed]);
            self.panel = self.offline_message(message).ok();
            return;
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
                    log_error!("Player update failed: {err}");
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
                        log_error!("Could not retire the previous player: {err}");
                    }
                }
            }
            Err(err) => log_error!("Player message failed: {err}"),
        }
    }

    async fn finished(&mut self, outcome: Result<()>) {
        if let Some(active) = self.active.take() {
            self.stopped_at = *active.position.borrow();
            self.radio.finish(self.stopped_at);
        }
        let skip = outcome.is_err();
        let delay = if let Err(err) = outcome {
            log_error!("Playback failed: {err}");
            let connected = self.voice.as_ref().is_some_and(|(_, v)| v.is_playable());
            #[cfg(test)]
            let connected = connected
                || self
                    .generated
                    .as_ref()
                    .is_some_and(|(_, sink)| !*sink.disconnected.borrow());
            let source = err.downcast_ref::<SourceError>();
            let Some(delay) = self.failures.skip_delay(source, &self.radio, connected) else {
                if !connected {
                    self.cancel_starts();
                }
                let message = source.map_or_else(
                    || "Playback stopped. Check the source and voice connection.".to_owned(),
                    ToString::to_string,
                );
                self.reply(&message).await;
                self.leave_quietly().await;
                return;
            };
            if self.failures.consecutive == 1 {
                self.reply("Could not play that track. Skipping it.").await;
            }
            delay
        } else {
            self.failures = PlaybackFailures::default();
            Duration::ZERO
        };
        if let Some(next) = self.radio.advance(skip) {
            self.start_after(next, delay).await;
        } else if !self.pending_queue() {
            self.leave_quietly().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loading_symbol_uses_the_servers_custom_emoji() {
        let id = "936525608404545566".parse().unwrap();
        let other = Emoji::custom("playing", id, true);
        assert_eq!(loading_emoji(&[]), None);
        assert_eq!(loading_emoji(&[other.clone()]), None);
        assert_eq!(
            loading_emoji(&[other, Emoji::custom("loading", id, true)]).as_deref(),
            Some("<a:loading:936525608404545566>")
        );
        assert_eq!(
            loading_emoji(&[Emoji::custom("loading", id, false)]).as_deref(),
            Some("<:loading:936525608404545566>")
        );
    }

    #[test]
    fn playback_label_switches_from_loading_to_play_after_the_first_frame() -> Result<()> {
        let config: Config = serde_json::from_str(include_str!("../radio.example.json"))?;
        let station = &config.stations[0];
        let emoji = "<a:loading:936525608404545566>";
        let first_frame = Duration::from_millis(20);
        assert_eq!(station.playback_label(Duration::ZERO, false), "⏳");
        station.loading_emoji.set(emoji.into()).unwrap();
        assert_eq!(station.playback_label(Duration::ZERO, false), emoji);
        assert_eq!(station.playback_label(first_frame, false), "▶\u{fe0e}");
        for elapsed in [Duration::ZERO, first_frame] {
            assert_eq!(station.playback_label(elapsed, true), "⏸\u{fe0e}");
        }
        Ok(())
    }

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
    async fn failed_leave_cleans_up_and_can_retry_without_a_runtime() -> Result<()> {
        let config: Config = serde_json::from_str(include_str!("../radio.example.json"))?;
        let station = config.stations[0].clone();
        let me = "42".parse()?;
        let handler = Handler {
            config,
            me: OnceLock::from(me),
            mentions_only: false,
            workers: Default::default(),
        };
        let http = Client::builder("test", gateway_intents::GUILDS).rest_only();
        let ctx = Context::new(http, Default::default());
        let (mut player, _tx) = Player::new(ctx.clone(), me, station.clone(), Default::default());
        let update = |user_id, channel_id| VoiceState {
            guild_id: Some(station.guild),
            user_id: Some(user_id),
            channel_id,
            ..Default::default()
        };
        handler
            .voice_state_update(ctx.clone(), &update(me, Some("55".parse()?)))
            .await;
        player.radio.continuous = true;
        player.radio.looping = true;
        // A REST-only context has no shard and rejects the gateway send.
        assert!(
            player
                .leave()
                .await
                .unwrap_err()
                .to_string()
                .contains("request failed")
        );
        assert!(!player.radio.continuous && !player.radio.looping);
        handler
            .voice_state_update(ctx.clone(), &update("77".parse()?, None))
            .await;
        assert!(player.leave().await.is_err());
        assert!(
            station
                .disconnect(async {
                    handler.voice_state_update(ctx, &update(me, None)).await;
                    Ok(())
                })
                .await?
        );
        assert!(!player.leave().await?);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn queued_disconnect_without_confirmation_is_retryable() -> Result<()> {
        let config: Config = serde_json::from_str(include_str!("../radio.example.json"))?;
        let station = &config.stations[0];
        station
            .presence
            .send_replace(Presence::Joined("55".parse()?));
        let failed = station.disconnect(async { Ok(()) }).await.unwrap_err();
        assert!(failed.to_string().contains("did not confirm"));
        assert!(
            station
                .disconnect(async {
                    station.presence.send_replace(Presence::Disconnected);
                    Ok(())
                })
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn reconnect_snapshot_recovers_a_missed_voice_update() -> Result<()> {
        let config: Config = serde_json::from_str(include_str!("../radio.example.json"))?;
        let station = &config.stations[0];
        let guild: discordrs::Guild = serde_json::from_value(serde_json::json!({
            "id": station.guild, "name": "Test",
            "voice_states": [{"user_id": "42", "channel_id": "55"}]
        }))?;
        let mut snapshot = discordrs::model::GuildCreate::from(guild);
        let handler = Handler {
            config,
            me: OnceLock::from("42".parse::<UserId>()?),
            mentions_only: false,
            workers: Default::default(),
        };
        let station = &handler.config.stations[0];
        let http = Client::builder("test", gateway_intents::GUILDS).rest_only();
        let ctx = Context::new(http, Default::default());
        handler
            .guild_create(ctx.clone(), &snapshot.clone().into())
            .await;
        assert!(*station.presence.borrow() == Presence::Joined("55".parse()?));
        snapshot.voice_states.clear();
        let absent = snapshot.into();
        handler.guild_create(ctx.clone(), &absent).await;
        assert!(*station.presence.borrow() == Presence::Disconnected);
        station.presence.send_replace(Presence::Joining);
        handler.guild_create(ctx, &absent).await;
        assert!(*station.presence.borrow() == Presence::Joining);
        Ok(())
    }

    #[tokio::test]
    async fn force_update_reconciles_only_after_a_successful_load() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config: Config = serde_json::from_str(include_str!("../radio.example.json"))?;
        let mut station = config.stations.remove(0);
        station.library.directory = dir.path().to_owned();
        station.library.youtube = false;
        let http = Client::builder("test", gateway_intents::GUILDS).rest_only();
        let ctx = Context::new(http, Default::default());
        let (mut player, _tx) = Player::new(ctx, "42".parse()?, station, Default::default());
        player.radio.add(vec![Track {
            api_fetched: None,
            source: Source::File("removed.wav".into()),
            title: "Removed".into(),
            artist: String::new(),
            duration: None,
        }]);
        player.command(request("queue", "1")).await?;
        player.command(request("update", "")).await?;
        assert_eq!(player.radio.songs.len(), 1);
        assert!(player.command(request("update", "typo")).await.is_err());
        player.station.library.playlist = Some("PLexample123".to_owned().try_into()?);
        assert!(player.command(request("update", "force")).await.is_err());
        assert_eq!(player.radio.songs.len(), 1);
        player.station.library.playlist = None;
        player.command(request("update", "force")).await?;
        assert!(player.radio.songs.is_empty());
        assert_eq!(player.radio.queue.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn commands_use_the_configured_library_without_logging_in() -> Result<()> {
        let mut config: Config = serde_json::from_str(include_str!("../radio.example.json"))?;
        let mut station = config.stations.remove(0);
        station.library.youtube = false;
        let http = Client::builder("test", gateway_intents::GUILDS).rest_only();
        let ctx = Context::new(http, Default::default());
        let (mut player, _tx) = Player::new(ctx, "42".parse()?, station, Default::default());
        let track = Track {
            api_fetched: None,
            source: Source::File("station.wav".into()),
            title: "A Song".into(),
            artist: "Someone".into(),
            duration: Some(Duration::from_secs(65)),
        };
        player.radio.add(vec![track]);
        assert!(player.command(request("find", "  ")).await.is_err());
        assert!(player.command(request("find", "***")).await.is_err());
        let missing = player
            .command(request("find", "zzzzzzz"))
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("No close matches"));
        assert!(player.radio.queue.is_empty());
        player.command(request("q", "A SONG")).await?;
        player.command(request("queue", "1")).await?;
        assert_eq!(player.radio.queue.len(), 2);
        let queue = player.queue_message();
        queue.validate()?;
        assert!(
            queue.embeds.unwrap()[0]
                .footer
                .as_ref()
                .unwrap()
                .text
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
