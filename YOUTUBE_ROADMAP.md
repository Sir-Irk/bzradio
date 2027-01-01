# BZRadio · Replacing yt-dlp in Rust

**Status — Stage 6 offline qualification on top of `cc69c94`. Keep yt-dlp.** See the
[baseline and Stage 1 results](YOUTUBE_RESULTS.md),
[Stage 2 results](YOUTUBE_STAGE_2_RESULTS.md),
[Stage 3 results](YOUTUBE_STAGE_3_RESULTS.md),
[Stage 4 results](YOUTUBE_STAGE_4_RESULTS.md),
[Stage 5 results](YOUTUBE_STAGE_5_RESULTS.md) and
[Stage 6 results](YOUTUBE_STAGE_6_RESULTS.md). A representative week of search
demand, an authorized live feed and audible listener verification remain open.

BZRadio serves one Discord server. Optimize for one
active station playing continuously while people search, queue and refresh playlists. Preserve
existing configuration compatibility. No new provider is enabled.

**Done means** a clean install can run the agreed YouTube features, including Discord voice
playback, without yt-dlp, Python, Node or Deno. Keep FFmpeg, ffprobe, Opus and the existing
Discord voice stack.

At baseline a pasted link started yt-dlp for metadata and again at playback.
Stage 1 skips the metadata launch on a fresh exact-ID hit. A cached rotation song
already skipped that process. The biggest opportunity for continuous radio is reducing
the gap between tracks. A faster catalog alone helps requests and refreshes but leaves one
yt-dlp launch per song.

## First decision — can we supply the audio?

