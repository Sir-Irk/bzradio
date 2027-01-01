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
