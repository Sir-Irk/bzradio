use super::*;
use crate::{
    media::{CachePolicy, RETENTION},
    youtube::tests::{
        api::video,
        playlist::{ADS, DATE, MUSIC, confirm, injected, page},
    },
};
use serde_json::json;
use std::{
    collections::HashMap,
    fs,
    sync::atomic::{AtomicI64, Ordering::Relaxed},
};

pub(super) fn configure(p: &mut Player, api: &Arc<DataApi>) {
    let lib = &mut p.station.library;
    lib.youtube = true;
    lib.playlist = Some(MUSIC.to_owned().try_into().unwrap());
    lib.commercials = Some(ADS.to_owned().try_into().unwrap());
    lib.directory = api.fixture_dir().join("audio");
    lib.inject_offline(api.clone());
}

fn cache(p: &Player) -> std::path::PathBuf {
    p.station
        .cache_dir()
        .join(format!("api-v3-{}.json", p.station.guild))
}

// Send the two first requests together. Subsequent responses deliberately
// close TCP so a page can arrive on either connection without ordering ties.
pub(super) async fn serve(f: &Fixture, songs: usize, spots: Option<usize>, offset: usize) {
    let pages = |n: usize| n.div_ceil(50).max(1);
    let item_pages = pages(songs) + spots.map_or(0, pages);
    let checks = usize::from(songs == 0) + usize::from(spots == Some(0));
    let batches = (songs + spots.unwrap_or_default()).div_ceil(50);
    let mut counts = [0; 3];
    let mut pending = Vec::new();
    if spots.is_some() {
        let (a, b) = tokio::join!(f.accept_path(), f.accept_path());
        pending.extend([a, b]);
    }
    for _ in 0..item_pages + checks + batches {
        let (mut socket, path) = match pending.pop() {
            Some(req) => req,
            None => f.accept_path().await,
        };
        let url = f.url.join(&path).unwrap();
        assert!(!path.contains("SECRET"));
        let q: HashMap<_, _> = url.query_pairs().collect();
        let reply = match url.path() {
            "/youtube/v3/playlistItems" => {
                counts[0] += 1;
                assert_eq!(q["maxResults"], "50");
                let source = &q["playlistId"];
                let (base, n) = match source.as_ref() {
                    MUSIC => (offset, songs),
                    ADS => (offset + songs, spots.unwrap()),
                    _ => panic!("wrong source"),
                };
                let start = q
                    .get("pageToken")
                    .map_or(0, |s| s.strip_prefix("next+&/=").unwrap().parse().unwrap());
                let ids: Vec<_> = (start..n.min(start + 50))
                    .map(|i| format!("{:011}", base + i))
                    .collect();
                page(
                    source,
                    start,
                    &ids.iter().map(String::as_str).collect::<Vec<_>>(),
                    n,
                )
            }
            "/youtube/v3/playlists" => {
                counts[1] += 1;
                assert!(q["fields"].contains("contentDetails/itemCount"));
                assert!(matches!(q["id"].as_ref(), MUSIC | ADS));
                confirm(&q["id"], 0)
            }
            "/youtube/v3/videos" => {
                let ids: Vec<_> = q["id"].split(',').collect();
                assert!((1..=50).contains(&ids.len()));
                for (i, id) in ids.iter().enumerate() {
                    assert_eq!(*id, format!("{:011}", offset + counts[2] * 50 + i));
                }
                counts[2] += 1;
                let rows: Vec<_> = ids
                    .into_iter()
                    .rev()
                    .map(|id| video(id, &format!("Song {id}")))
                    .collect();
                json!({"items":rows})
            }
            _ => panic!("unexpected endpoint"),
        };
        body(&mut socket, &reply.to_string(), true).await;
    }
    assert_eq!(counts, [item_pages, checks, batches]);
}

async fn paired<T>(work: impl Future<Output = T>, server: impl Future<Output = ()>) -> T {
    time::timeout(Duration::from_secs(5), async {
        tokio::join!(Box::pin(work), server)
    })
    .await
    .unwrap()
    .0
}

