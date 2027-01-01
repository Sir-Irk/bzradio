# Stage 6 · Offline qualification

**Keep yt-dlp.** Local branch `work/youtube-stage-6` starts at Stage 5
`cc69c9420fd05b8322f8cbfa14c67cef7d5d8fb5`. Implementation `833b60d`.
The release still accepts only `yt-dlp` and defaults to it. No live switch, deployment or removal.
No isolated target, resource limits or authorization for a target run
accompanied this handoff. All numbers below are from the development host.

## Release scorecard

Pass and fail refer only to the measured offline host checks. **Target
qualification is unmeasured for every row.** No production Rust audio
provider is available to promote.

| Roadmap row | Host outcome | Evidence or open condition |
| --- | --- | --- |
| Warm lookup | Pass | 0.147 ms Rust p95 in paired runs, under 10 ms. No warm metadata HTTP or child. |
| Uncached direct lookup | Pass | 1,257.02 → 0.811 ms p95, down 99.94% on synthetic records including CLI startup. |
| Search and refresh | Pass | 20 searches in the replay, one per miss, zero per hit. 21 item pages, 21 detail batches, zero searches per full refresh. |
| Start and track transition | **Fail** | Cold, warm and rotation send p95 fell 84.7%, 68.0% and 63.9%. Gap fell 611.43 ms. Local p95 increased 10.93 ms. The original and Stage 1 CLI comparisons also missed both no-regression targets. |
| Controls under load | Pass locally | Pause dispatch p95 0.0367 ms against 100 ms. Worst measured audio release 12.44 ms against 2,000 ms. Discord acknowledgement unmeasured. |
| Reliability | Pass on generated fixtures | 1,509 healthy worker starts, expected fault outcomes, no observed wrong recording, replay, dropped request, extra credit, stale join or partial publication. |
| Resource use | Unmeasured for 24 hours | Bounded pause and smoke checks passed. The six-minute sample cannot establish day-long stability. |
| Live coverage, Discord and clean image | Unmeasured | Need documented rights and mapping, an authorized target, representative demand week, display and deletion checks, join, DAVE readiness, real sends and a listener. Full feature matrix without yt-dlp, Python, Node or Deno remains open. |

Both Rust 1.88.0 and 1.100.1 passed 137 unit and 7 integration tests
and built locked releases. Matching 1.88 rustfmt and all-target Clippy
with warnings denied passed. Python formatting and lint passed with Ruff.
Live speech remained ignored. The launcher test ran only its disposable
copy. No operational station, credentials, Discord connection, live media
or live API was used.

## Audio decision

