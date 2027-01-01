//! Keep the real worker, commands and playback ownership. Only voice
//! authorization and the audio sink are simulated.
mod audio;
mod playlist;
use super::*;
use crate::youtube::{
    Client, DataApi, Kind,
    tests::{
        api::{ONE, detail},
        loopback::{Fixture, body, closed, complete, respond},
    },
};
use tokio::sync::oneshot;

pub(super) struct Playing {
    track: Track,
    paused: watch::Receiver<bool>,
    sent: watch::Sender<Duration>,
    finish: oneshot::Sender<()>,
}

pub(super) fn offline_voice(player: &mut Player) -> mpsc::UnboundedReceiver<Playing> {
    let (starts, receiver) = mpsc::unbounded_channel();
    player.offline_voice = Some(Box::new(move |track| {
        let (pause, paused) = watch::channel(false);
        let (sent, position) = watch::channel(Duration::ZERO);
        let (finish, done) = oneshot::channel();
        starts
            .send(Playing {
                track,
                paused,
                sent,
                finish,
            })
            .unwrap();
        Playback {
            stop: Default::default(),
            pause,
            position,
            task: tokio::spawn(async move {
                done.await?;
                Ok(())
            }),
        }
    }));
    receiver
}

async fn refresh(player: &mut Player, client: &Client, fixture: &Fixture) -> Result<()> {
    player
        .load_media("Refreshing…", async |_| {
            client
                .refresh(
                    async |op| op.page::<serde::de::IgnoredAny>(&fixture.url).await,
                    async |op| op.page::<serde::de::IgnoredAny>(&fixture.url).await,
                )
                .await?;
            Ok(())
        })
        .await
}

#[tokio::test]
async fn stalled_refresh_allows_eof_pause_skip_leave_and_ordered_edits() -> Result<()> {
    for configured in [false, true] {
        run_stall(configured).await?;
    }
    Ok(())
}

async fn run_stall(configured: bool) -> Result<()> {
    let fixture = Fixture::new().await;
    let client = Client::new()?;
    let (mut p, tx) = player()?;
    let dir = tempfile::tempdir()?;
    let api = DataApi::offline(&fixture, dir.path(), 0)?;
    if configured {
        playlist::configure(&mut p, &api);
    }
    let mut starts = offline_voice(&mut p);
    p.radio
        .add(vec![song("First"), song("Second"), song("Third")]);
    p.radio.set_rate(1);
    p.radio.set_commercials(vec![song("Spot")]);
    p.radio.continuous = true;
    let first = p.radio.advance(false).unwrap();
    p.start(first).await;
    let first = starts.recv().await.unwrap();
    assert_eq!(first.track.title, "First");
    p.begin_start();
    let driver = async {
        let (music, spots) = tokio::join!(fixture.stall(), fixture.stall());
        let send = |cmd, args| tx.try_send(Input::Command(request(cmd, args))).unwrap();
        send("clearq", "");
        send("q", "Third");
        send("q", "Second");

        // No sent frame on First, hence no commercial credit. The next
        // rotation can start with both catalog sockets still blocked.
        first.finish.send(()).unwrap();
        let mut second = starts.recv().await.unwrap();
        assert_eq!(second.track.title, "Second");
        second.sent.send_replace(Duration::from_millis(20));
        send("pause", "");
        second.paused.changed().await.unwrap();
        assert!(*second.paused.borrow_and_update());
        send("play", "");
        second.paused.changed().await.unwrap();
        assert!(!*second.paused.borrow_and_update());
        send("next", "");
        let third = starts.recv().await.unwrap();
        assert_eq!(third.track.title, "Third");
        third.finish.send(()).unwrap();
        let spot = starts.recv().await.unwrap();
        assert_eq!(spot.track.title, "Spot");

        send("play", "First");
        send("leave", "");
        spot.sent.closed().await;
        // Complete both responses *after* leave.
        tokio::join!(complete(music), complete(spots));
    };
    let (result, ()) = time::timeout(Duration::from_secs(2), async {
        let load = async {
            if configured {
                let err = p.command(request("update", "force")).await.unwrap_err();
                assert!(err.to_string().contains("Update failed"));
                assert_eq!(p.radio.songs.len(), 3);
                assert_eq!(p.radio.commercials[0].title, "Spot");
                api.assert_counts(0, 0, 0, 0);
                Ok(())
            } else {
                refresh(&mut p, &client, &fixture).await
            }
        };
        tokio::join!(load, driver)
    })
    .await?;
    result?;
    client.assert_idle();
    assert_eq!(fixture.calls(), 2);
    assert!(p.start_cancelled() && !p.playing() && p.voice.is_none());
    assert!(starts.try_recv().is_err());
    assert!(p.radio.queue.is_empty());
    assert_eq!(p.worker.deferred.len(), 3);
    while let Some(Input::Command(req)) = p.worker.deferred.pop_front() {
        p.command(req).await?;
    }
    assert_eq!(p.radio.queue.len(), 2);
    assert_eq!(p.radio.queue[0].title, "Third");
    assert_eq!(p.radio.queue[1].title, "Second");
    Ok(())
}