#[tokio::test]
async fn sizes_restart_and_expired_lookups_are_independent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let fixture = Fixture::new().await;
    let clock = Arc::new(AtomicI64::new(DATE));
    let api = injected(&fixture, dir.path(), &clock);
    let (mut p, _tx) = player()?;
    configure(&mut p, &api);
    let path = cache(&p);
    fs::create_dir_all(p.station.cache_dir())?;
    let cli = p
        .station
        .cache_dir()
        .join(format!("v2-{}.json", p.station.guild));
    fs::write(&cli, "rollback")?;
    for rows in [1, 50, 51, 1000, 0, 1] {
        let result = paired(
            p.command(request("update", "force")),
            serve(&fixture, rows, Some(0), 0),
        )
        .await?;
        assert!(result.contains(&format!("{rows} songs and 0 commercials")));
        assert_eq!(p.radio.songs.len(), rows);
        for (i, track) in p.radio.songs.iter().enumerate() {
            assert_eq!(track.title, format!("Song {i:011}"));
        }
        assert_eq!(fs::read_to_string(&cli)?, "rollback");
    }
    assert!(!dir.path().join("quota").exists());
    let before = fs::read(&path)?;
    let pending = path.with_extension("pending");
    fs::write(&pending, "interrupted")?;
    let (mut restarted, _tx) = player()?;
    configure(&mut restarted, &injected(&fixture, dir.path(), &clock));
    let (songs, _) = restarted.station.load(CachePolicy::PreferCache).await?;
    assert_eq!(songs[0].api_fetched, Some(DATE));
    assert!(!pending.exists());
    assert_eq!(before, fs::read(&path)?);
    // Neither restart nor a saved load warms an exact-ID lookup.
    let read = async { body(&mut fixture.accept().await, &detail("00000000000"), true).await };
    assert_eq!(
        paired(restarted.station.library.video("00000000000"), read)
            .await?
            .title,
        "Generated tone"
    );
    clock.store(DATE + 3599, Relaxed);
    assert_eq!(
        p.station.library.video("00000000000").await?.title,
        "Song 00000000000"
    );
    clock.store(DATE + 3600, Relaxed);
    p.station.load(CachePolicy::PreferCache).await?;
    let read = async { body(&mut fixture.accept().await, &detail("00000000000"), true).await };
    assert_eq!(
        paired(p.station.library.video("00000000000"), read)
            .await?
            .title,
        "Generated tone"
    );
    clock.store(DATE + RETENTION - 1, Relaxed);
    assert_eq!(p.station.load(CachePolicy::PreferCache).await?.0.len(), 1);
    clock.fetch_add(1, Relaxed);
    let fail = async { body(&mut fixture.accept().await, "{}", true).await };
    assert!(
        paired(restarted.station.load(CachePolicy::PreferCache), fail)
            .await
            .is_err()
    );
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn failed_spots_ambiguous_empty_and_shutdown_preserve_both_lists() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = Fixture::new().await;
    let api = DataApi::offline(&f, dir.path(), 0)?;
    let (mut p, _tx) = player()?;
    configure(&mut p, &api);
    paired(
        p.command(request("update", "force")),
        serve(&f, 1, Some(1), 0),
    )
    .await?;
    let path = cache(&p);
    let original = fs::read(&path)?;
    for ambiguous in [false, true] {
        let server = async {
            let (a, b) = tokio::join!(f.accept_path(), f.accept_path());
            let (mut song, mut ad) = if a.1.contains(MUSIC) {
                (a.0, b.0)
            } else {
                (b.0, a.0)
            };
            body(
                &mut song,
                &page(MUSIC, 0, &["abcdefghijk"], 1).to_string(),
                true,
            )
            .await;
            if ambiguous {
                body(&mut ad, &page(ADS, 0, &[], 0).to_string(), true).await;
                body(&mut f.accept().await, &confirm(MUSIC, 0).to_string(), true).await;
            } else {
                body(&mut ad, "SECRET", true).await;
            }
        };
        let err = paired(p.command(request("update", "force")), server)
            .await
            .unwrap_err();
        assert!(!err.to_string().contains("SECRET"));
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(p.radio.songs[0].title, "Song 00000000000");
        assert_eq!(p.radio.commercials[0].title, "Song 00000000001");
        assert_eq!(
            p.station.library.video("00000000000").await?.title,
            "Song 00000000000"
        );
    }
    let stop = p.shutdown.clone();
    let server = async {
        let (a, b) = tokio::join!(f.stall(), f.stall());
        stop.send_replace(true);
        tokio::join!(closed(a), closed(b));
    };
    assert!(
        paired(p.command(request("update", "force")), server)
            .await
            .is_err()
    );
    assert_eq!(fs::read(&path)?, original);
    api.assert_counts(0, 1, 0, 0);
    Ok(())
}

