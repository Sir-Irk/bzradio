//! One playback task owns the byte producer, decoder, stderr drains and Opus
//! encoder. Only pull input while decoding the next frame.
use crate::{
    Result,
    media::{self, Provider, SourceError, VideoId},
    radio::{Source, Track},
};
use discordrs::{VoiceRuntimeHandle, VoiceSpeakingFlags};
use opus2::{Application, Bitrate, Channels, Encoder};
#[cfg(test)]
use std::sync::Arc;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStdout, Command},
    sync::watch,
    task::JoinSet,
    time,
};

#[cfg(test)]
pub(crate) mod feed;
#[cfg(test)]
pub(crate) mod loopback;
#[cfg(test)]
pub(crate) mod probe;

const PERIOD: Duration = Duration::from_millis(20);
const SAMPLES: usize = 960 * 2;

pub(crate) enum Input {
    Station(Option<Provider>),
    #[cfg(test)]
    Generated(Arc<feed::Feed>),
}

// Each JoinSet owns one drain and aborts it on exceptional drop. Normal
// cancellation explicitly waits for both the child and its drain.
struct Process {
    child: Child,
    errors: JoinSet<Vec<u8>>,
}

impl Process {
    fn spawn(cmd: &mut Command) -> Result<Self> {
        let mut child = cmd
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stderr = child.stderr.take().expect("piped stderr");
        let mut errors = JoinSet::new();
        errors.spawn(async move {
            let mut tail = Vec::with_capacity(8192);
            let mut buf = [0; 2048];
            while let Ok(n) = stderr.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                tail.drain(..(tail.len() + n).saturating_sub(8192));
                tail.extend_from_slice(&buf[..n]);
            }
            tail
        });
        Ok(Self { child, errors })
    }

    async fn detail(&mut self) -> Result<Vec<u8>> {
        Ok(self
            .errors
            .join_next()
            .await
            .ok_or("missing diagnostics")??)
    }

    async fn stop(&mut self) -> Result<()> {
        if self.child.id().is_some() {
            let _ = self.child.start_kill();
            self.child.wait().await?;
        }
        self.errors.shutdown().await;
        Ok(())
    }

    async fn finish_source(&mut self, decoded: bool) -> Result<()> {
        match time::timeout(Duration::from_secs(2), self.child.wait()).await {
            Ok(status) => {
                if status?.success() {
                    return Ok(());
                }
                let detail = self.detail().await?;
                if decoded || !String::from_utf8_lossy(&detail).contains("Broken pipe") {
                    return Err(media::youtube_problem(&detail).into());
                }
            }
            Err(_) if decoded => {
                return Err(SourceError::Retryable("The YouTube stream did not finish.").into());
            }
            _ => {}
        }
        Ok(())
    }
}

async fn extractor(provider: Provider, id: &VideoId) -> Result<(Process, Stdio)> {
    let mut child = match provider {
        Provider::YtDlp => Process::spawn(media::youtube().args([
            "--no-playlist",
            "-f",
            "bestaudio/best",
            "-o",
            "-",
            "--",
            &id.url(),
        ]))?,
    };
    match child.child.stdout.take().expect("piped stdout").try_into() {
        Ok(pipe) => Ok((child, pipe)),
        Err(e) => {
            child.stop().await?;
            Err(e.into())
        }
    }
}

#[cfg(test)]
type Pump = std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>>;

struct Stream {
    input: Option<Process>,
    #[cfg(test)]
    pump: Option<Pump>,
    decoder: Process,
    pcm: ChildStdout,
    encoder: Encoder,
}