The [YouTube Data API](https://developers.google.com/youtube/data/reference/rest/v3/videos)
supplies metadata and embedded-player HTML. It has no audio endpoint for FFmpeg. YouTube's
[developer policies](https://developers.google.com/youtube/terms/developer-policies) restrict
audio separation, background playback and undocumented interfaces. The
[service terms](https://www.youtube.com/static?template=terms) also restrict automated access.
Evaluate the whole application before enabling a provider.

Make playback feasibility the first experiment. Record the supported source, permission to use
it in Discord, ID mapping, formats, failure modes and coverage of direct links, playlist
tracks, commercials and queue suggestions. No replacement audio source has been verified yet.

| Evidence | Decision |
| --- | --- |
| An authorized source can deliver the selected recordings with current link coverage | Qualify native playback and proceed toward full removal. |
| Only an independently licensed feed or station-owned files can be played | Map exact IDs only. Report missing recordings. This reduces link coverage and needs an explicit product decision before changing defaults. |
| No viable source | Keep full replacement open. Continue offline work and independent improvements such as repeat lookup elimination. Do not label a metadata-only build complete. |

## What listeners would notice about search quotas

Today BZRadio uses yt-dlp for remote search. The following budget applies **only if we adopt
the official Data API**. Google's
[default quotas](https://developers.google.com/youtube/data/determine_quota_cost) provide 100
`search.list` calls per project per day. Assuming only BZRadio uses the project, everyone on
this server shares those 100 calls. They reset at midnight Pacific time. Video and playlist
reads draw from a separate 10,000-unit daily pool.

| Action | Search calls | Other work |
| --- | ---: | --- |
| `.find`, `.list`, `.play title`, `.q 7`, direct or fuzzy library match | 0 | A cold library load may need playlist reads. |
| `.q words` misses both library passes | 1 on a cache miss | Request ten videos in one page, then at most one detail batch. Even zero results cost a call. |
| Select a suggestion, page through stored choices, or play the next track | 0 | Use the selected ID. Audio delivery is separate. |
| Paste a YouTube URL into `.q`, `.play` or `.add` | 0 | One video lookup on a metadata miss. |
| `.playlist`, `.update` or `.update force` | 0 | Playlist pages and batched video details. |

For example, 300 queue requests with 240 library matches, 40 links and 20 distinct remote
searches use **20 of 100** calls, assuming one page each and no retries. Each extra page or
retry consumes another call. Measure actual misses before deciding whether the allowance fits.

At exhaustion, keep local choices and URL lookup available while their own dependencies are
healthy. Reply once per failed request with “YouTube search is out of requests for today.
Paste a YouTube link or try `.find`.” Never stop the radio or retry the same exhausted
operation.

## Implementation sequence

Each stage should leave a runnable release. Check off a stage only with a test result,
benchmark or decision recorded against a commit. Stages 1–4 can proceed with synthetic
responses while audio feasibility remains open. Stage 5 needs an authorized source for live
testing.

### 0. Establish the baseline and test playback feasibility

The offline trace uses a generated tone and fake voice sink. Real voice join,
queueing, DAVE and live audio coverage are unmeasured.

- [x] Trace command preparation → metadata ready → source open → first decoded
  frame → first successful fake send. Measure rotation gaps from the previous
  track's last audio frame. Keep pause and backoff outside healthy samples.
- [ ] Measure live queue wait, voice join, DAVE readiness and Discord sends separately.
- [x] Count remote attempts per Pacific day at the search fallback in
  [commands.rs](src/commands.rs) without logging queries or user IDs.
- [ ] Compare the busiest day in a [typical week](README.md#measuring-search-demand)
  with 100. The current search path consumes no Data API quota.
- [x] Build a repeatable release-mode harness with synthetic metadata, a spoken or generated
  tone fixture, a controllable local HTTP server and a fake voice sink. Exercise the existing
  adapter first. Record process starts, requests, transferred bytes, CPU time, peak resident
  memory and open file descriptors.
- [x] Exercise the generated tone outside Discord through first frame, clean end,
  pause, skip and cancellation. Record the coverage gaps and decision.
- [ ] Verify permission and exact recording identity for a live replacement source.

**Exit** — a reproducible baseline and a coverage table. If playback is blocked, identify the
missing capability before spending time optimizing a candidate.

### 1. Separate lookup from playback and remove redundant work

- [x] In [media.rs](src/media.rs), move video, playlist and search operations behind a small
  Rust catalog interface. In [stream.rs](src/stream.rs), isolate opening a cancellable byte
  stream. Keep the current CLI behind adapters for comparison. Keep provider response types
  out of [radio.rs](src/radio.rs).
- [x] Validate links once into typed video or playlist IDs. The shared URL handler
  in [media.rs](src/media.rs) checks `library.youtube` first and reuses fresh
  metadata for the exact ID within that station.
  Never reuse a stream address or assume cached metadata guarantees playback. Preserve the
  request's queue position and commercial accounting.
- [x] Add an explicit provider selection during migration. Default existing config to current
  behavior. Local-only playback requires no YouTube key, YouTube client or extractor. Prevent
  silent switching between providers on failure.

**Exit** — equivalent watch, mobile, short and share URLs hit one identity. A warm metadata
hit starts zero processes and sends zero requests. A miss performs one logical lookup.
Disabled stations reject links even with a warm cache.

### 2. Build the Rust client and failure handling

The [client](src/youtube/mod.rs) is internal. These limits apply to the
new catalog transport. The station still uses the Stage 1 CLI adapters.

- [x] Add `src/youtube/` with one shared asynchronous HTTP client, connection reuse, small
  Serde response types and a test transport. Declare reqwest directly and check the locked
  build against Rust 1.88. Keep credentials out of config examples, diagnostics and URLs in
  logs.
- [x] Bound queued work, body size, page count and total elapsed time. Start with at most two
  concurrent catalog requests so music and commercials can load together. Reserve separate
  capacity for playback. Keep queue edits in arrival order. Cancel outstanding page requests
  on refresh failure.
- [x] Use one retry budget per operation. For read timeouts or transient server errors, allow
  one retry with jitter inside the original deadline. Do not automatically retry search.
  Respect rate-limit waits, distinguish quota exhaustion from permission denial and reject
  malformed responses. Avoid nested retries in the HTTP client and player.
- [x] Start with 5 seconds total for an interactive lookup and 90 seconds for a full refresh.
  Make waits cancellable. Keep voice controls and track completion responsive through
  [the worker](src/bot/worker.rs). Never hold a station lock across network I/O.

**Exit** — simulated slow responses, dropped connections, bad JSON, denied access, rate limits
and cancellation produce bounded request counts and safe errors. A stalled refresh cannot
prevent the current track ending, the next track starting or `.leave` cancelling a pending
start.

### 3. Implement direct lookup and search

The [adapter](src/youtube/api.rs) is available by offline test injection.
The [results](YOUTUBE_STAGE_3_RESULTS.md) cover the 300-command replay,
last-slot race, restart and Pacific resets. Discord display and retention
still need qualification before enabling any API provider.

- [x] Fetch title, channel, duration and availability by ID through
  [videos.list](https://developers.google.com/youtube/data/reference/rest/v3/videos/list).
  Parse ISO 8601 durations, including days and missing values. Preserve unknown duration as
  `None`. Map omitted IDs to unavailable results.
- [x] Preserve [local matching](src/radio/search.rs) and the queue-only fallback in
  [commands.rs](src/commands.rs). Use
  [search.list](https://developers.google.com/youtube/data/reference/rest/v3/search/list) for
  at most ten video suggestions. Keep the displayed ID bound to the [picker](src/bot/list.rs).
  A single suggestion still needs selection. Review attribution, order and display rules
  before applying the existing YouTube ranking.
- [x] Use a small in-memory cache for repeated queries where permitted. Key by query and
  search options. Count calls actually sent, including failures, separately from cache hits.
  Persist just the daily tally and reset date across restarts. Treat the provider's quota
  response as authoritative. Show a busy message for transient limits and the daily message
  only for exhausted search quota.

**Exit** — replay the quota example above. Simulate two listeners requesting different
searches with one call left. Restart, then advance the clock through Pacific midnight,
including daylight saving changes. Verify call 101 is withheld, local matches and pasted links
still work, the queue keeps playing and search resumes after reset.

### 4. Make playlist refresh safe and efficient

The [injected adapter](src/youtube/playlist.rs) and [API snapshot](src/media/api_cache.rs)
passed the [offline tests and refresh benchmark](YOUTUBE_STAGE_4_RESULTS.md).
The offline message sink discards rendered API output. Live Discord retention
and deletion during downtime remain open, so the last item stays unchecked.

- [x] Read
  [playlist items](https://developers.google.com/youtube/data/reference/rest/v3/playlistItems/list)
  in pages of 50. Batch unique detail IDs in groups of 50, join by ID and restore source
  order. Count raw rows before filtering unavailable entries or applying rotation
  deduplication. Fetch music and spots concurrently within the shared limit.
- [x] Reject repeated page tokens, missing pages, conflicting totals, duplicate playlist item
  IDs and ambiguous empty responses. A video may legitimately appear twice. Confirm an empty
  supported playlist against its
  [item count](https://developers.google.com/youtube/data/reference/rest/v3/playlists) before
  clearing saved entries. An inaccessible list must never erase a good one.
- [x] Extend [cache.rs](src/media/cache.rs) and [Station::load](src/bot.rs) with a separate
  versioned snapshot per station, provider and source pair. Keep v2 separate for rollback.
  Timestamp fresh data, publish both lists atomically and prevent older concurrent writers
  from overwriting newer results. Never persist media bytes, stream URLs, credentials or
  session additions.
- [ ] Refresh or delete public API data within the
  [30-day limit](https://developers.google.com/youtube/terms/developer-policies). Cover disk,
  memory, picker state and retained Discord output. Never extend freshness on failure. Keep
  still-valid data during outages. On a cold start without usable remote data, offer local
  playback with a visible warning. Explicit refresh and `check --force` must report failure.

**Exit** — extend [playlist_cache.rs](tests/playlist_cache.rs) for 0, 1, 50, 51 and 1,000
rows, private entries, missing details, interrupted writes, expiry, read-only storage and a
failed second list. Verify byte-identical preservation of valid snapshots on failure. Test
additive `.update`, replacement via `.update force`, session entries and pending requests
across both.

### 5. Stream authorized audio in Rust

The checks below cover the [generated loopback fixture](YOUTUBE_STAGE_5_RESULTS.md)
only. The station and fake voice sink exercised exact recordings and scripted
faults. All 1,008 timed Rust starts succeeded. Rotation send p95 fell 8.9%
against a curl audio stub.
Skip next-source preparation because opening did not dominate gaps. Live
qualification and the release scorecard remain open.

- [x] Open the selected source just before playback. Feed a bounded byte stream to FFmpeg's
  pipe input. Keep the local file path separate, 48 kHz stereo PCM, 20 ms Opus frames and DAVE
  checks. Pause must stop upstream reads once buffers fill. Never buffer a whole track.
- [ ] If source opening dominates measured gaps, test preparing one next source using
  [Radio::preview](src/radio.rs) where permitted. Prepare only connection or source metadata.
  Recheck the selected ID before use. Discard obsolete work on a queue change, shuffle, skip,
  loop change or leave. Keep this optimization only if it improves gaps without extra playback
  failures or wasted quota.
- [x] Give the playback task ownership of the producer, decoder and diagnostic drain. Cancel
  and reap them on skip, leave, voice loss and shutdown. Distinguish genuine end of stream
  from a truncated body, stalled source, empty audio and decoder failure.
- [x] Preserve the [startup retry](src/stream.rs) and [station recovery](src/bot.rs) rules.
  Allow one transient retry after two seconds only before any audio is sent. Never restart a
  partially heard song. Skip unavailable tracks, respect rate limits and retain the
  internal-error stop. Keep commercial credit tied to actual audio sent.

**Exit** — decode known fixtures to the expected frame count. Inject failures before and after
the first send, pause during a stall and cancel during backoff. Confirm zero replay, missed
queue entries, orphan tasks or extra commercial credit. Verify audible playback with a
listener in an authorized test channel before promotion.

### 6. Qualify on the target container and retire the CLI

- [x] Compare the real yt-dlp executable on generated loopback audio with
  the injected Rust path on the host. [Stage 6](YOUTUBE_STAGE_6_RESULTS.md)
  verified exact PCM and 100 samples per fixture on both paths. Rotation
  first-send p95 fell 63.9%, but local first-send p95 rose 10.93 ms.
  The strict no-regression check failed. These data exclude live resolution.
- [x] Exercise the one-station soak driver locally. A six-minute smoke
  run completed 1,509 healthy starts plus scripted faults. The 24-hour
  resource check remains open.
- [ ] Run the scorecard below on the target container when available. Use an isolated test
  station and separate credentials. Compare providers on the same permitted inputs. Avoid
  duplicating live search or audio traffic for measurement.
- [x] Rehearse rollback in isolation. The [rehearsal](YOUTUBE_STAGE_6_RESULTS.md#rollback-rehearsal)
  restored Stage 4 and Stage 5 executables, disposable configurations and
  matching v2 snapshots with v3 preserved.
- [ ] Keep the previous release, configuration and compatible snapshot
  available. Switch the single station when its queue is empty and
  playback has stopped. [run.sh](run.sh) can keep an unchanged binary running after a config
  edit, so verify the active provider after a controlled restart. Restarts clear in-memory
  queues.
- [ ] Roll back on a wrong recording, corrupt snapshot, leaked data, unresponsive controls or
  failed performance gate. Only after qualification remove the CLI adapters, stderr parsing,
  venv and JavaScript setup instructions, and obsolete test stubs. Update
  [setup and diagnostics](README.md), [example config](radio.example.json) and
  [launcher tests](tests/launcher.sh). Leave operator-owned installations and files alone.

**Exit** — run the full agreed feature matrix on a clean image with no extractor or JavaScript
runtime. Verify local-only operation offline and demonstrate rollback. Record any remaining
coverage gaps explicitly.

## Release scorecard

These are proposed acceptance targets. Validate them against Stage 0 before promotion. The
existing local measurement was **309 ms median** for 15 fresh yt-dlp processes reading
synthetic metadata after warm-up. It excludes network and audio work and says nothing about
the new container's speed.

| Test | Proposed pass condition |
| --- | --- |
| Warm lookup in a 1,000-track station | p95 under 10 ms, zero HTTP requests and zero child processes for metadata |
| Uncached direct lookup | At least 25% lower p95 than the CLI on the same local fixture, including process startup |
| Search and refresh | One search call per distinct remote miss, none on a cache hit. A 1,000-song plus 50-spot fixture takes 21 full item pages and at most 21 detail batches, excluding explicit validation reads. |
| Start and track transition | Report first decoded frame and first sent frame separately. At least 20% lower p95 selection-to-first-send on an already connected test sink. No regression in p95 rotation gap or local playback. |
| Controls under load | p95 under 100 ms from command admission to local control dispatch during a stalled refresh. Release cancelled media resources within 2 seconds. Measure Discord acknowledgement separately. |
| Reliability | 1,000 healthy fixture starts with no unexpected failures. Every injected failure ends in the intended state. Zero wrong tracks, replay, stale reconnects or partial cache commits. |
| Resource use | Run one simulated station for 24 hours with continuous rotation, bursts of requests, playlist refreshes and source failures. Report peak memory and CPU for the whole process tree. No sustained growth in memory, tasks, children or descriptors after warm-up. Verify pause buffers stay bounded. |

Run release builds on the same hardware and limits. Alternate baseline and candidate runs,
separate cold and warm samples, and use at least 100 samples per timed fixture. Record p50,
p95, failures and timeouts alongside CPU and memory. Compare successful timings only with
equal or better success rates. Keep live observations separate from deterministic tests. Never
log keys, signed URLs, raw queries or private playlist contents in benchmark reports.

**Starting checks** — `cargo test --locked --offline` passed 65 unit and 5 integration tests
at the baseline on Fedora with Rust 1.100.1. One live speech test was ignored. For each
implementation stage run the locked suite, formatting and Clippy. Use `bash tests/launcher.sh`
for launcher and release changes. Keep network and Discord tests opt-in.
