//! Keep the real worker, commands and playback ownership. Only voice
//! authorization and the audio sink are simulated.
use super::*;
use crate::youtube::{
    Client, Kind,
    tests::loopback::{Fixture, closed, complete, respond},
};
use tokio::sync::oneshot;

struct Playing {
    track: Track,
    paused: watch::Receiver<bool>,
    sent: watch::Sender<Duration>,
    finish: oneshot::Sender<()>,
}

fn offline_voice(player: &mut Player) -> mpsc::UnboundedReceiver<Playing> {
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
    let fixture = Fixture::new().await;
    let client = Client::new()?;
    let (mut p, tx) = player()?;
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
        tokio::join!(refresh(&mut p, &client, &fixture), driver)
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

async fn stalled_controls(client: &Client, fixture: &Fixture) -> Result<[Duration; 3]> {
    let (mut p, tx) = player()?;
    let shutdown = p.shutdown.clone();
    let mut starts = offline_voice(&mut p);
    p.start(Selection::Request(song("Playing"))).await;
    let mut playing = starts.recv().await.unwrap();
    let driver = async {
        let (a, b) = tokio::join!(fixture.stall(), fixture.stall());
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
        tokio::join!(closed(a), closed(b));
        client.assert_idle();
        samples[2] = start.elapsed();
        samples
    };
    let (result, samples) = time::timeout(Duration::from_secs(2), async {
        tokio::join!(refresh(&mut p, client, fixture), driver)
    })
    .await?;
    assert!(result.unwrap_err().to_string().contains("stopped"));
    p.leave().await?;
    Ok(samples)
}

#[tokio::test]
async fn shutdown_releases_both_refresh_sockets() -> Result<()> {
    let fixture = Fixture::new().await;
    stalled_controls(&Client::new()?, &fixture).await?;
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
        let times = stalled_controls(&client, &fixture).await?;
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
    Ok(())
}
