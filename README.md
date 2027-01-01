# bzradio

The Rust bot plays local audio and YouTube links in Discord voice channels.
It uses Discord's DAVE encryption and keeps an editable player in one
configured text channel per server.

## Start the station

On a configured server with the checkout in `~/bzradio`, log in as the
account that runs the bot and run this from the SSH prompt.

```sh
~/bzradio/run.sh
```

Wait for the launcher to say you can log out, then type `exit`. The bot runs
in a detached tmux session named `bzradio`. After a new start, use `.radio`
in Discord to start playback.

The same command updates a running bot. It fast-forwards `main`, builds the
release with locked dependencies and restarts only if the executable or
command mode changed. A restart interrupts playback and clears queued requests.
An unchanged build keeps playing. A failed update or build leaves the old
process running. The launcher refuses to overwrite local changes, start a
duplicate or stop an unrelated tmux session.

**Upgrading from the old launcher** takes one manual step. Stop the old bot
with Ctrl+C and wait for it to exit. If you started it in a tmux shell, close
that shell with `exit` to free the session name. At the original SSH prompt run
`git -C ~/bzradio pull --ff-only && ~/bzradio/run.sh` once.

- To see the console, use `tmux attach -t bzradio`. Press Ctrl+B, release both
  keys, then press D to detach. Press Ctrl+C only to stop the bot.
- Use `~/bzradio/run.sh --mentions` if another bot owns the command prefix.
  The launcher preserves that mode when updating a running instance.
- Use `~/bzradio/run.sh --foreground` for interactive troubleshooting with
  the bot stopped. Add `--mentions` after `--foreground` if needed.
- Builds default to two parallel jobs. Use `CARGO_BUILD_JOBS=1 ~/bzradio/run.sh`
  on a small server.

## First-time setup

Clone the repository into `~/bzradio` using an account that can fetch from
GitHub. The launcher uses Bash, `flock` (util-linux), `pgrep` (procps) and
tmux. Install tmux on Ubuntu with `sudo apt install tmux`.

