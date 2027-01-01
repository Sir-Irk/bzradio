# Stage 4 · Playlist refresh

Local `work/youtube-stage-4` from `165be37`. Only yt-dlp is selectable.
The API path requires explicit test injection. No live API, Discord, station
data or credentials were used. Playback and its startup retry are unchanged.

## Refresh and recovery

- [One refresh](src/youtube/playlist.rs) runs both listings concurrently,
  validates contiguous zero-based positions, stable totals, unique item IDs
  and terminal tokens, then joins unique details by exact video ID. It restores
  repeats before rotation deduplication. One 90 s HTTP operation covers both
  lists, confirmations, details, admission, waits and one transient retry.
  Limits remain two active reads, eight outstanding, 64 logical pages and
  512 KiB per response. Failure or shutdown drops sibling futures.
- An absent source costs nothing. A zero-row response needs a second read
  returning one matching public or unlisted playlist with zero videos.
  Nonempty but unusable, inaccessible, incomplete or ambiguous lists fail
  the pair. Ordinary loads prefer valid saved data, then offer local songs
  with a warning on failure. Explicit updates and forced checks report errors.
- [API v3](src/media/api_cache.rs) stores guild, provider, exact source IDs,
  generation, original fetch start and ordered video IDs, titles, channels
  and durations. No disk hit seeds the one-hour, 4,096-row lookup cache.
  Query hits retain the original five-minute deadline. CLI v2 stays separate.
  Directory locking and a metadata-free sequence file order writers even
  within one second. The writer syncs a temporary file, checks cancellation
  and renames the pair. Rename is the commit point. A subsequent directory
  sync failure warns. Power loss during commit was not tested.
- Track clones retain their original times through additive updates, sessions,
  requests, commercials and pickers. At 30 days access expires, including
  during outages. The worker checks memory on events and three-second idle
  ticks. Disk cleanup runs at load, worker startup and every minute.
  Periodic sweeps retire memory up to four seconds early and disk up to
  65 seconds early. Downtime, long stalls or unwritable storage can still
  delay physical deletion.
  The injected message sink validates and discards bodies, including player,
  list, queue, reply and selection output. It sends no API metadata to Discord.
  Live message edits, archived players, old or ephemeral replies, missing
  permissions, failed deletes and restart reconciliation remain unqualified.

## Public documentation review

