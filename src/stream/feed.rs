//! Explicit injection only. A generated recording has one ID and a known WAV
//! length. The caller supplies a loopback port, never an address from chat.
use super::*;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{io::AsyncWriteExt, process::ChildStdin};

pub(crate) struct Feed {
    http: reqwest::Client,
    port: u16,
    lengths: HashMap<VideoId, u64>,
    pub read: AtomicUsize,
    pub written: AtomicUsize,
    pub decoder: watch::Sender<Option<u32>>,
}

impl Feed {
    pub fn new(port: u16, lengths: impl IntoIterator<Item = (VideoId, u64)>) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            port,
            lengths: lengths.into_iter().collect(),
            http: reqwest::Client::builder()
                .http1_only()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .pool_max_idle_per_host(0)
                .build()?,
            read: AtomicUsize::default(),
            written: AtomicUsize::default(),
            decoder: watch::Sender::default(),
        }))
    }

    pub(super) async fn open(&self, id: &VideoId) -> Result<reqwest::Response> {
        use SourceError::*;
        let expected = self
            .lengths
            .get(id)
            .ok_or(Unavailable("No recording for this ID."))?;
        let request = self
            .http
            .get(format!("http://127.0.0.1:{}/audio/{id}", self.port));
        let response = time::timeout(Duration::from_secs(5), request.send())
            .await
            .map_err(|_| Retryable("Audio open timed out."))?
            .map_err(|_| Retryable("Audio open failed."))?;
        match response.status().as_u16() {
            200 => {}
            429 => return Err(RateLimited.into()),
            403 | 408 | 500 | 502..=504 => return Err(Retryable("Audio producer failed.").into()),
            _ => return Err(Unavailable("Recording unavailable.").into()),
        }
        let mut ids = response.headers().get_all("x-recording-id").iter();
        if ids.next().map(|v| v.as_bytes()) != Some(id.to_string().as_bytes())
            || ids.next().is_some()
        {
            return Err(Unavailable("Recording ID mismatch.").into());
        }
        match response.content_length() {
            Some(0) => Err(Unavailable("The audio stream was empty.").into()),
            Some(n) if n == *expected => Ok(response),
            _ => Err(Unavailable("Unexpected recording length.").into()),
        }
    }

    // Polled inline with PCM reads. No queue, detached writer or whole-body
    // timeout. A blocked stdin retains at most one bounded HTTP data frame.
    pub(super) async fn pump(
        self: Arc<Self>,
        mut body: reqwest::Response,
        mut stdin: ChildStdin,
    ) -> Result<()> {
        let mut remaining = body.content_length().unwrap();
        let short = || SourceError::Retryable("The audio body was truncated.");
        while let Some(chunk) = body.chunk().await.map_err(|_| short())? {
            if chunk.len() > 512 * 1024 || chunk.len() as u64 > remaining {
                return Err(SourceError::Unavailable("Invalid audio chunk.").into());
            }
            self.read.fetch_add(chunk.len(), Ordering::Relaxed);
            for part in chunk.chunks(8192) {
                stdin
                    .write_all(part)
                    .await
                    .map_err(|_| SourceError::Unavailable("FFmpeg closed the audio pipe early."))?;
                self.written.fetch_add(part.len(), Ordering::Relaxed);
            }
            remaining -= chunk.len() as u64;
        }
        if remaining != 0 {
            return Err(short().into());
        }
        Ok(())
    }
}