async fn stalled_controls(
    client: &Client,
    fixture: &Fixture,
    adapter: Option<&Arc<DataApi>>,
    configured: bool,
) -> Result<[Duration; 3]> {
    let (mut p, tx) = player()?;
    let shutdown = p.shutdown.clone();
    let mut starts = offline_voice(&mut p);
    p.start(Selection::Request(song("Playing"))).await;
    let mut playing = starts.recv().await.unwrap();
    let driver = async {
        let a = fixture.stall().await;
        let b = if adapter.is_none() || configured {
            Some(fixture.stall().await)
        } else {
            None
        };
        let mut samples = [Duration::ZERO; 3];
        for (index, command) in ["pause", "play"].into_iter().enumerate() {
            let input = Input::Command(request(command, ""));
            let start = time::Instant::now();
            tx.send(input).await.unwrap();
            playing.paused.changed().await.unwrap();
            samples[index] = start.elapsed();
            assert_eq!(*playing.paused.borrow_and_update(), index == 0);
        }
        let start = time::Instant::now();
        shutdown.send_replace(true);
        closed(a).await;
        if let Some(b) = b {
            closed(b).await;
        }
        client.assert_idle();
        samples[2] = start.elapsed();
        samples
    };
    let work = async {
        if let Some(api) = adapter {
            if configured {
                playlist::configure(&mut p, api);
                return p.command(request("update", "force")).await.map(|_| ());
            }
            p.station.library.youtube = true;
            p.station.library.inject_offline(api.clone());
            p.prepare_start(&request("play", "https://youtu.be/abcdefghijk"))
                .await
                .map(|_| ())
        } else {
            refresh(&mut p, client, fixture).await
        }
    };
    let (result, samples) =
        time::timeout(Duration::from_secs(2), async { tokio::join!(work, driver) }).await?;
    assert!(result.unwrap_err().to_string().contains("stopped"));
    p.leave().await?;
    Ok(samples)
}

#[tokio::test]
async fn shutdown_releases_both_refresh_sockets() -> Result<()> {
    let fixture = Fixture::new().await;
    stalled_controls(&Client::new()?, &fixture, None, false).await?;
    assert_eq!(fixture.calls(), 2);
    Ok(())
}

const N: usize = 100;

fn report(name: &str, mut values: Vec<Duration>) {
    assert_eq!(values.len(), N);
    values.sort_unstable();
    let ms = |index: usize| values[index].as_secs_f64() * 1000.0;
    println!(
        "{name} n={N} p50={:.6} p95={:.6} max={:.6} ms",
        ms(49),
        ms(94),
        ms(99)
    );
}

