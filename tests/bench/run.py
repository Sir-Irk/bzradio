"""Linux offline station benchmark. Run from the repository root."""

import argparse
import collections
import http.server
import io
import json
import math
import os
import resource
import shutil
import struct
import subprocess
import tempfile
import threading
import time
import wave
from pathlib import Path

ROOT = Path.cwd()
HERE = Path(__file__).resolve().parent
BASE = "3f29af3b114013a851928ca25d60f353ab00a575"
STAGE4 = "ad2a1ac4e8c497e198687988d90d1cec657c7297"
STAGE1 = "5256319f197b1e211ffe5f3215c97874161adc2c"


def replace(path, old, new):
    content = path.read_text()
    assert content.count(old) == 1, old
    path.write_text(content.replace(old, new))


def build(version, dest):
    # No checkout, config, launcher, production cache or bot binary involved.
    with tempfile.TemporaryDirectory() as tmp:
        src = Path(tmp)
        files = [
            "Cargo.lock",
            "Cargo.toml",
            "radio.example.json",
            "assets/branding/record.png",
        ]
        refs = {"before": BASE, "stage1": STAGE1, "stage4": STAGE4}
        if version in refs:
            ref = refs[version]
            archive = subprocess.check_output(["git", "archive", ref, "src", *files])
            subprocess.run(["tar", "-x", "-C", src], input=archive, check=True)
        else:
            shutil.copytree("src", src / "src")
            for name in files:
                (src / name).parent.mkdir(parents=True, exist_ok=True)
                shutil.copy(name, src / name)

        stream = src / "src/stream.rs"
        code = stream.read_text()
        # Compile the same playback loop against a fake voice handle. Keep real
        # pause, frame pacing, process teardown and trailing silence.
        if version in refs:
            silence = code[
                code.index("pub async fn silence") : code.index("pub async fn play(")
            ]
            play = code[code.index("async fn play_once(") :].split("#[cfg(test)]")[0]
            play = play.replace(
                "let mut speaking = false;",
                "voice.opened.set(Some(Instant::now())); let mut speaking = false;",
            )
            if version != "before":
                play = play.replace("    provider: Option<Provider>,\n", "").replace(
                    "Stream::open(track, provider)",
                    "Stream::open(track, Some(Provider::default()))",
                )
            sink = (HERE / "sink.rs").read_text() + (silence + play).replace(
                "VoiceRuntimeHandle", "Sink"
            )
        else:
            sink = (HERE / "sink.rs").read_text() + (HERE / "play.rs").read_text()
        if version == "paired":
            sink += (HERE / "identity.rs").read_text()
            http = src / "src/bot/worker/tests/http.rs"
            http.write_text(http.read_text() + "\nmod paired;\n")
            shutil.copy(HERE / "paired.rs", http.with_suffix("") / "paired.rs")
        stream.write_text(code + "\n#[cfg(test)] pub mod fixture {\n" + sink + "\n}\n")
        replace(
            stream,
            "let mut stereo = ",
            "#[cfg(test)] fixture::decoded(); let mut stereo = ",
        )
        if version == "paired":
            replace(
                stream,
                "fixture::decoded();",
                "fixture::decoded(); fixture::check(&bytes);",
            )
        replace(
            src / "src/commands.rs",
            "self.radio.looping = !self.radio.looping;",
            "self.radio.looping = !self.radio.looping; #[cfg(test)] crate::stream::fixture::CONTROL.set(Some(std::time::Instant::now()));",
        )
        worker = src / "src/bot/worker.rs"
        measure = (HERE / "measure.rs").read_text()
        if version != "before":
            measure = measure.replace(
                '"PLfixture123".into()', '"PLfixture123".to_owned().try_into()?'
            )
        if version not in refs:
            measure = measure.replace(
                "fixture::exercise_controls(&station.radio.songs[0]).await?;",
                "fixture::configure(10)?; fixture::exercise_controls(&station.radio.songs[0]).await?; fixture::configure(2)?;",
            )
        worker.write_text(worker.read_text().rstrip()[:-1] + measure + "}")
        out = subprocess.check_output(
            [
                "cargo",
                "test",
                "--release",
                "--locked",
                "--offline",
                "--bin",
                "bzradio",
                "--no-run",
                "--target-dir",
                ROOT / "target",
                "--message-format=json-render-diagnostics",
            ],
            cwd=src,
            text=True,
        )
        for line in out.splitlines():
            item = json.loads(line)
            if item.get("executable"):
                shutil.copy(item["executable"], dest)
                return
        raise RuntimeError("No release test binary")


def tone(frames=2):
    buf = io.BytesIO()
    with wave.open(buf, "wb") as f:
        f.setparams((2, 2, 48000, 0, "NONE", ""))
        for i in range(960 * frames):
            sample = round(8000 * math.sin(2 * math.pi * i / 100))
            f.writeframesraw(struct.pack("<hh", sample, sample))
    return buf.getvalue()


