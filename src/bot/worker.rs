//! One worker owns the radio. While metadata is pending it still services voice
//! and the player, but serializes edits to the library and request queue.
use super::{Input, Playback, Player, Result, Selection, Station};
use discordrs::{Context, GuildId, UserId, VoiceConnectionStatus};
use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc, watch},
    task::JoinSet,
    time,
};

const CAPACITY: usize = 32;
const UPDATE_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct Workers {
    pub(super) senders: HashMap<GuildId, mpsc::Sender<Input>>,
    tasks: JoinSet<()>,
    shutdown: watch::Sender<bool>,
}

impl Workers {
    pub(super) fn sender(
        &mut self,
        ctx: &Context,
        me: UserId,
        station: &Station,
    ) -> Option<&mpsc::Sender<Input>> {
        if *self.shutdown.borrow() {
            return None;
        }
        let guild = station.guild;
        if self
            .senders
            .get(&guild)
            .is_some_and(mpsc::Sender::is_closed)
        {
            self.senders.remove(&guild);
        }
        Some(self.senders.entry(guild).or_insert_with(|| {
            let (player, tx) = Player::new(ctx.clone(), me, station.clone(), self.shutdown.clone());
            self.tasks.spawn(player.run());
            tx
        }))
    }

    pub(super) async fn shutdown(workers: &Mutex<Self>) {
        // Close admission before signalling the workers. Keep the senders
        // alive while in-flight commands finish their Discord cleanup.
        let (_senders, mut tasks) = {
            let mut workers = workers.lock().await;
            workers.shutdown.send_replace(true);
            (
                std::mem::take(&mut workers.senders),
                std::mem::take(&mut workers.tasks),
            )
        };
        let drain = async {
            while let Some(result) = tasks.join_next().await {
                if let Err(err) = result {
                    log_error!("Player worker failed: {err}");
                }
            }
        };
        if time::timeout(Duration::from_secs(15), drain).await.is_err() {
            log_error!("Timed out stopping {} player(s)", tasks.len());
            // Dropping the JoinSet aborts any remaining workers.
        }
    }
}

pub(super) struct Worker {
    requests: mpsc::Receiver<Input>,
    deferred: VecDeque<Input>,
    update: time::Interval,
    start_cancelled: bool,
    start_waited: bool,
    resolving_queue: bool,
}

enum Event {
    Input(Input),
    Finished(Result<()>),
    Refresh,
}

impl Worker {
    pub(super) fn new() -> (Self, mpsc::Sender<Input>) {
        let (tx, requests) = mpsc::channel(CAPACITY);
        let mut update = time::interval(UPDATE_INTERVAL);
        update.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let worker = Self {
            requests,
            deferred: VecDeque::new(),
            update,
            start_cancelled: false,
            start_waited: false,
            resolving_queue: false,
        };
        (worker, tx)
    }

    // Only the waits are cancellable. Once selected, finish handling the
    // event even if the metadata becomes ready during a Discord request.
    async fn next(&mut self, active: &mut Option<Playback>, loading: bool) -> Option<Event> {
        tokio::select! {
            msg = async {
                if !loading && let Some(input) = self.deferred.pop_front() {
                    return Some(input);
                }
                self.requests.recv().await
            } => msg.map(Event::Input),
            done = async { (&mut active.as_mut().unwrap().task).await }, if active.is_some() => {
                Some(Event::Finished(done.unwrap_or_else(|_| Err("Audio task stopped.".into()))))
            }
            _ = self.update.tick() => Some(Event::Refresh),
        }
    }
}

impl Player {
    pub(crate) fn begin_start(&mut self) {
        self.worker.start_cancelled = false;
        self.worker.start_waited = false;
    }

    pub(crate) fn start_waited(&self) -> bool {
        self.worker.start_waited
    }

    pub(crate) fn start_cancelled(&self) -> bool {
        self.worker.start_cancelled
    }

    pub(crate) fn cancel_starts(&mut self) {
        self.worker.start_cancelled = true;
        self.worker
            .deferred
            .retain(|input| !matches!(input, Input::Command(req) if req.starts_playback()));
    }

    async fn respond(&self, response: Result<String>) {
        match response {
            Ok(text) if text.is_empty() => {}
            Ok(text) => self.reply(&text).await,
            Err(err) if err.is::<discordrs::DiscordError>() => {
                log_error!("Discord command error: {err}");
                self.reply("Discord could not complete that command. Check permissions.")
                    .await;
            }
            Err(err) => self.reply(&err.to_string()).await,
        }
    }

    pub(crate) fn expire_catalog(&mut self) {
        self.expire_before_next_tick(false);
    }

