# Stage 2 · Offline catalog client

Local work on `5256319`. Only yt-dlp is selectable. The station never
constructs the [client](src/youtube/mod.rs). The CLI, audio startup retry,
v2 snapshot, recent metadata and Pacific-day observations are unchanged.

## Limits

- One reqwest pool. Two active catalog reads and eight outstanding pages
  total, including admission waits and backoff. Excess work returns busy.
  Audio uses neither semaphore. The client accepts HTTPS in production
  builds. Tests restrict real HTTP to 127.0.0.1.
- 512 KiB per response, checked before appending each chunk. Two pages
  per interactive operation and 64 per refresh across both lists. This
  leaves room for the proposed 42 reads and validation in the scorecard.
- One 5 s interactive or 90 s refresh deadline covers admission, every
  page, reads, waits and retry. The read timeout is 2 s. A read timeout or
  HTTP 500, 502, 503 or 504 can spend one shared retry after 100–250 ms
  of jitter. Search gets none. Redirects and reqwest retries are disabled.
- Throttling, exhausted quota and permission failures return distinct
  errors without retry. Retry-After seconds or HTTP dates delay later
  requests on the same client. A missing throttle delay or invalid header
  defaults to 1 s. A wait beyond the remaining budget returns throttled.

## Release fixtures

Fedora 44, Ryzen 5 5600X, Rust 1.100.1. Nearest-rank p50 / p95 in ms,
100 samples per row. Every fixture completed with zero failures and
zero timeouts. Injected faults are separate tests.

| New client on loopback | p50 | p95 | HTTP requests |
| --- | ---: | ---: | ---: |
| Synthetic page, fresh TCP | 0.14410 | 0.21524 | 100 |
| Same page, one pooled socket | 0.02779 | 0.04086 | 100 + 1 primer |
| Pause during a stalled pair | 0.01788 | 0.02607 | 0 additional |
| Resume during the same stall | 0.00373 | 0.00619 | 0 additional |
| Shutdown to both sockets closed and permits free | 0.05561 | 0.06389 | 200 stalled |

The [worker fixture](src/bot/worker/tests/http.rs) times command admission
through the fake player's pause signal. The slowest resource release took
0.08674 ms. The test binary including the server used 0.03 CPU seconds
and peaked at 9,784 KiB RSS under GNU time. These measurements exclude
TLS, live endpoints, Discord authorization, replies and delivery.

### Station regression check

The existing harness timed the CLI station separately. The second
100-sample run had no concurrent builds from this task. Counts exclude
setup except for the rotation primer. The local WAV and synthetic
`--load-info-json` metadata fixture used no HTTP. First PCM and first
send use the same start time, before lookup or selection.

| CLI station | p50 / p95 ms | HTTP requests |
| --- | ---: | ---: |
| Cold URL metadata | 9.432 / 13.961 | 100 |
| Warm metadata in 1,000 tracks | 0.053 / 0.068 | 0, zero metadata processes |
| Cold first PCM, then first send | 112.32 / 174.57, 113.66 / 175.93 | 100 audio |
| Warm first PCM, then first send | 134.14 / 178.96, 135.59 / 180.60 | 100 audio |
| Rotation first PCM, then first send | 100.78 / 120.49, 102.13 / 121.87 | 101 audio |
| Rotation gap | 207.76 / 227.54 | Same rotation |
| Local first PCM, then first send | 85.51 / 139.01, 86.71 / 140.36 | 0 |
| Loop dispatch during a stall | 0.00211 / 0.00271 | 1 stalled read for 100 commands |
| Real yt-dlp startup and metadata | 365.85 / 677.55 | 0 |

Including setup, 406 HTTP calls, 88.209 CPU seconds, 122.47 MiB sampled
peak RSS and 35 peak descriptors. The first run overlapped a test build
and had local first-send p95 of 166.21 ms and rotation gap p95 of
204.89 ms. Both runs exceeded the historical Stage 1 playback timings.
Warm metadata stayed under 10 ms in both runs (Stage 1 p95 0.047 ms).

To compare on the same host, the harness alternated four 25-sample blocks
of `5256319` and the working source. The original `before` still uses
`3f29af3`. Each version made 104 rotation audio requests including primers,
zero local requests and 20 setup requests including four stalled reads.

| Paired playback, p50 / p95 ms | Stage 1 | Stage 2 |
| --- | ---: | ---: |
| Local first send | 140.44 / 204.16 | 146.64 / 182.63 |
| Rotation first send | 125.55 / 159.78 | 139.57 / 167.18 |
| Rotation gap | 231.04 / 265.42 | 244.45 / 271.79 |
| Loop dispatch | 0.00179 / 0.00262 | 0.00189 / 0.00408 |

Stage 1 / Stage 2 used 27.51 / 28.95 CPU seconds, 76.74 / 76.71 MiB peak
RSS and 35 / 28 peak descriptors. Local p95 fell, but rotation gap p95
rose 6.36 ms using unrounded samples. The no-regression gate remains
open. Timings varied widely even with the same CLI audio path. Neither
version invokes the new client for playback.

## Reproduce

Use cached dependencies, loopback access and the
[station fixture prerequisites](YOUTUBE_RESULTS.md#reproduction). Verify the
active tool versions first. The host's default Clippy was 1.87. For resource
measurements, run the release test executable directly under
`/usr/bin/time -v` with the same filter, `--ignored` and `--nocapture`.

```sh
export CARGO_NET_OFFLINE=true
# Rust, Cargo, rustfmt and Clippy from the 1.88.0 toolchain
rustc -V && cargo -V && cargo fmt --version && cargo clippy --version
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked

# System Rust 1.100.1
cargo test --locked
cargo test --release --locked --bin bzradio catalog_http_benchmark -- --ignored --nocapture
python3 tests/bench/run.py after --samples 100
python3 tests/bench/run.py stage1-vs-after --playback-only --samples 25 --blocks 4
```

Both compilers passed 90 unit and 5 integration tests. Formatting, strict
Clippy and the locked release build passed on 1.88.0. Local decoding passed
with only FFmpeg and ffprobe on a temporary PATH. The offline timing
test ran separately. The live speech test stayed ignored. Scripted and
socket tests cover admission, timeout and retry budgets, invalid data,
byte and page caps, redaction, connection reuse and sibling cancellation.
Offline worker tests cover EOF, commercial credit, pause, skip, ordered
edits, shutdown and a late CLI result after explicit leave.

Stage 3 owns real lookup and search, caching and quota enforcement. Live
audio permission, the demand week, target hardware, the 1,000-start test
and the 24-hour soak remain open.
