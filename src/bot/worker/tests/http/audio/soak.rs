//! One continuous station with an independent expected order. The test
//! driver runs only this test in a fresh process and samples its descendants.
use super::*;
use serde_json::json;
use std::{collections::VecDeque, fs, path::Path, time::Instant};

const IDS: [&str; 4] = [SONG, SPOT, "00000000002", "00000000003"];
const AD: usize = 3;

#[derive(Default)]
struct Work {
    rotation: usize,
    spots: usize,
    requests: usize,
    refreshes: usize,
    healthy: usize,
    missing: usize,
    retries: usize,
    wait_ms: u128,
    max_wait_ms: u128,
}

impl Work {
    fn report(&self, s: &StationTest, start: Instant, state: &str) -> Result<()> {
        let rss = fs::read_to_string("/proc/self/status")?
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .and_then(|line| line.split_whitespace().next())
            .ok_or("missing resident memory")?
            .parse::<usize>()?;
        let values = json!({
            "elapsed": start.elapsed().as_secs_f64(), "state": state,
            "rotation":self.rotation, "spots":self.spots, "requests":self.requests,
            "queue_ms":self.wait_ms, "max_queue_ms":self.max_wait_ms,
            "refreshes":self.refreshes, "healthy":self.healthy, "missing":self.missing,
            "retries":self.retries, "opens":s.audio.calls(), "catalog":s.catalog.calls(),
            "audio_bytes":s.feed.read.load(Relaxed),
            "catalog_bytes":crate::youtube::tests::loopback::payload(),
            "rss_kib":rss, "idle":idle()?,
        });
        println!("SOAK {values}");
        Ok(())
    }
}

// Observe only at joined track boundaries. A running measurement includes
// both fixture listeners, along with the test runtime's own descriptors.
fn idle() -> Result<[usize; 4]> {
    let mut fds = 0;
    let mut sockets = 0;
    for entry in fs::read_dir("/proc/self/fd")? {
        fds += 1;
        if fs::read_link(entry?.path())
            .is_ok_and(|p| p.as_os_str().as_encoded_bytes().starts_with(b"socket:"))
        {
            sockets += 1;
        }
    }
    let mut children = 0;
    for task in fs::read_dir("/proc/self/task")? {
        if let Ok(pids) = fs::read_to_string(task?.path().join("children")) {
            children += pids.split_whitespace().count();
        }
    }
    let tasks = tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks();
    Ok([fds, sockets, children, tasks])
}

async fn refresh(s: &mut StationTest, work: &mut Work) -> Result<()> {
    let (outcome, ()) = tokio::join!(
        Box::pin(s.player.command(request("update", "force"))),
        playlist::serve(&s.catalog, 3, Some(1), 0)
    );
    outcome?;
    work.refreshes += 1;
    s.api.assert_counts(0, work.refreshes, 0, 0);
    assert_eq!(s.catalog.calls(), 3 * work.refreshes);
    Ok(())
}

async fn fault(f: &Fixture, id: &str, code: u16) -> Result<()> {
    let mut socket = accept(f, id).await;
    socket
        .write_all(format!("HTTP/1.1 {code} Fault\r\nContent-Length: 0\r\n\r\n").as_bytes())
        .await?;
    closed(socket).await;
    Ok(())
}

