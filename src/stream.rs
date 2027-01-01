//! Decode one frame at a time. Pausing stops reads, applying backpressure to
//! FFmpeg and yt-dlp. Dropping the stream stops both child processes.
use crate::{
    Result,
    media::{self, Provider, SourceError, VideoId},
    radio::{Source, Track},
};
use discordrs::{VoiceRuntimeHandle, VoiceSpeakingFlags};
use opus2::{Application, Bitrate, Channels, Encoder};
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStdout, Command},
    sync::watch,
    task::JoinHandle,
    time,
};

const PERIOD: Duration = Duration::from_millis(20);
const SAMPLES: usize = 960 * 2;

// Drain stderr concurrently so a noisy child cannot block its stdout pipe.
// Keep only a small tail for classification, never a full log or signed URLs.
fn diagnostics(child: &mut Child) -> Result<JoinHandle<Vec<u8>>> {
    let mut stderr = child.stderr.take().ok_or("missing diagnostic pipe")?;
    Ok(tokio::spawn(async move {
        let mut tail = Vec::new();
        let mut buf = [0; 2048];
        while let Ok(n) = stderr.read(&mut buf).await {
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > 8192 {
                tail.drain(..tail.len() - 8192);
            }
        }
        tail
    }))
}

// The owner of the byte pipe also owns its kill-on-drop producer. Dropping
// playback while opening, reading or paused cancels the producer and decoder.
struct AudioSource {
    child: Child,
    errors: JoinHandle<Vec<u8>>,
}

