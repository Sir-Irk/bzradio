//! Real command, selection, retry, worker and decoder. No gateway or live audio.
#[cfg(target_os = "linux")]
mod soak;

use super::*;
use crate::{
    bot::list::SearchKind,
    stream::{feed::Feed, loopback::*, probe::Probe},
};
use std::sync::atomic::Ordering::Relaxed;
use tokio::io::AsyncWriteExt;

struct StationTest {
    player: Player,
    commands: mpsc::Sender<Input>,
    catalog: Fixture,
    api: Arc<DataApi>,
    audio: Fixture,
    feed: Arc<Feed>,
    sink: Arc<Probe>,
    _dir: tempfile::TempDir,
}

async fn station(ids: &[(&str, usize)]) -> Result<StationTest> {
    let (mut player, commands) = player()?;
    let dir = tempfile::tempdir()?;
    let catalog = Fixture::new().await;
    let api = DataApi::offline(&catalog, dir.path(), 0)?;
    playlist::configure(&mut player, &api);
    let audio = Fixture::new().await;
    let feed = feed(&audio, ids);
    let sink = Arc::new(Probe::default());
    player.generated = Some((feed.clone(), sink.clone()));
    Ok(StationTest {
        player,
        commands,
        catalog,
        api,
        audio,
        feed,
        sink,
        _dir: dir,
    })
}

async fn completion(p: &mut Player) -> Result<()> {
    loop {
        let event = p.worker.next(&mut p.active, false).await.unwrap();
        if let Event::Finished(result) = event {
            return result;
        }
        assert!(p.service(event).await.is_none());
    }
}

#[tokio::test]
async fn exact_link_picker_rotation_and_spot_reach_the_sink_in_order() -> Result<()> {
    let mut s = station(&[(A, 3), (B, 2), (SONG, 4), (SPOT, 5)]).await?;
    let p = &mut s.player;
    let server = async {
        playlist::serve(&s.catalog, 1, Some(1), 0).await;
        let (mut socket, path) = s.catalog.accept_path().await;
        assert!(path.contains(&format!("&id={B}&")));
        body(&mut socket, &detail(B), true).await;
        let (mut socket, path) = s.catalog.accept_path().await;
        assert!(path.starts_with("/youtube/v3/search?"));
        body(&mut socket, ONE, false).await;
        assert!(
            s.catalog
                .request(&mut socket)
                .await
                .contains(&format!("&id={A}&"))
        );
        body(&mut socket, &detail(A), true).await;
    };
    let driver = async {
        p.command(request("update", "force")).await?;
        p.command(request("q", &format!("https://youtu.be/{B}")))
            .await?;
        // Exercise the real picker without writing a production demand count.
        let choices = p.station.library.search("fixture").await?;
        p.post_search("", SearchKind::DataApi, choices, 1).await?;
        p.offline_pick(0).await?;
        p.radio.set_rate(1);
        p.command(request("radio", "")).await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    let (result, ()) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(Box::pin(driver), server)
    })
    .await?;
    result?;
    s.api.assert_counts(1, 3, 0, 0);
    let mut total = 0;
    for (id, hz, n) in [(B, 500, 2), (A, 1000, 3), (SONG, 1500, 4), (SPOT, 2000, 5)] {
        let current = p.radio.last.as_ref().unwrap();
        assert_eq!(current.source, track(id).source);
        assert!(current.api_fetched.is_some());
        let (outcome, ()) = time::timeout(LIMIT, async {
            tokio::join!(completion(p), serve(&s.audio, id, hz, n))
        })
        .await?;
        outcome?;
        reaped(&s.feed);
        total += n;
        assert_eq!(*s.sink.frames.borrow(), total);
        let count = *s.sink.crossings.borrow();
        assert!(
            count.abs_diff(hz / 100) <= 1,
            "{id} expected {hz} Hz, got {count} crossings"
        );
        if id != SPOT {
            p.finished(Ok(())).await;
        }
    }
    p.radio.continuous = false;
    p.finished(Ok(())).await;
    assert!(!p.playing() && p.radio.queue.is_empty());
    assert_eq!(s.sink.silence.load(Relaxed), 20);
    assert_eq!(s.audio.calls(), 4);
    Ok(())
}