#[tokio::test]
#[ignore = "offline release measurements"]
async fn catalog_http_benchmark() -> Result<()> {
    let client = Client::new()?;
    for pooled in [false, true] {
        let fixture = Fixture::new().await;
        let server = async {
            if pooled {
                let mut socket = fixture.accept().await;
                respond(&mut socket, false).await;
                for _ in 0..N {
                    fixture.request(&mut socket).await;
                    respond(&mut socket, false).await;
                }
            } else {
                for _ in 0..N {
                    respond(&mut fixture.accept().await, true).await;
                }
            }
        };
        let driver = async {
            if pooled {
                assert_eq!(fixture.lookup(&client, Kind::Lookup).await, Ok(7));
            }
            let mut samples = Vec::new();
            for _ in 0..N {
                let start = time::Instant::now();
                let result = fixture.lookup(&client, Kind::Lookup).await;
                samples.push(start.elapsed());
                assert_eq!(result, Ok(7));
                client.assert_idle();
            }
            samples
        };
        let (_, samples) = time::timeout(Duration::from_secs(10), async {
            tokio::join!(server, driver)
        })
        .await?;
        assert_eq!(fixture.calls(), N + usize::from(pooled));
        report(if pooled { "pooled" } else { "fresh TCP" }, samples);
        println!("HTTP requests including setup {}", fixture.calls());
    }

    let fixture = Fixture::new().await;
    let mut samples = [Vec::new(), Vec::new(), Vec::new()];
    for _ in 0..N {
        let times = stalled_controls(&client, &fixture, None, false).await?;
        for (values, elapsed) in samples.iter_mut().zip(times) {
            values.push(elapsed);
        }
    }
    assert_eq!(fixture.calls(), 2 * N);
    for (name, values) in ["pause", "resume", "release"].into_iter().zip(samples) {
        report(name, values);
    }
    println!(
        "stalled HTTP requests {}. All fixtures completed without failure or timeout.",
        fixture.calls()
    );
    println!(
        "payload bytes {}",
        crate::youtube::tests::loopback::payload()
    );
    Ok(())
}

#[tokio::test]
async fn stalled_api_lookup_keeps_rotation_controls_and_edits_live_without_reconnecting()
-> Result<()> {
    let fixture = Fixture::new().await;
    let dir = tempfile::tempdir()?;
    let api = DataApi::offline(&fixture, dir.path(), 0)?;
    let (mut p, tx) = player()?;
    p.station.library.youtube = true;
    p.station.library.inject_offline(api.clone());
    let mut starts = offline_voice(&mut p);
    p.radio
        .add(vec![song("First"), song("Second"), song("Third")]);
    p.radio.continuous = true;
    let first = p.radio.advance(false).unwrap();
    p.start(first).await;
    let first = starts.recv().await.unwrap();
    let driver = async {
        let mut socket = fixture.accept().await;
        let send = |cmd, args| tx.try_send(Input::Command(request(cmd, args))).unwrap();
        send("q", "Third");
        send("q", "First");
        first.finish.send(()).unwrap();
        let mut second = starts.recv().await.unwrap();
        assert_eq!(second.track.title, "Second");
        send("pause", "");
        second.paused.changed().await.unwrap();
        assert!(*second.paused.borrow());
        send("next", "");
        let third = starts.recv().await.unwrap();
        assert_eq!(third.track.title, "Third");
        send("play", "First");
        send("leave", "");
        third.sent.closed().await;
        body(&mut socket, &detail("abcdefghijk"), true).await;
    };
    let (result, ()) = time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            p.command(request("play", "https://youtu.be/abcdefghijk")),
            driver
        )
    })
    .await?;
    assert_eq!(result?, "");
    assert!(p.start_cancelled() && p.voice.is_none() && !p.playing());
    assert!(starts.try_recv().is_err() && p.radio.queue.is_empty());
    while let Some(Input::Command(req)) = p.worker.deferred.pop_front() {
        p.command(req).await?;
    }
    assert_eq!(p.radio.queue.len(), 2);
    assert_eq!(p.radio.queue[0].title, "Third");
    assert_eq!(p.radio.queue[1].title, "First");
    api.assert_counts(0, 1, 0, 0);
    Ok(())
}