1. Install Rust 1.88 or newer, Cargo, a C compiler, CMake, FFmpeg and ffprobe.
   For YouTube, install a current [yt-dlp](https://github.com/yt-dlp/yt-dlp)
   with its matching EJS package and a supported Node.js or Deno runtime.
   The bot prefers `.yt-dlp/venv/bin/yt-dlp` and otherwise uses PATH.
   It ignores user yt-dlp configuration. To reproduce the tested installation,
   run `python3 -m venv .yt-dlp/venv` and then
   `.yt-dlp/venv/bin/python -m pip install 'yt-dlp[default]==2026.12.12'`.
   Run `cargo test --locked public_speech_stream -- --ignored --nocapture`
   to check the YouTube and FFmpeg pipeline with a public speech clip.
   This optional network test does not connect to Discord or save a media file.
2. In the [Discord Developer Portal](https://discord.com/developers/applications),
   enable **Bot → Privileged Gateway Intents → Message Content Intent** for
   prefix commands. Grant View Channel, Send Messages and Embed Links in the
   command channel and View Channel, Connect and Speak in voice.
   Grant Attach Files in the command channel for the record thumbnail on `.list`.
3. Keep the bot token alone in `.discord-token` with permissions `0600`.
   Copy [radio.example.json](radio.example.json) to `radio.json` if you
   don't already have a config. Replace the server and command channel IDs.
   Both private files are ignored by Git. Launch from the repo root.
4. Put audio you have permission to play directly in `library/`. Put optional
   station spots in `library/commercials/`. Accepted extensions are MP3,
   FLAC, Ogg, Opus, WAV, AAC, M4A, WebM and MP4. The scanner reads title and
   artist tags from the container, then the first audio stream, regardless
   of tag capitalization. Missing titles use the filename. Chat cannot supply
   a file path.

Optional local checks before starting the station:

```sh
cargo test --locked
bash tests/launcher.sh
cargo run --locked -- check
```

In mention mode, use direct mentions such as `@bz radio 2 help`. Select the
actual bot in Discord's mention picker. Run one instance per token.

## Commands

Join a regular voice channel, then use `.radio` in the configured text channel.
If loading a playlist, looking up a track or joining voice takes over a second,
the bot posts a temporary status with the server's `:loading:` emoji (or ⏳).
It deletes that message when the operation finishes, even if it fails.
The progress bar shows the same emoji while a track loads, then switches to
▶︎ during playback or ⏸︎ when paused.
For a running player, join its channel to pause, resume, skip or disconnect.

Songs keep advancing during library scans, playlist updates and track lookups.
You can still pause, resume with `.play`, skip or leave. Queue and playlist
edits wait their turn. Leaving cancels pending playback starts, so a slow
lookup cannot bring the bot back into voice.

During `.radio`, unavailable tracks are skipped even if several fail in a row.
For YouTube timeouts, HTTP 403 or an unclassified load error, the bot tries
once more after two seconds if no audio has played. Private or unavailable
videos skip without a retry. A song that fails midway never restarts as a retry.

After three consecutive failed tracks the bot waits two seconds before the
next one. The delay doubles up to 30 seconds and resets after a successful
track. YouTube rate limits trigger a 30-second wait immediately. You can still
use `.next` or `.leave` during a wait. A lost voice connection or three
consecutive internal playback errors can still stop playback.

| Command | Behavior |
| --- | --- |
| `.play <title or YouTube URL>` or `.p` | Play immediately. A single request ends after queued requests unless radio or repeat is active. |
| `.play` | Resume, start the request queue, or start the loaded library. |
| `.radio` | Start continuous rotation. Shuffle when loading the station for the first time. Play waiting requests before rotation songs. |
| `.pause` or `.stop` | Pause in place, as in the TypeScript bot. |
| `.leave` or `.disconnect` | Stop playback and wait for Discord to confirm the disconnect. Retry if confirmation fails. |
| `.queue <title, number or URL>` or `.q` | Queue a direct match or choose a suggestion from the dropdown. Numbers use the offsets from `.list`. |
| `.next [N]` or `.n`, `.back [N]` or `.b` | Skip or jump through the playlist. Plain next consumes a queued request first. |
| `.loop`, `.shuffle` | Toggle repeat or randomize the playlist while retaining the current song. |
| `.list` | Browse up to 25 rotation songs in the On Air embed, ten per page. Pick a song from the dropdown to queue it. |
| `.find <query>` | Search the music library by artist and title, then queue a result from the dropdown. |
| `.listq` | Browse waiting requests, oldest first, ten per page. The compact embed shows the queue count and the current track during playback. |
| `.update` | Rescan local files, fetch both configured YouTube lists and add new songs to the current rotation. |
| `.update force` | Fetch both lists from scratch and rebuild the rotation, including title changes and removals. |
| `.add <URL>`, `.playlist <playlist ID or URL>` or `.pl` | Add a YouTube video or playlist for this session. |
| `.clear`, `.clearp`, `.clearq` | Show clearing options, clear the playlist or clear requests. Files are never deleted. |
| `.comrate N` | Insert a shuffled commercial after N rotation songs. A song counts once it sends audio, even if skipped later. Zero disables commercials. |
| `.player`, `.link`, `.setps <symbol>` or `.setprogsymbol` | Repost the player, show the public link or change the marker. |
| `.help`, `.ping` | Show commands or report message latency. |

Using `.queue`, `.add` or `.playlist` before the first `.radio` keeps your
requests and session additions alongside the configured songs and commercials.
Use `.play` to start just the queue from idle.

If no playlist is loaded, `.list` and `.find` load and shuffle the library
without joining voice. During playback the `.list` header shows the current
track when you open the list or change pages.

`.find` ranks exact titles and artists first. It accepts reordered words,
partial names, missing accents and common typos. For example, `.find CHVCHES`
finds CHVRCHES and `.find peg stely dan` finds Peg by Steely Dan. You can
combine a compact artist name with title words in either order, as in
`.find DaftPunk Time` or `.find Time DaftPunk`. Short names and numbers use
stricter matching. Search shows the best 100 results, ten per page.

`.q` queues a YouTube link, a rotation number or one unambiguous library match
immediately. For multiple matches it shows up to 100 choices, ten per page.
If there is no direct match, it tries the same fuzzy library search as `.find`.
When that also comes up empty and YouTube is enabled, it searches YouTube for
music, removes duplicate video IDs and ranks up to ten suggestions by title,
artist and music clues such as “Official Audio”.

For example, try `.q mr indianapolis`. Click a YouTube title to open the video
or use **Queue a song** to request it. Even a single fuzzy or YouTube search
result waits for your selection. A selected video joins the request queue
without being added to the rotation.

**Previous** and **Next** edit the same message for everyone. On `.list`,
`.find` and `.q` the song order stays fixed for that message. The dropdown
queues the exact song shown and confirms it privately. Typed `.q N` always
counts from the current rotation position. Each server keeps the last eight
lists, searches and suggestion messages interactive until the bot restarts.

`.listq` is read-only and works without loading a playlist or joining voice.
It skips the vinyl image and dropdown. Position 01 is the oldest waiting
request. Changing pages refreshes the queue and current track. If the page
you requested no longer exists, the bot shows the last available page.
With ten or fewer requests, run `.listq` again to refresh the view. Only
longer queues have page buttons. Each server remembers the last eight
multi-page queue views separately until restart.

During playback the bot edits the same player every three seconds. When a
track starts, it reuses the player if it is still the last message in the
channel. If newer messages are below it, the bot posts a fresh player at the
bottom and marks the old one as previously played. The 40-position bar clamps
at the last position. Unknown durations display `--:--`. Requests, shuffle
order, loop mode and command changes live in memory. The library and config
survive a restart.

## Measuring search demand

Each remote queue search attempt, including an empty or failed search,
increments one count in `.search-demand/YYYY-MM-DD` using Pacific time.
Install system `tzdata` for the America/Los_Angeles rules. There are no
queries, user IDs or credentials in these files. The counts survive restarts.
A storage or timezone error logs a warning and leaves search available.

After a typical week, substitute the seven completed Pacific dates below.
The first line is the busiest day. A missing file means zero only if the
bot ran and the counter was healthy throughout that day.

```bash
for day in 2027-01-{04..10}; do
    file=".search-demand/$day"
    count=0
    if test -f "$file"; then read -r count < "$file"; fi
    printf '%s %s\n' "$count" "$day"
done | sort -nr
```

Compare the peak with the proposed official API budget of 100 searches
per project per day, assuming one page per attempt and no retries. The
current yt-dlp path consumes zero official API calls and has no such cap.

## YouTube provider and URL lookups

`library.provider` defaults to `"yt-dlp"` when omitted. This is the only
supported provider for metadata and audio. Unknown values fail configuration
loading. For a local-only station, set `library.youtube` to `false` and leave
both playlist fields null or absent. Local files need FFmpeg and ffprobe.
No YouTube key, client or extractor is required.

With YouTube enabled, `.play`, `.q` and `.add` share recent metadata for
the exact, case-sensitive video ID. Watch, mobile, Shorts and share links
can all identify the same recording. Each station retains up to 4,096
recent metadata rows in memory from successful video, search and playlist
fetches. They expire one hour after the fetch began. Reusing a row never
extends its lifetime. A successful refresh replaces the lookup data with
the freshly fetched music and commercials, even when plain `.update`
leaves an older title in rotation. A failed refresh leaves the previous
data and its original expiry intact. `.clearp` clears this lookup data.

Disk snapshots have no fetch time and cannot seed fresh URL lookups.
Playback always opens the audio separately. A video can become unavailable
even when its title is cached. See the [offline measurements](YOUTUBE_RESULTS.md).

## Playlist cache

The first library load saves the configured YouTube music and commercial
listings together in `.playlist-cache/`, one file per server. Later loads,
including after a restart or `.clearp`, reuse the saved metadata until you
update it. Changing either playlist ID or losing the cache triggers a fresh
fetch. Local files are scanned separately. Audio, stream URLs, queued requests
and session additions from `.add` or `.playlist` are never saved to disk.

The first load after upgrading from a v1 cache fetches both configured lists
again. Older files lack the information needed to exclude private videos.
The new v2 cache omits those entries and leaves the old files untouched.

After editing a playlist on YouTube, use **`.update force`**. This refreshes
the disk cache and replaces the configured tracks in memory. The current track
can finish, and requests and session additions stay in place. Plain `.update`
also refreshes the cache and commercials, but only adds songs to the running
rotation. A confirmed empty playlist clears its saved entries. If either
fetch fails or returns incomplete metadata, the bot keeps the previous lists.

For a server without a running bot, `cargo run --locked -- check` can prepare
the cache before the first request. Use `cargo run --locked -- check --force`
to rebuild it from the terminal. The terminal command does not change an
already running player's in-memory rotation.

Optional `playlist` and `commercials` fields accept YouTube playlist IDs
or HTTPS links for authorized material. The original IDs are in [`guild.ts`](https://github.com/Sir-Irk/bzradio/blob/832a6d427c80d7f9db5526444db4f2b473e01479/guild.ts). Neither
playlist is loaded by default. YouTube availability depends on the video,
the host network and the extractor. The bot streams through FFmpeg without
saving downloads or loading a whole song into memory.

## Where to read the code

- [commands.rs](src/commands.rs) handles commands. Follow `play` into
  [bot.rs](src/bot.rs) to see the voice session and player updates.
- [worker.rs](src/bot/worker.rs) handles track endings, player refreshes and
  voice controls while the server waits for media metadata.
- [list.rs](src/bot/list.rs) shares the On Air layout and button handling
  with the [request queue](src/bot/list/queue.rs) and handles song pickers
  for the rotation and search results.
- [search.rs](src/radio/search.rs) normalizes titles and artists and ranks
  library matches for `.find`.
- [radio.rs](src/radio.rs) handles requests, rotation and commercials.
  A Rust `VecDeque` handles the queue operations you might implement with
  a ring buffer in C. An `Option<usize>` represents an unset cursor without
  reserving a sentinel index.
- [media.rs](src/media.rs) scans files and resolves YouTube metadata.
  [stream.rs](src/stream.rs) converts PCM to 20 ms Opus frames. Each server
  owns one command worker and hands audio to a separate task.
- [display.rs](src/display.rs) formats elapsed time and the progress bar.

## One-shot voice diagnostic

Use a separate Discord application and a regular voice channel with a listener.
The Rust program never reads the original bot's `config.json`.

1. Create a test application in the [Developer Portal](https://discord.com/developers/applications).
   Under **Installation → Guild Install**, include `bot` with **View Channels**,
   **Connect** and **Speak** (3146752). Use the install link to add it to the
   test server. Check channel overrides if the room is private.
2. Save only that application's bot token in `.discord-token` at the repo root.
   Keep the file private with `chmod 600 .discord-token`. Git ignores it.
3. Enable **User Settings → Advanced → Developer Mode** in Discord.
   Right-click the server and voice channel to copy their IDs.
4. Join the channel to listen. You can mute your mic. The bot joins self-deafened.

Use Rust 1.88 or newer, Cargo, a C compiler and CMake for libopus.
FFmpeg is only needed to make the sample file. Run from the repo root.

```sh
cargo test --locked
ffmpeg -f lavfi -i 'sine=frequency=440:sample_rate=48000:duration=4' \
  -af 'volume=0.5,afade=t=in:d=0.1,afade=t=out:st=3.8:d=0.2' \
  -ac 2 -c:a pcm_s16le voice-test.wav
cargo run --locked -- SERVER_ID VOICE_CHANNEL_ID voice-test.wav
```

Replace both IDs with decimal numbers. Skip FFmpeg if the file already exists.
This diagnostic accepts up to ten seconds of 48 kHz, stereo, signed 16-bit PCM WAV.
It encodes the clip before connecting so file errors stay local.

**Pass criteria** — The test bot appears in the intended channel, reports a
nonzero DAVE version and a transport mode, sends 200 audio frames for this
sample, and leaves. A listener must hear the four-second tone. A successful
UDP send alone cannot tell us what the listener heard.

The [Discord voice protocol](https://docs.discord.com/developers/topics/voice-connections)
has two encryption layers. The transport protects the link to Discord. DAVE
protects the audio between participants. The test waits up to 30 seconds for
the group keys. It refuses a transport-only session, including a Stage channel.

## Reading the code from C

Start with [audio.rs](src/audio.rs). One frame contains 960 samples per channel.
The local array `[i16; 1920]` is like `int16_t stereo[1920]`. A slice
`&[i16]` carries the length along with the pointer. The final short slice
is copied into a zero-filled array so the encoder always sees a whole frame.

Then follow [main.rs](src/main.rs) from `main` to `run` to `play`.

- `Vec<VoiceOpusFrame>` owns the allocation. Passing `&frames` to a function
  taking `&[VoiceOpusFrame]` lends it a read-only view. There is no matching
  `free` to remember.
- `Result<T, E>` holds either a value or an error. The `?` operator returns
  early on error. Look at how `run` saves the playback result until it has
  called `close`. Dropping memory is automatic, but an async disconnect
  still needs an explicit `.await`.
- `tokio::select!` lets the Discord gateway and the test make progress together.
  While the test waits for a join confirmation, the gateway can receive it.

## First feature — time display

Start with `format_duration` in [src/display.rs](src/display.rs). It ports
`make_duration_str` from [`index.ts`](https://github.com/Sir-Irk/bzradio/blob/832a6d427c80d7f9db5526444db4f2b473e01479/index.ts#L84). The terminal diagnostic and Discord player both show elapsed and total time.
The test counts encoded frames, including any final zero padding, and excludes
the five silent packets sent at disconnect.

In C you might take a millisecond count, an output buffer and its capacity,
then call `snprintf`. Here the caller constructs a `Duration`, which makes
the choice of milliseconds or seconds explicit. The function takes a copy.
`as_secs()` drops the fractional part, so the division and remainder work
just like unsigned integer arithmetic in C.

The final `format!` expression builds an owned `String`. The `02` requests
zero padding to a minimum of two digits. The function returns that expression
because it has no trailing semicolon. The caller owns the string and Rust frees
its storage when the owner goes out of scope.

Run just this example's tests with `cargo test --locked display`. No login
or audio device is involved.