#[tokio::test]
async fn older_completed_last_cannot_publish_or_seed_memory() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = Fixture::new().await;
    let api = DataApi::offline(&f, dir.path(), 0)?;
    let (mut p, _tx) = player()?;
    configure(&mut p, &api);
    p.station.library.commercials = None;
    let other = p.station.clone();
    let slow = other.prepare(CachePolicy::Fetch);
    tokio::pin!(slow);
    let mut socket = tokio::select! {
        socket = f.accept() => socket,
        _ = &mut slow => panic!("early completion"),
    };
    paired(p.command(request("update", "force")), serve(&f, 1, None, 0)).await?;
    let before = fs::read(cache(&p))?;
    let server = async {
        body(
            &mut socket,
            &page(MUSIC, 0, &["00000000000"], 1).to_string(),
            true,
        )
        .await;
        body(&mut f.accept().await, &detail("00000000000"), true).await;
    };
    assert!(paired(slow, server).await.is_err());
    assert_eq!(before, fs::read(cache(&p))?);
    assert_eq!(p.radio.songs[0].title, "Song 00000000000");
    assert_eq!(
        p.station.library.video("00000000000").await?.title,
        "Song 00000000000"
    );
    let late = other.prepare(CachePolicy::PreferCache).await?;
    paired(p.command(request("update", "force")), serve(&f, 1, None, 1)).await?;
    assert!(p.station.library.current(&late).is_err());
    api.assert_counts(0, 3, 0, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "offline release measurements"]
async fn playlist_refresh_benchmark() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = Fixture::new().await;
    let api = DataApi::offline(&f, dir.path(), 0)?;
    let (mut p, _tx) = player()?;
    configure(&mut p, &api);
    let mut cold = Vec::new();
    let mut reuse = Vec::new();
    let mut warm = Vec::new();
    for i in 0..N {
        if i > 0 {
            fs::remove_file(cache(&p))?;
        }
        let start = time::Instant::now();
        paired(
            p.station.load(CachePolicy::Fetch),
            serve(&f, 1000, Some(50), 0),
        )
        .await?;
        cold.push(start.elapsed());
        let start = time::Instant::now();
        let (songs, spots) = p.station.load(CachePolicy::PreferCache).await?;
        reuse.push(start.elapsed());
        assert_eq!((songs.len(), spots.len()), (1000, 50));
        assert_eq!(songs[0].title, "Song 00000000000");
        assert_eq!(spots[49].title, "Song 00000001049");
        let start = time::Instant::now();
        let track = p.station.library.video("00000000000").await?;
        warm.push(start.elapsed());
        assert_eq!(track.source, songs[0].source);
        assert_eq!(f.calls(), (i + 1) * 42);
    }
    report("cold refresh", cold);
    report("saved snapshot", reuse);
    report("warm ID", warm);
    let mut samples = [Vec::new(), Vec::new(), Vec::new()];
    for _ in 0..N {
        let times = stalled_controls(api.transport_client(), &f, Some(&api), true).await?;
        for (values, elapsed) in samples.iter_mut().zip(times) {
            values.push(elapsed);
        }
    }
    for (name, values) in ["pause", "resume", "release"].into_iter().zip(samples) {
        report(name, values);
    }
    api.assert_counts(0, N * 21, 0, 0);
    assert_eq!(f.calls(), N * 44);
    println!(
        "{} item pages, {} details, no search or validation, {} stalls. Zero failures or timeouts.",
        N * 21,
        N * 21,
        N * 2
    );
    println!(
        "payload bytes {}",
        crate::youtube::tests::loopback::payload()
    );
    Ok(())
}

