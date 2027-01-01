# Stage 5 · Generated audio on loopback

Local `work/youtube-stage-5` implementation `63e1f81`, based on Stage 4 `ad2a1ac`.
**Live qualification is open.** Only yt-dlp is selectable. The generated feed and
fake sink require test injection. No listener input or configuration can enable
them. CLI v2 rollback, API v3 isolation and the disabled-before-cache check remain
in place. No live media, credentials, station state or Discord login were used.

## Source decision

The [video resource](https://developers.google.com/youtube/data/reference/rest/v3/videos)
documents metadata and an embedded player. I found no supported audio pipe for
FFmpeg. [Developer policies III.I](https://developers.google.com/youtube/terms/developer-policies)
restrict audio separation, background playback and undocumented access.
[Service terms](https://www.youtube.com/static?template=terms) restrict automated
access and retransmission. These documents do not establish permission to relay
recordings to Discord. No independent feed or rights inventory was supplied.

Only generated audio was authorized for offline tests. The [station test](src/bot/worker/tests/http/audio.rs)
checks the ID on the wire, Opus frame counts and decoded tone frequency.

| Selection | Synthetic ID | Hz / frames | Missing for live use |
| --- | --- | ---: | --- |
| Pasted link | `Abcdefghijk` | 500 / 2 | Authorized audio for arbitrary links |
| Stored suggestion | `abcdefghijk` | 1,000 / 3 | Exact picker ID coverage |
| Playlist rotation | `00000000000` | 1,500 / 4 | Mapping for every selected entry |
| Commercial | `00000000001` | 2,000 / 5 | Spot rights and matching recordings |

The [feed](src/stream/feed.rs) accepts only mapped IDs on 127.0.0.1 with
HTTP 200, one matching ID header and the expected byte length. This relies
on a trusted fixture server. No redirects, proxies, title substitutions,
CLI fallback, saved audio URLs, catalog permits or shared cooldowns.

[Playback](src/stream.rs) opens after station delay (5 s HTTP limit). The
producer runs inline with PCM reads. One HTTP chunk (512 KiB limit) feeds
FFmpeg in ≤8 KiB writes. Pause suspends the pending read and its 35 s
deadline. Each stderr tail holds 8 KiB. File and pipe protocol lists stay
separate. Stereo 48 kHz, 960 samples/channel, 96 kb/s Opus, 20 ms pacing,
DAVE checks and five trailing silence packets remain.

[Cancellation](src/bot.rs) interrupts open, streaming, voice waits, retry and
backoff. Playback drops the body and stdin, reaps children and joins drains.
One transient retry waits two seconds and requires zero successful sends.
[Tests](src/stream/loopback.rs) cover early decoder exit, blocked stdin,
stalled reads across pause and truncation after successful sends. The worker
retains rate limiting, backoff and the internal-error stop. Only rotation
tracks with successful audio sends earn commercial credit.

## Paired audio results

System Rust 1.100.1 release, Ryzen 5 5600X, Fedora 44, FFmpeg 8.1.4.
Four alternating Stage 4 CLI → Rust blocks, 84 samples per phase per block.
**1,008 / 1,008 timed starts on each path**, zero failures and timeouts.
The [driver](tests/bench/run.py) used the same host limits, loopback server,
two-frame 480 Hz WAV, Opus sink and zero added delay. No builds from this
task overlapped samples. Host load varied sharply, exceeding 27 on 12
logical CPUs. Nearest-rank p50 / p95 in ms, 336 samples per cell.
The paired run preceded the final worker and fault test additions. Its
timed stream and sink logic are unchanged.

| Phase | Stage 4 CLI | Rust audio |
| --- | ---: | ---: |
| Cold metadata | 15.69 / 31.44 | 18.77 / 32.30 |
| Cold open | 19.09 / 34.76 | 20.59 / 35.23 |
| Cold PCM | 204.30 / 377.46 | 202.13 / 362.02 |
| Cold send | 205.68 / 378.82 | 203.50 / 364.04 |
| Warm metadata | 0.048 / 0.063 | 0.051 / 0.063 |
| Warm open | 1.64 / 5.83 | 1.69 / 5.33 |
| Warm PCM | 228.59 / 420.41 | 189.83 / 354.28 |
| Warm send | 229.94 / 421.81 | 191.22 / 355.79 |
| Rotation open | 1.59 / 5.00 | 1.43 / 5.96 |
| Rotation PCM | 217.25 / 465.12 | 193.12 / 423.58 |
| Rotation send | 218.66 / 466.49 | 194.50 / 424.95 |
| Rotation gap | 324.26 / 572.37 | 300.16 / 530.98 |

Cold misses and warm hits in 1,000 IDs share the CLI catalog stub. Open,
PCM and send start at command preparation or selection. Open marks pipes
ready. Only Rust has already validated HTTP headers. From metadata-ready
to send, cold was 185.32 / 352.84 vs 182.96 / 334.71 ms and warm was
229.89 / 421.75 vs 191.16 / 355.73. Gap includes EOF and trailing silence.

Both paths made 336 cold and zero warm metadata calls, plus 336 cold, 336
warm and 340 rotation audio calls including four primers. Totals include
setup. CLI audio stubs run curl. Four cancelled Rust opens avoided FFmpeg.

| Including setup | Stage 4 CLI | Rust audio |
| --- | ---: | ---: |
| HTTP calls / body bytes | 1,368 / 8,690,880 | 1,368 / 8,690,880 |
| Catalog stubs / audio stubs / decoders | 344 / 1,024 / 1,024 | 344 / 0 / 1,020 |
| CPU s / peak MiB RSS / peak FDs | 146.170 / 78.46 / 38 | 138.546 / 79.21 / 32 |

CPU includes waited children. Process-tree sampling at ~5 ms can miss peaks
and double-count shared pages. Python server and monitor excluded.

Rotation gap p95 fell 41.39 ms. Cold, warm and rotation send p95 fell 3.9%,
15.7% and 8.9%, short of 20%. **Skip next-source preparation.** Rust open
p95 was 5.96 ms against a 531 ms rotation gap. No live permission exists
for speculative work. No audio prefetch.

## Controls and catalog regressions

Each release fixture below ran 100 times with zero failures or timeouts.
The [control benchmark](src/bot/worker/tests/http/audio.rs) measures local
command admission to pause dispatch during two blocked playlist reads and
a stalled audio body. Shutdown includes three closed sockets, permits
returned, task joined and FFmpeg PID gone. Times are ms.

| Control | p50 | p95 | Max |
| --- | ---: | ---: | ---: |
| Pause | 0.0242 | 0.0340 | 0.0490 |
| Resume | 0.0061 | 0.0170 | 0.0248 |
| Shutdown | 0.1249 | 0.1711 | 0.1840 |
| Leave after resuming a full pipe | 4.139 | 4.593 | 5.692 |

With 38,400,044 bytes offered, pause stabilized cumulative body reads at
1,003,458 / 1,012,162 bytes (max 1,125,932), stdin writes at 913,452 /
946,220 and server writes at 3,728,684 / 3,859,244. All three byte
positions stayed fixed for another 100 ms
before resume. Together the two runs used 400 requests, 200 decoders,
11.02 CPU seconds and GNU time maximum RSS 61,516 KiB.

| Catalog check | p50 / p95 ms | HTTP total | CPU s / max KiB |
| --- | --- | ---: | ---: |
| 1,000 songs + 50 spots, saved pair, warm ID | 13.851 / 16.307, 0.651 / 0.927, 0.030 / 0.038 | 4,400 | 1.42 / 14,292 |
| Direct, warm ID, query miss, hit | 0.074 / 0.082, 0.030 / 0.031, 0.150 / 0.209, 0.003 / 0.004 | 1,400 | 0.08 / 12,388 |
| Fresh TCP, pooled | 0.144 / 0.227, 0.029 / 0.051 | 401 | 0.03 / 10,764 |

Totals include primers and stalls. Each cold refresh used 21 item pages,
21 detail batches and zero searches. The 300-command replay still sent
exactly 20 searches. Quota, picker, expiry and snapshot tests passed.

## CLI regression checks

100 samples each, p50 / p95 ms. Zero failures or timeouts. The single run
used 406 HTTP calls, 2,544,528 body bytes, 79.924 CPU s, 124.63 MiB peak
RSS and 28 peak FDs. It launched 102 catalog stubs, 304 audio stubs, 404
decoders, 100 real yt-dlp processes on synthetic JSON and 100 FFmpeg probes.
Cold / warm metadata was 8.567 / 9.467 and 0.042 / 0.057 (zero warm calls
or launches). Real CLI metadata took 415.17 / 494.11. Cold / warm first
send was 95.25 / 101.88 and 90.88 / 104.82.

| Four alternating CLI blocks | Stage 1 | Stage 5 |
| --- | ---: | ---: |
| Local PCM | 99.43 / 139.56 | 104.10 / 141.62 |
| Local send | 100.74 / 140.94 | 105.49 / 143.00 |
| Rotation PCM | 103.53 / 139.01 | 103.57 / 144.00 |
| Rotation send | 104.92 / 140.38 | 104.97 / 145.37 |
| Gap | 210.09 / 246.01 | 210.94 / 250.99 |
| CPU s / peak MiB / peak FDs | 24.557 / 76.38 / 28 | 24.750 / 78.02 / 24 |

Each used 124 HTTP calls, 1,655,312 bytes, 116 producers and 216 decoders
including setup. Local send p95 rose 2.06 ms and gap p95 rose 4.98 ms.
The no-regression gate stays open. Host load differed across experiments.

## Reproduction

Use the [Linux prerequisites](YOUTUBE_RESULTS.md#reproduction), cached
dependencies, tzdata, GNU time and permission to bind 127.0.0.1. Run at the
repository root with no concurrent builds. In a separate shell for Rust 1.88
use the matching tools and a separate target directory.

```sh
export CARGO_NET_OFFLINE=true
export RUSTUP_HOME=/tmp/bz-tz.gbJMGUYF/rustup RUSTUP_TOOLCHAIN=1.88.0
export PATH="$HOME/.cargo/bin:$PATH" CARGO_TARGET_DIR="$PWD/target/rust-1.88"
rustc -V && cargo -V && cargo fmt --version && cargo clippy --version
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
```

In a fresh system shell with the default target run the following commands.

```sh
export CARGO_NET_OFFLINE=true
rustc -V && cargo -V
cargo test --locked
cargo build --release --locked
cargo test --release --locked --bin bzradio --no-run --message-format=json > target/stage5-bench.json
bin=$(python3 -c 'import json; print(next(x["executable"] for x in map(json.loads,open("target/stage5-bench.json")) if x.get("executable")))')
for name in playlist_refresh_benchmark catalog_adapter_benchmark catalog_http_benchmark audio_controls_benchmark; do
    /usr/bin/time -v "$bin" "$name" --ignored --nocapture
done
python3 tests/bench/run.py after --samples 100
python3 tests/bench/run.py stage1-vs-after --playback-only --samples 25 --blocks 4
python3 tests/bench/run.py stage4-vs-rust --samples 84 --blocks 4
```

Both compilers passed 136 unit and 7 integration tests and locked release
builds. Matching 1.88 formatting and strict Clippy passed. The local decoder
also passed with only FFmpeg and ffprobe on PATH. Live speech stayed ignored.

## Remaining decisions

Obtain a documented feed, exact-ID inventory and permission to relay each
recording to Discord. Decide acceptable coverage if some IDs are missing.
Live feed access, Discord login and a listener in an authorized test channel
each need explicit authorization. Verify actual recording identity, DAVE,
audibility, join and acknowledgement times there. Discord message retention,
downtime deletion, a representative Pacific demand week, target hardware
and a 24-hour soak remain open. No rollout or Stage 6 work.
