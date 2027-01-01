//! Exercise the actual command worker and CLI, including subprocess counts.
//! Run each case in its own directory so no test mutates global PATH or cwd.
use super::*;
use crate::media::CachePolicy;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const LINK: &str = "https://youtu.be/abcdefghijk";

fn in_fixture(name: &str) -> Result<bool> {
    if let Some(dir) = std::env::var_os("BZ_TEST_CATALOG") {
        assert_eq!(std::env::current_dir()?, Path::new(&dir));
        return Ok(true);
    }
    let temp = tempfile::tempdir()?;
    let bin = temp.path().join(".yt-dlp/venv/bin");
    fs::create_dir_all(&bin)?;
    let stub = bin.join("yt-dlp");
    fs::write(
        &stub,
        r#"#!/bin/sh
set -eu
case "$*" in
    *ytsearch10:*) echo search >> calls; exit 1 ;;
    *PLcommercials*) echo spots >> calls; test ! -f fail; cat spots ;;
    *PLoriginal123*) echo songs >> calls; cat songs ;;
    *--no-playlist*) echo audio >> calls; exit 1 ;;
    *)
        echo video >> calls
        if test -f stall; then
            echo $$ > started
            while test ! -f resume; do sleep 0.01; done
        fi
        echo '{"id":"abcdefghijk","title":"Tone","url":"discard-me"}' ;;
esac
"#,
    )?;
    fs::set_permissions(stub, fs::Permissions::from_mode(0o700))?;
    let output = Command::new(std::env::current_exe()?)
        .current_dir(temp.path())
        .env("BZ_TEST_CATALOG", temp.path().canonicalize()?)
        .args([
            "--exact",
            &format!("bot::worker::tests::catalog::{name}"),
            "--nocapture",
        ])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8(output.stdout)?.contains("1 passed"));
    Ok(false)
}

#[tokio::test]
async fn counts_only_remote_fallback_attempts() -> Result<()> {
    if !in_fixture("counts_only_remote_fallback_attempts")? {
        return Ok(());
    }
    let (mut player, _tx) = player()?;
    player.station.library.youtube = true;
    player.radio.add(vec![song("CHVRCHES")]);
    player.command(request("q", "CHVRCHES")).await?;
    // The offline Discord endpoint rejects the fuzzy picker.
    assert!(
        player
            .command(request("q", "CHVCHES"))
            .await
            .unwrap_err()
            .is::<discordrs::DiscordError>()
    );
    player
        .command(request("q", "https://youtu.be/abcdefghijk"))
        .await?;
    assert_eq!(fs::read_to_string("calls")?, "video\n");
    assert!(!Path::new(".search-demand").exists());
    for _ in 0..2 {
        assert!(player.command(request("q", "zzzzzzzzz")).await.is_err());
    }
    assert_eq!(fs::read_to_string("calls")?, "video\nsearch\nsearch\n");
    let mut attempts = 0;
    for entry in fs::read_dir(".search-demand")? {
        let entry = entry?;
        assert!(
            entry
                .file_name()
                .to_str()
                .unwrap()
                .parse::<jiff::civil::Date>()
                .is_ok()
        );
        attempts += fs::read_to_string(entry.path())?.trim().parse::<u64>()?;
    }
    assert_eq!(attempts, 2);
    Ok(())
}