impl AudioSource {
    fn open(provider: Provider, id: &VideoId) -> Result<(Self, Stdio)> {
        let mut child = match provider {
            Provider::YtDlp => media::youtube()
                .args([
                    "--no-playlist",
                    "-f",
                    "bestaudio/best",
                    "-o",
                    "-",
                    "--",
                    &id.url(),
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        };
        let pipe = child
            .stdout
            .take()
            .ok_or("missing media stream")?
            .try_into()?;
        let errors = diagnostics(&mut child)?;
        Ok((Self { child, errors }, pipe))
    }

    async fn finish(mut self, decoded: bool) -> Result<()> {
        match time::timeout(Duration::from_secs(2), self.child.wait()).await {
            Ok(status) => {
                if status?.success() {
                    return Ok(());
                }
                let detail = self.errors.await?;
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

struct Stream {
    input: Option<AudioSource>,
    decoder_errors: JoinHandle<Vec<u8>>,
    decoder: Child,
    pcm: ChildStdout,
    encoder: Encoder,
}

impl Stream {
    fn open(track: &Track, provider: Option<Provider>) -> Result<Self> {
        let mut cmd = Command::new("ffmpeg");
        cmd.kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-threads",
                "1",
            ]);
        let input = match &track.source {
            Source::File(path) => {
                cmd.stdin(Stdio::null())
                    .args(["-protocol_whitelist", "file", "-i"])
                    .arg(path);
                None
            }
            Source::Youtube(id) => {
                let provider = provider.ok_or("YouTube is disabled for this station.")?;
                let (source, pipe) = AudioSource::open(provider, id)?;
                cmd.stdin(pipe)
                    .args(["-protocol_whitelist", "pipe", "-i", "pipe:0"]);
                Some(source)
            }
        };
        let mut decoder = cmd
            .args([
                "-map", "0:a:0", "-vn", "-ac", "2", "-ar", "48000", "-f", "s16le", "pipe:1",
            ])
            .spawn()?;
        let decoder_errors = diagnostics(&mut decoder)?;
        let pcm = decoder.stdout.take().ok_or("missing PCM output")?;
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::Audio)?;
        encoder.set_bitrate(Bitrate::Bits(96_000))?;
        Ok(Self {
            input,
            decoder,
            decoder_errors,
            pcm,
            encoder,
        })
    }

    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        let mut bytes = [0; SAMPLES * 2];
        let mut used = 0;
        while used < bytes.len() {
            let read = self.pcm.read(&mut bytes[used..]).await?;
            if read == 0 {
                break;
            }
            used += read;
        }
        if used == 0 {
            let decoded = self.decoder.wait().await?;
            // An empty pipe also makes FFmpeg fail. Report the producer's error first.
            if let Some(input) = self.input.take() {
                input.finish(decoded.success()).await?;
            }
            if !decoded.success() {
                let detail = (&mut self.decoder_errors).await?;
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

pub async fn silence(voice: &VoiceRuntimeHandle) -> Result<()> {
    for _ in 0..5 {
        voice.send_opus_frame(&[0xf8, 0xff, 0xfe], PERIOD).await?;
        time::sleep(PERIOD).await;
    }
    voice.set_speaking(VoiceSpeakingFlags::default(), 0)?;
    Ok(())
}

pub async fn play(
    voice: Arc<VoiceRuntimeHandle>,
    track: Track,
    provider: Option<Provider>,
    paused: watch::Receiver<bool>,
    position: watch::Sender<Duration>,
    delay: Duration,
) -> Result<()> {
    play_with_retry(&track.source, &position, delay, || {
        play_once(&voice, &track, provider, paused.clone(), &position)
    })
    .await
}

// Both waits belong to the cancellable audio task. The station worker stays
// responsive to skip, leave, disconnect and shutdown throughout an outage.
async fn play_with_retry<F: Future<Output = Result<()>>>(
    source: &Source,
    position: &watch::Sender<Duration>,
    delay: Duration,
    mut attempt: impl FnMut() -> F,
) -> Result<()> {
    if !delay.is_zero() {
        time::sleep(delay).await;
    }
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
        time::sleep(Duration::from_secs(2)).await;
        return attempt().await;
    }
    result
}

async fn play_once(
    voice: &VoiceRuntimeHandle,
    track: &Track,
    provider: Option<Provider>,
    mut paused: watch::Receiver<bool>,
    position: &watch::Sender<Duration>,
) -> Result<()> {
    let mut stream = Stream::open(track, provider)?;
    let mut speaking = false;
    let mut elapsed = Duration::ZERO;
    let mut clock = time::interval(PERIOD);
    clock.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    loop {
        if *paused.borrow() {
            if speaking {
                silence(voice).await?;
                speaking = false;
            }
            paused
                .wait_for(|p| !*p)
                .await
                .map_err(|_| "player stopped")?;
        }
        let frame = time::timeout(Duration::from_secs(35), stream.next())
            .await
            .map_err(|_| SourceError::Retryable("The audio source timed out."))??;
        let Some(frame) = frame else { break };
        if *paused.borrow() {
            if speaking {
                silence(voice).await?;
                speaking = false;
            }
            paused
                .wait_for(|p| !*p)
                .await
                .map_err(|_| "player stopped")?;
        }
        if !voice.is_playable() {
            time::timeout(Duration::from_secs(30), voice.wait_until_playable())
                .await
                .map_err(|_| "waiting for DAVE keys timed out")??;
        }
        if !speaking {
            voice.set_speaking(VoiceSpeakingFlags::MICROPHONE, 0)?;
            clock.reset_immediately();
            speaking = true;
        }
        clock.tick().await;
        let dave = voice.dave_status();
        if !dave.ready || dave.protocol_version == 0 || !dave.can_send_audio() {
            return Err("DAVE session unavailable".into());
        }
        voice.send_opus_frame(&frame, PERIOD).await?;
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
            let result = play_with_retry(&source, &position, Duration::from_secs(4), || {
                calls.push(start.elapsed().as_secs());
                std::future::ready(if recover && calls.len() == 2 {
                    Ok(())
                } else {
                    Err(media::youtube_problem(b"Could not load").into())
                })
            })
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
            let result = play_with_retry(source, &position, Duration::ZERO, || {
                calls += 1;
                position.send_replace(elapsed);
                std::future::ready(Err(media::youtube_problem(error.as_bytes()).into()))
            })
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
            let playback = play_with_retry(&source, &position, Duration::from_secs(delay), || {
                calls += 1;
                std::future::ready(Err(media::youtube_problem(b"load failed").into()))
            });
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
        let mut stream = Stream::open(&track, Some(library.provider))?;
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
        let mut stream = Stream::open(&songs[0], None)?;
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
        Ok(())
    }
}