#[tokio::test]
async fn session_shuffle_stored_pick_and_active_commercial_survive_updates() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = Fixture::new().await;
    let api = DataApi::offline(&f, dir.path(), 0)?;
    let (mut p, _tx) = player()?;
    configure(&mut p, &api);
    let mut starts = offline_voice(&mut p);
    paired(
        p.command(request("update", "force")),
        serve(&f, 2, Some(1), 0),
    )
    .await?;
    let before = fs::read(cache(&p))?;
    paired(p.command(request("playlist", MUSIC)), serve(&f, 1, None, 9)).await?;
    assert_eq!(fs::read(cache(&p))?, before);
    p.radio.continuous = true;
    p.radio.set_rate(1);
    let next = p.radio.advance(false).unwrap();
    p.radio.begin(next);
    p.radio.finish(Duration::from_millis(20));
    let spot = p.radio.advance(false).unwrap();
    p.start(spot).await;
    let playing = starts.recv().await.unwrap();
    assert_eq!(playing.track.title, "Song 00000000002");
    p.command(request("list", "")).await?;
    let selected = p.radio.relative(1, false).unwrap().source.clone();
    p.command(request("shuffle", "")).await?;
    p.offline_pick(0).await?;
    assert_eq!(p.radio.queue[0].source, selected);
    paired(p.command(request("update", "")), serve(&f, 2, Some(1), 3)).await?;
    assert_eq!(p.radio.songs.len(), 5);
    assert_eq!(p.radio.commercials[0].title, "Song 00000000005");
    paired(
        p.command(request("update", "force")),
        serve(&f, 1, Some(1), 6),
    )
    .await?;
    assert_eq!(p.radio.songs.len(), 2);
    assert!(p.radio.songs.iter().any(|s| s.title == "Song 00000000009"));
    assert_eq!(p.radio.queue[0].source, selected);
    assert_eq!(p.radio.last.as_ref().unwrap().source, playing.track.source);
    assert!(p.playing() && starts.try_recv().is_err());
    assert!(p.offline_pick(0).await.is_err());
    let saved = fs::read_to_string(cache(&p))?;
    for excluded in [
        "00000000009",
        "00000000001",
        "http",
        "SECRET",
        "signature",
        "query",
        "queue",
    ] {
        assert!(!saved.contains(excluded));
    }
    p.command(request("clearp", "")).await?;
    assert!(p.radio.songs.is_empty() && p.radio.commercials.is_empty());
    assert_eq!(p.radio.queue[0].source, selected);
    assert_eq!(p.station.load(CachePolicy::PreferCache).await?.0.len(), 1);
    assert_eq!(fs::read_to_string(cache(&p))?, saved);
    p.leave().await?;
    api.assert_counts(0, 4, 0, 0);
    Ok(())
}