#[tokio::test]
async fn commands_share_only_fresh_exact_ids_within_one_station() -> Result<()> {
    if !in_fixture("commands_share_only_fresh_exact_ids_within_one_station")? {
        return Ok(());
    }
    let (mut first, _tx) = player()?;
    first.station.library.youtube = true;
    first.command(request("q", LINK)).await?;
    first
        .command(request("add", "https://m.youtube.com/watch?v=abcdefghijk"))
        .await?;
    let play = request("play", "https://youtube.com/shorts/abcdefghijk");
    assert_eq!(first.prepare_start(&play).await?.unwrap().title, "Tone");
    assert_eq!(fs::read_to_string("calls")?, "video\n");

    first.station.library.youtube = false;
    for cmd in ["q", "add"] {
        assert!(
            first
                .command(request(cmd, LINK))
                .await
                .unwrap_err()
                .to_string()
                .contains("disabled")
        );
    }
    assert!(
        first
            .prepare_start(&play)
            .await
            .unwrap_err()
            .to_string()
            .contains("disabled")
    );
    assert_eq!(first.radio.queue.len(), 1);
    first.station.library.youtube = true;
    assert!(
        first
            .command(request("q", "https://youtu.be/bad"))
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string("calls")?, "video\n");

    // The fixture always returns the lowercase ID. Never queue that recording
    // for an uppercase request, even if its title is identical.
    assert!(
        first
            .command(request("q", "https://youtu.be/Abcdefghijk"))
            .await
            .is_err()
    );
    assert_eq!(first.radio.queue.len(), 1);
    let (mut second, _other) = player()?;
    second.station.library.youtube = true;
    second.command(request("q", LINK)).await?;
    assert_eq!(fs::read_to_string("calls")?, "video\n".repeat(3));

    time::pause();
    time::advance(Duration::from_secs(3590)).await;
    first.command(request("q", LINK)).await?;
    assert_eq!(fs::read_to_string("calls")?, "video\n".repeat(3));
    time::advance(Duration::from_secs(10)).await;
    time::resume();
    first.command(request("q", LINK)).await?;
    assert_eq!(fs::read_to_string("calls")?, "video\n".repeat(4));
    first.command(request("clearp", "")).await?;
    first.command(request("q", LINK)).await?;
    assert_eq!(fs::read_to_string("calls")?, "video\n".repeat(5));
    Ok(())
}

#[tokio::test]
async fn only_complete_fresh_pairs_replace_lookup_metadata() -> Result<()> {
    if !in_fixture("only_complete_fresh_pairs_replace_lookup_metadata")? {
        return Ok(());
    }
    let (mut p, _tx) = player()?;
    let lib = &mut p.station.library;
    lib.youtube = true;
    lib.playlist = Some("PLoriginal123".to_owned().try_into()?);
    lib.commercials = Some("PLcommercials".to_owned().try_into()?);
    let list = |id: &str, title: &str| {
        serde_json::json!({
            "_type": "playlist", "playlist_count": 1, "entries": [{"title": title, "id": id}]
        })
        .to_string()
    };
    fs::write("songs", list("abcdefghijk", "Original"))?;
    fs::write("spots", list("01234567890", "Spot"))?;
    p.command(request("update", "")).await?;
    let library = p.station.library.clone();
    assert_eq!(library.video(LINK).await?.title, "Original");
    assert_eq!(library.video("01234567890").await?.title, "Spot");
    fs::write("songs", list("abcdefghijk", "Changed"))?;
    fs::write("fail", [])?;
    assert!(p.command(request("update", "force")).await.is_err());
    assert_eq!(library.video(LINK).await?.title, "Original");
    fs::remove_file("fail")?;
    p.command(request("update", "")).await?;
    assert_eq!(library.video(LINK).await?.title, "Changed");
    assert_eq!(p.radio.songs[0].title, "Original");
    assert_eq!(fs::read_to_string("calls")?, "songs\nspots\n".repeat(3));

    // A restart can use v2 for rotation, but a pasted link must fetch once.
    let (mut restarted, _other) = player()?;
    restarted.station.library.youtube = true;
    restarted.station.library.playlist = library.playlist.clone();
    restarted.station.library.commercials = library.commercials.clone();
    let (songs, _) = restarted.station.load(CachePolicy::PreferCache).await?;
    assert_eq!(songs[0].title, "Changed");
    assert_eq!(restarted.station.library.video(LINK).await?.title, "Tone");
    fs::write("songs", list("ABCDEFGHIJK", "New track"))?;
    p.command(request("update", "force")).await?;
    assert_eq!(library.video(LINK).await?.title, "Tone");
    assert_eq!(
        fs::read_to_string("calls")?,
        "songs\nspots\n".repeat(3) + "video\nsongs\nspots\nvideo\n"
    );
    Ok(())
}

