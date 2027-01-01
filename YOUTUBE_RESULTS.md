# BZRadio stages 0 and 1

## Playback decision

Keep yt-dlp as the default. The shared lookup now reuses up to 4,096
station-local metadata rows for one hour from fetch start. The [lookup
rules](README.md#youtube-provider-and-url-lookups) cover expiry, refresh
and the unchanged v2 snapshot.

No authorized replacement feed or mapping from
YouTube IDs to independently licensed recordings was supplied. The Data API
is catalog-only for this project. No live media was requested. The generated
tone is ours to test locally and proves only the decoder and control path.

| Selection | Exact recording required | What was verified | Missing evidence |
| --- | --- | --- | --- |
| Direct link | Selected video ID | Canonical ID and synthetic audio through a pipe | Permission and audio for arbitrary IDs |
| Rotation | Selected playlist entry ID | Synthetic playlist, repeated transitions | Authorized feed covering each entry |
| Commercial | Selected spot ID | Shared catalog and snapshot, sent-audio accounting in unit tests | Audio rights and matching spot files |
| Search suggestion | ID bound to the picker | Existing ranking and picker tests | Authorized recording for each selectable result |

The loopback producer serves generated 480 Hz stereo WAV, signed 16-bit
PCM at 48 kHz. FFmpeg feeds 20 ms frames to Opus at 96 kb/s. The fake
sink decodes the first packet and checks for nonzero samples. A separate
ten-frame test pauses after the first send, checks the count stays fixed
after allowing one already scheduled frame, resumes and checks clean EOF.
Dropping playback after a send models skip. Cancelling during an HTTP stall
also checks that the server sees EOF. Both check the decoder PID disappears
within two seconds. No Discord transport, listener, other format or live
provider was qualified. Never substitute by title.

## Reproduction

From the checkout root on Linux with Cargo dependencies already fetched,
Python 3, curl, FFmpeg, ffprobe and yt-dlp installed, run

```sh
python3 tests/bench/run.py before --samples 100
python3 tests/bench/run.py both --samples 50 --blocks 2
python3 tests/bench/run.py both --rotation-only --samples 50 --blocks 4
```

The driver builds temporary release test binaries from Git archive
`3f29af3` and the current source. It instruments the first complete PCM
frame and local control dispatch, and compiles the playback loop against
a fake voice handle. Each block runs in a new directory with an offline
Discord client. Only the fixture uses HTTP, bound to 127.0.0.1. Use
`--delay-ms 25` to inject server latency. The stall withholds a playlist
response until all the control commands have been dispatched.

The clock starts at command preparation, after admission, or immediately
before local/rotation selection. Open means the producer and decoder pipes
are ready, potentially before any source bytes. PCM precedes Opus encoding.
Send means the fake sink accepted the first packet. Audio runs from metadata
ready or selection to first send. Gap runs from the previous last audio send
through EOF and the five trailing silence packets to the next first audio
send. The first rotation track primes the measurement. Queue wait, voice
join and DAVE wait are simulated as zero. Discord acknowledgements, player
edits and gateway latency are unmeasured. Healthy samples have no pauses
or backoff. Failure retry and station backoff use separate unit tests.

## Initial baseline

Fedora 44, Ryzen 5 5600X, Rust 1.100.1 release, FFmpeg 8.1.4 and
yt-dlp 2026.12.12. Before changing lookup behavior, the 100-sample
baseline had zero failures and timeouts. Real CLI startup with one
synthetic JSON record took 328.87 / 352.81 ms (p50 / p95). With the
loopback stub, cold and warm metadata took 8.17 / 9.07 and 8.46 / 10.02 ms.
Both started 100 metadata processes. Rotation started zero, with
190.59 / 204.88 ms gaps. Local first send was 86.51 / 181.06 ms and
control dispatch 1.35 / 1.87 µs. The run used 72.51 CPU seconds and
peaked at 120.63 MiB sampled RSS and 28 FDs. Other build work overlapped
this first run. Use the alternating runs below for comparison.

## Alternating release comparison

Two 50-sample blocks per version, baseline then candidate in each pair.
Times are nearest-rank p50 / p95 in milliseconds. Cold URLs use unique
IDs absent from the station. Warm URLs use exact IDs in 1,000 freshly
loaded songs. The shell stub replaces itself with curl for one loopback
request per operation. The separate CLI fixture starts real yt-dlp in a
cold station for each `--load-info-json` lookup with no download. It
includes any tool probes and has no audio phase. It cannot establish
live latency. Control timing covers admission of `.loop` to its local
state change during the stalled read, excluding the offline reply.

| Fixture | Metadata | Open | First PCM | First send | Audio only |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cold URL before | 7.96 / 9.02 | 8.36 / 9.47 | 90.36 / 102.89 | 91.68 / 104.24 | 83.65 / 96.35 |
| Cold URL after | 8.10 / 9.03 | 8.47 / 9.44 | 89.36 / 95.93 | 90.66 / 97.25 | 82.51 / 89.40 |
| Warm URL before | 7.97 / 8.58 | 8.33 / 9.03 | 89.64 / 94.14 | 90.85 / 95.41 | 82.66 / 87.27 |
| Warm URL after | 0.034 / 0.047 | 0.446 / 0.550 | 81.15 / 88.80 | 82.34 / 90.13 | 82.31 / 90.09 |
| Rotation before | — | 0.423 / 0.477 | 81.88 / 85.43 | 83.16 / 86.61 | 83.15 / 86.61 |
| Rotation after | — | 0.422 / 0.475 | 81.76 / 88.62 | 83.02 / 89.93 | 83.01 / 89.92 |
| Local WAV before | — | 0.243 / 0.274 | 81.55 / 88.00 | 82.82 / 89.38 | 82.82 / 89.37 |
| Local WAV after | — | 0.239 / 0.275 | 81.20 / 86.35 | 82.50 / 87.66 | 82.50 / 87.65 |

| Other timing | Before | After |
| --- | ---: | ---: |
| Rotation gap | 188.58 / 191.99 | 188.37 / 195.50 |
| Control dispatch | 0.00149 / 0.00222 | 0.00137 / 0.00175 |
| Real CLI metadata | 318.10 / 360.49 | 315.72 / 328.22 |

All fixtures completed 100/100 per version with zero failures or timeouts
(5 s per media sample, 8 s for the control batch). Warm lookup met the
10 ms target. Cold metadata p95 changed by +0.01 ms. Local first-send p95
and control dispatch both decreased. The real CLI fixture still runs the
same extractor on misses. Treat its timing variation as run-to-run noise.
The rotation median stayed nearly flat, while p95 rose by 3.51 ms.

| Work over both blocks | Before | After |
| --- | ---: | ---: |
| Cold URL metadata starts / HTTP calls | 100 / 100 | 100 / 100 |
| Warm URL metadata starts / HTTP calls | 100 / 100 | 0 / 0 |
| Rotation metadata starts / HTTP calls | 0 / 0 | 0 / 0 |
| Audio starts / HTTP calls including two rotation primers | 302 / 302 | 302 / 302 |
| FFmpeg decoders including 100 local plays | 402 | 402 |
| Separate real metadata CLI starts / observed FFmpeg probes | 100 / 100 | 100 / 100 |
| Loopback HTTP calls including setup | 512 | 412 |
| HTTP payload bytes including setup | 2,771,856 | 2,765,256 |
| CPU seconds | 69.948 | 68.463 |
| Sampled peak RSS (MiB) / FDs | 121.10 / 26 | 122.23 / 25 |

Starts count wrapped adapter and FFmpeg invocations. Each block also
opens two setup listings and three control-test audio sources with three
decoders. One source is cancelled before receiving a body. Payload bytes
exclude headers. CPU is user plus system time for the test process and
waited-for descendants. The driver samples summed process-tree RSS and
FD counts from Linux procfs roughly every 5 ms. Shared pages can count
twice and short peaks can be missed. The Python server, monitoring and
builds are outside those resource totals.

## Rotation follow-up

To check the p95 increase, four more alternating 50-gap blocks per version
repeated the rotation and stall fixtures alone. Both versions completed
200/200 with zero failures or timeouts. Gap p50 / p95 was **188.78 / 196.93
ms before** and **189.19 / 196.30 ms after**. Selection to first send was
83.29 / 91.48 and 83.75 / 90.73 ms. Control dispatch was 1.37 / 1.97 and
1.27 / 1.65 µs. Both versions started 204 producers and 204 decoders for
rotation including primers, with 204 HTTP calls and 1,575,696 body bytes.
Including setup, CPU was 19.65 / 19.73 seconds before / after, peak RSS
75.66 / 76.29 MiB and peak FDs 28 / 24. The increase did not repeat.
There is no consistent gap improvement either. Rotation already skipped
metadata and still opens a new audio source per track.

## Verification and open checks

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
bash tests/launcher.sh
```

All checks passed. Stage 0 passed 67 unit and 5 integration tests. Stage 1
passed 73 unit and 5 integration tests on Rust 1.88.0 and 1.100.1. One
opt-in live speech test stayed ignored. Formatting and Clippy used a
temporary matching 1.88 toolchain because the host's Clippy defaults to
1.87. The locked release and benchmarks used the system 1.100.1 compiler.

The launcher test uses its own mock executable, Git remote and tmux
socket. The local-only decoder also passed with an empty environment
apart from temporary HOME and PATH containing just FFmpeg and ffprobe.

The [counter](README.md#measuring-search-demand) records logical remote
search attempts, including failures. It does not count yt-dlp's internal
HTTP retries or enforce the future 100-call daily allowance. Current
official API use is zero. Compare seven complete Pacific days once
running. No production observation, live source, Discord delivery, target
container test, 1,000-start qualification or 24-hour soak is claimed.
Stage 2, publishing and deployment remain outside this change.
