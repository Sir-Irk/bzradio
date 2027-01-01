//! The command vocabulary from index.ts. Only one worker mutates a server's radio.
mod demand;

use crate::{
    Result,
    bot::{
        PanelUpdate, Player, Request,
        list::{SEARCH_LIMIT, SearchKind},
    },
    display::{format_duration, safe_text},
    media::CachePolicy,
    radio::{Selection, Track},
};
use std::time::{SystemTime, UNIX_EPOCH};

const HELP: &str = "**BzRadio**\n\
`radio` start the library • `play [title or URL]` • `pause` • `leave`\n\
`queue` or `q <title, number or URL>` request a song or pick a suggestion\n\
`next [count]` • `back [count]` • `shuffle` • `loop`\n\
`list` browse rotation and queue a song • `listq` browse requests, oldest first (10 per page)\n\
`find <artist or title>` fuzzy search and queue a match • `player` • `link`\n\
`update` fetch additions • `update force` refetch both lists and apply removals\n\
`add <URL>` • `playlist <ID or URL>` • `clearp` • `clearq`\n\
`comrate <songs between ads, 0 disables>` • `setps <marker>` • `ping`";

fn play_matches<'a>(tracks: impl IntoIterator<Item = &'a Track>) -> String {
    let mut out = String::from("**Matches • try an exact title**");
    let mut count = 0;
    for (i, t) in tracks.into_iter().enumerate() {
        let title = safe_text(&t.title, 120);
        let time = t
            .duration
            .map(format_duration)
            .unwrap_or_else(|| "--:--".into());
        let line = format!("\n{}. {title} · {time}", i + 1);
        if i == 25 || out.encode_utf16().count() + line.encode_utf16().count() > 1950 {
            out.push_str("\n…more results omitted");
            break;
        }
        out.push_str(&line);
        count += 1;
    }
    if count == 0 {
        "No tracks found.".into()
    } else {
        out
    }
}

fn number(s: &str) -> Result<usize> {
    s.parse()
        .map_err(|_| "Use a nonnegative whole number.".into())
}

impl Request {
    pub(crate) fn starts_playback(&self) -> bool {
        matches!(self.command.as_str(), "play" | "p" | "radio")
    }
}

impl Player {
    async fn load_library(&mut self) -> Result<()> {
        let loaded = self
            .load_media("Loading the playlist…", async |station| {
                station.prepare(CachePolicy::PreferCache).await
            })
            .await?;
        self.station.library.current(&loaded)?;
        self.radio.add(loaded.songs);
        self.radio.set_commercials(loaded.spots);
        if loaded.warning {
            self.reply(crate::bot::LOCAL_WARNING).await;
        }
        Ok(())
    }

    async fn update(&mut self, args: &str) -> Result<String> {
        let replace = match args.to_ascii_lowercase().as_str() {
            "" => false,
            "force" | "--force" => true,
            _ => return Err("Use update or update force.".into()),
        };
        let loaded = self
            .load_media("Refreshing the playlists…", async |station| {
                station.prepare(CachePolicy::Fetch).await
            })
            .await
            .map_err(|err| format!("Update failed. Kept the previous playlists. {err}"))?;
        self.station.library.current(&loaded)?;
        let crate::media::Loaded { songs, spots, .. } = loaded;
        let summary = if replace {
            self.radio.replace_library(songs);
            "Rebuilt the playlist.".to_owned()
        } else {
            format!("Added {} tracks.", self.radio.add(songs))
        };
        self.radio.set_commercials(spots);
        Ok(format!(
            "{summary} {} songs and {} commercials loaded.",
            self.radio.songs.len(),
            self.radio.commercials.len()
        ))
    }

    async fn video(&mut self, url: &str) -> Result<Track> {
        self.load_media("Looking up the track…", async |station| {
            station.library.video(url).await
        })
        .await
    }

