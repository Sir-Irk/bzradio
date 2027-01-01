//! Exercise the real CLI across process restarts with a local metadata fixture.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn check(dir: &Path, force: bool, success: bool) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bzradio"));
    cmd.current_dir(dir).arg("check");
    if force {
        cmd.arg("--force");
    }
    let out = cmd.output().unwrap();
    assert_eq!(out.status.success(), success, "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn playlist(entries: &[Value]) -> String {
    json!({"_type": "playlist", "playlist_count": entries.len(), "entries": entries}).to_string()
}

fn fixture() -> std::io::Result<tempfile::TempDir> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let bin = dir.join(".yt-dlp/venv/bin");
    fs::create_dir_all(&bin)?;
    let stub = bin.join("yt-dlp");
    fs::write(
        &stub,
        r#"#!/bin/sh
set -eu
case "$*" in *--dump-single-json*) ;; *) exit 1 ;; esac
echo fetch >> calls
case "$*" in
    *PLcommercials*) cat spots; test ! -e fail ;;
    *) cat music ;;
esac
"#,
    )?;
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))?;
    let config = r#"{"prefix":".","stations":[{"guild":"42","channel":"24","commercial_interval":1,
        "library":{"directory":"library","youtube":true,"playlist":"PLoriginal123","commercials":"PLcommercials"}}]}"#;
    fs::write(dir.join("radio.json"), config)?;
    fs::write(
        dir.join("music"),
        playlist(&[json!({"title":"Original","id":"abcdefghijk","url":"temporary-link"})]),
    )?;
    fs::write(
        dir.join("spots"),
        playlist(&[json!({"title":"Spot","id":"01234567890"})]),
    )?;
    Ok(tmp)
}

// Like an SSH terminal after logout, this descriptor opens successfully but
// rejects writes. Only redirect the child, leaving the test harness intact.
fn disconnected_output() -> std::io::Result<std::process::Stdio> {
    let (reader, writer) = std::io::pipe()?;
    drop(reader);
    Ok(writer.into())
}

#[test]
fn lost_stdout_does_not_interrupt_cache_save_or_load() -> std::io::Result<()> {
    let tmp = fixture()?;
    let dir = tmp.path();
    for _ in 0..2 {
        let out = Command::new(env!("CARGO_BIN_EXE_bzradio"))
            .current_dir(dir)
            .arg("check")
            .stdout(disconnected_output()?)
            .output()?;
        assert!(out.status.success(), "{out:?}");
    }
    // The second process must have used the snapshot from the first.
    assert_eq!(fs::read_to_string(dir.join("calls"))?.lines().count(), 2);
    Ok(())
}

#[test]
fn lost_stderr_keeps_cache_save_warnings_nonfatal() -> std::io::Result<()> {
    let tmp = fixture()?;
    let dir = tmp.path();
    fs::write(dir.join(".playlist-cache"), "block directory creation")?;
    let out = Command::new(env!("CARGO_BIN_EXE_bzradio"))
        .current_dir(dir)
        .arg("check")
        .stderr(disconnected_output()?)
        .output()?;
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("Original"));
    // Manual refresh must still report the real save failure to its caller.
    check(dir, true, false);
    Ok(())
}

#[test]
fn cache_survives_restart_and_a_failed_second_playlist() -> std::io::Result<()> {
    let tmp = fixture()?;
    let dir = tmp.path();
    let file = dir.join("radio.json");
    let config = fs::read_to_string(&file)?;
    assert!(check(dir, false, true).contains("Original"));
    let cache = dir.join(".playlist-cache/v2-42.json");
    let original = fs::read_to_string(&cache)?;
    assert!(!original.contains("temporary-link"));
    assert!(original.contains("Spot"));

    fs::write(
        dir.join("music"),
        playlist(&[json!({"title":"New","id":"ABCDEFGHIJK"})]),
    )?;
    fs::write(dir.join("fail"), "")?;
    assert!(check(dir, false, true).contains("Original"));
    assert_eq!(fs::read_to_string(dir.join("calls"))?.lines().count(), 2);
    // A nonzero extractor exit after printing usable JSON must not commit half an update.
    check(dir, true, false);
    assert_eq!(fs::read_to_string(&cache)?, original);
    assert!(check(dir, false, true).contains("Original"));
    fs::remove_file(dir.join("fail"))?;
    assert!(check(dir, true, true).contains("New"));
    assert!(check(dir, false, true).contains("New"));

    fs::write(&file, config.replace("PLoriginal123", "PLchanged1234"))?;
    assert!(check(dir, false, true).contains("Saved fresh"));
    fs::write(&cache, "{truncated")?;
    assert!(check(dir, false, true).contains("Saved fresh"));
    fs::write(
        &file,
        config
            .replace("PLoriginal123", "PLchanged1234")
            .replace("true", "false"),
    )?;
    check(dir, false, false);
    Ok(())
}