    fn expire_before_next_tick(&mut self, idle_tick: bool) {
        if let Some(now) = self.station.library.expire() {
            // On periodic maintenance retire copies that would otherwise
            // cross the age limit before the next tick.
            let now = if idle_tick && now > 0 {
                now + UPDATE_INTERVAL.as_secs() as i64 + 1
            } else {
                now
            };
            self.radio.expire(now);
            self.expire_listings(now);
            if self.radio.last.is_none() {
                self.panel = None;
            }
        }
    }

    async fn service(&mut self, event: Event) -> Option<Input> {
        self.expire_before_next_tick(matches!(event, Event::Refresh));
        match event {
            Event::Input(input) => return Some(input),
            Event::Finished(outcome) => self.finished(outcome).await,
            Event::Refresh => {
                if let Some((channel, _)) = &self.voice {
                    let connected = self
                        .ctx
                        .voice()
                        .read()
                        .await
                        .connection(self.station.guild)
                        .is_some_and(|s| {
                            s.status == VoiceConnectionStatus::Connected && s.channel_id == *channel
                        });
                    if !connected {
                        self.cancel_starts();
                        self.leave_quietly().await;
                    } else if self.active.is_some() && self.panel.is_some() {
                        self.show(super::PanelUpdate::Refresh).await;
                    }
                }
            }
        }
        None
    }

    pub(crate) async fn load_media<T>(
        &mut self,
        label: &str,
        work: impl AsyncFnOnce(&super::Station) -> Result<T>,
    ) -> Result<T> {
        self.worker.start_waited = true;
        let ctx = self.ctx.clone();
        let station = self.station.clone();
        let loading = Self::while_loading(
            &ctx,
            &station,
            label,
            self.shutdown.subscribe(),
            Box::pin(work(&station)),
        );
        tokio::pin!(loading);
        loop {
            if *self.shutdown.borrow() {
                return loading.await;
            }
            let event = tokio::select! {
                result = &mut loading => return result,
                event = self.worker.next(&mut self.active, true) => event.ok_or("Player stopped.")?,
            };
            let Some(input) = self.service(event).await else {
                continue;
            };
            if let Input::Command(req) = &input
                && let Some(result) = self.control(req).await.transpose()
            {
                self.respond(result).await;
            } else if self.worker.deferred.len() < CAPACITY {
                self.worker.deferred.push_back(input);
            } else {
                let busy = "Too many pending requests. Try again shortly.";
                match input {
                    Input::Command(_) => self.reply(busy).await,
                    Input::List(click) => self.list_response(click, busy.into()).await,
                }
            }
        }
    }

    // At the end of a single song keep the connection just long enough to
    // resolve a request the listener already submitted. An explicit leave
    // drops the handle, so late queue results can never reconnect the bot.
    pub(super) fn pending_queue(&self) -> bool {
        self.worker.resolving_queue
            || self.worker.deferred.iter().any(|input| match input {
                Input::Command(req) => matches!(req.command.as_str(), "queue" | "q"),
                Input::List(click) => click.queues_song(),
            })
    }

    async fn run(mut self) {
        // Sweep on startup and while idle, including during a stalled load.
        // The worker never waits for directory locks, parsing or fsync.
        let mut maintenance = JoinSet::new();
        if self.station.library.uses_api() {
            let station = self.station.clone();
            maintenance.spawn(async move {
                loop {
                    if station
                        .library
                        .sweep_snapshot(&station.cache_dir(), station.guild.get())
                        .await
                        .is_err()
                    {
                        log_error!("Could not clean up expired API playlists.");
                    }
                    time::sleep(crate::media::SNAPSHOT_SWEEP).await;
                }
            });
        }
        let mut stopping = self.shutdown.subscribe();
        loop {
            let event = tokio::select! {
                biased;
                _ = stopping.wait_for(|stop| *stop) => break,
                event = self.worker.next(&mut self.active, false) => event,
            };
            let Some(event) = event else { break };
            match self.service(event).await {
                Some(Input::Command(req)) => {
                    self.worker.resolving_queue = matches!(req.command.as_str(), "queue" | "q");
                    let result = self.command(req).await;
                    self.worker.resolving_queue = false;
                    if *stopping.borrow() {
                        break;
                    }
                    self.respond(result).await;
                }
                Some(Input::List(click)) => self.handle_list(click).await,
                None => continue,
            }
            if *stopping.borrow() {
                break;
            }
            if self.voice.is_some() && !self.playing() {
                if let Some(next) = self.radio.queue.pop_front() {
                    self.start(Selection::Request(next)).await;
                } else if !self.pending_queue() {
                    self.leave_quietly().await;
                }
            }
        }
        self.leave_quietly().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bot::{Config, Request},
        radio::{Source, Track},
    };
    use discordrs::RestClient;
    use std::sync::Arc;