#[tokio::test]
async fn unmapped_rotation_skips_without_credit_and_failure_after_send_counts_once() -> Result<()> {
    const REQUEST: &str = "request0001";
    let mut s = station(&[(A, 1000), (B, 2), (SPOT, 2), (REQUEST, 2)]).await?;
    let p = &mut s.player;
    p.radio.add(vec![track(SONG), track(A), track(B)]);
    p.radio.set_commercials(vec![track(SPOT)]);
    p.radio.set_rate(2);
    p.radio.continuous = true;
    let selection = p.radio.advance(false).unwrap();
    p.start(selection).await;
    let result = completion(p).await;
    assert!(
        result
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("No recording")
    );
    p.finished(result).await;
    assert_eq!(s.audio.calls(), 0);

    // A fails after at least one send. Even with repeat enabled it must
    // yield to both queued requests. Only A and B in rotation earn credit.
    let mut sent = s.sink.frames.subscribe();
    p.radio.looping = true;
    p.radio.queue.extend([track(REQUEST), track(B)]);
    let producer = async {
        let mut socket = accept(&s.audio, A).await;
        header(&mut socket, A, length(1000)).await;
        tone(&mut socket, 500, 1000, 260, 3840).await.unwrap();
        sent.changed().await.unwrap();
    };
    let (result, ()) = time::timeout(Duration::from_secs(9), async {
        tokio::join!(completion(p), producer)
    })
    .await?;
    assert!(
        result
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("truncated")
    );
    p.finished(result).await;
    p.radio.looping = false;
    for id in [REQUEST, B, B, SPOT] {
        let (result, ()) = time::timeout(LIMIT, async {
            tokio::join!(completion(p), serve(&s.audio, id, 500, 2))
        })
        .await?;
        result?;
        if id == SPOT {
            p.radio.continuous = false;
        }
        p.finished(Ok(())).await;
    }
    assert!(p.radio.queue.is_empty());
    assert_eq!(s.audio.calls(), 5);
    assert!(!p.playing());
    Ok(())
}

#[tokio::test]
async fn retry_once_then_success_or_cancel_before_reopen() -> Result<()> {
    for cancel in [false, true] {
        let mut s = station(&[(A, 2)]).await?;
        let p = &mut s.player;
        p.start(Selection::Request(track(A))).await;
        let mut socket = accept(&s.audio, A).await;
        let start = time::Instant::now();
        socket
            .write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n")
            .await?;
        closed(socket).await;
        if cancel {
            time::sleep(Duration::from_millis(50)).await;
            time::timeout(LIMIT, p.command(request("leave", ""))).await??;
            assert_eq!(s.audio.calls(), 1);
            assert!(s.feed.decoder.borrow().is_none());
            assert_eq!(Arc::strong_count(&s.feed), 2);
        } else {
            let server = async {
                serve(&s.audio, A, 500, 2).await;
                assert!(start.elapsed() >= Duration::from_secs(2));
            };
            let (outcome, ()) = time::timeout(Duration::from_secs(5), async {
                tokio::join!(completion(p), server)
            })
            .await?;
            outcome?;
            p.finished(Ok(())).await;
            assert_eq!(s.audio.calls(), 2);
            assert_eq!(*s.sink.frames.borrow(), 2);
            reaped(&s.feed);
        }
    }
    Ok(())
}