impl Stream {
    async fn open(track: &Track, input: &Input) -> Result<Self> {
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::Audio)?;
        encoder.set_bitrate(Bitrate::Bits(96_000))?;
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-threads",
            "1",
        ]);
        let mut cli = None;
        #[cfg(test)]
        let mut recording = None;
        match (&track.source, input) {
            (Source::File(path), _) => {
                cmd.stdin(Stdio::null())
                    .args(["-protocol_whitelist", "file", "-i"])
                    .arg(path);
            }
            (Source::Youtube(id), source) => {
                let pipe = match source {
                    #[cfg(test)]
                    Input::Generated(feed) => {
                        recording = Some((feed.clone(), feed.open(id).await?));
                        Stdio::piped()
                    }
                    Input::Station(provider) => {
                        if track.api_fetched.is_some() {
                            return Err(SourceError::Unavailable(
                                "No audio provider for API tracks.",
                            )
                            .into());
                        }
                        let provider = provider.ok_or("YouTube is disabled for this station.")?;
                        let (process, pipe) = extractor(provider, id).await?;
                        cli = Some(process);
                        pipe
                    }
                };
                cmd.stdin(pipe)
                    .args(["-protocol_whitelist", "pipe", "-i", "pipe:0"]);
            }
        }
        let mut decoder = match Process::spawn(cmd.args([
            "-map", "0:a:0", "-vn", "-ac", "2", "-ar", "48000", "-f", "s16le", "pipe:1",
        ])) {
            Ok(process) => process,
            Err(e) => {
                if let Some(mut input) = cli {
                    input.stop().await?;
                }
                return Err(e);
            }
        };
        let pcm = decoder.child.stdout.take().expect("piped PCM");
        #[cfg(test)]
        let pump = recording.map(|(feed, body)| {
            feed.decoder.send_replace(decoder.child.id());
            let stdin = decoder.child.stdin.take().expect("piped audio");
            Box::pin(feed.pump(body, stdin)) as Pump
        });
        Ok(Self {
            input: cli,
            #[cfg(test)]
            pump,
            decoder,
            pcm,
            encoder,
        })
    }

    async fn close(mut self) -> Result<()> {
        #[cfg(test)]
        self.pump.take();
        drop(self.pcm);
        let producer = async {
            if let Some(input) = &mut self.input {
                input.stop().await?;
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        };
        let (decoder, producer) = tokio::join!(self.decoder.stop(), producer);
        decoder.and(producer)
    }

    async fn read(&mut self, bytes: &mut [u8]) -> Result<usize> {
        #[cfg(test)]
        if let Some(pump) = &mut self.pump {
            tokio::select! {
                biased;
                result = pump => {
                    self.pump = None;
                    result?;
                }
                read = self.pcm.read(bytes) => {
                    let n = read?;
                    if n == 0 {
                        return Err(SourceError::Unavailable("FFmpeg stopped before the recording ended.").into());
                    }
                    return Ok(n);
                }
            }
        }
        Ok(self.pcm.read(bytes).await?)
    }

    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        let mut bytes = [0; SAMPLES * 2];
        let mut used = 0;
        while used < bytes.len() {
            let read = self.read(&mut bytes[used..]).await?;
            if read == 0 {
                break;
            }
            used += read;
        }
        if used == 0 {
            let decoded = self.decoder.child.wait().await?;
            // An empty pipe also makes FFmpeg fail. Report the producer's error first.
            if let Some(input) = &mut self.input {
                input.finish_source(decoded.success()).await?;
            }
            if !decoded.success() {
                let detail = self.decoder.detail().await?;
                let message = if String::from_utf8_lossy(&detail).contains("matches no streams") {
                    "This source contains no audio track."
                } else {
                    "FFmpeg could not decode the audio stream."
                };
                return Err(SourceError::Unavailable(message).into());
            }
            return Ok(None);
        }
        let mut stereo = [0i16; SAMPLES];
        for (out, pair) in stereo.iter_mut().zip(bytes.as_chunks::<2>().0) {
            *out = i16::from_le_bytes(*pair);
        }
        Ok(Some(self.encoder.encode_vec(&stereo, 1000)?))
    }
}

