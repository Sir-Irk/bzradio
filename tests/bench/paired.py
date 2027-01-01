"""Compare the default CLI with the injected catalog and feed in one release binary."""

import argparse
import collections
import json
import math
import os
import shutil
import signal
import subprocess
import tempfile
import time
from pathlib import Path

import run

# The adapter discards the original argv. No URL or search string from the
# station is ever passed to the executable. Only prewritten records can open.
ADAPTER = """#!/bin/sh
set -eu
test "$AUDIO" = cli
for target do :; done
key=${target##*=}
case "$*" in
  *--dump-single-json*) op=playlist; set -- --no-clean-info-json --flat-playlist --skip-download --dump-single-json ;;
  *ytsearch10:*) key=abcdefghijk; op=search; set -- --flat-playlist --skip-download --dump-json ;;
  *--dump-json*) op=metadata; set -- --flat-playlist --skip-download --dump-json ;;
  *--no-playlist*) op=audio; set -- --no-playlist -f bestaudio/best -o - ;;
  *) exit 1 ;;
esac
case "$key" in ''|*[!a-zA-Z0-9]*) exit 1 ;; esac
test -f "$key.json"
read -r phase < phase || :
echo "$phase $op $$" >> starts
exec "$REAL" --ignore-config --no-plugin-dirs --no-cache-dir --no-js-runtimes --proxy '' \
    --quiet --no-warnings --socket-timeout 5 --retries 0 --extractor-retries 0 \
    "$@" --load-info-json "$key.json"
"""

FFMPEG = """#!/bin/sh
set -eu
read -r phase < phase || :
case "$*" in
  *-protocol_whitelist*) op=decoder ;;
  *) op=probe ;;
esac
echo "$phase $op $$" >> starts
exec "$FFMPEG" "$@"
"""


def block(binary, version, n, real):
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        for name, script in [
            ("yt-dlp", ADAPTER),
            ("ffmpeg", FFMPEG),
            (
                "ffprobe",
                FFMPEG.replace("FFMPEG", "FFPROBE").replace("op=probe", "op=ffprobe"),
            ),
        ]:
            path = directory / name
            path.write_text(script)
            path.chmod(0o700)
        env = {
            "AUDIO": version,
            "SAMPLES": str(n),
            "HOME": tmp,
            "TMPDIR": tmp,
            "XDG_CONFIG_HOME": tmp,
            "XDG_CACHE_HOME": tmp,
            "PYTHONNOUSERSITE": "1",
            "PYTHONDONTWRITEBYTECODE": "1",
            "PATH": tmp + os.pathsep + os.defpath,
            "REAL": str(real),
            "FFMPEG": shutil.which("ffmpeg"),
            "FFPROBE": shutil.which("ffprobe"),
        }
        # The wrapper execs in place. Require the same PID running the chosen
        # executable with an info record, independent of the wrapper log.
        seen = set()

        def observe(path):
            if path.name not in seen:
                argv = (path / "cmdline").read_bytes().split(b"\0")
                if os.fsencode(real) in argv and b"--load-info-json" in argv:
                    seen.add(path.name)

        peak_rss = peak_fds = 0
        start = run.cpu()
        load = [os.getloadavg()[0]]
        with (directory / "results").open("w") as out:
            proc = subprocess.Popen(
                [
                    binary,
                    "bot::worker::tests::http::paired::paired_station",
                    "--exact",
                    "--ignored",
                    "--nocapture",
                ],
                cwd=tmp,
                env=env,
                stdout=out,
                stderr=out,
                start_new_session=True,
            )
            try:
                while proc.poll() is None:
                    rss, fds = run.process_tree(proc.pid, observe)
                    peak_rss = max(peak_rss, rss)
                    peak_fds = max(peak_fds, fds)
                    time.sleep(0.005)
            finally:
                if proc.poll() is None:
                    os.killpg(proc.pid, signal.SIGKILL)
                    proc.wait()
        cpu = run.cpu() - start
        load.append(os.getloadavg()[0])
        log = (directory / "results").read_text()
        if proc.returncode or "1 passed" not in log:
            raise RuntimeError(log[-1200:])
        # A forked grandchild may still expose its parent's argv until exec.
        # Count only observed PIDs that the adapter recorded before exec.
        verified = set()
        starts = collections.Counter()
        for line in (directory / "starts").read_text().splitlines():
            phase, op, pid = line.split()
            starts[f"{phase} {op}"] += 1
            if op not in ("decoder", "probe", "ffprobe"):
                assert pid in seen, "missing real yt-dlp process"
                verified.add(pid)
        real_n = n if version == "cli" else 0
        assert len(verified) == (8 * n + 1 if real_n else 0), (
            len(verified),
            len(seen),
            starts,
        )
        assert starts["refresh playlist"] == 2 * real_n
        assert starts["search search"] == starts["repeat search"] == real_n
        assert starts["cold metadata"] == real_n
        samples = collections.defaultdict(list)
        calls, sizes = {}, {}
        for line in log.splitlines():
            if line.startswith("SAMPLE "):
                _, phase, metric, ns = line.split()
                samples[f"{phase} {metric}"].append(int(ns) / 1e6)
            elif line.startswith("COUNT "):
                _, phase, requests, size = line.split()
                calls[phase], sizes[phase] = int(requests), int(size)
        for phase in ["cold", "warm", "rotation", "local"]:
            count = n + int(phase == "rotation")
            audio = 0 if phase == "local" else count
            assert starts[phase + " decoder"] == count
            assert starts[phase + " audio"] == (audio if real_n else 0)
            assert calls[phase + "_audio"] == audio
            assert sizes[phase + "_audio"] == audio * 7724
            for key in ["open", "pcm", "sent", "audio"]:
                assert len(samples[f"{phase} {key}"]) == n
        assert calls["refresh"] == (n - real_n) * 42
        assert calls["search"] == (n - real_n) * 2
        assert calls["cold"] == n - real_n
        assert calls["warm"] == starts["warm metadata"] == 0
        assert len(samples) == 29 and all(len(s) == n for s in samples.values()), {
            k: len(v) for k, v in samples.items()
        }
        return {
            "version": version,
            "load1": load,
            "cpu": cpu,
            "rss": peak_rss,
            "fds": peak_fds,
            "starts": starts,
            "verified": len(verified),
            "http": calls,
            "bytes": sizes,
            "samples": samples,
            "failures": 0,
            "timeouts": 0,
        }