#[tokio::test]
async fn rate_limit_backoff_and_voice_loss_cancel_without_another_open() -> Result<()> {
    for rate in [false, true] {
        let mut s = station(&[(A, 2), (B, 2)]).await?;
        let p = &mut s.player;
        p.radio.queue.push_back(track(B));
        p.start(Selection::Request(track(A))).await;
        let mut socket = accept(&s.audio, A).await;
        if rate {
            socket
                .write_all(b"HTTP/1.1 429 Slow\r\nContent-Length: 0\r\n\r\n")
                .await?;
        } else {
            header(&mut socket, A, length(2)).await;
            s.feed.decoder.subscribe().wait_for(Option::is_some).await?;
            p.pause(true);
            s.sink.disconnected.send_replace(true);
        }
        let result = time::timeout(LIMIT, completion(p)).await?;
        assert!(result.is_err());
        p.finished(result).await;
        closed(socket).await;
        if rate {
            assert!(p.playing());
            assert_eq!(p.radio.last.as_ref().unwrap().source, track(B).source);
            assert!(
                time::timeout(Duration::from_millis(100), s.audio.accept())
                    .await
                    .is_err()
            );
            time::timeout(LIMIT, p.command(request("leave", ""))).await??;
        } else {
            assert_eq!(p.radio.queue.len(), 1);
            assert!(p.start_cancelled());
        }
        assert!(!p.playing());
        assert_eq!(s.audio.calls(), 1);
        reaped(&s.feed);
    }
    Ok(())
}

#[tokio::test]
async fn saturated_refresh_allows_real_eof_skip_and_leave_during_open() -> Result<()> {
    let mut s = station(&[(A, 2), (B, 2), (SPOT, 2)]).await?;
    let p = &mut s.player;
    p.radio.queue.extend([track(B), track(SPOT)]);
    p.start(Selection::Request(track(A))).await;
    let tx = &s.commands;
    let driver = async {
        let (a, b) = tokio::join!(s.catalog.stall(), s.catalog.stall());
        serve(&s.audio, A, 500, 2).await;
        let next = accept(&s.audio, B).await;
        assert_eq!(*s.sink.frames.borrow(), 2);
        tx.try_send(Input::Command(request("next", ""))).unwrap();
        closed(next).await;
        let spot = accept(&s.audio, SPOT).await;
        tx.try_send(Input::Command(request("play", "Pending")))
            .unwrap();
        tx.try_send(Input::Command(request("leave", ""))).unwrap();
        closed(spot).await;
        tokio::join!(complete(a), complete(b));
    };
    let (result, ()) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(Box::pin(p.command(request("update", "force"))), driver)
    })
    .await?;
    assert!(result.is_err());
    assert!(p.start_cancelled() && !p.playing() && p.worker.deferred.is_empty());
    assert_eq!(s.audio.calls(), 3);
    assert_eq!(s.catalog.calls(), 2);
    s.api.transport_client().assert_idle();
    reaped(&s.feed);
    Ok(())
}

