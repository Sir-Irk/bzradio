// Included only in the temporary test build, beside the real Stream.
use super::*;
use std::{cell::Cell, time::Instant};

thread_local! {
    static PCM: Cell<Option<Instant>> = const { Cell::new(None) };
    pub static CONTROL: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub fn decoded() {
    if PCM.get().is_none() {
        PCM.set(Some(Instant::now()));
    }
}

#[derive(Default)]
pub struct Sink {
    opened: Cell<Option<Instant>>,
    first: Cell<Option<Instant>>,
    last: Cell<Option<Instant>>,
    frames: Cell<usize>,
    silent: Cell<usize>,
    pub ready: bool,
    pub protocol_version: u8,
}

impl Sink {
    fn is_playable(&self) -> bool {
        true
    }
    async fn wait_until_playable(&self) -> Result<()> {
        Ok(())
    }
    fn dave_status(&self) -> &Self {
        self
    }
    fn can_send_audio(&self) -> bool {
        true
    }
    fn set_speaking(&self, _: VoiceSpeakingFlags, _: u8) -> Result<()> {
        Ok(())
    }

    async fn send_opus_frame(&self, frame: &[u8], period: Duration) -> Result<()> {
        assert_eq!(period, PERIOD);
        if frame != [0xf8, 0xff, 0xfe] {
            if self.frames.get() == 0 {
                let mut decoder = opus2::Decoder::new(48000, Channels::Stereo)?;
                let mut pcm = [0; SAMPLES];
                assert_eq!(decoder.decode(frame, &mut pcm, false)?, 960);
                assert!(pcm.iter().any(|sample| sample.unsigned_abs() > 100));
                self.first.set(Some(Instant::now()));
            }
            self.frames.set(self.frames.get() + 1);
            self.last.set(Some(Instant::now()));
        } else {
            self.silent.set(self.silent.get() + 1);
        }
        Ok(())
    }
}

pub async fn measure(track: &Track) -> Result<[Instant; 4]> {
    PCM.set(None);
    let sink = Sink {
        ready: true,
        protocol_version: 1,
        ..Default::default()
    };
    let (_pause, paused) = watch::channel(false);
    let position = watch::Sender::default();
    play_once(&sink, track, paused, &position).await?;
    assert_eq!(sink.frames.get(), 2);
    assert_eq!(sink.silent.get(), 5);
    assert_eq!(*position.borrow(), 2 * PERIOD);
    Ok([
        sink.opened.get().unwrap(),
        PCM.get().unwrap(),
        sink.first.get().unwrap(),
        sink.last.get().unwrap(),
    ])
}

// Separate, untimed feasibility checks. Dropping play_once models the
// playback task being aborted on skip, including before the first byte.
pub async fn exercise_controls(track: &Track) -> Result<()> {
    use std::{fs, path::Path};
    let sink = Sink {
        ready: true,
        protocol_version: 1,
        ..Default::default()
    };
    let (pause, paused) = watch::channel(false);
    let (position, mut observed) = watch::channel(Duration::ZERO);
    {
        let mut play = Box::pin(play_once(&sink, track, paused, &position));
        tokio::select! {
            result = &mut play => panic!("ended before pause: {result:?}"),
            _ = observed.changed() => {}
        }
        pause.send_replace(true);
        assert!(
            time::timeout(Duration::from_millis(160), &mut play)
                .await
                .is_err()
        );
        // One frame may already be waiting on the 20 ms clock.
        let paused_at = sink.frames.get();
        assert!((1..=2).contains(&paused_at));
        assert!(
            time::timeout(Duration::from_millis(80), &mut play)
                .await
                .is_err()
        );
        assert_eq!(sink.frames.get(), paused_at);
        pause.send_replace(false);
        play.await?;
        assert_eq!(sink.frames.get(), 10);
    }
    for stall in [false, true] {
        if stall {
            fs::write("cancel", [])?;
        }
        let (position, mut observed) = watch::channel(Duration::ZERO);
        let mut play = Box::pin(play_once(&sink, track, pause.subscribe(), &position));
        let stop = async {
            if stall {
                while !Path::new("cancel-ready").exists() {
                    time::sleep(Duration::from_millis(2)).await;
                }
            } else {
                observed.changed().await.unwrap();
            }
        };
        tokio::select! {
            result = &mut play => panic!("ended before skip: {result:?}"),
            done = time::timeout(Duration::from_secs(3), stop) => done?
        }
        drop(play);
        assert_eq!(sink.frames.get(), 11);
        let pid = fs::read_to_string("decoder-pid")?;
        time::timeout(Duration::from_secs(2), async {
            while Path::new(&format!("/proc/{}", pid.trim())).exists()
                || (stall && !Path::new("cancelled").exists())
            {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
    }
    fs::remove_file("cancel")?;
    Ok(())
}
