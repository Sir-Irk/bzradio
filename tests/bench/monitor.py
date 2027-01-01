"""Run one named, offline release test and sample its process tree on Linux."""

import argparse
import json
import math
import os
import shutil
import signal
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

from run import cpu, process_tree

PREFIX = "bot::worker::tests::http::"
TESTS = {
    "catalog_adapter_benchmark": "",
    "catalog_http_benchmark": "",
    "playlist_refresh_benchmark": "playlist::",
    "audio_controls_benchmark": "audio::",
    "station_soak": "audio::soak::",
}


def release():
    output = subprocess.check_output(
        [
            "cargo",
            "test",
            "--bin",
            "bzradio",
            "--release",
            "--locked",
            "--offline",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ],
        text=True,
    )
    return next(
        item["executable"]
        for item in map(json.loads, output.splitlines())
        if item.get("executable")
    )


def tree_cpu(pid):
    # Include reaped child time at the root. A short-lived decoder may be
    # charged entirely to the window in which wait() returned.
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return sum(map(int, fields[11:15])) / os.sysconf("SC_CLK_TCK")


def publish(directory, data):
    tmp = directory / "pending"
    tmp.write_text(json.dumps(data) + "\n")
    tmp.replace(directory / "status.json")


def measure(args):
    soak = args.name == "station_soak"
    if soak and not (0 <= args.warmup < args.seconds <= 86400):
        raise ValueError("specify --seconds (1..86400) and a shorter warmup")
    directory = args.directory.absolute()
    binary = release()
    directory.mkdir(parents=True)
    name = PREFIX + TESTS[args.name] + args.name
    status = {
        "name": args.name,
        "state": "running",
        "seconds": args.seconds,
        "warmup": args.warmup,
        "load1": os.getloadavg()[0],
        "peak_fds": 0,
        "peak_rss": 0,
        "peak_children": 0,
        "peak_threads": 0,
        "peak_cpu_pct": 0,
    }
    publish(directory, status)
    with (
        tempfile.TemporaryDirectory() as tmp,
        (directory / "test.log").open("w") as log,
        (directory / "tree.jsonl").open("w", buffering=1) as windows,
    ):
        # Supply only the two media programs. Even an unexpected CLI fallback
        # cannot start an extractor.
        for program in ("ffmpeg", "ffprobe"):
            os.symlink(shutil.which(program), Path(tmp) / program)
        start = previous = time.monotonic()
        before = cpu()
        prev_cpu = 0
        env = {
            "HOME": tmp,
            "TMPDIR": tmp,
            "PATH": tmp,
            "SOAK_SECONDS": str(args.seconds),
            "SOAK_STOP": str(directory / "STOP"),
        }
        proc = subprocess.Popen(
            [binary, name, "--exact", "--ignored", "--nocapture"],
            cwd=tmp,
            env=env,
            stdout=log,
            stderr=log,
            start_new_session=True,
        )
        try:
            while proc.poll() is None:
                processes = threads = 0

                def count(path):
                    nonlocal processes, threads
                    processes += 1
                    threads += len(os.listdir(path / "task"))

                rss, fds = process_tree(proc.pid, count)
                status["peak_rss"] = max(status["peak_rss"], rss)
                status["peak_fds"] = max(status["peak_fds"], fds)
                status["peak_children"] = max(status["peak_children"], processes - 1)
                status["peak_threads"] = max(status["peak_threads"], threads)
                now = time.monotonic()
                if now - previous >= 1:
                    try:
                        total = tree_cpu(proc.pid)
                    except FileNotFoundError:
                        continue
                    pct = 100 * (total - prev_cpu) / (now - previous)
                    status.update(
                        elapsed=now - start,
                        cpu=total,
                        peak_cpu_pct=max(status["peak_cpu_pct"], pct),
                    )
                    print(
                        json.dumps(
                            {
                                "elapsed": now - start,
                                "cpu_pct": pct,
                                "rss": rss,
                                "fds": fds,
                                "children": processes - 1,
                                "threads": threads,
                            }
                        ),
                        file=windows,
                    )
                    previous, prev_cpu = now, total
                    publish(directory, status)
                time.sleep(0.01 if soak else 0.005)
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
        status.update(
            elapsed=time.monotonic() - start,
            cpu=cpu() - before,
            final_load1=os.getloadavg()[0],
        )
    output = (directory / "test.log").read_text()
    checkpoints = points(output)
    if proc.returncode or "1 passed" not in output or (soak and not checkpoints):
        status["state"] = "failed"
        publish(directory, status)
        raise RuntimeError(output[-1800:])
    if previous == start:
        status["peak_cpu_pct"] = None  # No complete one-second window.
    if soak:
        waits = sorted(
            int(line[8:]) for line in output.splitlines() if line.startswith("WAIT_MS ")
        )
        last = checkpoints[-1]
        if len(waits) != last["requests"] or sum(waits) != last["queue_ms"]:
            status["state"] = "failed"
            publish(directory, status)
            raise RuntimeError("incomplete request wait samples")
        if waits:
            status["queue_p50_p95_ms"] = [
                waits[math.ceil(q * len(waits)) - 1] for q in (0.5, 0.95)
            ]
    status["state"] = checkpoints[-1]["state"] if soak else "complete"
    publish(directory, status)
    if not soak:
        print(output)
    report(directory)


def points(output):
    return [
        json.loads(line[5:])
        for line in output.splitlines()
        if line.startswith("SOAK ") and line.endswith("}")
    ]


def report(directory, progress=False):
    status = json.loads((directory / "status.json").read_text())
    print(json.dumps(status, sort_keys=True))
    if status["name"] != "station_soak":
        return
    rows = points((directory / "test.log").read_text())
    if not rows:
        return
    last = rows[-1]
    print(json.dumps(last, sort_keys=True))
    if progress:
        return
    print(
        "completed 24h workload:",
        status["state"] == "complete"
        and status["seconds"] == 86400
        and last["elapsed"] >= 86400,
    )
    # Aggregate both busy and quiescent samples. Keep original windows for
    # review. A duration flag alone cannot decide whether growth is sustained.
    warm = status["warmup"]
    tree = [
        json.loads(line)
        for line in (directory / "tree.jsonl").read_text().splitlines()
        if line.endswith("}")
    ]
    for i in range(4):
        span = (last["elapsed"] - warm) / 4

        def select(data, i=i, span=span):
            return [
                r
                for r in data
                if warm + i * span <= r["elapsed"] < warm + (i + 1) * span
            ]

        joined, busy = select(rows), select(tree)
        if joined and busy:
            print(
                "quarter",
                i + 1,
                "idle median KiB",
                statistics.median(r["rss_kib"] for r in joined),
                "max idle [fds,sockets,children,tasks]",
                list(map(max, zip(*(r["idle"] for r in joined)))),
                "median CPU %",
                round(statistics.median(r["cpu_pct"] for r in busy), 2),
                "tree median KiB",
                statistics.median(r["rss"] for r in busy) / 1024,
                "max sampled FDs/children/threads",
                *(max(r[k] for r in busy) for k in ["fds", "children", "threads"]),
            )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    for action in ["run", "progress", "stop", "report"]:
        command = sub.add_parser(action)
        if action == "run":
            command.add_argument("name", choices=TESTS)
            command.add_argument("--seconds", type=int, default=0)
            command.add_argument("--warmup", type=int, default=0)
        command.add_argument("directory", type=Path)
    args = parser.parse_args()
    if args.action == "run":
        measure(args)
    elif args.action == "stop":
        (args.directory / "STOP").touch()
    else:
        report(args.directory, args.action == "progress")