def report(rows):
    for version in ["cli", "rust"]:
        group = [row for row in rows if row["version"] == version]
        print(
            version,
            "CPU s",
            round(sum(r["cpu"] for r in group), 3),
            "peak MiB",
            round(max(r["rss"] for r in group) / 2**20, 2),
            "peak FDs",
            max(r["fds"] for r in group),
            "verified CLI",
            sum(r["verified"] for r in group),
        )
        for key in ["starts", "http", "bytes"]:
            total = collections.Counter()
            for row in group:
                total.update(row[key])
            print(key, dict(total))
        for key in sorted(group[0]["samples"]):
            values = sorted(t for r in group for t in r["samples"][key])
            print(
                key,
                len(values),
                *(f"{values[math.ceil(q * len(values)) - 1]:.6f}" for q in (0.5, 0.95)),
            )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--samples", type=int, choices=range(1, 101), metavar="1..100", default=25
    )
    parser.add_argument("--blocks", type=int, default=4)
    parser.add_argument("--json", type=Path, required=True)
    args = parser.parse_args()
    if args.blocks < 1 or not __debug__:
        parser.error("use at least one block with Python assertions enabled")
    real = run.ROOT / ".yt-dlp/venv/bin/yt-dlp"
    if not real.is_file():
        real = Path(shutil.which("yt-dlp") or "missing").absolute()
    with tempfile.TemporaryDirectory() as tmp:
        version = subprocess.check_output(
            [
                real,
                "--ignore-config",
                "--no-plugin-dirs",
                "--no-cache-dir",
                "--proxy",
                "",
                "--no-js-runtimes",
                "--version",
            ],
            cwd=tmp,
            env={
                "HOME": tmp,
                "PATH": os.defpath,
                "PYTHONDONTWRITEBYTECODE": "1",
                "PYTHONNOUSERSITE": "1",
            },
            text=True,
        ).strip()
        print("yt-dlp", version, flush=True)
        binary = Path(tmp) / "paired"
        run.build("paired", binary)
        # Check both transports before committing to long alternating blocks.
        for side in ["rust", "cli"]:
            print(side, "untimed preflight", flush=True)
            block(binary, side, 2, real)
        rows = []
        for i in range(args.blocks):
            for side in ["cli", "rust"]:
                print(side, "block", i + 1, flush=True)
                rows.append(block(binary, side, args.samples, real))
                args.json.write_text(
                    json.dumps({"yt_dlp": version, "blocks": rows}) + "\n"
                )
        report(rows)