#[tokio::test]
#[ignore = "explicit bounded offline station soak via tests/bench/monitor.py"]
async fn station_soak() -> Result<()> {
    let duration = Duration::from_secs(std::env::var("SOAK_SECONDS")?.parse()?);
    let stop = std::env::var("SOAK_STOP")?;
    assert!(!duration.is_zero() && duration.as_secs() <= 86400);
    let mut s = station(&IDS.map(|id| (id, 2))).await?;
    let mut work = Work::default();
    time::timeout(LIMIT, refresh(&mut s, &mut work)).await??;
    s.player.radio.set_rate(3);
    let mut waiting = VecDeque::<(usize, Instant)>::new();
    let mut credit = 0;
    let mut baseline = None;
    let start = Instant::now();
    let mut report = start;
    s.player.command(request("radio", "")).await?;
    loop {
        let mut missing = false;
        let mut retry = false;
        let index = if let Some((i, admitted)) = waiting.pop_front() {
            let wait = admitted.elapsed().as_millis();
            // Stream individual waits to the external reporter so the station
            // never accumulates a day of latency samples in memory.
            println!("WAIT_MS {wait}");
            work.wait_ms += wait;
            work.max_wait_ms = work.max_wait_ms.max(wait);
            work.requests += 1;
            i
        } else if credit == 3 {
            credit = 0;
            work.spots += 1;
            AD
        } else {
            let i = work.rotation % 3;
            work.rotation += 1;
            missing = work.rotation % 20 == 2;
            retry = work.rotation % 60 == 4;
            if !missing {
                credit += 1;
            }
            if work.rotation % 10 == 1 && start.elapsed() < duration && !Path::new(&stop).exists() {
                // The current audio open is outstanding during a real snapshot
                // refresh and three direct requests. All three must be warm.
                time::timeout(LIMIT, refresh(&mut s, &mut work)).await??;
                for j in [2, 0, 1] {
                    let link = format!("https://youtu.be/{}", IDS[j]);
                    waiting.push_back((j, Instant::now()));
                    time::timeout(LIMIT, s.player.command(request("q", &link))).await??;
                }
            }
            i
        };
        let id = IDS[index];
        let hz = (index + 1) * 500;
        let p = &mut s.player;
        assert_eq!(p.radio.queue.len(), waiting.len());
        assert_eq!(p.radio.last.as_ref().unwrap().source, track(id).source);
        let server = async {
            if missing {
                return fault(&s.audio, id, 404).await;
            }
            if retry {
                let at = Instant::now();
                fault(&s.audio, id, 503).await?;
                let mut socket = accept(&s.audio, id).await;
                assert!(at.elapsed() >= Duration::from_secs(2));
                header(&mut socket, id, length(2)).await;
                tone(&mut socket, hz, 2, 2, 73).await?;
            } else {
                serve(&s.audio, id, hz, 2).await;
            }
            Ok(())
        };
        let (outcome, served) = time::timeout(Duration::from_secs(8), async {
            tokio::join!(completion(p), server)
        })
        .await?;
        served?;
        if missing {
            assert!(matches!(
                outcome
                    .as_ref()
                    .unwrap_err()
                    .downcast_ref::<crate::media::SourceError>(),
                Some(crate::media::SourceError::Unavailable(_))
            ));
            work.missing += 1;
        } else {
            if let Err(e) = &outcome {
                panic!("unexpected playback failure: {e}");
            }
            assert!(s.sink.crossings.borrow().abs_diff(hz / 100) <= 1);
            work.retries += usize::from(retry);
            work.healthy += usize::from(!retry);
        }
        let played = work.healthy + work.retries;
        assert_eq!(*s.sink.frames.borrow(), played * 2);
        assert_eq!(s.sink.silence.load(Relaxed), played * 5);
        assert_eq!(s.audio.calls(), played + work.missing + work.retries);
        assert_eq!(s.feed.read.load(Relaxed), played * length(2) as usize);
        assert_eq!(s.feed.written.load(Relaxed), s.feed.read.load(Relaxed));
        reaped(&s.feed);
        assert_eq!(Arc::strong_count(&s.feed), 2);
        assert_eq!(Arc::strong_count(&s.sink), 2);
        // Let closed hyper connections finish before looking for leaked tasks.
        time::timeout(LIMIT, async {
            loop {
                tokio::task::yield_now().await;
                let current = idle().unwrap();
                if current[2..] == [0, 0] && baseline.is_none_or(|expected| expected == current) {
                    baseline = Some(current);
                    break;
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| format!("resource drift: {baseline:?} -> {:?}", idle()))?;
        let stopped = Path::new(&stop).exists();
        let finish = (start.elapsed() >= duration || stopped) && waiting.is_empty() && !missing;
        if finish {
            p.radio.continuous = false;
        }
        if finish || report.elapsed().as_secs() >= if duration.as_secs() >= 3600 { 30 } else { 1 } {
            work.report(&s, start, "running")?;
            report = Instant::now();
        }
        s.player.finished(outcome).await;
        if finish {
            assert!(!s.player.playing() && s.player.radio.queue.is_empty());
            assert_eq!(work.requests, (work.refreshes - 1) * 3);
            s.api.transport_client().assert_idle();
            work.report(&s, start, if stopped { "stopped" } else { "complete" })?;
            return Ok(());
        }
        assert!(s.player.playing());
    }
}