    fn player() -> Result<(Player, mpsc::Sender<Input>)> {
        let mut config: Config = serde_json::from_str(include_str!("../../radio.example.json"))?;
        let mut station = config.stations.remove(0);
        station.library.youtube = false;
        // Even the command acknowledgements must stay offline.
        let http = RestClient::builder("test", None)
            .api_base("offline://test")
            .build()?;
        let ctx = Context::new(Arc::new(http), Default::default());
        Ok(Player::new(ctx, "42".parse()?, station, Default::default()))
    }

    fn request(command: &str, args: &str) -> Request {
        Request {
            user: "123".parse().unwrap(),
            id: "456".parse().unwrap(),
            command: command.into(),
            args: args.into(),
        }
    }

    fn song(title: &str) -> Track {
        Track {
            api_fetched: None,
            source: Source::File(title.into()),
            title: title.into(),
            artist: String::new(),
            duration: None,
        }
    }

    #[tokio::test]
    async fn unavailable_tracks_keep_advancing_with_bounded_delays_until_recovery() -> Result<()> {
        let (mut player, _tx) = player()?;
        player.radio.continuous = true;
        player.radio.looping = true;
        player.radio.queue.extend([song("First"), song("Second")]);
        player.radio.add(vec![song("A"), song("B")]);
        let error = crate::media::youtube_problem(b"Video unavailable");
        for (title, seconds) in [
            ("First", 0),
            ("Second", 0),
            ("A", 2),
            ("B", 4),
            ("A", 8),
            ("B", 16),
            ("A", 30),
            ("B", 30),
        ] {
            let delay = player
                .failures
                .skip_delay(Some(&error), &player.radio, true);
            assert_eq!(delay, Some(Duration::from_secs(seconds)));
            let next = player.radio.advance(true).unwrap();
            assert_eq!(player.radio.begin(next).title, title);
            player.radio.finish(Duration::ZERO);
        }

        // A successful track clears the backoff and restores normal repeat.
        player.finished(Ok(())).await;
        assert!(player.radio.continuous && player.radio.looping);
        assert_eq!(player.failures.consecutive, 0);
        assert_eq!(
            player
                .failures
                .skip_delay(Some(&error), &player.radio, true),
            Some(Duration::ZERO)
        );
        Ok(())
    }