#[tokio::test]
async fn shutdown_releases_stalled_video_socket_and_both_permits() -> Result<()> {
    let fixture = Fixture::new().await;
    let tmp = tempfile::tempdir()?;
    let api = DataApi::offline(&fixture, tmp.path(), 0)?;
    stalled_controls(api.transport_client(), &fixture, Some(&api), false).await?;
    api.assert_counts(0, 1, 0, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "offline release measurements"]
async fn catalog_adapter_benchmark() -> Result<()> {
    // Same IDs, titles and 40 ms lengths as tests/bench/run.py. Prime a
    // 1,000-song station through the real adapter without a playlist source.
    let fixture = Fixture::new().await;
    let tmp = tempfile::tempdir()?;
    let api = DataApi::offline(&fixture, tmp.path(), 0)?;
    let (mut p, _tx) = player()?;
    p.station.library.youtube = true;
    p.station.library.inject_offline(api.clone());
    let server = async {
        let (mut socket, first) = fixture.accept_path().await;
        assert!(first.contains("&id=00000000000&"));
        body(&mut socket, &detail("00000000000"), false).await;
        for i in 1..1000 + N {
            let id = if i < 1000 {
                format!("{i:011}")
            } else {
                format!("c{:010}", i - 1000)
            };
            assert!(
                fixture
                    .request(&mut socket)
                    .await
                    .contains(&format!("&id={id}&"))
            );
            body(&mut socket, &detail(&id), false).await;
        }
        for i in 0..N {
            assert!(
                fixture
                    .request(&mut socket)
                    .await
                    .starts_with("/youtube/v3/search?")
            );
            body(&mut socket, ONE, false).await;
            assert!(
                fixture
                    .request(&mut socket)
                    .await
                    .contains("&id=abcdefghijk&")
            );
            body(&mut socket, &detail("abcdefghijk"), i + 1 == N).await;
        }
    };
    let driver = async {
        let mut tracks = Vec::new();
        for i in 0..1000 {
            tracks.push(p.station.library.video(&format!("{i:011}")).await?);
        }
        assert_eq!(p.radio.add(tracks), 1000);
        for warm in [false, true] {
            let mut samples = Vec::new();
            for i in 0..N {
                let id = if warm {
                    format!("{i:011}")
                } else {
                    format!("c{i:010}")
                };
                let req = request("play", &format!("https://youtu.be/{id}"));
                let start = time::Instant::now();
                let track = p.prepare_start(&req).await?.unwrap();
                samples.push(start.elapsed());
                assert_eq!(track.source, Source::Youtube(id.parse()?));
                assert_eq!(track.duration, Some(Duration::from_millis(40)));
            }
            report(
                if warm {
                    "warm exact ID"
                } else {
                    "uncached direct"
                },
                samples,
            );
            api.assert_counts(0, 1000 + N, 0, 0);
        }
        let mut miss = Vec::new();
        let mut hit = Vec::new();
        for i in 0..N {
            let query = format!("sample {i}");
            for samples in [&mut miss, &mut hit] {
                let start = time::Instant::now();
                let tracks = p.station.library.search(&query).await?;
                samples.push(start.elapsed());
                assert_eq!(tracks[0].source, Source::Youtube("abcdefghijk".parse()?));
            }
        }
        report("query miss", miss);
        report("query hit", hit);
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    let ((), result) = time::timeout(Duration::from_secs(30), async {
        tokio::join!(server, driver)
    })
    .await?;
    result?;
    api.assert_counts(N, 1000 + 2 * N, N, 0);
    assert_eq!(fixture.calls(), 1000 + 3 * N);
    let mut samples = [Vec::new(), Vec::new(), Vec::new()];
    for _ in 0..N {
        let times = stalled_controls(api.transport_client(), &fixture, Some(&api), false).await?;
        for (values, elapsed) in samples.iter_mut().zip(times) {
            values.push(elapsed);
        }
    }
    for (name, values) in ["pause", "resume", "release"].into_iter().zip(samples) {
        report(name, values);
    }
    api.assert_counts(N, 1000 + 3 * N, N, 0);
    assert_eq!(fixture.calls(), 1000 + 4 * N);
    println!(
        "HTTP {} including 1000 primers. Zero failures or timeouts.",
        fixture.calls()
    );
    println!(
        "payload bytes {}",
        crate::youtube::tests::loopback::payload()
    );
    Ok(())
}