    // Only queue commands can return None after posting a picker. A suggested
    // song is not a request until a listener chooses it.
    async fn resolve(&mut self, args: &str, queue: bool) -> Result<Option<Track>> {
        if args.is_empty() {
            return Err("Provide a title, list number or YouTube URL.".into());
        }
        if args.contains("://") {
            return self.video(args).await.map(Some);
        }
        if !self.radio.library_loaded() && self.radio.songs.is_empty() {
            self.load_library().await?;
        }
        if queue && let Ok(offset) = args.parse::<usize>() {
            return self
                .radio
                .relative(offset, false)
                .cloned()
                .map(Some)
                .ok_or_else(|| "The playlist is empty.".into());
        }
        let mut matches = self.radio.request_matches(args);
        if let [track] = matches.as_slice() {
            return Ok(Some((*track).clone()));
        }
        if !queue {
            return if matches.is_empty() {
                Err("No match in the playlist.".into())
            } else {
                Err(play_matches(matches).into())
            };
        }

        if matches.is_empty() {
            matches = self.radio.find(args);
        }
        if !matches.is_empty() {
            let total = matches.len();
            let tracks = matches.into_iter().take(SEARCH_LIMIT).cloned().collect();
            self.post_search(args, SearchKind::Library, tracks, total)
                .await?;
        } else if self.station.library.youtube {
            let tracks = self
                .load_media("Searching YouTube…", async |station| {
                    let (result, ()) = tokio::join!(station.library.search(args), demand::record());
                    result
                })
                .await?;
            let total = tracks.len();
            if self.station.library.uses_api() {
                self.post_search("", SearchKind::DataApi, tracks, total)
                    .await?;
            } else {
                self.post_search(args, SearchKind::YouTube, tracks, total)
                    .await?;
            }
        } else {
            return Err("No match in the playlist.".into());
        }
        Ok(None)
    }