    #[tokio::test]
    async fn recovery_respects_voice_loss_queue_end_rate_limits_and_internal_errors() -> Result<()>
    {
        let (mut player, _tx) = player()?;
        let failures = &mut player.failures;
        let radio = &mut player.radio;
        let error = crate::media::youtube_problem(b"HTTP Error 429");
        assert_eq!(failures.skip_delay(Some(&error), radio, true), None);
        radio.queue.push_back(song("Next"));
        assert_eq!(
            failures.skip_delay(Some(&error), radio, true),
            Some(Duration::from_secs(30))
        );
        radio.continuous = true;
        assert_eq!(failures.skip_delay(Some(&error), radio, false), None);
        assert!(failures.skip_delay(None, radio, true).is_some());
        assert!(failures.skip_delay(None, radio, true).is_some());
        assert_eq!(failures.skip_delay(None, radio, true), None);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_removes_the_notice_even_if_the_post_is_in_flight() {
        let (stop, shutdown) = watch::channel(false);
        let id = "202".parse().unwrap();
        let mut removed = None;
        let post = async {
            stop.send_replace(true);
            time::sleep(Duration::from_millis(50)).await;
            Some(id)
        };
        let remove = async |message| {
            removed = Some(message);
        };
        let work = std::future::pending::<Result<()>>();
        let result = time::timeout(
            Duration::from_secs(2),
            Player::with_notice(shutdown, work, post, remove),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        assert_eq!(removed, Some(id));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_a_pending_lookup_and_awaits_the_player() -> Result<()> {
        let (mut player, tx) = player()?;
        let station = player.station.clone();
        let ctx = player.ctx.clone();
        let me = player.me;
        let (position_tx, position) = watch::channel(Duration::from_secs(12));
        player.active = Some(Playback {
            stop: Default::default(),
            task: tokio::spawn(std::future::pending()),
            pause: watch::Sender::default(),
            position,
        });
        let mut workers = Workers::default();
        player.shutdown = workers.shutdown.clone();
        workers.senders.insert(station.guild, tx);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finished, mut done) = tokio::sync::oneshot::channel();
        workers.tasks.spawn(async move {
            let lookup = player.load_media("Refreshing…", async |_| {
                started.send(()).unwrap();
                std::future::pending::<Result<()>>().await
            });
            assert!(lookup.await.is_err());
            player.run().await;
            finished.send(()).unwrap();
        });
        let workers = Mutex::new(workers);
        ready.await?;
        time::timeout(Duration::from_secs(1), Workers::shutdown(&workers)).await?;
        done.try_recv()?;
        assert!(position_tx.is_closed());
        assert!(workers.lock().await.sender(&ctx, me, &station).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn playback_and_controls_progress_while_queue_edits_wait_in_order() -> Result<()> {
        let (mut player, tx) = player()?;
        let (pause, _) = watch::channel(false);
        let (position_tx, position) = watch::channel(Duration::from_secs(10));
        player.active = Some(Playback {
            stop: Default::default(),
            task: tokio::spawn(async { Ok(()) }),
            pause,
            position,
        });
        player.radio.queue.extend([song("First"), song("Second")]);
        for cmd in ["clearq", "q", "loop"] {
            tx.try_send(Input::Command(request(cmd, "New"))).unwrap();
        }

        // The lookup cannot finish until the worker has observed EOF and
        // received all three commands. No real-time ordering assumptions.
        let lookup = player.load_media("Refreshing…", async |_| {
            position_tx.closed().await;
            drop(tx.reserve_many(CAPACITY).await.unwrap());
            Ok(17)
        });
        assert_eq!(time::timeout(Duration::from_secs(2), lookup).await??, 17);
        assert!(!player.playing());
        assert_eq!(player.stopped_at, Duration::from_secs(10));
        assert!(player.radio.looping);
        assert_eq!(player.radio.queue.len(), 1);
        assert_eq!(player.radio.queue[0].title, "Second");

        player.radio.add(vec![song("New")]);
        for expected in ["clearq", "q"] {
            let req = loop {
                let event = player.worker.next(&mut player.active, false).await.unwrap();
                if let Some(Input::Command(req)) = player.service(event).await {
                    break req;
                }
            };
            assert_eq!(req.command, expected);
            player.command(req).await?;
        }
        assert_eq!(player.radio.queue.len(), 1);
        assert_eq!(player.radio.queue[0].title, "New");
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_discards_only_older_starts() -> Result<()> {
        let (mut player, _tx) = player()?;
        player.begin_start();
        for cmd in ["p", "radio", "queue", "play"] {
            player
                .worker
                .deferred
                .push_back(Input::Command(request(cmd, "test")));
        }
        player.cancel_starts();
        assert!(player.start_cancelled());
        assert_eq!(player.worker.deferred.len(), 1);
        assert!(player.pending_queue());
        player.begin_start();
        assert!(!player.start_cancelled());
        Ok(())
    }

    #[tokio::test]
    async fn radio_loads_songs_and_spots_before_consuming_requests() -> Result<()> {
        let (mut player, _tx) = player()?;
        let dir = tempfile::tempdir()?;
        player.station.library.directory = dir.path().into();
        let spots = dir.path().join("commercials");
        std::fs::create_dir(&spots)?;
        for path in [dir.path().join("Station.wav"), spots.join("Spot.wav")] {
            let mut wav = hound::WavWriter::create(
                path,
                hound::WavSpec {
                    channels: 1,
                    sample_rate: 48000,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )?;
            wav.write_sample(0i16)?;
            wav.finalize()?;
        }

        player.radio.queue.push_back(song("Request"));
        player.prepare_start(&request("play", "")).await?;
        assert!(!player.radio.library_loaded());
        player.prepare_start(&request("radio", "")).await?;
        assert_eq!(player.radio.commercials[0].title, "Spot");
        assert_eq!(player.radio.advance(true).unwrap().track().title, "Request");
        player.radio.continuous = true;
        let rotation = player.radio.advance(false).unwrap();
        assert_eq!(player.radio.begin(rotation).title, "Station");
        player.radio.finish(Duration::from_millis(20));
        assert_eq!(player.radio.advance(false).unwrap().track().title, "Spot");

        player.radio.clear();
        player.radio.add_session(vec![song("Session")]);
        player.prepare_start(&request("radio", "")).await?;
        assert_eq!(player.radio.songs.len(), 2);
        assert_eq!(player.radio.commercials.len(), 1);
        assert_eq!(player.radio.request_matches("Session").len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn failed_radio_load_keeps_requests_and_can_retry() -> Result<()> {
        let (mut player, _tx) = player()?;
        let dir = tempfile::tempdir()?;
        player.station.library.directory = dir.path().into();
        player.station.library.playlist = Some("PLoriginal123".to_owned().try_into()?);
        player.radio.queue.push_back(song("Request"));
        let radio = request("radio", "");
        assert!(player.prepare_start(&radio).await.is_err());
        assert!(!player.radio.library_loaded());
        player.station.library.playlist = None;
        player.prepare_start(&radio).await?;
        assert!(player.radio.library_loaded());
        assert_eq!(player.radio.queue[0].title, "Request");
        Ok(())
    }

    #[cfg(unix)]
    mod catalog;
    mod http;
}