#[tokio::test]
async fn catalog_cooldown_cannot_delay_recording_or_send_failure_stop() -> Result<()> {
    let mut s = station(&[(A, 2), (B, 2)]).await?;
    let client = s.api.transport_client();
    let server = async {
        let mut socket = s.catalog.accept().await;
        socket
            .write_all(b"HTTP/1.1 429 Slow\r\nRetry-After: 60\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(s.catalog.lookup(client, Kind::Lookup), server);
    assert!(result.is_err());
    let p = &mut s.player;
    p.radio.continuous = true;
    p.radio.add(vec![track(A), track(B)]);
    s.sink.failed.store(true, Relaxed);
    let selection = p.radio.advance(false).unwrap();
    p.start(selection).await;
    for id in [A, B, A] {
        let (result, ()) = time::timeout(LIMIT, async {
            tokio::join!(completion(p), serve(&s.audio, id, 500, 2))
        })
        .await?;
        assert!(result.as_ref().unwrap_err().to_string().contains("send"));
        reaped(&s.feed);
        p.finished(result).await;
    }
    assert!(!p.playing() && !p.radio.continuous);
    assert_eq!(*s.sink.frames.borrow(), 0);
    assert_eq!(s.audio.calls(), 3);
    assert_eq!(s.catalog.calls(), 1);
    Ok(())
}

async fn stalled_dispatch() -> Result<[Duration; 3]> {
    let mut s = station(&[(A, 2)]).await?;
    let p = &mut s.player;
    p.start(Selection::Request(track(A))).await;
    let mut paused = p.active.as_ref().unwrap().pause.subscribe();
    let shutdown = p.shutdown.clone();
    let driver = async {
        let mut socket = accept(&s.audio, A).await;
        header(&mut socket, A, length(2)).await;
        socket.write_all(b"RIFF").await.unwrap();
        while s.feed.written.load(Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
        let (music, spots) = tokio::join!(s.catalog.stall(), s.catalog.stall());
        let mut samples = [Duration::ZERO; 3];
        for (i, cmd) in ["pause", "play"].into_iter().enumerate() {
            let input = Input::Command(request(cmd, ""));
            let start = time::Instant::now();
            s.commands.send(input).await.unwrap();
            paused.changed().await.unwrap();
            samples[i] = start.elapsed();
            assert_eq!(*paused.borrow_and_update(), i == 0);
        }
        let start = time::Instant::now();
        shutdown.send_replace(true);
        tokio::join!(closed(socket), closed(music), closed(spots));
        (samples, start)
    };
    let worker = async {
        let result = p.command(request("update", "force")).await;
        assert!(result.unwrap_err().to_string().contains("stopped"));
        p.leave().await.unwrap();
    };
    let ((), (mut samples, start)) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(Box::pin(worker), driver)
    })
    .await?;
    reaped(&s.feed);
    s.api.transport_client().assert_idle();
    assert_eq!(Arc::strong_count(&s.feed), 2);
    assert_eq!(Arc::strong_count(&s.sink), 2);
    samples[2] = start.elapsed();
    assert!(samples[2] < LIMIT);
    assert_eq!((s.audio.calls(), s.catalog.calls()), (1, 2));
    Ok(samples)
}

#[tokio::test]
async fn shutdown_reaps_decoder_and_all_three_stalled_sockets() -> Result<()> {
    stalled_dispatch().await?;
    Ok(())
}

// Fill the transport with a much longer recording than a pipe or a TCP
// window. Observe server backpressure independently of reqwest chunk reads.
async fn slow_consumer() -> Result<(usize, usize, usize, Duration, usize)> {
    const FRAMES: usize = 10_000;
    let mut s = station(&[(A, FRAMES)]).await?;
    let p = &mut s.player;
    let mut sent = s.sink.frames.subscribe();
    p.start(Selection::Request(track(A))).await;
    let mut socket = accept(&s.audio, A).await;
    header(&mut socket, A, length(FRAMES)).await;
    let produced = std::sync::atomic::AtomicUsize::new(0);
    let server = async {
        tone(&mut socket, 500, FRAMES, 1, 3840).await?;
        let frame = samples(500);
        for _ in 1..FRAMES {
            socket.write_all(&frame).await?;
            produced.fetch_add(frame.len(), Relaxed);
        }
        Ok::<_, std::io::Error>(())
    };
    let driver = async {
        sent.changed().await.unwrap();
        p.pause(true);
        let counts = || {
            (
                s.feed.read.load(Relaxed),
                s.feed.written.load(Relaxed),
                produced.load(Relaxed) + 3884,
            )
        };
        let mut previous = counts();
        loop {
            time::sleep(Duration::from_millis(50)).await;
            let now = counts();
            if now == previous {
                break;
            }
            previous = now;
        }
        let n = *sent.borrow_and_update();
        time::sleep(Duration::from_millis(100)).await;
        assert_eq!(*sent.borrow(), n);
        assert_eq!(counts(), previous);
        let (read, written, server) = previous;
        assert!(written > 0 && written <= read && read <= server + 3840);
        assert!(read - written <= 512 * 1024);
        assert!(read < 2 * 1024 * 1024 && (server as u64) < length(FRAMES));
        p.pause(false);
        sent.changed().await.unwrap();
        let start = time::Instant::now();
        p.leave().await.unwrap();
        reaped(&s.feed);
        (read, written, server, start)
    };
    let (outcome, (read, written, server, start)) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(server, driver)
    })
    .await?;
    assert!(outcome.is_err(), "server completed the full recording");
    let release = start.elapsed();
    assert!(release < LIMIT);
    Ok((
        read,
        written,
        server,
        release,
        produced.load(Relaxed) + 3884,
    ))
}

