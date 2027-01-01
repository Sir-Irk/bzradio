//! Script one recording at a time. Only the fixture server generates bytes.
use super::*;
use crate::youtube::tests::loopback::{Fixture, closed};
use feed::Feed;
use probe::Probe;
use std::sync::atomic::Ordering::Relaxed;
use tokio::{io::AsyncWriteExt, net::TcpStream};

pub(crate) const A: &str = "abcdefghijk";
pub(crate) const B: &str = "Abcdefghijk";
pub(crate) const SONG: &str = "00000000000";
pub(crate) const SPOT: &str = "00000000001";
pub(crate) const LIMIT: Duration = Duration::from_secs(2);

pub(crate) fn track(id: &str) -> Track {
    Track {
        source: Source::Youtube(id.parse().unwrap()),
        api_fetched: Some(1_798_703_999), // fixed DataApi::offline clock
        title: "Identical title".into(),
        artist: String::new(),
        duration: None,
    }
}

pub(crate) fn length(frames: usize) -> u64 {
    (44 + frames * SAMPLES * 2) as u64
}

pub(crate) fn feed(f: &Fixture, ids: &[(&str, usize)]) -> Arc<Feed> {
    Feed::new(
        f.url.port().unwrap(),
        ids.iter().map(|(id, n)| (id.parse().unwrap(), length(*n))),
    )
    .unwrap()
}

pub(crate) async fn accept(f: &Fixture, id: &str) -> TcpStream {
    let (socket, path) = f.accept_path().await;
    assert_eq!(path, format!("/audio/{id}"));
    socket
}

pub(crate) async fn header(socket: &mut TcpStream, id: &str, bytes: u64) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nX-Recording-ID: {id}\r\nContent-Length: {bytes}\r\nConnection: close\r\n\r\n"
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

pub(crate) fn samples(hz: usize) -> [u8; 3840] {
    let mut frame = [0; 3840];
    for (i, stereo) in frame.chunks_exact_mut(4).enumerate() {
        let value = (8000.0 * (std::f64::consts::TAU * (hz * i) as f64 / 48000.).sin()) as i16;
        stereo[..2].copy_from_slice(&value.to_le_bytes());
        stereo[2..].copy_from_slice(&value.to_le_bytes());
    }
    frame
}

// Send a WAV header followed by repetitions of a single 20 ms sine frame.
// The server can stop mid-recording without allocating the rest.
pub(crate) async fn tone(
    socket: &mut TcpStream,
    hz: usize,
    frames: usize,
    send: usize,
    fragment: usize,
) -> std::io::Result<()> {
    let mut wav =
        *b"RIFF....WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data....";
    let size = length(frames) as u32;
    wav[4..8].copy_from_slice(&(size - 8).to_le_bytes());
    wav[40..44].copy_from_slice(&(size - 44).to_le_bytes());
    let frame = samples(hz);
    for chunk in wav.chunks(fragment) {
        socket.write_all(chunk).await?;
    }
    for _ in 0..send {
        for chunk in frame.chunks(fragment) {
            socket.write_all(chunk).await?;
            if fragment < 100 {
                tokio::task::yield_now().await;
            }
        }
    }
    Ok(())
}

pub(crate) async fn serve(f: &Fixture, id: &str, hz: usize, frames: usize) {
    let mut socket = accept(f, id).await;
    header(&mut socket, id, length(frames)).await;
    tone(&mut socket, hz, frames, frames, 73).await.unwrap();
}

pub(crate) fn reaped(feed: &Feed) {
    if let Some(pid) = *feed.decoder.borrow() {
        #[cfg(target_os = "linux")]
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "decoder {pid} still present"
        );
    }
}

pub(super) fn controls() -> (watch::Sender<bool>, watch::Sender<bool>, Controls) {
    let (pause, paused) = watch::channel(false);
    let (stop, stopping) = watch::channel(false);
    let controls = Controls {
        paused,
        position: watch::Sender::default(),
        stop: stopping,
        shutdown: stop.subscribe(),
    };
    (pause, stop, controls)
}