#[test]
fn only_confirmed_empty_lists_replace_the_cache() -> std::io::Result<()> {
    let tmp = fixture()?;
    let dir = tmp.path();
    let cache = dir.join(".playlist-cache/v2-42.json");
    assert!(check(dir, false, true).contains("1 tracks • 1 commercials"));
    let original = fs::read_to_string(&cache)?;
    fs::write(
        dir.join("music"),
        playlist(&[json!({"title":"New","id":"ABCDEFGHIJK"})]),
    )?;
    for incomplete in [
        "",
        r#"{"_type":"playlist","entries":[]}"#,
        r#"{"_type":"playlist","playlist_count":1,"entries":[]}"#,
        r#"{"_type":"playlist","playlist_count":0,"entries":null}"#,
    ] {
        fs::write(dir.join("spots"), incomplete)?;
        check(dir, true, false);
        assert_eq!(fs::read_to_string(&cache)?, original);
    }
    fs::write(dir.join("spots"), playlist(&[]))?;
    let refreshed = check(dir, true, true);
    assert!(refreshed.contains("1 tracks • 0 commercials"));
    assert!(refreshed.contains("New"));
    fs::write(dir.join("music"), playlist(&[]))?;
    assert!(check(dir, true, true).contains("0 tracks • 0 commercials"));
    fs::write(dir.join("fail"), "")?;
    assert!(check(dir, false, true).contains("0 tracks • 0 commercials"));
    Ok(())
}

#[test]
fn private_entries_and_legacy_snapshots_do_not_reenter_rotation() -> std::io::Result<()> {
    let tmp = fixture()?;
    let dir = tmp.path();
    let cache = dir.join(".playlist-cache/v2-42.json");
    assert!(check(dir, false, true).contains("Original"));
    // v1 dropped the availability field, so previously private rows cannot be identified.
    fs::rename(&cache, dir.join(".playlist-cache/v1-42.json"))?;
    let private = json!({"id":"ABCDEFGHIJK","title":"Private title","availability":"private"});
    let public = json!({"id":"abcdefghijk","title":"Public title","availability":"public"});
    fs::write(dir.join("music"), playlist(&[private.clone(), public]))?;
    fs::write(dir.join("spots"), playlist(&[private]))?;
    let refreshed = check(dir, false, true);
    assert!(refreshed.contains("1 tracks • 0 commercials"));
    assert!(refreshed.contains("Public title"));
    assert!(!fs::read_to_string(&cache)?.contains("ABCDEFGHIJK"));
    fs::write(dir.join("fail"), "")?;
    assert!(check(dir, false, true).contains("Public title"));
    Ok(())
}

#[test]
fn cli_rollback_ignores_api_state_and_rejects_http_injection() -> std::io::Result<()> {
    let tmp = fixture()?;
    let dir = tmp.path();
    let cache = dir.join(".playlist-cache");
    fs::create_dir(&cache)?;
    let api = cache.join("api-v3-42.json");
    fs::write(&api, b"independent API snapshot")?;
    assert!(check(dir, true, true).contains("Original"));
    let v2 = fs::read(cache.join("v2-42.json"))?;
    fs::write(dir.join("fail"), "")?;
    assert!(check(dir, false, true).contains("Original"));
    check(dir, true, false);
    assert_eq!(fs::read(cache.join("v2-42.json"))?, v2);
    assert_eq!(fs::read(&api)?, b"independent API snapshot");
    let file = dir.join("radio.json");
    let config = fs::read_to_string(&file)?;
    for field in [
        r#""provider":"youtube-data-api""#,
        r#""api":"http://127.0.0.1""#,
    ] {
        fs::write(
            &file,
            config.replace("\"youtube\":true", &format!("\"youtube\":true,{field}")),
        )?;
        check(dir, false, false);
    }
    Ok(())
}

#[test]
fn cli_page_boundaries_preserve_repeated_videos_across_restart() -> std::io::Result<()> {
    let tmp = fixture()?;
    let dir = tmp.path();
    for count in [0, 1, 50, 51, 1000] {
        fs::write(
            dir.join("music"),
            playlist(&vec![json!({"title":"Repeated","id":"abcdefghijk"}); count]),
        )?;
        let expected = format!("• {count} tracks • 1 commercials");
        assert!(check(dir, true, true).contains(&expected));
        assert!(check(dir, false, true).contains(&expected));
    }
    assert_eq!(fs::read_to_string(dir.join("calls"))?.lines().count(), 10);
    Ok(())
}