    // Only these commands can overtake metadata work. Queue and playlist
    // changes keep their arrival order, including selections from the UI.
    pub(crate) async fn control(&mut self, req: &Request) -> Result<Option<String>> {
        let args = req.args.as_str();
        let cmd = req.command.as_str();
        let response = match cmd {
            "help" => HELP.into(),
            "ping" => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
                format!(
                    "Pong! {} ms",
                    now.saturating_sub(req.id.timestamp() as u128)
                )
            }
            "play" | "p" if args.is_empty() && self.playing() => {
                self.user_channel(req.user).await?;
                self.cancel_starts();
                self.pause(false);
                "Playing.".into()
            }
            "pause" | "stop" => {
                self.user_channel(req.user).await?;
                if self.pause(true) {
                    self.cancel_starts();
                    "Paused. Use play to resume.".into()
                } else {
                    "Nothing playing.".into()
                }
            }
            "leave" | "disconnect" => {
                self.user_channel(req.user).await?;
                self.cancel_starts();
                if self.leave().await? {
                    "Left voice.".into()
                } else {
                    "Already disconnected from voice.".into()
                }
            }
            "next" | "n" | "back" | "b" => {
                if !self.playing() {
                    return Err("Start playback first.".into());
                }
                self.user_channel(req.user).await?;
                let back = matches!(cmd, "back" | "b");
                let track = if args.is_empty() && !back {
                    self.radio.advance(true)
                } else {
                    self.radio
                        .jump(if args.is_empty() { 1 } else { number(args)? }, back)
                };
                let track = track.ok_or("No more tracks.")?;
                self.cancel_starts();
                self.start(track).await;
                String::new()
            }
            "loop" => {
                self.radio.looping = !self.radio.looping;
                format!(
                    "Repeat is {}.",
                    if self.radio.looping { "on" } else { "off" }
                )
            }
            "link" => self
                .radio
                .last
                .as_ref()
                .and_then(Track::link)
                .unwrap_or_else(|| "No public link for this track.".into()),
            "player" => {
                if !self.playing() {
                    return Err("Nothing playing.".into());
                }
                self.show(PanelUpdate::Repost).await;
                String::new()
            }
            _ => return Ok(None),
        };
        Ok(Some(response))
    }

    // Decide before touching voice. Only .radio always needs the configured
    // rotation, even with a queued URL, session tracks or a playing request.
    pub(crate) async fn prepare_start(&mut self, req: &Request) -> Result<Option<Track>> {
        let radio = req.command == "radio";
        let plain_start = req.args.is_empty()
            && !self.playing()
            && self.radio.songs.is_empty()
            && self.radio.queue.is_empty();
        if (radio && !self.radio.library_loaded()) || plain_start {
            self.load_library().await?;
            if radio {
                self.radio.shuffle();
            }
        }
        if req.args.is_empty() || self.start_cancelled() {
            return Ok(None);
        }
        self.resolve(&req.args, false).await
    }

    async fn play_request(&mut self, req: &Request) -> Result<String> {
        let channel = self.user_channel(req.user).await?;
        let radio = req.command == "radio";
        self.begin_start();
        let selected = self.prepare_start(req).await?;
        if self.start_cancelled() {
            return Ok(String::new());
        }
        if self.start_waited() && self.user_channel(req.user).await? != channel {
            return Err("Voice channel changed. Request playback again.".into());
        }
        if selected.is_none() && self.playing() {
            self.radio.continuous |= radio;
            self.pause(false);
            return Ok("Playing.".into());
        }
        if selected.is_none() && self.radio.songs.is_empty() && self.radio.queue.is_empty() {
            return Err("The library is empty. Add local audio or play a YouTube link.".into());
        }
        self.join(channel).await?;
        if radio || (selected.is_none() && self.radio.queue.is_empty()) {
            self.radio.continuous = true;
        }
        let track = selected
            .map(Selection::Request)
            .or_else(|| self.radio.advance(true))
            .ok_or("No track available.")?;
        self.start(track).await;
        Ok(String::new())
    }

    pub async fn command(&mut self, req: Request) -> Result<String> {
        self.expire_catalog();
        if req.starts_playback() {
            return self.play_request(&req).await;
        }
        if let Some(reply) = self.control(&req).await? {
            return Ok(reply);
        }
        let args = req.args.as_str();
        let cmd = req.command.as_str();
        let response = match cmd {
            "queue" | "q" => {
                let Some(track) = self.resolve(args, true).await? else {
                    return Ok(String::new());
                };
                let title = safe_text(&track.title, 180);
                self.radio.queue.push_back(track);
                format!("Queued **{title}** • {} waiting", self.radio.queue.len())
            }
            "shuffle" => {
                if self.radio.songs.is_empty() {
                    return Err("Playlist is empty.".into());
                }
                self.radio.shuffle();
                "Shuffled the playlist.".into()
            }
            "setps" | "setprogsymbol" => {
                if args.is_empty() || args.chars().count() > 40 || args.contains(['\n', '\r', '@'])
                {
                    return Err("Provide one short progress marker.".into());
                }
                self.marker = args.into();
                "Updated progress marker.".into()
            }
            "find" | "list" => {
                if cmd == "find" && !args.chars().any(char::is_alphanumeric) {
                    return Err("Provide a title or artist.".into());
                }
                if self.radio.songs.is_empty() {
                    self.load_library().await?;
                    self.radio.shuffle();
                }
                if cmd == "find" {
                    self.post_find(args).await?;
                } else {
                    self.post_list().await?;
                }
                String::new()
            }
            "listq" => {
                self.post_queue().await?;
                String::new()
            }
            "clear" => "Use clearp for the playlist or clearq for requests.".into(),
            "clearq" => {
                self.radio.queue.clear();
                "Queue cleared.".into()
            }
            "clearp" => {
                self.radio.clear();
                self.station.library.clear_recent();
                "Playlist cleared.".into()
            }
            "add" => {
                let track = self.video(args).await?;
                if self.radio.add_session(vec![track]) == 1 {
                    "Added to the playlist.".into()
                } else {
                    "Already in the playlist.".into()
                }
            }
            "pl" | "playlist" => {
                let tracks = self
                    .load_media("Loading the playlist…", async |station| {
                        station.library.playlist(args).await
                    })
                    .await?;
                format!("Added {} tracks.", self.radio.add_session(tracks))
            }
            "update" => self.update(args).await?,
            "comrate" => {
                let n = number(args)?;
                self.radio.set_rate(n);
                if n == 0 {
                    "Commercials disabled.".into()
                } else {
                    format!("One commercial every {n} songs.")
                }
            }
            _ => "Unknown command. Try help.".into(),
        };
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radio::Source;
    #[test]
    fn long_results_fit_a_discord_message() {
        let track = Track {
            api_fetched: None,
            source: Source::Youtube("abcdefghijk".parse().unwrap()),
            title: "🎧".repeat(300),
            artist: String::new(),
            duration: None,
        };
        let results = play_matches(std::iter::repeat_n(&track, 50));
        assert!(results.encode_utf16().count() <= 2000);
        assert!(results.ends_with("more results omitted"));
    }
}