async fn wait_for_lookup() {
    while !Path::new("started").exists() {
        time::sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn a_late_lookup_cannot_undo_a_cancelled_start() -> Result<()> {
    if !in_fixture("a_late_lookup_cannot_undo_a_cancelled_start")? {
        return Ok(());
    }
    let (mut p, _tx) = player()?;
    p.station.library.youtube = true;
    fs::write("stall", [])?;
    let (sent, position) = watch::channel(Duration::ZERO);
    // Voice loss runs the same cancel_starts + leave path as an authorized
    // .leave. Release the pending CLI only after the worker takes the player.
    p.active = Some(Playback {
        stop: Default::default(),
        task: tokio::spawn(async {
            wait_for_lookup().await;
            Err("voice lost".into())
        }),
        pause: watch::Sender::default(),
        position,
    });
    let release = async {
        sent.closed().await;
        fs::write("resume", [])
    };
    p.begin_start();
    let req = request("play", LINK);
    let (selected, done) = time::timeout(Duration::from_secs(3), async {
        tokio::join!(p.prepare_start(&req), release)
    })
    .await?;
    done?;
    assert_eq!(selected?.unwrap().title, "Tone");
    assert!(p.start_cancelled());
    assert!(p.voice.is_none() && !p.playing());
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shutdown_kills_a_stalled_cli_without_warming_the_cache() -> Result<()> {
    if !in_fixture("shutdown_kills_a_stalled_cli_without_warming_the_cache")? {
        return Ok(());
    }
    let (mut p, _tx) = player()?;
    p.station.library.youtube = true;
    fs::write("stall", [])?;
    let stop = p.shutdown.clone();
    let cancel = async {
        wait_for_lookup().await;
        stop.send_replace(true);
    };
    let req = request("play", LINK);
    let (result, ()) = time::timeout(Duration::from_secs(3), async {
        tokio::join!(p.prepare_start(&req), cancel)
    })
    .await?;
    assert!(result.is_err());
    let pid = fs::read_to_string("started")?;
    time::timeout(Duration::from_secs(2), async {
        while Path::new(&format!("/proc/{}", pid.trim())).exists() {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    fs::write("resume", [])?;
    assert_eq!(p.station.library.video(LINK).await?.title, "Tone");
    assert_eq!(fs::read_to_string("calls")?, "video\nvideo\n");
    Ok(())
}

#[tokio::test]
async fn explicit_leave_prevents_a_pending_play_from_rejoining() -> Result<()> {
    if !in_fixture("explicit_leave_prevents_a_pending_play_from_rejoining")? {
        return Ok(());
    }
    let (mut p, tx) = player()?;
    p.offline_voice = Some(Box::new(|_| panic!("stale start")));
    p.station.library.youtube = true;
    fs::write("stall", [])?;
    let leave = async {
        wait_for_lookup().await;
        tx.try_send(Input::Command(request("leave", ""))).unwrap();
        drop(tx.reserve_many(CAPACITY).await.unwrap());
        fs::write("resume", [])
    };
    let (result, released) = time::timeout(Duration::from_secs(3), async {
        tokio::join!(p.command(request("play", LINK)), leave)
    })
    .await?;
    released?;
    assert_eq!(result?, "");
    assert!(p.start_cancelled() && p.voice.is_none() && !p.playing());
    assert_eq!(fs::read_to_string("calls")?, "video\n");
    Ok(())
}

#[tokio::test]
async fn stage_three_replays_300_queue_commands_and_keeps_search_observational() -> Result<()> {
    use crate::youtube::{
        DataApi,
        tests::{
            api::{ONE, detail},
            loopback::{Fixture, body},
        },
    };
    if !in_fixture("stage_three_replays_300_queue_commands_and_keeps_search_observational")? {
        return Ok(());
    }
    let fixture = Fixture::new().await;
    let api = DataApi::offline(&fixture, Path::new("."), 0)?;
    let (mut p, _tx) = player()?;
    let _starts = super::http::offline_voice(&mut p);
    p.station.library.youtube = true;
    p.station.library.inject_offline(api.clone());
    p.radio.add(vec![song("CHVRCHES")]);
    p.command(request("find", "CHVCHES")).await?;
    p.command(request("list", "")).await?;
    assert!(p.prepare_start(&request("play", "zzzzzzzz")).await.is_err());
    for _ in 0..238 {
        p.command(request("q", "CHVRCHES")).await?;
    }
    p.command(request("q", "1")).await?;
    p.command(request("q", "CHVCHES")).await?;
    assert_eq!(p.radio.queue.len(), 239);
    p.offline_pick(0).await?;
    api.assert_counts(0, 0, 0, 0);
    let server = async {
        for i in 0..40 {
            let (mut socket, path) = fixture.accept_path().await;
            let id = format!("v{i:010}");
            assert!(path.contains(&format!("&id={id}&")));
            body(&mut socket, &detail(&id), true).await;
        }
        for i in 0..20 {
            let (mut socket, path) = fixture.accept_path().await;
            assert!(path.contains(&format!("&q=zzzzzzzz{i}&")));
            body(&mut socket, ONE, false).await;
            assert!(
                fixture
                    .request(&mut socket)
                    .await
                    .contains("&id=abcdefghijk&")
            );
            body(&mut socket, &detail("abcdefghijk"), true).await;
        }
    };
    let driver = async {
        for i in 0..40 {
            p.command(request("q", &format!("https://youtu.be/v{i:010}")))
                .await?;
        }
        assert_eq!(p.radio.queue.len(), 280);
        for i in 0..20 {
            p.command(request("q", &format!("zzzzzzzz{i}"))).await?;
            assert_eq!(p.radio.queue.len(), 280 + i);
            p.offline_pick(0).await?;
            assert_eq!(
                p.radio.queue.back().unwrap().source,
                Source::Youtube("abcdefghijk".parse()?)
            );
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    let ((), result) = time::timeout(Duration::from_secs(10), async {
        tokio::join!(server, driver)
    })
    .await?;
    result?;
    assert_eq!(p.radio.queue.len(), 300);
    api.assert_counts(20, 60, 0, 0);
    assert_eq!(fixture.calls(), 80);
    assert_eq!(fs::read_to_string("quota")?, "2026-12-31 020\n");
    p.command(request("q", "zzzzzzzz0")).await?;
    p.offline_pick(0).await?;
    p.command(request("q", LINK)).await?;
    api.assert_counts(20, 60, 1, 0);
    let attempts = fs::read_dir(".search-demand")?
        .map(|entry| {
            fs::read_to_string(entry.unwrap().path())
                .unwrap()
                .trim()
                .parse::<u64>()
                .unwrap()
        })
        .sum::<u64>();
    assert_eq!(attempts, 21);
    assert!(!Path::new("calls").exists());
    Ok(())
}

#[tokio::test]
async fn exhausted_command_returns_one_daily_reply_while_radio_and_links_continue() -> Result<()> {
    use crate::youtube::{
        DataApi,
        tests::{
            api::detail,
            loopback::{Fixture, body},
        },
    };
    if !in_fixture("exhausted_command_returns_one_daily_reply_while_radio_and_links_continue")? {
        return Ok(());
    }
    let fixture = Fixture::new().await;
    let api = DataApi::offline(&fixture, Path::new("."), 100)?;
    let (mut p, _tx) = player()?;
    let mut starts = super::http::offline_voice(&mut p);
    p.station.library.youtube = true;
    // A CLI row in the original handle must not leak through the injection.
    assert_eq!(p.station.library.video(LINK).await?.title, "Tone");
    let cli = p.station.library.clone();
    p.station.library.inject_offline(api.clone());
    p.radio.add(vec![song("Station")]);
    p.start(Selection::Request(song("Playing"))).await;
    let _playing = starts.recv().await.unwrap();
    let message = p
        .command(request("q", "zzzzzzz"))
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        message,
        "YouTube search is out of requests for today. Paste a YouTube link or try `.find`."
    );
    p.command(request("q", "Station")).await?;
    let server = async { body(&mut fixture.accept().await, &detail("abcdefghijk"), true).await };
    let (queued, ()) = time::timeout(Duration::from_secs(2), async {
        tokio::join!(p.command(request("q", LINK)), server)
    })
    .await?;
    queued?;
    assert_eq!(p.radio.queue[1].title, "Generated tone");
    assert_eq!(cli.video(LINK).await?.title, "Tone");
    assert_eq!(fs::read_to_string("calls")?, "video\n");
    assert!(p.playing());
    api.assert_counts(0, 1, 0, 1);
    p.leave().await?;
    Ok(())
}

#[tokio::test]
async fn refresh_does_not_touch_search_files_or_renew_a_stored_suggestion() -> Result<()> {
    use crate::youtube::tests::{
        api::{ONE, detail},
        loopback::{Fixture, body},
        playlist::{DATE, MUSIC, injected, page},
    };
    use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
    if !in_fixture("refresh_does_not_touch_search_files_or_renew_a_stored_suggestion")? {
        return Ok(());
    }
    let f = Fixture::new().await;
    let clock = Arc::new(AtomicI64::new(DATE));
    let api = injected(&f, Path::new("."), &clock);
    let (mut p, _tx) = player()?;
    let _starts = super::http::offline_voice(&mut p);
    p.station.library.youtube = true;
    p.station.library.inject_offline(api.clone());
    p.radio.add(vec![song("Local")]);
    let reset = jiff::Timestamp::from_second(DATE)?
        .in_tz("America/Los_Angeles")?
        .date()
        .tomorrow()?;
    fs::write("quota", format!("{reset} 000\n"))?;
    let server = async {
        body(&mut f.accept().await, ONE, true).await;
        body(&mut f.accept().await, &detail("abcdefghijk"), true).await;
    };
    let (result, ()) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(p.command(request("q", "zzzzzzzzz")), server)
    })
    .await?;
    result?;
    assert!(p.radio.queue.is_empty());
    let demand = fs::read_dir(".search-demand")?.next().unwrap()?.path();
    let tally = fs::read("quota")?;
    let observed = fs::read(&demand)?;
    clock.fetch_add(3600, Relaxed);
    p.station.library.playlist = Some(MUSIC.to_owned().try_into()?);
    let server = async {
        body(
            &mut f.accept().await,
            &page(MUSIC, 0, &["Abcdefghijk"], 1).to_string(),
            true,
        )
        .await;
        body(&mut f.accept().await, &detail("Abcdefghijk"), true).await;
    };
    let (result, ()) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(p.command(request("update", "force")), server)
    })
    .await?;
    result?;
    p.offline_pick(0).await?;
    assert_eq!(
        p.radio.queue[0].source,
        Source::Youtube("abcdefghijk".parse()?)
    );
    assert_ne!(p.radio.songs[0].source, p.radio.queue[0].source);
    assert_eq!(fs::read(&demand)?, observed);
    assert_eq!(fs::read("quota")?, tally);
    clock.store(DATE + crate::media::RETENTION, Relaxed);
    assert!(p.offline_pick(0).await.is_err());
    assert!(p.radio.queue.is_empty());
    assert_eq!(p.radio.songs.len(), 1);
    api.assert_counts(1, 2, 0, 0);
    Ok(())
}
