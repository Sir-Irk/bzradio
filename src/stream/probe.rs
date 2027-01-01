//! Offline voice endpoint. Observe the signal in accepted Opus packets.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

#[derive(Default)]
pub(crate) struct Probe {
    pub disconnected: watch::Sender<bool>,
    pub failed: AtomicBool,
    decoder: std::sync::Mutex<Option<opus2::Decoder>>,
    pub frames: watch::Sender<usize>,
    pub silence: AtomicUsize,
    pub crossings: watch::Sender<usize>,
}

impl Voice for Probe {
    fn opened(&self) {
        *self.decoder.lock().unwrap() = Some(opus2::Decoder::new(48000, Channels::Stereo).unwrap());
    }
    async fn lost(&self) {
        let _ = self.disconnected.subscribe().wait_for(|lost| *lost).await;
    }
    async fn ready(&self) -> Result<()> {
        Ok(())
    }
    fn speaking(&self, _: bool) -> Result<()> {
        Ok(())
    }
    async fn send(&self, frame: &[u8]) -> Result<()> {
        if frame == [0xf8, 0xff, 0xfe] {
            self.silence.fetch_add(1, Relaxed);
            return Ok(());
        }
        if self.failed.load(Relaxed) {
            return Err("voice send failed".into());
        }
        let mut pcm = [0; SAMPLES];
        let mut state = self.decoder.lock().unwrap();
        let decoder = state.as_mut().unwrap();
        assert_eq!(decoder.decode(frame, &mut pcm, false)?, 960);
        // Positive crossings on the left channel after the codec lookahead.
        let count = pcm[960..]
            .windows(3)
            .step_by(2)
            .filter(|x| x[0] <= 0 && x[2] > 0)
            .count();
        self.crossings.send_replace(count);
        self.frames.send_modify(|n| *n += 1);
        Ok(())
    }
}
