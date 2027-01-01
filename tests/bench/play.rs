// Current builds implement the same voice interface as Discord. Historical
// snapshots still need the copied loop in run.py.
impl Voice for Sink {
    fn opened(&self) {
        self.opened.set(Some(Instant::now()));
    }

    async fn ready(&self) -> Result<()> {
        if !self.is_playable() {
            self.wait_until_playable().await?;
        }
        Ok(())
    }

    fn speaking(&self, active: bool) -> Result<()> {
        self.set_speaking(
            if active {
                VoiceSpeakingFlags::MICROPHONE
            } else {
                VoiceSpeakingFlags::default()
            },
            0,
        )
    }

    async fn send(&self, frame: &[u8]) -> Result<()> {
        let dave = self.dave_status();
        assert!(dave.ready && dave.protocol_version > 0 && dave.can_send_audio());
        self.send_opus_frame(frame, PERIOD).await
    }
}

thread_local! {
    static FEED: std::cell::RefCell<Option<Arc<feed::Feed>>> = const { std::cell::RefCell::new(None) };
}

pub fn configure(frames: u64) -> Result<()> {
    if std::env::var("AUDIO")? == "rust" {
        let port = std::env::var("PORT")?.parse()?;
        let n = std::env::var("SAMPLES")?.parse::<usize>()?;
        generated(port, n, frames)?;
    }
    Ok(())
}

pub fn generated(port: u16, n: usize, frames: u64) -> Result<()> {
    let ids = (0..1000)
        .map(|i| format!("{i:011}"))
        .chain((0..n).map(|i| format!("c{i:010}")));
    let feed = feed::Feed::new(
        port,
        ids.map(|id| (id.parse().unwrap(), 44 + frames * 3840)),
    )?;
    FEED.replace(Some(feed));
    Ok(())
}

async fn play_once(
    sink: &Sink,
    track: &Track,
    paused: watch::Receiver<bool>,
    position: &watch::Sender<Duration>,
) -> Result<()> {
    let input = FEED.with_borrow(|feed| {
        feed.clone()
            .map_or(Input::Station(Some(Provider::default())), Input::Generated)
    });
    let (stop, stopping) = watch::channel(false);
    let controls = Controls {
        paused,
        position: position.clone(),
        stop: stopping,
        shutdown: stop.subscribe(),
    };
    super::play_once(sink, track, &input, &controls).await
}