pub(crate) trait Voice {
    async fn lost(&self) {
        std::future::pending::<()>().await;
    }
    async fn ready(&self) -> Result<()>;
    fn speaking(&self, active: bool) -> Result<()>;
    async fn send(&self, frame: &[u8]) -> Result<()>;
    #[cfg(test)]
    fn opened(&self) {}
}

impl Voice for VoiceRuntimeHandle {
    async fn lost(&self) {
        // The voice runtime owns the only sender, including while paused.
        let mut state = self.subscribe();
        while state.changed().await.is_ok() {}
    }
    async fn ready(&self) -> Result<()> {
        if !self.is_playable() {
            time::timeout(Duration::from_secs(30), self.wait_until_playable())
                .await
                .map_err(|_| "waiting for DAVE keys timed out")??;
        }
        Ok(())
    }

    fn speaking(&self, active: bool) -> Result<()> {
        let flags = if active {
            VoiceSpeakingFlags::MICROPHONE
        } else {
            VoiceSpeakingFlags::default()
        };
        self.set_speaking(flags, 0)?;
        Ok(())
    }

    async fn send(&self, frame: &[u8]) -> Result<()> {
        let dave = self.dave_status();
        if !dave.ready || dave.protocol_version == 0 || !dave.can_send_audio() {
            return Err("DAVE session unavailable".into());
        }
        self.send_opus_frame(frame, PERIOD).await?;
        Ok(())
    }
}

pub async fn silence(voice: &impl Voice) -> Result<()> {
    for _ in 0..5 {
        voice.send(&[0xf8, 0xff, 0xfe]).await?;
        time::sleep(PERIOD).await;
    }
    voice.speaking(false)
}

pub(crate) struct Controls {
    pub paused: watch::Receiver<bool>,
    pub position: watch::Sender<Duration>,
    pub stop: watch::Receiver<bool>,
    pub shutdown: watch::Receiver<bool>,
}

impl Controls {
    async fn cancelled(&self, voice: &impl Voice) {
        let mut stop = self.stop.clone();
        let mut shutdown = self.shutdown.clone();
        tokio::select! {
            _ = stop.wait_for(|s| *s) => {}
            _ = shutdown.wait_for(|s| *s) => {}
            _ = voice.lost() => {}
        }
    }
}

pub(crate) async fn play(
    voice: &impl Voice,
    track: Track,
    input: Input,
    controls: Controls,
    delay: Duration,
) -> Result<()> {
    play_with_retry(
        &track.source,
        &controls.position,
        delay,
        || controls.cancelled(voice),
        || play_once(voice, &track, &input, &controls),
    )
    .await
}

async fn wait(delay: Duration, cancelled: impl Future<Output = ()>) -> Result<()> {
    if !delay.is_zero() {
        tokio::select! {
            biased;
            _ = cancelled => return Err("player stopped".into()),
            _ = time::sleep(delay) => {}
        }
    }
    Ok(())
}

// Both waits belong to the cancellable audio task. The station worker stays
// responsive to skip, leave, disconnect and shutdown throughout an outage.
async fn play_with_retry<F: Future<Output = Result<()>>, C: Future<Output = ()>>(
    source: &Source,
    position: &watch::Sender<Duration>,
    delay: Duration,
    cancelled: impl Fn() -> C,
    mut attempt: impl FnMut() -> F,
) -> Result<()> {
    wait(delay, cancelled()).await?;
    let result = attempt().await;
    if let Err(err) = &result
        && matches!(source, Source::Youtube(_))
        && position.borrow().is_zero()
        && matches!(
            err.downcast_ref::<SourceError>(),
            Some(SourceError::Retryable(_))
        )
    {
        log_error!("Could not start track: {err} Retrying once in 2 seconds.");
        wait(Duration::from_secs(2), cancelled()).await?;
        return attempt().await;
    }
    result
}