def video(key):
    return {"id": key, "title": "Generated tone", "duration": 0.04}


def serve(directory, calls, delay):
    audio = tone()
    longer = tone(10)
    (directory / "tone.wav").write_bytes(audio)
    entries = [video(f"{i:011}") for i in range(1000)]
    listing = json.dumps(
        {"_type": "playlist", "playlist_count": 1000, "entries": entries}
    ).encode()

    class Fixture(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            _, op, key = self.path.split("/")
            if op == "cancel" or (op == "audio" and (directory / "cancel").exists()):
                calls["setup", "cancel"] += 1
                (directory / "cancel-ready").touch()
                self.connection.settimeout(3)
                if self.connection.recv(1) == b"":
                    (directory / "cancelled").touch()
                return
            if op == "stall":
                (directory / "blocked").touch()
                deadline = time.monotonic() + 9
                while not (directory / "release").exists():
                    if time.monotonic() >= deadline:
                        return
                    time.sleep(0.001)
            if delay:
                time.sleep(delay / 1000)
            phase = (directory / "phase").read_text()
            body = {
                "audio": longer if phase == "setup" else audio,
                "playlist": listing,
                "stall": listing,
                "metadata": json.dumps(video(key)).encode(),
            }[op]
            calls[phase, op] += 1
            calls[phase, "bytes"] += len(body)
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            if op == "audio":
                self.send_header("X-Recording-ID", key)
            self.end_headers()
            self.wfile.write(body)

    server = http.server.HTTPServer(("127.0.0.1", 0), Fixture)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


STUB = """#!/bin/sh
set -eu
for target do :; done
key=${target##*=}
case "$*" in
  *--dump-single-json*) op=playlist; if [ "$key" = PLstalled123 ]; then op=stall; fi ;;
  *--dump-json*) op=metadata ;;
  *--no-playlist*) op=audio ;;
  *) exit 1 ;;
esac
if [ "$op" = audio ] && [ -e cancel ]; then op=cancel; fi
read -r phase < phase || :
echo "$phase $op" >> starts
if [ "$key" = real0000000 ]; then
    exec "$REAL" --ignore-config --no-plugin-dirs --no-cache-dir --proxy '' --no-js-runtimes --quiet --no-warnings --socket-timeout 10 --retries 2 --extractor-retries 1 --flat-playlist --skip-download --dump-json --load-info-json synthetic.json
fi
exec curl -q --noproxy '*' --fail --silent --max-time 10 "$BASE/$op/$key"
"""


def process_tree(pid, observe=None):
    # Sample resident pages and FDs of all descendants, including ffmpeg.
    rss = fds = 0
    path = Path("/proc") / str(pid)
    try:
        if observe:
            observe(path)
        rss += int((path / "statm").read_text().split()[1]) * os.sysconf("SC_PAGE_SIZE")
        fds += len(os.listdir(path / "fd"))
        for task in (path / "task").iterdir():
            for child in (task / "children").read_text().split():
                r, f = process_tree(child, observe)
                rss += r
                fds += f
    # A child can exit or exec between reading its PID and listing FDs.
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        pass
    return rss, fds


def cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def run(binary, n, delay, stats):
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        (directory / "phase").write_text("setup")
        calls = collections.Counter()
        server = serve(directory, calls, delay)
        base = f"http://127.0.0.1:{server.server_port}"
        record = dict(
            video("real0000000"),
            url=base + "/audio/real0000000",
            ext="wav",
            extractor="generic",
        )
        (directory / "synthetic.json").write_text(json.dumps(record))
        for name, script in [
            ("yt-dlp", STUB),
            (
                "ffmpeg",
                """#!/bin/sh
read -r phase < phase || :
echo "$phase decoder" >> starts
echo $$ > decoder-pid
exec "$FFMPEG" "$@"
""",
            ),
        ]:
            (directory / name).write_text(script)
            (directory / name).chmod(0o700)
        real = ROOT / ".yt-dlp/venv/bin/yt-dlp"
        env = {
            "PYTHONNOUSERSITE": "1",
            "XDG_CONFIG_HOME": tmp,
            "REAL": str(real if real.exists() else shutil.which("yt-dlp")),
            "FFMPEG": shutil.which("ffmpeg"),
            "BASE": base,
            "PORT": str(server.server_port),
            "AUDIO": binary.name,
            "SAMPLES": str(n),
            "BENCH_PHASES": " ".join(args.phases),
            "HOME": tmp,
            "XDG_CACHE_HOME": tmp,
            "PYTHONDONTWRITEBYTECODE": "1",
            "PATH": tmp + os.pathsep + os.environ["PATH"],
        }
        start = cpu()
        with (directory / "results").open("w") as out:
            proc = subprocess.Popen(
                [binary, "station_benchmark", "--ignored", "--nocapture"],
                stdout=out,
                stderr=out,
                cwd=tmp,
                env=env,
            )
            try:
                while proc.poll() is None:
                    rss, fds = process_tree(proc.pid)
                    stats["rss"] = max(stats["rss"], rss)
                    stats["fds"] = max(stats["fds"], fds)
                    time.sleep(0.005)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
        stats["cpu"] += cpu() - start
        server.shutdown()
        server.server_close()
        log = (directory / "results").read_text()
        if proc.returncode or "1 passed" not in log:
            raise RuntimeError(log[-1000:])
        stats["http"].update(calls)
        stats["starts"].update((directory / "starts").read_text().splitlines())
        for line in log.splitlines():
            if line.startswith("SAMPLE "):
                _, phase, metric, ns = line.split()
                stats["samples"][phase, metric].append(int(ns) / 1e6)
            elif line.startswith("FAILED "):
                stats["errors"][line[7:]] += 1


def report(version, stats, n):
    print(
        version,
        "child CPU s",
        round(stats["cpu"], 3),
        "peak MiB",
        round(stats["rss"] / 2**20, 2),
        "peak FDs",
        stats["fds"],
        "errors",
        dict(stats["errors"]),
    )
    print("starts", dict(stats["starts"]), "\nHTTP", dict(stats["http"]))
    for (phase, name), values in sorted(stats["samples"].items()):
        values.sort()
        print(
            phase,
            name,
            len(values),
            *(f"{values[math.ceil(q * len(values)) - 1]:.6f}" for q in [0.5, 0.95]),
        )
    assert not stats["errors"]
    assert all(len(values) == n for values in stats["samples"].values())
    for phase in args.phases:
        if phase == "cli":
            continue
        expected = (
            n if phase == "cold" or (phase == "warm" and version == "before") else 0
        )
        assert (
            stats["starts"][phase + " metadata"]
            == stats["http"][phase, "metadata"]
            == expected
        )
        audio = n + args.blocks if phase == "rotation" else n
        assert stats["starts"][phase + " decoder"] == audio
        calls = 0 if phase == "local" else audio
        assert stats["http"][phase, "audio"] == calls
        assert stats["starts"][phase + " audio"] == (0 if version == "rust" else calls)
        if calls:
            assert stats["http"][phase, "bytes"] >= calls * len(tone())
    assert stats["starts"]["cli metadata"] == (n if "cli" in args.phases else 0)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "versions",
        choices=["before", "after", "both", "stage1-vs-after", "stage4-vs-rust"],
    )
    parser.add_argument("--samples", type=int, default=100, help="samples per block")
    parser.add_argument("--blocks", type=int, default=1)
    parser.add_argument("--json", type=Path, help="save timings in ms and counters")
    parser.add_argument("--delay-ms", type=float, default=0)
    fixtures = parser.add_mutually_exclusive_group()
    fixtures.add_argument(
        "--rotation-only",
        dest="phases",
        action="store_const",
        const=["rotation"],
        help="repeat the gap check without URL, CLI or local timings",
    )
    fixtures.add_argument(
        "--playback-only",
        dest="phases",
        action="store_const",
        const=["rotation", "local"],
        help="compare rotation and local playback without URL or CLI timings",
    )
    parser.set_defaults(phases=["cold", "warm", "rotation", "local", "cli"])
    args = parser.parse_args()
    if args.versions == "stage4-vs-rust" and "cli" in args.phases:
        args.phases = ["cold", "warm", "rotation"]
    versions = {
        "both": ["before", "after"],
        "stage4-vs-rust": ["stage4", "rust"],
        "stage1-vs-after": ["stage1", "after"],
    }.get(args.versions, [args.versions])
    with tempfile.TemporaryDirectory() as tmp:
        stats = {}
        for v in versions:
            stats[v] = {
                "load1": [],
                "rss": 0,
                "fds": 0,
                "cpu": 0,
                "starts": collections.Counter(),
                "http": collections.Counter(),
                "errors": collections.Counter(),
                "samples": collections.defaultdict(list),
            }
            build(v, Path(tmp) / v)
        for block in range(args.blocks):
            for v in versions:
                print(v, "block", block + 1, flush=True)
                stats[v]["load1"].append(os.getloadavg()[0])
                run(Path(tmp) / v, args.samples, args.delay_ms, stats[v])
                stats[v]["load1"].append(os.getloadavg()[0])
                print(
                    "completed",
                    v,
                    block + 1,
                    "errors",
                    dict(stats[v]["errors"]),
                    flush=True,
                )
        if args.json:
            data = {}
            for v, row in stats.items():
                data[v] = dict(row)
                for field in ("http", "samples"):
                    data[v][field] = {" ".join(k): val for k, val in row[field].items()}
            args.json.write_text(json.dumps(data) + "\n")
        for v in versions:
            report(v, stats[v], args.samples * args.blocks)