#[tokio::test]
async fn fail_closed_before_decoder_or_cli() -> Result<()> {
    let f = Fixture::new().await;
    let feed = feed(&f, &[(A, 2)]);
    let source = Input::Generated(feed.clone());
    for (id, input) in [(B, &source), (A, &Input::Station(Some(Provider::YtDlp)))] {
        assert!(matches!(
            Stream::open(&track(id), input)
                .await
                .err()
                .unwrap()
                .downcast_ref::<SourceError>(),
            Some(SourceError::Unavailable(_))
        ));
    }
    assert_eq!(f.calls(), 0);
    let (_pause, _stop, controls) = controls();
    for (id, bytes, message) in [
        (B, length(2), "mismatch"),
        (A, 0, "empty"),
        (A, length(1), "length"),
    ] {
        let server = async {
            header(&mut accept(&f, A).await, id, bytes).await;
        };
        let probe = Probe::default();
        let t = track(A);
        let (result, ()) = tokio::join!(play_once(&probe, &t, &source, &controls), server);
        assert!(result.unwrap_err().to_string().contains(message));
    }
    assert!(feed.decoder.borrow().is_none());
    assert_eq!(feed.read.load(Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn producer_decoder_and_send_failures_stay_distinct() -> Result<()> {
    for case in ["truncated", "decode", "voice", "rate", "missing"] {
        let f = Fixture::new().await;
        let feed = feed(&f, &[(A, 2)]);
        let (_pause, _stop, controls) = controls();
        let probe = Probe::default();
        probe.failed.store(case == "voice", Relaxed);
        let server = async {
            let mut socket = accept(&f, A).await;
            if matches!(case, "rate" | "missing") {
                let status = if case == "rate" { 429 } else { 404 };
                socket
                    .write_all(
                        format!("HTTP/1.1 {status} Error\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                    )
                    .await
                    .unwrap();
                return;
            }
            header(&mut socket, A, length(2)).await;
            match case {
                "truncated" => socket.write_all(b"RIFF").await.unwrap(),
                "decode" => socket.write_all(&[0; 7724]).await.unwrap(),
                _ => tone(&mut socket, 500, 2, 2, 1000).await.unwrap(),
            }
        };
        let t = track(A);
        let input = Input::Generated(feed.clone());
        let (result, ()) = time::timeout(LIMIT, async {
            tokio::join!(play_once(&probe, &t, &input, &controls), server)
        })
        .await?;
        let err = result.unwrap_err();
        match case {
            "truncated" => assert!(
                matches!(err.downcast_ref::<SourceError>(),Some(SourceError::Retryable(s)) if s.contains("truncated"))
            ),
            "decode" => assert!(err.to_string().contains("decode")),
            "voice" => assert!(
                err.downcast_ref::<SourceError>().is_none() && err.to_string().contains("send")
            ),
            "rate" => assert!(matches!(
                err.downcast_ref::<SourceError>(),
                Some(SourceError::RateLimited)
            )),
            _ => assert!(matches!(
                err.downcast_ref::<SourceError>(),
                Some(SourceError::Unavailable(_))
            )),
        }
        assert!(controls.position.borrow().is_zero());
        reaped(&feed);
    }
    Ok(())
}

#[tokio::test]
async fn early_decoder_exit_drops_stalled_input() -> Result<()> {
    let f = Fixture::new().await;
    let feed = feed(&f, &[(A, 50)]);
    let input = Input::Generated(feed.clone());
    let t = track(A);
    let server = async {
        let mut socket = accept(&f, A).await;
        header(&mut socket, A, length(50)).await;
        socket
    };
    let (stream, socket) = tokio::join!(Stream::open(&t, &input), server);
    let mut stream = stream?;
    stream.decoder.child.start_kill()?;
    let err = time::timeout(LIMIT, stream.next()).await?.unwrap_err();
    assert!(err.to_string().contains("FFmpeg stopped"));
    stream.close().await?;
    closed(socket).await;
    reaped(&feed);
    Ok(())
}

#[tokio::test]
async fn pause_freezes_inflight_read_deadline_and_resume_preserves_frame() -> Result<()> {
    for resume in [true, false] {
        let f = Fixture::new().await;
        let feed = feed(&f, &[(A, 3)]);
        let input = Input::Generated(feed.clone());
        let (pause, _stop, controls) = controls();
        let probe = Probe::default();
        let t = track(A);
        let server = async {
            let mut socket = accept(&f, A).await;
            header(&mut socket, A, length(3)).await;
            let mut pid = feed.decoder.subscribe();
            pid.wait_for(Option::is_some).await.unwrap();
            if resume {
                pause.send_replace(true);
                // The biased join polls playback first on the next turn,
                // before jumping the shared clock past the read deadline.
                tokio::task::yield_now().await;
            }
            time::pause();
            time::advance(Duration::from_secs(40)).await;
            tokio::task::yield_now().await;
            time::resume();
            if resume {
                tone(&mut socket, 500, 3, 3, 31).await.unwrap();
                time::sleep(Duration::from_millis(40)).await;
                assert_eq!(feed.read.load(Relaxed), 0);
                pause.send_replace(false);
            } else {
                closed(socket).await;
            }
        };
        let (result, ()) = tokio::join!(biased; play_once(&probe, &t, &input, &controls), server);
        if resume {
            result?;
            assert_eq!(*probe.frames.borrow(), 3);
        } else {
            assert!(result.unwrap_err().to_string().contains("timed out"));
        }
        reaped(&feed);
    }
    Ok(())
}

#[tokio::test]
async fn late_truncation_is_not_eof_and_never_replays() -> Result<()> {
    let f = Fixture::new().await;
    let feed = feed(&f, &[(A, 1000)]);
    let (_pause, _stop, controls) = controls();
    let probe = Probe::default();
    let mut sent = probe.frames.subscribe();
    let server = async {
        let mut socket = accept(&f, A).await;
        header(&mut socket, A, length(1000)).await;
        tone(&mut socket, 500, 1000, 260, 3840).await.unwrap();
        sent.changed().await.unwrap();
        // Close after a successful send, while FFmpeg still has playable PCM.
    };
    let (result, ()) = time::timeout(Duration::from_secs(9), async {
        tokio::join!(
            play(
                &probe,
                track(A),
                Input::Generated(feed.clone()),
                controls,
                Duration::ZERO
            ),
            server
        )
    })
    .await?;
    assert!(result.unwrap_err().to_string().contains("truncated"));
    assert!((1..=260).contains(&*sent.borrow()));
    assert_eq!(f.calls(), 1);
    reaped(&feed);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_closes_a_full_stdin_and_joins_the_drain() -> Result<()> {
    // Deliberately replace FFmpeg with a child that never reads. An ordinary
    // decoder may drain stdin before the test observes a blocked write.
    let f = Fixture::new().await;
    let feed = feed(&f, &[(A, 10000)]);
    let id = A.parse()?;
    let server = async {
        let mut socket = accept(&f, A).await;
        header(&mut socket, A, length(10000)).await;
        socket
    };
    let (body, mut socket) = tokio::join!(feed.open(&id), server);
    let mut child = Process::spawn(Command::new("sleep").arg("15").stdin(Stdio::piped()))?;
    let mut pump = Box::pin(feed.clone().pump(body?, child.child.stdin.take().unwrap()));
    let server = async {
        let frame = samples(500);
        for _ in 0..9999 {
            socket.write_all(&frame).await?;
        }
        Ok::<_, std::io::Error>(())
    };
    tokio::pin!(server);
    tokio::select! {
        result=&mut pump => panic!("pump completed: {result:?}"),
        result=&mut server => panic!("unexpected server completion: {result:?}"),
        _=time::sleep(Duration::from_millis(150)) => {}
    }
    let written = feed.written.load(Relaxed);
    assert!(feed.read.load(Relaxed) > written);
    let stop = async {
        drop(pump);
        child.stop().await.unwrap();
        assert!(child.errors.is_empty());
        assert!(child.child.id().is_none());
    };
    let ((), result) = time::timeout(LIMIT, async { tokio::join!(stop, server) }).await?;
    assert!(result.is_err());
    assert_eq!(Arc::strong_count(&feed), 1);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn noisy_child_keeps_only_the_last_eight_kib() -> Result<()> {
    let mut process =
        Process::spawn(Command::new("sh").args(["-c", "printf '%100000sEND' x >&2"]))?;
    assert!(time::timeout(LIMIT, process.child.wait()).await??.success());
    let tail = process.detail().await?;
    assert_eq!(tail.len(), 8192);
    assert!(tail.ends_with(b"xEND"));
    process.stop().await?;
    assert!(process.errors.is_empty());
    Ok(())
}