#[tokio::test]
async fn paused_consumer_stops_both_body_reads_and_server_writes() -> Result<()> {
    let values = slow_consumer().await?;
    println!("paused (read, written, server, release, total server) {values:?}");
    Ok(())
}

#[tokio::test]
#[ignore = "offline release measurements"]
async fn audio_controls_benchmark() -> Result<()> {
    let mut samples = [Vec::new(), Vec::new(), Vec::new()];
    for _ in 0..N {
        for (values, t) in samples.iter_mut().zip(stalled_dispatch().await?) {
            values.push(t);
        }
    }
    for (name, values) in ["pause", "resume", "shutdown"].into_iter().zip(samples) {
        report(name, values);
    }
    // Four audio bytes per stalled body, plus one per stalled catalog response.
    let mut bytes = 4 * N + crate::youtube::tests::loopback::payload();
    let mut release = Vec::new();
    let mut counts = [Vec::new(), Vec::new(), Vec::new()];
    for _ in 0..N {
        let (read, written, server, t, sent) = slow_consumer().await?;
        bytes += sent;
        release.push(t);
        for (values, n) in counts.iter_mut().zip([read, written, server]) {
            values.push(n);
        }
    }
    println!("payload bytes {bytes} (completed writes)");
    report("leave after resume", release);
    for (name, mut values) in ["body", "stdin", "server"].into_iter().zip(counts) {
        values.sort_unstable();
        println!(
            "{name} bytes n={N} p50={} p95={} max={}",
            values[49], values[94], values[99]
        );
    }
    Ok(())
}

#[tokio::test]
async fn disabled_youtube_rejects_mapped_audio_and_warm_link_before_io() -> Result<()> {
    let mut s = station(&[(A, 2)]).await?;
    let p = &mut s.player;
    let request = request("play", &format!("https://youtu.be/{A}"));
    let server = async { body(&mut s.catalog.accept().await, &detail(A), true).await };
    let (selection, ()) = tokio::join!(p.prepare_start(&request), server);
    let track = selection?.unwrap();
    p.station.library.youtube = false;
    assert!(p.prepare_start(&request).await.is_err());
    p.start(Selection::Request(track)).await;
    let outcome = time::timeout(LIMIT, completion(p)).await?;
    assert!(
        outcome
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("disabled")
    );
    p.finished(outcome).await;
    assert_eq!((s.catalog.calls(), s.audio.calls()), (1, 0));
    assert!(s.feed.decoder.borrow().is_none());
    Ok(())
}

#[tokio::test]
async fn repeat_reopens_the_current_recording_after_shuffle_without_spending_requests() -> Result<()>
{
    let mut s = station(&[(A, 2), (B, 3)]).await?;
    let p = &mut s.player;
    p.radio.add(vec![track(A), track(B)]);
    p.radio.continuous = true;
    let selection = p.radio.advance(false).unwrap();
    p.start(selection).await;
    p.radio.queue.push_back(track(B));
    p.command(request("loop", "")).await?;
    p.command(request("shuffle", "")).await?;
    for i in 0..2 {
        assert_eq!(p.radio.queue.len(), 1);
        assert_eq!(p.radio.last.as_ref().unwrap().source, track(A).source);
        let (outcome, ()) = time::timeout(LIMIT, async {
            tokio::join!(completion(p), serve(&s.audio, A, 500, 2))
        })
        .await?;
        outcome?;
        if i == 1 {
            p.command(request("loop", "")).await?;
        }
        p.finished(Ok(())).await;
    }
    assert!(p.radio.queue.is_empty());
    let (outcome, ()) = time::timeout(LIMIT, async {
        tokio::join!(completion(p), serve(&s.audio, B, 1000, 3))
    })
    .await?;
    outcome?;
    p.radio.continuous = false;
    p.finished(Ok(())).await;
    assert_eq!(*s.sink.frames.borrow(), 7);
    assert_eq!(s.audio.calls(), 3);
    Ok(())
}
