"""Restore an archived executable, configuration and snapshot in a disposable station."""

import hashlib
import json
import os
import select
import shutil
import subprocess
import tempfile
from pathlib import Path

from monitor import PREFIX, release
from run import ROOT, STAGE4, tone

STAGE5 = "cc69c9420fd05b8322f8cbfa14c67cef7d5d8fb5"
STUB = """#!/bin/sh
set -eu
echo fetch >> calls
case "$*" in
  *PLcommercials*) echo '{"_type":"playlist","playlist_count":1,"entries":[{"title":"Prior spot","id":"01234567890"}]}'; test ! -e fail ;;
  *PLmusic12345*)
    if test -e fail; then
        echo '{"_type":"playlist","playlist_count":1,"entries":[{"title":"Replacement","id":"ABCDEFGHIJK"}]}'
    else
        echo '{"_type":"playlist","playlist_count":1,"entries":[{"title":"Prior song","id":"abcdefghijk"}]}'
    fi ;;
  *) exit 1 ;;
esac
"""


def archive_build(ref, directory):
    source = directory / ref
    source.mkdir()
    archive = subprocess.check_output(
        [
            "git",
            "archive",
            ref,
            "Cargo.toml",
            "Cargo.lock",
            "src",
            "assets/branding/record.png",
            "radio.example.json",
        ]
    )
    subprocess.run(["tar", "-x", "-C", source], input=archive, check=True)
    # Git archives carry historical mtimes. Cargo can reuse a newer binary
    # across different archives with the same package name and version.
    return build(source, ROOT / "target/stage6/rollback-build" / ref)


def build(source, target):
    subprocess.run(
        [
            "cargo",
            "build",
            "--release",
            "--locked",
            "--offline",
            "--target-dir",
            target,
        ],
        cwd=source,
        check=True,
    )
    return target / "release/bzradio"


def check(station, env, force=False, failure=None):
    cmd = ["./bzradio", "check"]
    if force:
        cmd.append("--force")
    result = subprocess.run(
        cmd,
        check=False,
        cwd=station,
        env=env,
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode == (1 if failure else 0), result.stderr
    if failure:
        assert failure in result.stderr, result.stderr
    return result.stdout


def disabled(station, cache, env):
    # A barrier event after process exit bounds the observation. Watch only
    # the synthetic snapshot directory, never the checkout.
    sentinel = cache / "barrier"
    sentinel.touch()
    with subprocess.Popen(
        ["inotifywait", "-m", "-e", "open", "--format", "%f", cache],
        env={"PATH": os.defpath, "LC_ALL": "C"},
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    ) as watch:
        try:
            assert "Setting up" in watch.stderr.readline()
            assert "Watches established" in watch.stderr.readline()
            check(station, env, failure="YouTube is disabled")
            sentinel.read_bytes()
            assert select.select([watch.stdout], [], [], 3)[0], "missing witness event"
            assert watch.stdout.readline().strip() == sentinel.name, (
                "disabled station opened cache"
            )
        finally:
            watch.terminate()


def install(source, destination):
    # Never truncate an executable in place. The kernel can still hold the
    # previous image open briefly after the disposable check exits.
    pending = destination.with_suffix(".new")
    shutil.copy(source, pending)
    pending.replace(destination)


def exercise(previous, candidate, test, station):
    tools = station / "tools"
    tools.mkdir()
    for name in ["ffmpeg", "ffprobe"]:
        os.symlink(shutil.which(name), tools / name)
    env = {"HOME": str(station), "TMPDIR": str(station), "PATH": str(tools)}
    exe = station / "bzradio"
    install(previous, exe)
    config = json.loads((ROOT / "radio.example.json").read_text())
    server = config["stations"][0]
    library = server["library"]
    library.update(
        playlist="PLmusic12345", commercials="PLcommercials", provider="yt-dlp"
    )
    settings = station / "radio.json"
    settings.write_text(json.dumps(config))
    cache = station / ".playlist-cache"
    v2 = cache / f"v2-{server['guild']}.json"
    v3 = cache / f"api-v3-{server['guild']}.json"
    stub = tools / "yt-dlp"
    stub.write_text(STUB)
    stub.chmod(0o700)
    assert "Prior song" in check(station, env, force=True)
    calls = station / "calls"
    assert calls.read_text().splitlines() == ["fetch"] * 2
    backup = station / "backup"
    backup.mkdir()
    for path in (exe, settings, v2):
        shutil.copy(path, backup / path.name)

    install(candidate, exe)
    # The injected v3 writer runs in its own temporary station. Import only
    # its known generated JSON into the disposable release directory.
    output = subprocess.check_output(
        [
            test,
            PREFIX + "playlist::rollback_snapshot_uses_the_real_api_writer_and_reader",
            "--exact",
            "--nocapture",
        ],
        cwd=station,
        env=env,
        text=True,
        timeout=10,
    )
    assert "1 passed" in output
    data = next(
        line[10:] for line in output.splitlines() if line.startswith("GENERATED ")
    )
    assert json.loads(data)["identity"]["guild"] == int(server["guild"])
    v3.write_text(data)
    original = v2.read_bytes()
    assert "Prior song" in check(station, env)
    assert calls.read_text().splitlines() == ["fetch"] * 2
    (station / "fail").touch()
    check(station, env, force=True, failure="yt-dlp could not load")
    assert calls.read_text().splitlines() == ["fetch"] * 4
    assert v2.read_bytes() == original and v3.read_text() == data

    library["youtube"] = False
    settings.write_text(json.dumps(config))
    disabled(station, cache, env)
    stub.unlink()
    library.update(playlist=None, commercials=None)
    settings.write_text(json.dumps(config))
    audio = station / "library"
    audio.mkdir()
    (audio / "local.wav").write_bytes(tone())
    assert "local" in check(station, env)
    local = subprocess.check_output(
        [test, "stream::tests::local_stream_is_decodable_and_finishes", "--exact"],
        cwd=station,
        env=env,
        text=True,
        timeout=10,
    )
    assert "1 passed" in local
    assert v2.read_bytes() == original and v3.read_text() == data
    (audio / "local.wav").unlink()

    # Displace the working v2 to require a genuine restore from backup.
    v2.rename(station / "displaced")
    for path in (exe, settings, v2):
        install(backup / path.name, path)
        assert path.read_bytes() == (backup / path.name).read_bytes()
    assert exe.read_bytes() == previous.read_bytes()
    restored = check(station, env)
    assert (
        "Loaded cached" in restored
        and "Prior song" in restored
        and "1 commercials" in restored
    )
    assert v2.read_bytes() == original and v3.read_text() == data
    assert calls.read_text().splitlines() == ["fetch"] * 4
    print(
        "restored prior release, config and v2:",
        len(original),
        "bytes, v3 unchanged:",
        len(data),
    )


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("enable Python assertions")
    test = release()
    candidate = build(ROOT, ROOT / "target")
    images = set()
    for ref in [STAGE4, STAGE5]:
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            previous = archive_build(ref, directory)
            digest = hashlib.sha256(previous.read_bytes()).hexdigest()
            assert digest not in images, "archive builds unexpectedly identical"
            images.add(digest)
            print("release SHA256", digest)
            station = directory / "station"
            station.mkdir()
            print("rehearsing", ref, flush=True)
            exercise(previous, candidate, test, station)
