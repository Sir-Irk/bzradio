//! Decode one frame at a time. Pausing stops reads, applying backpressure to
//! FFmpeg and yt-dlp. Dropping the stream stops both child processes.
use crate::{
    Result, media,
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

#[derive(Debug)]
pub struct PlaybackError(pub &'static str);

impl std::fmt::Display for PlaybackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PlaybackError {}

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

struct Stream {
    input: Option<(Child, JoinHandle<Vec<u8>>)>,
    decoder_errors: JoinHandle<Vec<u8>>,
    decoder: Child,
    pcm: ChildStdout,
    encoder: Encoder,
}

impl Stream {
    fn open(track: &Track) -> Result<Self> {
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
            Source::Youtube(_) => {
                let url = track.link().ok_or("missing video link")?;
                let mut child = media::youtube()
                    .args([
                        "--no-playlist",
                        "-f",
                        "bestaudio/best",
                        "-o",
                        "-",
                        "--",
                        &url,
                    ])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                let pipe: Stdio = child
                    .stdout
                    .take()
                    .ok_or("missing media stream")?
                    .try_into()?;
                cmd.stdin(pipe)
                    .args(["-protocol_whitelist", "pipe", "-i", "pipe:0"]);
                let errors = diagnostics(&mut child)?;
                Some((child, errors))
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
            if let Some((mut input, errors)) = self.input.take() {
                let status = time::timeout(Duration::from_secs(2), input.wait()).await;
                let status = match status {
                    Ok(exit) => Some(exit?),
                    Err(_) => None,
                };
                if status.is_some_and(|s| !s.success()) {
                    let detail = errors.await?;
                    if decoded.success()
                        || !String::from_utf8_lossy(&detail).contains("Broken pipe")
                    {
                        return Err(PlaybackError(media::youtube_problem(&detail)).into());
                    }
                } else if status.is_none() && decoded.success() {
                    return Err(PlaybackError("The YouTube stream did not finish.").into());
                }
            }
            if !decoded.success() {
                let detail = (&mut self.decoder_errors).await?;
                let message = if String::from_utf8_lossy(&detail).contains("matches no streams") {
                    "This source contains no audio track."
                } else {
                    "FFmpeg could not decode the audio stream."
                };
                return Err(PlaybackError(message).into());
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
    mut paused: watch::Receiver<bool>,
    position: watch::Sender<Duration>,
) -> Result<()> {
    let mut stream = Stream::open(&track)?;
    let mut speaking = false;
    let mut elapsed = Duration::ZERO;
    let mut clock = time::interval(PERIOD);
    clock.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    loop {
        if *paused.borrow() {
            if speaking {
                silence(&voice).await?;
                speaking = false;
            }
            paused
                .wait_for(|p| !*p)
                .await
                .map_err(|_| "player stopped")?;
        }
        let frame = time::timeout(Duration::from_secs(35), stream.next())
            .await
            .map_err(|_| "audio source timed out")??;
        let Some(frame) = frame else { break };
        if *paused.borrow() {
            if speaking {
                silence(&voice).await?;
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
        return Err("empty audio stream".into());
    }
    silence(&voice).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "live network check with a public spoken video, no Discord login"]
    async fn public_speech_stream() -> Result<()> {
        let library = media::Library {
            directory: "library".into(),
            youtube: true,
            playlist: None,
            commercials: None,
        };
        let track = library
            .video("https://www.youtube.com/watch?v=jNQXAC9IVRw")
            .await?;
        let mut stream = Stream::open(&track)?;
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
        let library = media::Library {
            directory: dir.path().to_owned(),
            youtube: false,
            playlist: None,
            commercials: None,
        };
        let cache = dir.path().join("cache.json");
        let (songs, spots) = library
            .load(&cache, media::CachePolicy::PreferCache)
            .await?;
        assert!(!cache.exists());
        assert_eq!(songs.len(), 1);
        assert!(spots.is_empty());
        let mut stream = Stream::open(&songs[0])?;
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
