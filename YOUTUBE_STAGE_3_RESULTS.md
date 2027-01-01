# Stage 3 · Direct lookup and queue search

Local branch `work/youtube-stage-3` from `0c8e5cb`. Only yt-dlp is
configurable. Tests inject the [catalog adapter](src/youtube/api.rs)
with a shared Stage 2 client. It has no playlist or audio implementation.
CLI ranking, the v2 snapshot and playback stay on their existing paths.

## Decisions and open restrictions

- [videos.list](https://developers.google.com/youtube/data/reference/rest/v3/videos/list)
  can omit inaccessible IDs. Only exact, case-sensitive, processed public or
  unlisted entries qualify. Omission means unavailable. Playability and
  region access remain unverified. [Video durations](https://developers.google.com/youtube/data/reference/rest/v3/videos)
  use 24-hour days. Zero, missing, invalid or overflowing values stay unknown.
- After both library passes miss, queue text can trigger one
  [search.list](https://developers.google.com/youtube/data/reference/rest/v3/search/list)
  page of up to ten video IDs and one detail batch. Both share five seconds
  with no retries. Direct lookup retains one transient retry. Keep the first
  occurrence of each available ID in relevance order. The offline YouTube
  picker links full titles, shows channels and requires selection by stored ID.
- [Developer policies III.C, III.E and III.F](https://developers.google.com/youtube/terms/developer-policies)
  restrict modifying or mixing results and require attribution. We kept CLI
  reranking off API results. Limited public data needs refresh or deletion
  within 30 days. Verify filtering, [linked branding](https://developers.google.com/youtube/terms/branding-guidelines),
  privacy, Discord presentation and message retention before rollout.
  [Playback restrictions](https://developers.google.com/youtube/terms/developer-policies-guide)
  and an authorized exact-recording feed remain unresolved.
- Cache 32 successful searches including empty results in memory for five
  minutes from start. Keys include exact encoded query and all options.
  Evict oldest first and return busy for simultaneous identical misses.
  Hits skip quota and never renew the station's 4,096 one-hour ID rows.

## Quota evidence

The fixture uses the [published default](https://developers.google.com/youtube/data/determine_quota_cost)
of 100 searches per Pacific day. Project entitlement and a typical week of
demand are unverified. One process shares one [budget](src/youtube/budget.rs).
Only reset date and used allowance persist, separate from demand. A slot
is reserved atomically after HTTP waits and returned on pre-dispatch
cancellation. A crash or failed rollback can strand one slot. Missing,
corrupt, unwritable or future-dated state and clock errors block new misses.

Search exhaustion seals the tally at 100 even after fewer sends. General
quota exhaustion blocks detail-dependent misses in memory until reset.
Denied and throttled searches cost one dispatch each. In-memory counters
separate dispatches, detail reads, hits and blocks.

The [worker replay](src/bot/worker/tests/catalog.rs) queued 240 library
choices, 40 links and 20 distinct misses with **20 searches and 60 detail
calls**. One extra cache hit raised isolated demand to 21 without dispatch.
[Race and restart tests](src/youtube/tests/api.rs) admitted one of two
misses at 99, withheld 101 and recovered at Pacific midnight in standard
and daylight time, including 23- and 25-hour days. Local matches, healthy
links and playback stayed available at search exhaustion.

## Release measurements

Fedora 44, Ryzen 5 5600X, Rust 1.100.1. Nearest-rank p50 / p95 in ms,
100 samples per row. Timed separately from builds. The [adapter benchmark](src/bot/worker/tests/http.rs)
used one pooled loopback socket for metadata, temporary storage on tmpfs
and no child processes. Zero failures or timeouts.

| Injected adapter | p50 | p95 | HTTP requests |
| --- | ---: | ---: | ---: |
| Uncached direct | 0.05891 | 0.08073 | 100 |
| Warm exact ID in 1,000 songs | 0.00443 | 0.00693 | 0 |
| Query miss with tally write and detail | 0.17554 | 0.24314 | 200 |
| Same query again | 0.00262 | 0.00347 | 0 |
| Pause during stalled lookup | 0.01788 | 0.02347 | 0 extra |
| Resume | 0.00429 | 0.00543 | 0 extra |
| Shutdown to socket closed and permits free | 0.04124 | 0.05269 | 100 stalled |

Including 1,000 primer reads, 1,400 requests used 0.08 CPU seconds and
12,328 KiB peak RSS. Maximum cancellation took 0.08018 ms. The separate
Stage 2 transport run used 401 requests, zero children, 0.04 CPU seconds
and 10,448 KiB peak RSS with zero failures or timeouts. Both runs include
the fixture server.

| Transport check | p50 / p95 ms | HTTP requests |
| --- | ---: | ---: |
| Fresh TCP | 0.21383 / 0.24096 | 100 |
| Pooled | 0.03939 / 0.07298 | 101 including primer |
| Pause, resume during two stalled reads | 0.02120 / 0.02884, 0.00430 / 0.00701 | 0 extra |
| Release both reads | 0.06267 / 0.08577 | 200 stalled |

### Working CLI station

The [station driver](tests/bench/run.py) used matching synthetic 40 ms tone
metadata. Uncached adapter p95 fell **99.09%** vs launching the loopback
stub and **99.99%** vs real yt-dlp startup with a local JSON record.
Both exceed the 25% target on these fixtures. The servers, connection
reuse and process costs differ. These figures cannot predict live latency.

| CLI fixture | p50 / p95 ms | HTTP | Process starts |
| --- | ---: | ---: | ---: |
| Cold URL metadata | 8.485 / 8.920 | 100 | 100 stub |
| Warm ID metadata | 0.050 / 0.070 | 0 | 0 |
| yt-dlp with synthetic JSON | 506.09 / 631.30 | 0 | 100 CLI + 100 FFmpeg probes |
| Cold first PCM, first send | 91.99 / 101.45, 93.34 / 102.78 | 100 | 100 producers + 100 decoders |
| Warm first PCM, first send | 113.38 / 203.60, 114.73 / 204.98 | 100 | 100 + 100 |
| Rotation first PCM, first send | 137.29 / 177.05, 138.66 / 178.07 | 101 | 101 + 101 including primer |
| Rotation gap | 244.32 / 284.93 | Same rotation | Same rotation |
| Local first PCM, first send | 146.27 / 171.12, 147.64 / 172.74 | 0 | 100 decoders |
| Loop dispatch during a stall | 0.00118 / 0.00197 | 1 setup stall | 1 stub |

Zero failures or timeouts. With setup, 406 HTTP calls, 99.835 CPU seconds,
123.29 MiB sampled peak process-tree RSS and 35 peak FDs. The Python server
and monitor are excluded. First PCM and first send share the same start.

### Paired playback

Four alternating 25-sample blocks per version, 100 samples each, all
successful with zero timeouts. Both ran the existing CLI audio path.
No builds from this task overlapped timed samples. The machine was shared
and the one-minute load average exceeded 20 on 12 logical CPUs during the run.

| p50 / p95 ms | Stage 1 (`5256319`) | Stage 3 |
| --- | ---: | ---: |
| Local first PCM | 201.48 / 428.07 | 198.65 / 412.49 |
| Local first send | 202.89 / 429.45 | 200.02 / 415.22 |
| Rotation first PCM | 173.64 / 391.46 | 218.09 / 403.88 |
| Rotation first send | 175.02 / 392.81 | 219.46 / 406.28 |
| Rotation gap | 284.45 / 497.40 | 326.60 / 511.96 |
| Loop dispatch | 0.00197 / 0.00324 | 0.00188 / 0.00257 |

Each ran 104 rotation producers and decoders including primers, 100 local
decoders and 124 HTTP calls including 20 for setup. Stage 1 / Stage 3 used
31.978 / 33.120 CPU seconds, 76.87 / 77.46 MiB peak RSS and 36 peak FDs each.
Local first-send p95 fell 14.23 ms. Rotation gap p95 **rose 14.56 ms**.
The no-regression and 20% faster start targets remain open. Neither
playback run invoked the adapter. The cause of the gap change is unknown.

## Reproduce

Use the [offline station prerequisites](YOUTUBE_RESULTS.md#reproduction),
system tzdata, cached Cargo dependencies and loopback access. From the
repository root use a matching Rust 1.88.0 toolchain with its own target
directory for the first block. Repeat tests and release build with system
Rust 1.100.1, then run the second block with no other builds active.

```sh
export CARGO_NET_OFFLINE=true
rustc -V && cargo -V && cargo fmt --version && cargo clippy --version
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
```

```sh
export CARGO_NET_OFFLINE=true
cargo test --release --locked --bin bzradio --no-run --message-format=json > target/bench.json
bin=$(python3 -c 'import json; print(next(x["executable"] for x in map(json.loads,open("target/bench.json")) if x.get("executable")))')
/usr/bin/time -v "$bin" catalog_adapter_benchmark --ignored --nocapture
/usr/bin/time -v "$bin" catalog_http_benchmark --ignored --nocapture
python3 tests/bench/run.py after --samples 100
python3 tests/bench/run.py stage1-vs-after --playback-only --samples 25 --blocks 4
```

Both compilers passed 106 unit tests, 5 integration tests and the release
build. Formatting and strict Clippy passed on 1.88. Local decoding passed
with only FFmpeg and ffprobe on PATH. Live speech stayed ignored. No API
key, live provider, Discord connection or production state was used.
Stage 4 playlist and retention work has not started.