[playlistItems.list](https://developers.google.com/youtube/data/reference/rest/v3/playlistItems/list)
allows 50 rows and warns that unsupported lists can appear empty.
[Item positions and IDs](https://developers.google.com/youtube/data/reference/rest/v3/playlistItems)
do not establish isolation from edits during pagination. Restrict empty
acceptance to ordinary `PL` IDs as a conservative fixture rule. The prefix
alone does not prove support. Verify with [playlists.list](https://developers.google.com/youtube/data/reference/rest/v3/playlists/list)
and [contentDetails.itemCount](https://developers.google.com/youtube/data/reference/rest/v3/playlists).
[videos.list](https://developers.google.com/youtube/data/reference/rest/v3/videos/list)
accepts 50 IDs and may omit inaccessible videos. Processed public or unlisted
metadata cannot guarantee regional availability or playback. The three
list methods cost one general unit per call under the [default quotas](https://developers.google.com/youtube/data/determine_quota_cost).
Search has a separate allowance.

[Developer policies III.C, E and F](https://developers.google.com/youtube/terms/developer-policies)
limit storage of non-authorized data, restrict modifying search results
and require clear sourcing. Review filtering, mixed local displays,
[linked branding](https://developers.google.com/youtube/terms/branding-guidelines),
persistent output and deletion during downtime before any rollout.
This review and synthetic responses establish no right to deliver audio.

## Release fixtures

Fedora 44, Ryzen 5 5600X, Rust 1.100.1. Nearest-rank p50 / p95 in milliseconds,
100 samples per fixture. Builds were separate from timed runs. All Rust
fixtures used 127.0.0.1, zero children, zero failures and zero timeouts.
CPU and peak RSS include the fixture server.

| [Playlist benchmark](src/bot/worker/tests/http/playlist.rs) | p50 | p95 | HTTP per sample |
| --- | ---: | ---: | --- |
| Cold, 1,000 songs + 50 spots | 14.056 | 16.126 | 21 item pages + 21 detail batches |
| Saved pair | 0.587 | 0.689 | 0 |
| Warm exact ID | 0.02910 | 0.04004 | 0 |
| Pause during refresh | 0.01103 | 0.03433 | 0 extra |
| Resume | 0.02272 | 0.03480 | 0 extra |
| Shutdown to both sockets closed and permits free | 0.07445 | 0.10917 | 2 stalled |

Cold runs start without a snapshot and include serialization and publication
on tmpfs. The server closes each page connection. Zero search or count
reads for these nonempty lists. Each confirmed empty adds one validation
read in the boundary tests. Total 4,400 HTTP calls, 1.40 CPU seconds and
13,820 KiB peak RSS. Slowest release 0.12169 ms. Controls stop at local
dispatch and exclude Discord acknowledgement.

| [Other loopback runs](src/bot/worker/tests/http.rs) | p50 / p95 ms | HTTP total |
| --- | --- | ---: |
| Direct, warm ID | 0.07389 / 0.08435, 0.02956 / 0.03359 | 100, 0 |
| Query miss, hit | 0.15744 / 0.23591, 0.00295 / 0.00404 | 200, 0 |
| Lookup stall pause, resume, release | 0.01758 / 0.02036, 0.00477 / 0.00623, 0.03648 / 0.04433 | 100 |
| Fresh TCP, pooled | 0.13882 / 0.17900, 0.03055 / 0.04024 | 100, 101 |
| Transport stall pause, resume, release | 0.01984 / 0.02597, 0.00413 / 0.00631, 0.05754 / 0.07963 | 200 |

Adapter including 1,000 primers used 1,400 HTTP calls, 0.09 CPU seconds and
12,668 KiB peak RSS. Transport used 401 calls, 0.03 CPU seconds and
10,788 KiB peak RSS. The 300-command replay still dispatched 20 searches.

### CLI station

Generated tone, fake voice sink, 100 successful samples each, zero timeouts.
First PCM and first successful send share the same start. Setup included,
406 HTTP calls, 67.945 CPU seconds, 123.04 MiB sampled peak process-tree RSS
and 28 peak descriptors. Python server and monitor excluded.

| Fixture | p50 / p95 ms | HTTP | Process starts |
| --- | --- | ---: | --- |
| Cold URL metadata | 7.790 / 8.390 | 100 | 100 stubs |
| Warm URL metadata | 0.03476 / 0.04975 | 0 | 0 |
| Real yt-dlp with synthetic JSON | 320.36 / 351.18 | 0 | 100 CLI + 100 FFmpeg probes |
| Cold first PCM, first send | 86.97 / 93.84, 88.26 / 95.12 | 100 audio | 100 producers + 100 decoders |
| Warm first PCM, first send | 80.34 / 83.63, 81.73 / 84.88 | 100 audio | 100 + 100 |
| Rotation first PCM, first send | 79.10 / 82.53, 80.43 / 83.92 | 101 audio | 101 + 101 with primer |
| Rotation gap | 185.95 / 189.37 | Same | Same |
| Local first PCM, first send | 80.30 / 84.58, 81.64 / 85.89 | 0 | 100 decoders |
| Loop dispatch during stall | 0.00123 / 0.00174 | 1 setup | 1 stub |

### Alternating playback

Four alternating blocks of 25 samples each, 100 per version. Zero failures
or timeouts. Both versions used CLI audio. Each made 124 HTTP calls,
including 20 for setup, and started 104 rotation producers and decoders
with primers plus 100 local decoders.

| p50 / p95 ms | Stage 1 (`5256319`) | Stage 4 |
| --- | --- | --- |
| Local first PCM | 79.82 / 87.56 | 81.56 / 89.80 |
| Local first send | 81.26 / 88.91 | 82.67 / 91.07 |
| Rotation first PCM | 79.58 / 84.99 | 79.81 / 84.24 |
| Rotation first send | 80.87 / 86.19 | 81.00 / 85.39 |
| Rotation gap | 186.32 / 191.74 | 186.44 / 190.48 |
| Loop dispatch | 0.00147 / 0.00261 | 0.00146 / 0.00507 |

Stage 1 / Stage 4 used 18.404 / 18.589 CPU seconds, 76.36 / 77.72 MiB
peak RSS and 24 / 25 peak FDs. Rotation gap p95 fell 1.26 ms, while
local first-send p95 rose 2.16 ms. The Stage 3 gap increase did not repeat.
The no-regression and 20% faster-start gates remain open. These timings
cannot establish cause or predict live behavior.

## Reproduction

Use [offline prerequisites](YOUTUBE_RESULTS.md#reproduction), Linux, system
tzdata, GNU time, cached Cargo dependencies and loopback access. Use matching
Rust 1.88.0 tools in a separate shell with `CARGO_TARGET_DIR=$PWD/target/rust-1.88`.
Host Clippy defaults to 1.87. Repeat tests and release build with system
Rust 1.100.1 and its default target before timing.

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
cargo test --release --locked --bin bzradio --no-run --message-format=json > target/stage4-bench.json
bin=$(python3 -c 'import json; print(next(x["executable"] for x in map(json.loads,open("target/stage4-bench.json")) if x.get("executable")))')
for name in playlist_refresh_benchmark catalog_adapter_benchmark catalog_http_benchmark; do
    /usr/bin/time -v "$bin" "$name" --ignored --nocapture
done
python3 tests/bench/run.py after --samples 100
python3 tests/bench/run.py stage1-vs-after --playback-only --samples 25 --blocks 4
```

Both compilers passed 119 unit and 7 integration tests and built locked
releases. Formatting and strict Clippy passed on 1.88. Live speech stayed
ignored. [Worker tests](src/bot/worker/tests/http/playlist.rs) cover 0, 1,
50, 51 and 1,000 rows, ordered requests, session tracks, commercial playback,
expiry, restart, concurrent writers and byte preservation after failure.
The [CLI tests](tests/playlist_cache.rs) also check rollback and rejection of
HTTP configuration. The CLI timings preceded the final API-only idle cleanup
margin. Live audio authorization, the Pacific demand week, target hardware,
1,000 healthy starts and a 24-hour soak remain open. Stage 5 has not started.
