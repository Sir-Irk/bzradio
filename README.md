# bzradio

The Rust bot plays local audio and YouTube links in Discord voice channels.
It uses Discord's DAVE encryption and keeps an editable player in one
configured text channel per server.

## Run the station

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
3. Keep the bot token alone in `.discord-token` with permissions `0600`.
   Copy [radio.example.json](radio.example.json) to `radio.json` if you
   don't already have a config. Replace the server and command channel IDs.
   Both private files are ignored by Git. Launch from the repo root.
4. Put audio you have permission to play directly in `library/`. Put optional
   station spots in `library/commercials/`. Accepted extensions are MP3,
   FLAC, Ogg, Opus, WAV, AAC, M4A, WebM and MP4. The scanner reads title and
   artist tags and falls back to the filename. Chat cannot supply a file path.

```sh
cargo test --locked
cargo run --locked -- check
cargo run --locked -- serve
```

While another bot owns the prefix, use `cargo run --locked -- serve --mentions`.
This only accepts direct mentions such as `@bz radio 2 help`. Select the actual
bot in Discord's mention picker. Run one instance per token. Press Ctrl+C to
stop the foreground process.

## Commands

Join a regular voice channel, then use the configured text channel. Try
`.play Voice test` with the sample installed on this machine. Playback follows
the caller into voice. For a running player, join its channel to pause, resume,
skip or disconnect.

| Command | Behavior |
| --- | --- |
| `.play <title or YouTube URL>` or `.p` | Play immediately. A single request ends after queued requests unless radio or repeat is active. |
| `.play` | Resume, start the request queue, or start the loaded library. |
| `.radio` | Start continuous rotation. Shuffle on first load. |
| `.pause` or `.stop` | Pause in place, as in the TypeScript bot. |
| `.leave` or `.disconnect` | Stop and leave voice. |
| `.queue <title, number or URL>` or `.q` | Append a request. Numbers use the offsets from `.list`. Unmatched titles can search YouTube when enabled. |
| `.next [N]` or `.n`, `.back [N]` or `.b` | Skip or jump through the playlist. Plain next consumes a queued request first. |
| `.loop`, `.shuffle` | Toggle repeat or randomize the playlist while retaining the current song. |
| `.find <query>`, `.list`, `.listp`, `.listq` | Search the loaded playlist by title or artist, or show upcoming, previous or queued tracks. |
| `.update` | Scan the configured library and add new tracks without starting playback. |
| `.add <URL>`, `.playlist <playlist ID or URL>` or `.pl` | Add a YouTube video or playlist for this session. |
| `.clear`, `.clearp`, `.clearq` | Show clearing options, clear the playlist or clear requests. Files are never deleted. |
| `.comrate N` | Insert a shuffled commercial after N rotation songs. Zero disables commercials. |
| `.player`, `.link`, `.setps <symbol>` or `.setprogsymbol` | Repost the player, show the public link or change the marker. |
| `.help`, `.ping` | Show commands or report message latency. |

During playback the bot edits the same player every three seconds. When a
track starts, it reuses the player if it is still the last message in the
channel. If newer messages are below it, the bot posts a fresh player at the
bottom and marks the old one as previously played. The 40-position bar clamps
at the last position. Unknown durations display `--:--`. Requests, shuffle
order, loop mode and command changes live in memory. The library and config
survive a restart. `.update` adds new items. Use `.clearp` then `.update` to
rebuild the playlist after removing files.

Set `library.youtube` to false for local-only playback. Optional `playlist`
and `commercials` fields accept YouTube playlist IDs or HTTPS links for
authorized material. The original IDs are in [`guild.ts`](https://github.com/Sir-Irk/bzradio/blob/832a6d427c80d7f9db5526444db4f2b473e01479/guild.ts). Neither
playlist is loaded by default. YouTube availability depends on the video,
the host network and the extractor. The bot streams through FFmpeg without
saving downloads or loading a whole song into memory.

## Where to read the code

- [commands.rs](src/commands.rs) handles commands. Follow `play` into
  [bot.rs](src/bot.rs) to see the voice session and player updates.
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