async fn play_once(
    voice: &impl Voice,
    track: &Track,
    input: &Input,
    controls: &Controls,
) -> Result<()> {
    let mut stream = tokio::select! {
        biased;
        _ = controls.cancelled(voice) => return Err("player stopped".into()),
        result = Stream::open(track, input) => result?,
    };
    #[cfg(test)]
    voice.opened();
    let result = tokio::select! {
        biased;
        _ = controls.cancelled(voice) => Err("player stopped".into()),
        result = render(voice, &mut stream, controls.paused.clone(), &controls.position) => result,
    };
    stream.close().await?;
    result
}

async fn render(
    voice: &impl Voice,
    stream: &mut Stream,
    mut paused: watch::Receiver<bool>,
    position: &watch::Sender<Duration>,
) -> Result<()> {
    let mut speaking = false;
    let mut elapsed = Duration::ZERO;
    let mut clock = time::interval(PERIOD);
    clock.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    loop {
        // Keep a partially read frame and its producer alive but unpolled
        // during pause. Only active read time counts toward the deadline.
        let next = stream.next();
        tokio::pin!(next);
        let mut remaining = Duration::from_secs(35);
        let frame = loop {
            if *paused.borrow_and_update() {
                if speaking {
                    silence(voice).await?;
                    speaking = false;
                }
                paused
                    .wait_for(|p| !*p)
                    .await
                    .map_err(|_| "player stopped")?;
            }
            let start = time::Instant::now();
            tokio::select! {
                biased;
                changed = paused.changed() => {
                    changed.map_err(|_| "player stopped")?;
                    remaining = remaining.saturating_sub(start.elapsed());
                }
                result = time::timeout(remaining, &mut next) => {
                    break result.map_err(|_| SourceError::Retryable("The audio source timed out."))??;
                }
            }
        };
        let Some(frame) = frame else { break };
        voice.ready().await?;
        if !speaking {
            voice.speaking(true)?;
            clock.reset_immediately();
            speaking = true;
        }
        clock.tick().await;
        voice.send(&frame).await?;
        elapsed += PERIOD;
        position.send_replace(elapsed);
    }
    if elapsed.is_zero() {
        return Err(SourceError::Unavailable("The audio stream was empty.").into());
    }
    silence(voice).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn youtube_startup_retries_once_then_propagates_the_final_result() {
        let source = Source::Youtube("abcdefghijk".parse().unwrap());
        let position = watch::Sender::default();
        for recover in [true, false] {
            let mut calls = Vec::new();
            let start = time::Instant::now();
            let result = play_with_retry(
                &source,
                &position,
                Duration::from_secs(4),
                std::future::pending,
                || {
                    calls.push(start.elapsed().as_secs());
                    std::future::ready(if recover && calls.len() == 2 {
                        Ok(())
                    } else {
                        Err(media::youtube_problem(b"Could not load").into())
                    })
                },
            )
            .await;
            assert_eq!(calls, [4, 6]);
            assert_eq!(result.is_ok(), recover);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn skips_unavailable_sources_and_never_restarts_a_song_midway() {
        let youtube = Source::Youtube("abcdefghijk".parse().unwrap());
        let file = Source::File("clip.wav".into());
        for (source, error, elapsed, attempts) in [
            (&youtube, "HTTP Error 403", Duration::ZERO, 2),
            (&youtube, "request timed out", Duration::ZERO, 2),
            (&youtube, "request timed out", PERIOD, 1),
            (&youtube, "Private video", Duration::ZERO, 1),
            (&youtube, "Video unavailable", Duration::ZERO, 1),
            (&youtube, "Sign in to confirm your age", Duration::ZERO, 1),
            (
                &youtube,
                "Requested format is not available",
                Duration::ZERO,
                1,
            ),
            (&youtube, "HTTP Error 429", Duration::ZERO, 1),
            (&file, "request timed out", Duration::ZERO, 1),
        ] {
            let position = watch::Sender::default();
            let mut calls = 0;
            let result = play_with_retry(
                source,
                &position,
                Duration::ZERO,
                std::future::pending,
                || {
                    calls += 1;
                    position.send_replace(elapsed);
                    std::future::ready(Err(media::youtube_problem(error.as_bytes()).into()))
                },
            )
            .await;
            assert!(result.is_err());
            assert_eq!(calls, attempts, "{error} at {elapsed:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_wait_never_opens_another_stream() {
        let source = Source::Youtube("abcdefghijk".parse().unwrap());
        let position = watch::Sender::default();
        for (delay, expected) in [(0, 1), (30, 0)] {
            let mut calls = 0;
            let playback = play_with_retry(
                &source,
                &position,
                Duration::from_secs(delay),
                std::future::pending,
                || {
                    calls += 1;
                    std::future::ready(Err(media::youtube_problem(b"load failed").into()))
                },
            );
            assert!(
                time::timeout(Duration::from_secs(1), playback)
                    .await
                    .is_err()
            );
            time::advance(Duration::from_secs(60)).await;
            assert_eq!(calls, expected);
        }
    }

    #[tokio::test]
    #[ignore = "live network check with a public spoken video, no Discord login"]
    async fn public_speech_stream() -> Result<()> {
        let library: media::Library =
            serde_json::from_str(r#"{"directory":"library","youtube":true}"#)?;
        let track = library
            .video("https://www.youtube.com/watch?v=jNQXAC9IVRw")
            .await?;
        let mut stream = Stream::open(&track, &Input::Station(Some(library.provider))).await?;
        let mut frames = 0;
        let mut decoder = opus2::Decoder::new(48_000, Channels::Stereo)?;
        let mut peak = 0;
        while let Some(frame) = time::timeout(Duration::from_secs(35), stream.next()).await?? {
            let mut pcm = [0; SAMPLES];
            assert_eq!(decoder.decode(&frame, &mut pcm, false)?, 960);
            peak = peak.max(pcm.iter().map(|s| s.unsigned_abs()).max().unwrap());
            frames += 1;
        }
        println!("Decoded {frames} speech frames, peak {peak}");
        assert!((850..1050).contains(&frames) && peak > 100);
        Ok(())
    }

    #[tokio::test]
    async fn local_stream_is_decodable_and_finishes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("clip with spaces.wav");
        let mut wav = hound::WavWriter::create(
            &path,
            hound::WavSpec {
                channels: 1,
                sample_rate: 24000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )?;
        for i in 0..2401 {
            wav.write_sample(if i % 48 < 24 { 2000i16 } else { -2000i16 })?;
        }
        wav.finalize()?;
        let library: media::Library =
            serde_json::from_value(serde_json::json!({"directory": dir.path()}))?;
        let cache = dir.path().join("cache.json");
        let media::Loaded { songs, spots, .. } = library
            .load(&cache, 42, media::CachePolicy::PreferCache)
            .await?;
        assert!(!cache.exists());
        assert_eq!(songs.len(), 1);
        assert!(spots.is_empty());
        let mut stream = Stream::open(&songs[0], &Input::Station(None)).await?;
        let mut decoder = opus2::Decoder::new(48_000, Channels::Stereo)?;
        let mut count = 0;
        let mut peak = 0;
        while let Some(frame) = stream.next().await? {
            let mut pcm = [0; SAMPLES];
            assert_eq!(decoder.decode(&frame, &mut pcm, false)?, 960);
            peak = peak.max(pcm.iter().map(|n| n.unsigned_abs()).max().unwrap());
            count += 1;
        }
        assert_eq!(count, 6);
        assert!(peak > 100);
        stream.close().await?;

        // Exercise the complete local send loop without a configured provider.
        let (_pause, _stop, controls) = loopback::controls();
        let probe = probe::Probe::default();
        play(
            &probe,
            songs[0].clone(),
            Input::Station(None),
            controls,
            Duration::ZERO,
        )
        .await?;
        assert_eq!(*probe.frames.borrow(), 6);
        assert_eq!(probe.silence.load(std::sync::atomic::Ordering::Relaxed), 5);
        Ok(())
    }
}
