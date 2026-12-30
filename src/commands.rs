//! The command vocabulary from index.ts. Only one worker mutates a server's radio.
use crate::{
    Result,
    bot::{PanelUpdate, Player, Request},
    display::{format_duration, safe_text},
    radio::Track,
};
use std::time::{SystemTime, UNIX_EPOCH};

const HELP: &str = "**BzRadio**\n\
`radio` start the library • `play [title or URL]` • `pause` • `leave`\n\
`queue <title, number or URL>` • `next [count]` • `back [count]` • `shuffle` • `loop`\n\
`find <text>` • `list` • `listp` • `listq` • `player` • `link`\n\
`update` rescan library • `add <URL>` • `playlist <ID or URL>` • `clearp` • `clearq`\n\
`comrate <songs between ads, 0 disables>` • `setps <marker>` • `ping`";

fn list<'a>(label: &str, tracks: impl IntoIterator<Item = &'a Track>, links: bool) -> String {
    let mut out = format!("**{label}**");
    let mut count = 0;
    for (i, t) in tracks.into_iter().enumerate() {
        let title = safe_text(&t.title, 120);
        let time = t
            .duration
            .map(format_duration)
            .unwrap_or_else(|| "--:--".into());
        let url = if links {
            t.link().map(|u| format!(" <{u}>")).unwrap_or_default()
        } else {
            String::new()
        };
        let line = format!("\n{}. {title} · {time}{url}", i + 1);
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

impl Player {
    async fn refresh(&mut self) -> Result<usize> {
        let (songs, spots) = self.station.library.load().await?;
        let added = self.radio.add(songs);
        self.radio.set_commercials(spots);
        Ok(added)
    }

    async fn resolve(&mut self, args: &str, queue: bool) -> Result<Track> {
        if args.is_empty() {
            return Err("Provide a title, list number or YouTube URL.".into());
        }
        if args.contains("://") {
            return self.station.library.video(args).await;
        }
        if self.radio.songs.is_empty() {
            self.refresh().await?;
        }
        if queue && let Ok(offset) = args.parse::<usize>() {
            return self
                .radio
                .relative(offset, false)
                .cloned()
                .ok_or_else(|| "The playlist is empty.".into());
        }
        let matches = self.radio.matches(args, true);
        match matches.as_slice() {
            [t] => Ok((*t).clone()),
            [] if queue && self.station.library.youtube => {
                let results = self.station.library.search(args).await?;
                if results.len() == 1 {
                    Ok(results[0].clone())
                } else {
                    Err(list("YouTube results • queue a link", &results, true).into())
                }
            }
            [] => Err("No match in the playlist.".into()),
            _ => Err(list("Matches • try an exact title", matches, false).into()),
        }
    }

    pub async fn command(&mut self, req: Request) -> Result<String> {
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
            "radio" | "play" | "p" => {
                let channel = self.user_channel(req.user).await?;
                if args.is_empty() && self.playing() {
                    if cmd == "radio" {
                        if self.radio.songs.is_empty() {
                            self.refresh().await?;
                        }
                        self.radio.continuous = true;
                    }
                    self.pause(false);
                    return Ok("Playing.".into());
                }
                let selected = if args.is_empty() {
                    if self.radio.songs.is_empty() && self.radio.queue.is_empty() {
                        self.refresh().await?;
                        if cmd == "radio" {
                            self.radio.shuffle();
                        }
                    }
                    if self.radio.songs.is_empty() && self.radio.queue.is_empty() {
                        return Err(
                            "The library is empty. Add local audio or play a YouTube link.".into(),
                        );
                    }
                    None
                } else {
                    Some(self.resolve(args, false).await?)
                };
                self.join(channel).await?;
                if cmd == "radio" || (args.is_empty() && self.radio.queue.is_empty()) {
                    self.radio.continuous = true;
                }
                let track = selected
                    .or_else(|| self.radio.advance(true))
                    .ok_or("No track available.")?;
                self.start(track).await;
                String::new()
            }
            "pause" | "stop" => {
                self.user_channel(req.user).await?;
                if self.pause(true) {
                    "Paused. Use play to resume.".into()
                } else {
                    "Nothing playing.".into()
                }
            }
            "leave" | "disconnect" => {
                self.user_channel(req.user).await?;
                self.leave().await;
                "Left voice.".into()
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
                self.start(track.ok_or("No more tracks.")?).await;
                String::new()
            }
            "queue" | "q" => {
                let track = self.resolve(args, true).await?;
                let title = safe_text(&track.title, 180);
                self.radio.queue.push_back(track);
                format!("Queued **{title}** • {} waiting", self.radio.queue.len())
            }
            "loop" => {
                self.radio.looping = !self.radio.looping;
                format!(
                    "Repeat is {}.",
                    if self.radio.looping { "on" } else { "off" }
                )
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
            "link" => self
                .radio
                .last
                .as_ref()
                .and_then(Track::link)
                .unwrap_or_else(|| "No public link for this track.".into()),
            "find" => {
                if args.is_empty() {
                    return Err("Provide a title or artist.".into());
                }
                list("Matches", self.radio.matches(args, false), false)
            }
            "list" | "listp" => {
                let back = cmd == "listp";
                list(
                    if back { "Previous songs" } else { "Next songs" },
                    (1..=self.radio.songs.len()).filter_map(|i| self.radio.relative(i, back)),
                    false,
                )
            }
            "listq" => list(
                &format!("{} queued", self.radio.queue.len()),
                &self.radio.queue,
                false,
            ),
            "clear" => "Use clearp for the playlist or clearq for requests.".into(),
            "clearq" => {
                self.radio.queue.clear();
                "Queue cleared.".into()
            }
            "clearp" => {
                self.radio.clear();
                "Playlist cleared.".into()
            }
            "add" => {
                let track = self.station.library.video(args).await?;
                if self.radio.add(vec![track]) == 1 {
                    "Added to the playlist.".into()
                } else {
                    "Already in the playlist.".into()
                }
            }
            "pl" | "playlist" => {
                let tracks = self.station.library.playlist(args).await?;
                format!("Added {} tracks.", self.radio.add(tracks))
            }
            "update" => {
                let added = self.refresh().await?;
                format!(
                    "Added {added} tracks. {} songs and {} commercials loaded.",
                    self.radio.songs.len(),
                    self.radio.commercials.len()
                )
            }
            "comrate" => {
                let n = number(args)?;
                self.radio.set_rate(n);
                if n == 0 {
                    "Commercials disabled.".into()
                } else {
                    format!("One commercial every {n} songs.")
                }
            }
            "player" => {
                if !self.playing() {
                    return Err("Nothing playing.".into());
                }
                self.show(PanelUpdate::Repost).await;
                String::new()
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
            source: Source::Youtube("abcdefghijk".into()),
            title: "🎧".repeat(300),
            artist: String::new(),
            duration: None,
        };
        let results = list("Found", std::iter::repeat_n(&track, 50), true);
        assert!(results.encode_utf16().count() <= 2000);
        assert!(results.ends_with("more results omitted"));
    }
}