#[tokio::test]
async fn idle_expiry_removes_api_copies_and_keeps_local_audio_and_newer_requests() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = Fixture::new().await;
    let clock = Arc::new(AtomicI64::new(DATE));
    let api = injected(&f, dir.path(), &clock);
    let (mut p, _tx) = player()?;
    configure(&mut p, &api);
    let mut starts = offline_voice(&mut p);
    paired(
        p.command(request("update", "force")),
        serve(&f, 12, Some(1), 0),
    )
    .await?;
    paired(
        p.command(request("playlist", MUSIC)),
        serve(&f, 1, None, 19),
    )
    .await?;
    let first = p.radio.songs[0].clone();
    p.radio.queue.extend(p.radio.songs.clone());
    p.start(Selection::Rotation(first)).await;
    let _playing = starts.recv().await.unwrap();
    p.command(request("list", "")).await?;
    p.command(request("listq", "")).await?;
    p.command(request("player", "")).await?;
    p.reply("transient response").await;
    assert!(p.panel.is_some() && p.offline_messages.load(Relaxed) >= 4);
    assert_eq!(p.lists.len(), 1);
    let path = cache(&p);
    let original = fs::read(&path)?;
    p.radio.add_session(vec![song("Local")]);
    clock.store(DATE + RETENTION - 5, Relaxed);
    let server = async { body(&mut f.accept().await, &detail("abcdefghijk"), true).await };
    paired(
        p.command(request("q", "https://youtu.be/abcdefghijk")),
        server,
    )
    .await?;
    p.service(Event::Refresh).await;
    assert_eq!(p.radio.songs.len(), 14);
    assert_eq!(fs::read(&path)?, original);
    clock.fetch_add(1, Relaxed);
    // Last idle pass ahead of the deadline, without waiting for another command.
    p.service(Event::Refresh).await;
    assert_eq!(p.radio.songs.len(), 1);
    assert_eq!(p.radio.songs[0].title, "Local");
    assert!(p.radio.last.is_none() && p.radio.commercials.is_empty());
    assert!(p.lists.is_empty() && p.panel.is_none());
    assert!(p.offline_pick(0).await.is_err());
    assert_eq!(p.radio.queue.len(), 1);
    assert_eq!(p.radio.queue[0].title, "Generated tone");
    assert!(!p.radio.library_loaded());
    // No command or voice connection required to reap the disk snapshot.
    let stop = p.shutdown.clone();
    let task = tokio::spawn(p.run());
    time::timeout(Duration::from_secs(2), async {
        while path.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    stop.send_replace(true);
    task.await?;
    Ok(())
}

#[tokio::test]
async fn corrupt_mismatched_and_unwritable_state_fails_closed_and_warns_with_local_audio()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = Fixture::new().await;
    let clock = Arc::new(AtomicI64::new(DATE));
    let api = injected(&f, dir.path(), &clock);
    let (mut p, _tx) = player()?;
    configure(&mut p, &api);
    p.station.library.commercials = None;
    paired(p.command(request("update", "force")), serve(&f, 1, None, 0)).await?;
    let path = cache(&p);
    let original = fs::read(&path)?;
    p.station.library.youtube = false;
    assert!(p.station.load(CachePolicy::PreferCache).await.is_err());
    assert_eq!(fs::read(&path)?, original);
    p.station.library.youtube = true;
    for (key, value) in [
        ("/identity/provider", json!("yt-dlp")),
        ("/identity/guild", json!(123)),
        ("/identity/music", json!(ADS)),
        ("/identity/commercials", json!(MUSIC)),
        ("/identity/version", json!(2)),
        ("/fetched", json!(DATE + 1)),
        ("/songs/0/id", json!("invalid")),
        (
            "/songs/0/title",
            json!("https://private.invalid/?signature=SECRET"),
        ),
    ] {
        let mut data: serde_json::Value = serde_json::from_slice(&original)?;
        *data.pointer_mut(key).unwrap() = value;
        fs::write(&path, data.to_string())?;
        if key == "/fetched" {
            assert!(p.station.load(CachePolicy::PreferCache).await.is_err());
            assert_eq!(fs::read(&path)?, data.to_string().as_bytes());
            continue;
        }
        let fail = async { body(&mut f.accept().await, "{}", true).await };
        assert!(
            paired(p.station.load(CachePolicy::PreferCache), fail)
                .await
                .is_err()
        );
    }
    fs::write(&path, b"truncated")?;
    paired(p.command(request("update", "force")), serve(&f, 1, None, 0)).await?;
    let before = fs::read(&path)?;
    // A directory in place of the sequence file deterministically rejects
    // writes even when tests have elevated filesystem privileges.
    let counter = path.with_extension("seq");
    fs::remove_file(&counter)?;
    fs::create_dir(&counter)?;
    assert!(p.station.load(CachePolicy::Fetch).await.is_err());
    assert_eq!(fs::read(&path)?, before);
    assert_eq!(p.station.load(CachePolicy::PreferCache).await?.0.len(), 1);
    fs::remove_dir(counter)?;
    fs::remove_file(&path)?;
    let local = &p.station.library.directory;
    fs::create_dir_all(local)?;
    let mut wav = hound::WavWriter::create(
        local.join("Local.wav"),
        hound::WavSpec {
            channels: 1,
            sample_rate: 24000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    for _ in 0..2400 {
        wav.write_sample(1_i16)?;
    }
    wav.finalize()?;
    p.command(request("clearp", "")).await?;
    let fail = async { body(&mut f.accept().await, "{}", true).await };
    paired(p.prepare_start(&request("radio", "")), fail).await?;
    assert_eq!(p.radio.songs[0].title, "Local");
    assert_eq!(p.offline_messages.load(Relaxed), 1);
    let fail = async { body(&mut f.accept().await, "{}", true).await };
    assert!(
        paired(p.command(request("update", "force")), fail)
            .await
            .is_err()
    );
    assert_eq!(p.radio.songs[0].title, "Local");
    Ok(())
}

#[tokio::test]
async fn shared_batch_omits_private_items_and_restores_each_source() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = Fixture::new().await;
    let api = DataApi::offline(&f, dir.path(), 0)?;
    let (mut p, _tx) = player()?;
    configure(&mut p, &api);
    let server = async {
        let (a, b) = tokio::join!(f.accept_path(), f.accept_path());
        for (mut s, path) in [a, b] {
            let mut payload = if path.contains(MUSIC) {
                let mut data = page(MUSIC, 0, &["abcdefghijk", "private0000", "abcdefghijk"], 3);
                data["items"][1]["status"]["privacyStatus"] = json!("private");
                data
            } else {
                page(ADS, 0, &["abcdefghijk"], 1)
            };
            payload["url"] = json!("https://private.invalid/?signature=SECRET");
            body(&mut s, &payload.to_string(), true).await;
        }
        let (mut s, path) = f.accept_path().await;
        assert!(path.contains("&id=abcdefghijk&"));
        body(&mut s, &detail("abcdefghijk"), true).await;
    };
    paired(p.command(request("update", "force")), server).await?;
    let saved = fs::read_to_string(cache(&p))?;
    assert!(!saved.contains("private0000") && !saved.contains("SECRET"));
    assert_eq!(saved.matches("abcdefghijk").count(), 3);
    assert_eq!(p.radio.songs.len(), 1);
    assert_eq!(p.radio.commercials[0].source, p.radio.songs[0].source);
    api.assert_counts(0, 1, 0, 0);
    Ok(())
}

#[tokio::test]
async fn failed_sibling_and_failed_disk_commit_leave_the_previous_bytes_intact() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let f = Fixture::new().await;
    let api = DataApi::offline(&f, dir.path(), 0)?;
    let (mut p, _tx) = player()?;
    configure(&mut p, &api);
    paired(
        p.command(request("update", "force")),
        serve(&f, 1, Some(1), 0),
    )
    .await?;
    let path = cache(&p);
    let original = fs::read(&path)?;
    let server = async {
        let (stalled, mut failed) = tokio::join!(f.stall(), f.accept());
        body(&mut failed, "{}", true).await;
        closed(stalled).await;
    };
    assert!(
        paired(p.command(request("update", "force")), server)
            .await
            .is_err()
    );
    api.assert_counts(0, 1, 0, 0);
    let parent = path.parent().unwrap();
    let permissions = fs::metadata(parent)?.permissions();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o555))?;
    // Root can bypass mode bits. The pending-directory fault below also
    // exercises the actual publish failure independently of privileges.
    let probe = parent.join("probe");
    if fs::File::create_new(&probe).is_err() {
        assert_eq!(p.station.load(CachePolicy::PreferCache).await?.0.len(), 1);
        assert!(p.station.load(CachePolicy::Fetch).await.is_err());
    } else {
        fs::remove_file(probe)?;
    }
    fs::set_permissions(parent, permissions)?;
    let pending = path.with_extension("pending");
    let server = async {
        let (a, b) = tokio::join!(f.accept_path(), f.accept_path());
        fs::create_dir(&pending).unwrap();
        for (mut s, path) in [a, b] {
            let id = if path.contains(MUSIC) { MUSIC } else { ADS };
            body(&mut s, &page(id, 0, &["00000000000"], 1).to_string(), true).await;
        }
        body(&mut f.accept().await, &detail("00000000000"), true).await;
    };
    assert!(
        paired(p.command(request("update", "force")), server)
            .await
            .is_err()
    );
    fs::remove_dir(pending)?;
    assert_eq!(fs::read(&path)?, original);
    assert_eq!(p.radio.songs[0].title, "Song 00000000000");
    assert_eq!(
        p.station.library.video("00000000000").await?.title,
        "Song 00000000000"
    );
    api.assert_counts(0, 2, 0, 0);
    Ok(())
}

#[tokio::test]
async fn rollback_snapshot_uses_the_real_api_writer_and_reader() -> Result<()> {
    // Emit only these generated records for the separate release rehearsal.
    let dir = tempfile::tempdir()?;
    let f = Fixture::new().await;
    let api = DataApi::offline(&f, dir.path(), 0)?;
    let (mut p, _tx) = player()?;
    configure(&mut p, &api);
    let path = cache(&p);
    paired(
        p.command(request("update", "force")),
        serve(&f, 1, Some(1), 0),
    )
    .await?;
    let saved = fs::read_to_string(&path)?;
    let (songs, spots) = p.station.load(CachePolicy::PreferCache).await?;
    assert_eq!(songs[0].title, "Song 00000000000");
    assert_eq!(spots[0].title, "Song 00000000001");
    assert_eq!(f.calls(), 3);
    assert_eq!(saved, fs::read_to_string(path)?);
    println!("GENERATED {saved}");
    Ok(())
}