I checked the public [video resource](https://developers.google.com/youtube/data/reference/rest/v3/videos)
and found metadata, stream properties and embedded player HTML. I found
no documented pipe to supply the chosen recording to FFmpeg. The
[developer policies](https://developers.google.com/youtube/terms/developer-policies)
restrict audio separation, background playback and undocumented interfaces.
The [service terms](https://www.youtube.com/static?template=terms) restrict
automation and redistribution. None establishes the rights needed for a
Discord relay. No independent feed, recording inventory or license was
supplied. Only generated recordings were approved for offline use.

| Selection | Synthetic mapping checked through the worker | Live mapping and permission |
| --- | --- | --- |
| Pasted link | `Abcdefghijk`, 500 Hz, 2 frames | Unverified for arbitrary links |
| Selected suggestion | `abcdefghijk`, 1,000 Hz, 3 frames | Unverified for each displayed ID |
| Playlist entry | `00000000000`, 1,500 Hz, 4 frames | No music inventory |
| Commercial | `00000000001`, 2,000 Hz, 5 frames | No spot inventory or relay grant |

These four recordings belong to the [identity test](src/bot/worker/tests/http/audio.rs).
Other fixtures have independent mappings. Retain exact, case-sensitive
IDs and fail closed on missing mappings. Never use title matching to
supply audio. A smaller licensed catalog needs an explicit coverage decision.
The next decision is whether to provide an authorized exact-ID inventory
or keep the current features on the existing provider. Live source access,
credentials, Discord login, a listener in an authorized test channel and
operational changes each need separate authorization.

## What was timed

The [paired driver](tests/bench/paired.py) builds one temporary locked
release test binary. It alternates the current default CLI and test-only
Rust paths in fresh station directories. The [fixture](tests/bench/paired.rs)
loads 1,000 songs plus 50 spots, verifies source order, reloads saved
snapshots, uses the worker's actual URL preparation and advances the radio
for rotation. New IDs miss the station cache. Warm IDs come from the
loaded station. The search pair measures the library adapter after a
fallback, first a distinct query and then the same query. It bypasses the
demand counter. The request replay tests command dispatch separately.

The disposable CLI adapter replaces all station arguments with local
`--load-info-json` records. Only synthetic playlists use
`--no-clean-info-json` to preserve their entries. Audio runs yt-dlp with
`--no-playlist -f bestaudio/best -o -`. Its only URL is the exact WAV route
on 127.0.0.1. Each exec PID must appear in procfs with the chosen executable
and info-file argument. The server asserts the selected route. Both sides
get the same generated 7,724 bytes for each ID. The [PCM check](tests/bench/identity.rs)
compares both complete frames byte for byte before Opus encoding. The sink
decodes the first packet, checks nonzero signal, accepts two audio packets
and counts five trailing silence packets. No prefetch, user config, plugins,
proxy, downloader cache or JavaScript runtime. No live extraction. Each
measured operation with a paired server has a five-second timeout. A missing sample, PID or identity match invalidates
the comparison.

The CLI catalog reads synthetic local JSON. The Rust catalog reads matching
IDs and metadata from the loopback API fixture, including real pagination,
quota accounting and snapshot publication. These are different transports.
The executable measurement includes startup, parsing and any tool probes.
It cannot measure YouTube discovery, live resolution, TLS or delivery.

The clock starts before request preparation or local/rotation selection.
Metadata ends after the selected track is known. Open means the pipes are
ready. Rust has already validated HTTP headers, while CLI startup can
still be in progress. PCM marks the first complete decoder frame. Send
marks the first accepted fake Opus packet. Gap starts at the preceding
last audio send, includes EOF and silence, and ends at the next first send.
A primer supplies each block's first gap. The paired timer enters the
playback loop directly on an already-ready sink. It omits worker admission,
voice join and waiting for DAVE. The separate station workload exercises
actual spawned playback, queueing and retry. FFmpeg still accepts only
file or pipe as appropriate. Stereo 48 kHz, 960 samples per channel,
20 ms pacing, 96 kb/s Opus and production DAVE guards are unchanged.

## Host and statistics

Fedora 44, Ryzen 5 5600X, 12 logical CPUs, approximately 31 GiB RAM.
The observed host cgroup had no CPU or memory cap. System Rust 1.100.1
release, FFmpeg and ffprobe 8.1.4, yt-dlp 2026.12.12, curl 8.18.0,
Python 3.14.11. No task builds overlapped timed runs. Shared host load
can vary. Times are nearest-rank p50 / p95 in milliseconds. CPU is user
plus system seconds of the test and waited descendants. Peak RSS sums
resident pages and peak FDs sum open descriptors across the tree. Polling
at about 5 ms (10 ms for soak) can miss peaks and count shared pages twice.
The external Python monitor and historical Python server are excluded.
The paired and named Rust runs include their loopback servers. Bytes count
response bodies, excluding headers. Counts include setup unless indicated.

## Paired result with the real executable

Four alternating CLI → Rust blocks of 25 samples, zero added latency.
Every cell completed 100 / 100 on both paths. **400 timed starts per side**
plus four rotation primers. Zero unexpected failures and zero timeouts.
One-minute load samples ranged from 9.11 to 24.11. The CLI runs took
longer, so alternating blocks could not equalize the changing background
load. Compare within this experiment only. The [machine-readable summary](tests/bench/stage6.json)
includes unrounded percentiles, load observations, process starts and counts.

| Catalog | yt-dlp with local info | Rust with loopback API |
| --- | ---: | ---: |
| Cold URL metadata | 598.84 / 1,257.02 | 0.549 / 0.811 |
| Warm exact ID | 0.0708 / 0.0916 | 0.1011 / 0.1470 |
| New query | 602.28 / 1,039.06 | 0.414 / 0.969 |
| Same query again | 603.69 / 997.53 | 0.0073 / 0.0097 |
| Fetch and publish music + spots | 1,655.06 / 3,172.07 | 25.77 / 55.63 |
| Load saved pair | 0.682 / 3.845 | 1.094 / 3.933 |

Each cold URL used one yt-dlp launch or one detail read. Neither warm path
issued metadata HTTP or spawned a metadata child. CLI search ran twice
per query. Rust used one search and one detail batch per miss, zero on
repeat. The CLI used two synthetic listing processes per refresh. Rust
used 21 item pages and 21 detail batches with no validation or search for
these nonempty lists. Snapshot hits made no requests.

| From selection | CLI | Rust |
| --- | ---: | ---: |
| Cold open | 601.21 / 1,261.54 | 1.18 / 3.51 |
| Cold PCM | 1,085.06 / 2,142.66 | 132.93 / 325.72 |
| Cold send | 1,086.44 / 2,144.01 | 134.34 / 327.08 |
| Warm open | 1.15 / 4.44 | 0.87 / 3.47 |
| Warm PCM | 491.37 / 1,043.79 | 138.31 / 333.14 |
| Warm send | 492.75 / 1,045.18 | 140.17 / 334.52 |
| Rotation open | 1.18 / 5.18 | 0.79 / 3.30 |
| Rotation PCM | 560.66 / 964.76 | 127.43 / 347.66 |
| Rotation send | 562.32 / 966.14 | 128.82 / 349.04 |
| Last audio to next first audio | 668.93 / 1,072.09 | 234.48 / 460.66 |
| Local open | 0.59 / 3.13 | 0.29 / 2.11 |
| Local PCM | 181.62 / 304.51 | 120.48 / 313.83 |
| Local send | 183.00 / 305.87 | 121.95 / 316.80 |

| Playback split | CLI | Rust |
| --- | ---: | ---: |
| Cold metadata ready → GET | 389.55 / 726.49 | 0.175 / 0.242 |
| Cold GET → send | 77.37 / 230.31 | 133.64 / 326.39 |
| Warm metadata ready → GET | 404.85 / 873.35 | 0.292 / 0.334 |
| Warm GET → send | 89.76 / 228.33 | 139.77 / 334.12 |
| Rotation selected → GET | 444.33 / 790.41 | 0.311 / 0.368 |
| Rotation GET → send | 96.58 / 224.57 | 128.51 / 348.75 |

The largest difference preceded the GET. This interval includes process
startup and info processing on the CLI side. After the GET, Rust took
longer to reach the sink. The CLI can start FFmpeg while yt-dlp starts.
Rust waits for validated headers. This split includes decoding and
scheduling, so it cannot isolate HTTP throughput. Percentiles do not add.

| Work over four blocks | CLI | Rust |
| --- | ---: | ---: |
| Audio GETs / bytes | 304 / 2,348,096 | 304 / 2,348,096 |
| Catalog HTTP / bytes | 0 / 0 | 4,500 / 36,732,000 |
| Verified yt-dlp launches, audio / catalog | 304 / 500 | 0 / 0 |
| FFmpeg decoders / tool probes | 404 / 300 | 404 / 0 |
| CPU s / peak RSS MiB / peak FDs | 494.490 / 174.63 / 40 | 54.256 / 81.30 / 34 |

Local send p95 **rose 10.93 ms** on the same local path. Per-block local
p95 pairs were 339.86 / 387.63, 304.51 / 161.76, 233.84 / 123.74 and
111.49 / 112.26 ms. The direction varied. Rotation first-send p95 fell
in all four pairs. The local result still fails the strict gate.

Two development attempts were discarded before the final full rerun. One
counted all matching process command lines, which can include descendants
between fork and exec. The next included extra gaps outside rotation. The
final checks require each distinct logged adapter PID to be observed in
procfs, exactly one gap per timed rotation and complete paired samples.
A two-sample preflight on each side is excluded.

## Historical checks

### Historical curl fixture

The unchanged comparison label `stage4-vs-rust` means archived Stage 4
`ad2a1ac` with a shell script that execs curl for audio versus the Stage 5
Rust feed. **Neither side launches yt-dlp for audio here.** Both use the
same curl metadata stub. The earlier 8.9% result belongs to this test.
Four alternating blocks of 84 per phase gave **1,008 / 1,008** timed
starts per side, zero failures or timeouts, one-minute load samples
1.00–6.26. The measured Stage 5 stream code preceded the Stage 6 test
additions. The later sink assertion also verifies all five silent packets.

| Phase, 336 samples | Stage 4 curl | Rust feed |
| --- | ---: | ---: |
| Cold metadata | 7.32 / 8.25 | 7.32 / 7.88 |
| Cold open | 7.64 / 8.62 | 7.82 / 8.40 |
| Cold PCM | 86.94 / 94.94 | 86.61 / 91.00 |
| Cold send | 88.24 / 96.15 | 87.86 / 92.28 |
| Warm metadata | 0.0348 / 0.0470 | 0.0337 / 0.0470 |
| Warm open | 0.40 / 0.46 | 0.69 / 0.80 |
| Warm PCM | 79.56 / 85.28 | 80.10 / 84.95 |
| Warm send | 80.86 / 86.48 | 81.26 / 86.20 |
| Rotation open | 0.37 / 0.42 | 0.67 / 0.76 |
| Rotation PCM | 79.98 / 86.28 | 79.94 / 85.99 |
| Rotation send | 81.25 / 87.62 | 81.22 / 87.16 |
| Rotation gap | 186.72 / 192.75 | 186.67 / 192.36 |

Rotation send p95 fell 0.52% and gap p95 fell 0.39 ms. Each side used
1,368 requests and 8,690,880 body bytes, 344 catalog stubs, 336 cold
metadata calls, zero warm metadata calls and four rotation primers.
Stage 4 launched 1,024 audio stubs and 1,024 decoders. Rust launched
1,020 decoders and no audio stubs. Four cancelled Rust opens ended before
decoder startup. CPU seconds / peak MiB / peak FDs were 93.025 / 78.71 /
25 and 85.850 / 79.05 / 26 respectively. Keep next-source preparation
skipped. Open remains a small part of the gap.

### CLI regressions

`3f29af3` is the original pre-optimization [baseline](YOUTUBE_RESULTS.md).
At Stage 1 `5256319` the station began skipping redundant metadata
launches. Stage 4 was the last pre-streaming CLI branch. Stage 5 and this
branch still use the CLI in production. Historical timings from other runs
are context only.

The standalone `after` check completed 100 / 100 per phase with zero
failures or timeouts. Cold and warm metadata took 7.451 / 8.597 and
0.0266 / 0.0326 ms. There were 100 cold and zero warm metadata requests
and launches. Cold and warm sends took 88.78 / 96.80 and 81.50 / 86.91.
Real yt-dlp on a single synthetic metadata record took 308.85 / 327.67.
This last test has no audio phase. All remote playback in this regression
check uses curl. Including setup there were 406 requests, 2,544,528 body
bytes, 102 catalog stubs, 304 audio stubs, 404 decoders, 100 real metadata
processes and 100 FFmpeg probes. CPU 66.899 s, peak 124.25 MiB / 25 FDs,
one-minute load 4.85 at start and 1.80 at end.

The four alternating Stage 1 / current blocks also use curl on both
sides. Each cell has 100 successes, zero failures or timeouts. One-minute
load samples ranged from 2.53 to 4.78.

| Playback regression | Stage 1 | Current CLI |
| --- | ---: | ---: |
| Local PCM | 79.80 / 87.48 | 80.34 / 88.69 |
| Local send | 81.04 / 88.74 | 81.71 / 89.91 |
| Rotation PCM | 79.33 / 86.74 | 80.30 / 90.53 |
| Rotation send | 80.66 / 88.04 | 81.55 / 91.81 |
| Gap | 186.09 / 192.82 | 186.97 / 197.38 |
| CPU s / peak MiB / peak FDs | 18.396 / 76.20 / 24 | 18.578 / 78.55 / 24 |

Each used 124 requests and 1,655,312 body bytes, eight listing stubs,
116 audio stubs and 216 decoders. Using unrounded samples, local send p95
rose 1.17 ms and gap p95 rose 4.56 ms. Both also rose in the Stage 5
comparison. This fails the strict check. Host variation prevents attributing
the increases to a particular change.

The separate `both --playback-only` run compared the original archive
with the current CLI, again using curl for audio. Four alternating blocks
of 25 gave 100 / 100 successes for every cell, zero failures and zero
timeouts. One-minute load samples ranged from 3.22 to 7.21. Each side
used 124 requests, 1,655,312 body bytes, eight listing stubs, 116 audio
stubs and 216 decoders. Local send p95 rose 2.27 ms and gap p95 rose
4.43 ms against this baseline.

| Playback regression | Original `3f29af3` | Current CLI |
| --- | ---: | ---: |
| Local PCM | 83.04 / 88.10 | 82.61 / 90.28 |
| Local send | 84.33 / 89.29 | 83.87 / 91.56 |
| Rotation PCM | 83.06 / 87.88 | 83.82 / 92.14 |
| Rotation send | 84.39 / 89.06 | 85.11 / 93.43 |
| Gap | 189.49 / 194.60 | 190.65 / 199.03 |
| CPU s / peak MiB / peak FDs | 18.948 / 75.45 / 23 | 19.114 / 78.51 / 24 |

## Control and catalog results

Each named release benchmark ran by itself. Each fixture had 100
successes, zero unexpected failures and zero timeouts. These separate
runs had one-minute load samples of 11.05–14.95. They do not supply the
paired denominators above.

| Named fixture | p50 / p95 ms | HTTP calls / bytes | CPU s / peak MiB / FDs |
| --- | --- | ---: | ---: |
| Playlist fetch, saved, warm ID | 14.208 / 16.450, 0.669 / 0.959, 0.0303 / 0.0433 | 4,400 / 36,688,400 | 1.447 / 14.59 / 14 |
| Adapter direct, warm, search, hit | 0.0763 / 0.1075, 0.0376 / 0.0434, 0.1506 / 0.1880, 0.0027 / 0.0040 | 1,400 / 240,900 | 0.107 / 12.82 / 12 |
| Transport fresh TCP, pooled | 0.1592 / 0.1865, 0.0295 / 0.0388 | 401 / 9,647 | 0.040 / 10.83 / 14 |
| Audio controls, details below | 100 stalls + 100 full pipes | 400 / 376,394,120 | 11.391 / 73.79 / 23 |

The first three had zero children. Audio controls started 200 FFmpeg
decoders, at most one at once. HTTP totals include primers and stalled
requests. For cancelled streams bytes count completed server writes.
Partial writes on socket failure are excluded.

| Local event | p50 / p95 / max ms |
| --- | ---: |
| Pause during stalled playlist pair | 0.0085 / 0.0318 / 0.0537 |
| Resume during that stall | 0.0248 / 0.0283 / 0.0418 |
| Cancel both catalog sockets | 0.0744 / 0.1019 / 0.1181 |
| Pause during stalled pair and audio | 0.0247 / 0.0367 / 0.0658 |
| Resume during all three stalls | 0.0066 / 0.0139 / 0.0169 |
| Shutdown, three sockets closed and FFmpeg gone | 0.1340 / 0.1940 / 0.2536 |
| Leave after resuming a full pipe | 4.348 / 5.439 / 12.444 |

The control clock starts just before command admission and ends on
the player's pause signal. The shutdown check includes returned permits
and joined playback. In each pause trial, the server offered 38,400,044
bytes. After stabilization, all observed byte positions and the frame
count stayed fixed for a further 100 ms before resume.

| Cumulative paused position | p50 / p95 / max bytes |
| --- | ---: |
| Body read | 1,003,458 / 1,012,162 / 1,125,932 |
| Decoder stdin | 913,452 / 946,220 / 946,220 |
| Server writes | 3,728,684 / 3,859,244 / 3,989,804 |

The [300-command worker replay](src/bot/worker/tests/catalog.rs) produced
exactly 20 searches, 60 detail calls and 300 ordered requests. An extra
repeat hit skipped dispatch. Pacific rollover, last-slot race, withheld
call 101, restart, picker identity, expiry, snapshot generations, failed
second list and stale pending-start checks passed. A representative week
of actual Pacific demand, retained Discord messages and physical deletion
during downtime remain unmeasured.

[Worker faults](src/bot/worker/tests/http/audio.rs) and
[stream faults](src/stream/loopback.rs) passed, including early decoder
exit, full stdin, pause across the read deadline, truncation after send,
rate limiting and leave during open, retry or backoff. One retry waits
two seconds and requires zero successful sends. Failures after a send
did not replay. Repeat survived shuffle without consuming requests.
Only sent rotation tracks earned credit. Three internal errors stopped
playback. Voice loss and explicit leave prevented stale starts. API tracks
could not enter the CLI. These checks use an offline context and fake sink.

## Station smoke result

The bounded run lasted **360.10 s** with a 30 s warm-up excluded only
from trend calculations. There were **1,509 healthy starts**, 49 scripted
404 skips and 17 successful retry recoveries. Zero unexpected failures
or timeouts. The workload selected 973 rotations, 294 queued requests
and 308 spots, with 99 committed refreshes, 297 catalog HTTP requests
(145,629 bytes), 1,592 audio requests (11,786,824 bytes), 1,526 decoders
and no extractors. All queued requests were accounted for. Mean observed
request wait was 425.63 ms, maximum 819 ms in these bursts of three.
The worker test drives commands and completion directly. It does not
run a gateway or the full worker maintenance loop.

Process-tree CPU totaled 135.761 s. Peak CPU was 60.97% of one logical
CPU across approximately one-second windows. Waited decoder CPU is charged
when reaped. Sampled peaks were 77.98 MiB RSS, 23 FDs, one child and
19 OS threads. The parent returned to 12 descriptors including the
measurement directory, five sockets including the two listeners, zero
children and zero live Tokio tasks between tracks. No sustained growth
was evident in this short run. Idle checkpoints include the fixture and
runtime. Post-warm-up medians by elapsed quarter follow.

| Quarter | Joined station RSS KiB | Sampled tree RSS KiB | CPU % of one core |
| --- | ---: | ---: | ---: |
| 1 | 13,508 | 13,508 | 42.29 |
| 2 | 13,520 | 13,520 | 40.78 |
| 3 | 13,316 | 13,422 | 41.65 |
| 4 | 13,320 | 13,336 | 42.98 |

In a separate early-stop test the station drained three requests, exited
after 4.10 s and reported `stopped`. No 24-hour run was launched.

After adding individual wait logging, a separate 160.02 s run recorded
129 / 129 waits at **426 / 657 ms**, maximum 694 ms, in the same bursts
(15 s trend warm-up). These are integer milliseconds from queue admission
to observation after selection. This workload used 665 healthy starts,
22 scripted skips, eight recovered retries, 44 refreshes and 673 decoders.
There were 703 audio requests (5,198,252 bytes) and 132 catalog reads
(64,724 bytes), no unexpected failures or timeouts, 60.157 CPU seconds,
77.96 MiB peak RSS and 23 peak FDs. These short generated songs cannot
predict real station wait times or Discord acknowledgement.

## Rollback rehearsal

[The isolated script](tests/bench/rollback.py) built each archived release
in its own target directory. It started each check as a new process.
It never ran a real launcher or connected to Discord.

| Archived build | Observed executable SHA-256 | Restored |
| --- | --- | --- |
| Stage 4 `ad2a1ac` | `2eb63cf2b3faf52453c99b9e3000da22d737e57fc38f531ee1af9052ae368b1f` | Yes |
| Stage 5 `cc69c94` | `d77801a8384ab5dcec30546b6ccea0feba167d95460e94c233d02b0417a62c69` | Yes |

The hashes identify this run. Earlier attempts exposed an in-place
executable replacement error and possible reuse of a build across archives
with old timestamps. The final script stages files and renames them,
uses a separate target per revision and checks for distinct images.

1. The archived `check --force` wrote a real 340-byte v2 snapshot from a
   stub listing. The script saved the release, generated config and snapshot,
   installed the current binary and placed a 406-byte v3 file beside v2. The v3 file
   came from the injected API writer and passed its reader in a second
   disposable station. The production binary accepts no API selector.
2. The current release reused v2 without fetching. A forced refresh with
   changed music and a failed second listing returned failure and preserved
   both files byte for byte. With the sources still configured and YouTube
   disabled, `check` failed before opening any snapshot. An inotify watch
   saw only the witness file opened after exit.
3. With both sources cleared and the stub removed, `check` found a
   generated local WAV. In a separate release test the local decoder,
   Opus and fake sink completed six frames and five silent packets with
   only FFmpeg and ffprobe on PATH, no provider and no key.
4. The script displaced v2 and restored all three backups. Byte comparisons
   passed. Each restored executable read the prior song and spot without
   an extractor present. The v3 file remained identical. The rehearsal
   tested process restarts and cache compatibility. No live provider
   change, recovery of queued requests or audible rollback was attempted.

For a future separately authorized switch, save the last working release,
configuration and matching CLI v2 together. Wait for an empty queue and
stopped playback. Use a controlled restart and verify the active provider.
A config edit alone can leave the same process running. Restarting clears
requests. Reject promotion or restore the saved set and verify it again
on a wrong recording, data exposure, corrupt snapshot, unresponsive
controls or a failed performance gate. This run leaves the CLI in place.

## Reproduce on Linux

Use a disposable checkout with the listed Git objects, cached locked Cargo
dependencies, C compiler, CMake, tzdata, procfs, loopback permission,
FFmpeg, ffprobe, Python 3.10+, curl, yt-dlp, tar and inotify-tools.
The launcher test uses Bash, tmux, flock, pgrep, a temporary Git remote,
a private socket and a mock executable. Never launch the station here.
Use fresh output directories. Save the host or authorized target's CPU,
memory, process limits and load alongside each independent run. Run one
command at a time with no concurrent builds or other station activity.
The default host Clippy was 1.87. Check all four tools before using the
temporary 1.88 installation. Substitute an equivalent matching installation
if that directory no longer exists.

```sh
export CARGO_NET_OFFLINE=true
export RUSTUP_HOME=/tmp/bz-tz.gbJMGUYF/rustup RUSTUP_TOOLCHAIN=1.88.0
export PATH="$HOME/.cargo/bin:$PATH" CARGO_TARGET_DIR="$PWD/target/rust-1.88"
rustc -V && cargo -V && cargo fmt --version && cargo clippy --version
cargo fmt --check
rustfmt --edition 2024 --check tests/bench/*.rs
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="env -C $(mktemp -d)" cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
```

In a fresh system shell at the repository root with its own default target,
run the following. For a future authorized isolated target, use the same
system block with its matched toolchain and a separate output directory.
The runner override gives x86-64 Linux tests a temporary working directory.
Use the target triple of the guest if different. The scripts invoke only the
specified offline tests. Do not run the whole ignored suite. It includes
live speech.

```sh
export CARGO_NET_OFFLINE=true
rustc -V && cargo -V
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="env -C $(mktemp -d)" cargo test --locked
cargo build --release --locked
bash tests/launcher.sh
out=target/stage6
mkdir -p "$out"
python3 -B tests/bench/rollback.py
for name in playlist_refresh_benchmark catalog_adapter_benchmark catalog_http_benchmark audio_controls_benchmark; do
    python3 -B tests/bench/monitor.py run "$name" "$out/$name" || exit 1
done
python3 -B tests/bench/run.py after --samples 100 --json "$out/after.json"
python3 -B tests/bench/run.py both --playback-only --samples 25 --blocks 4 --json "$out/both.json"
python3 -B tests/bench/run.py stage1-vs-after --playback-only --samples 25 --blocks 4 --json "$out/stage1-vs-after.json"
python3 -B tests/bench/run.py stage4-vs-rust --samples 84 --blocks 4 --json "$out/stage4-vs-rust.json"
python3 -B tests/bench/paired.py --samples 25 --blocks 4 --json "$out/paired.json"
```

### Station workload

The [monitor](tests/bench/monitor.py) starts a single ignored release
[test](src/bot/worker/tests/http/audio/soak.rs). Only FFmpeg and ffprobe
are on the child PATH. One player stays alive, serving two-frame recordings.
A spot follows three sent rotation songs. During the first and every tenth
subsequent rotation open, force a playlist refresh and enqueue three warm
links. A 404 on rotation 2 of every 20 must skip without credit. A 503 on
rotation 4 of every 60 must recover with one retry after two seconds.
An independent model checks each selection, route, frequency, packet count,
request order, spot, body byte count and decoder cleanup. Counts for
healthy plays exclude recovered faults. The queue clock runs from submission
to observation of the selected request on an already connected fake station.
The catalog clock is fixed. Quota reset and expiry are separate tests.

Use a new directory for each run. A normal run stays in the foreground.
The progress and stop commands work from another shell in the same checkout.
Stop creates a marker, finishes the current work and drains pending requests.
Inspect the final state and all resource trends. A stopped, failed or short
run cannot satisfy the duration gate. The monitor retains process-tree data
in `tree.jsonl`, status in `status.json` and station checkpoints in `test.log`.

```sh
export CARGO_NET_OFFLINE=true
python3 -B tests/bench/monitor.py run station_soak target/stage6/smoke --seconds 360 --warmup 30
python3 -B tests/bench/monitor.py report target/stage6/smoke
python3 -B tests/bench/monitor.py run station_soak target/stage6/queue --seconds 160 --warmup 15
```

For the full workload only after agreeing on a time and isolated target,
start with the first command below. The third command is for early stop
only. Report after the foreground command exits.

```sh
export CARGO_NET_OFFLINE=true
python3 -B tests/bench/monitor.py run station_soak target/stage6/day --seconds 86400 --warmup 600
python3 -B tests/bench/monitor.py progress target/stage6/day
python3 -B tests/bench/monitor.py stop target/stage6/day
python3 -B tests/bench/monitor.py report target/stage6/day
```
