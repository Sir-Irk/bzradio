//! Only the station operator supplies filesystem paths. Chat input is matched
//! against the library, or converted to a canonical YouTube ID before use.
use crate::{
    Result,
    radio::{Source, Track},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};
use url::Url;

mod cache;
pub use cache::CachePolicy;

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Library {
    pub directory: PathBuf,
    #[serde(default)]
    pub youtube: bool,
    pub playlist: Option<String>,
    pub commercials: Option<String>,
}

// Only these metadata fields can reach the cache. Never store stream URLs or file paths.
#[derive(Deserialize, Serialize)]
struct Video {
    id: String,
    title: String,
    channel: Option<String>,
    uploader: Option<String>,
    duration: Option<f64>,
}

impl Video {
    fn valid(&self) -> bool {
        valid_video_id(&self.id) && !self.title.trim().is_empty()
    }

    fn into_track(self) -> Track {
        Track {
            source: Source::Youtube(self.id),
            title: self.title,
            artist: self.channel.or(self.uploader).unwrap_or_default(),
            duration: self.duration.and_then(length),
        }
    }
}

fn length(seconds: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|d| !d.is_zero())
}

fn valid_id(id: &str) -> bool {
    id.bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn valid_video_id(id: &str) -> bool {
    id.len() == 11 && valid_id(id)
}

fn youtube_url(text: &str, playlist: bool) -> Result<String> {
    let text = text.trim_matches(['<', '>']);
    let mut id = text.to_owned();
    if let Ok(url) = Url::parse(text) {
        let host = url.host_str().unwrap_or_default();
        if url.scheme() != "https"
            || !matches!(
                host,
                "youtube.com"
                    | "www.youtube.com"
                    | "music.youtube.com"
                    | "m.youtube.com"
                    | "youtu.be"
            )
        {
            return Err("Use a YouTube HTTPS link.".into());
        }
        id = if !playlist && (host == "youtu.be" || url.path().starts_with("/shorts/")) {
            url.path().rsplit('/').next().unwrap_or_default().to_owned()
        } else {
            let key = if playlist { "list" } else { "v" };
            url.query_pairs()
                .find(|(k, _)| k == key)
                .ok_or("Missing YouTube ID.")?
                .1
                .into_owned()
        };
    }
    if !valid_id(&id) {
        return Err("Invalid YouTube ID.".into());
    }
    if playlist && (10..=100).contains(&id.len()) {
        Ok(format!("https://www.youtube.com/playlist?list={id}"))
    } else if !playlist && id.len() == 11 {
        Ok(format!("https://www.youtube.com/watch?v={id}"))
    } else {
        Err("Invalid YouTube link or ID.".into())
    }
}

pub fn youtube() -> Command {
    // Keep the extractor and its JS support package on matching releases.
    let local = Path::new(".yt-dlp/venv/bin/yt-dlp");
    let mut cmd = if local.is_file() {
        let mut cmd = Command::new(local);
        cmd.env_remove("PYTHONPATH");
        cmd
    } else {
        Command::new("yt-dlp")
    };
    cmd.kill_on_drop(true).stdin(Stdio::null()).args([
        "--ignore-config",
        "--js-runtimes",
        "node",
        "--quiet",
        "--no-warnings",
        "--socket-timeout",
        "10",
        "--retries",
        "2",
        "--extractor-retries",
        "1",
    ]);
    cmd
}

// A bad track can be skipped without tearing down a working voice connection.
#[derive(Debug)]
pub enum SourceError {
    Unavailable(&'static str),
    Retryable(&'static str),
    RateLimited,
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unavailable(message) | Self::Retryable(message) => message,
            Self::RateLimited => "YouTube is rate-limiting requests. Try again later.",
        })
    }
}

impl std::error::Error for SourceError {}

// Never echo raw tool output into Discord. It can contain temporary media URLs.
pub fn youtube_problem(stderr: &[u8]) -> SourceError {
    use SourceError::*;
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if text.contains("http error 429") {
        RateLimited
    } else if text.contains("confirm your age") || text.contains("age-restricted") {
        Unavailable("YouTube requires age verification for this video.")
    } else if text.contains("private video") || text.contains("video unavailable") {
        Unavailable("That YouTube video is private or unavailable.")
    } else if text.contains("sign in") {
        Unavailable("YouTube requires a signed-in session for this request.")
    } else if text.contains("requested format is not available") {
        Unavailable("YouTube offered no playable audio format.")
    } else if text.contains("http error 403") {
        Retryable("YouTube denied the audio request (HTTP 403).")
    } else if text.contains("timed out") {
        Retryable("The YouTube request timed out.")
    } else {
        Retryable("yt-dlp could not load the YouTube source.")
    }
}

fn parse_entry(row: serde_json::Value) -> Result<Option<Video>> {
    // Flat playlists can give private videos a nonempty placeholder title.
    // Count the row for completeness but never put it in rotation or the cache.
    let unavailable = row["availability"] == "private"
        || row.get("title").is_some_and(serde_json::Value::is_null);
    if unavailable && row["id"].as_str().is_some_and(valid_video_id) {
        return Ok(None);
    }
    let video: Video =
        serde_json::from_value(row).map_err(|_| "Invalid YouTube metadata. Try again.")?;
    if !video.valid() {
        return Err("Invalid YouTube entry. Try again.".into());
    }
    Ok(Some(video))
}

fn parse_playlist(output: &[u8]) -> Result<Vec<Video>> {
    #[derive(Deserialize)]
    struct Playlist {
        #[serde(rename = "_type")]
        kind: String,
        playlist_count: usize,
        entries: Vec<serde_json::Value>,
    }

    let list: Playlist = serde_json::from_slice(output)
        .map_err(|_| "Incomplete YouTube playlist metadata. Try again.")?;
    // Require a matching count even when the extractor reports zero entries.
    if list.kind != "playlist" || list.playlist_count != list.entries.len() {
        return Err("YouTube returned an incomplete playlist. Try again.".into());
    }
    list.entries
        .into_iter()
        .filter_map(|entry| parse_entry(entry).transpose())
        .collect()
}

fn parse_videos(output: &[u8]) -> Result<Vec<Video>> {
    let mut videos = Vec::new();
    let mut rows = 0;
    let mut expected = None;
    for line in output
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
    {
        let row: serde_json::Value =
            serde_json::from_slice(line).map_err(|_| "Incomplete YouTube metadata. Try again.")?;
        rows += 1;
        if let Some(count) = row["playlist_count"].as_u64() {
            if expected.is_some_and(|previous| previous != count) {
                return Err("The playlist length changed during the fetch. Try again.".into());
            }
            expected = Some(count);
        }
        if let Some(video) = parse_entry(row)? {
            videos.push(video);
        }
    }
    if expected.is_some_and(|count| rows != count) {
        return Err("YouTube returned an incomplete playlist. Try again.".into());
    }
    if videos.is_empty() {
        return Err("No accessible YouTube tracks found.".into());
    }
    Ok(videos)
}

impl Library {
    async fn fetch(&self, target: &str, playlist: bool) -> Result<Vec<Video>> {
        if !self.youtube {
            return Err("YouTube is disabled for this station.".into());
        }
        let output = timeout(
            Duration::from_secs(90),
            youtube()
                .args([
                    "--flat-playlist",
                    "--skip-download",
                    // Per-video output cannot distinguish an empty list from a
                    // silent extractor. Ask for playlist-level metadata too.
                    if playlist {
                        "--dump-single-json"
                    } else {
                        "--dump-json"
                    },
                    "--",
                    target,
                ])
                .output(),
        )
        .await
        .map_err(|_| "YouTube metadata timed out.")?
        .map_err(|_| "Could not start yt-dlp.")?;
        if !output.status.success() {
            return Err(youtube_problem(&output.stderr).into());
        }
        if playlist {
            parse_playlist(&output.stdout)
        } else {
            parse_videos(&output.stdout)
        }
    }

    pub async fn video(&self, url: &str) -> Result<Track> {
        self.fetch(&youtube_url(url, false)?, false)
            .await?
            .into_iter()
            .next()
            .map(Video::into_track)
            .ok_or_else(|| "No video found.".into())
    }

    pub async fn playlist(&self, url: &str) -> Result<Vec<Track>> {
        let videos = self.fetch(&youtube_url(url, true)?, true).await?;
        Ok(videos.into_iter().map(Video::into_track).collect())
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Track>> {
        let mut target = format!("ytsearch10:{query}");
        if !query
            .split_whitespace()
            .any(|word| word.eq_ignore_ascii_case("music"))
        {
            target.push_str(" music");
        }
        let videos = self.fetch(&target, false).await?;
        let mut tracks = videos.into_iter().map(Video::into_track).collect();
        crate::radio::rank_youtube(query, &mut tracks);
        Ok(tracks)
    }

    pub async fn load(
        &self,
        cache_file: &Path,
        policy: CachePolicy,
    ) -> Result<(Vec<Track>, Vec<Track>)> {
        let mut songs = scan(&self.directory).await?;
        let mut spots = scan(&self.directory.join("commercials")).await?;
        if self.playlist.is_some() || self.commercials.is_some() {
            let lists = self.configured_playlists(cache_file, policy).await?;
            songs.extend(lists.songs.into_iter().map(Video::into_track));
            spots.extend(lists.spots.into_iter().map(Video::into_track));
        }
        Ok((songs, spots))
    }
}

async fn scan(dir: &Path) -> Result<Vec<Track>> {
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(
            ext.as_str(),
            "mp3" | "opus" | "ogg" | "wav" | "m4a" | "flac" | "aac" | "webm" | "mp4"
        ) {
            files.push(path.canonicalize()?);
        }
    }
    files.sort();
    let mut tracks = Vec::new();
    for path in files {
        let result = timeout(
            Duration::from_secs(8),
            Command::new("ffprobe")
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .args([
                    "-v",
                    "error",
                    "-protocol_whitelist",
                    "file",
                    "-select_streams",
                    "a:0",
                    "-show_entries",
                    "stream=index:stream_tags=artist,title:format=duration:format_tags=artist,title",
                    "-of",
                    "json",
                ])
                .arg(&path)
                .output(),
        )
        .await;
        let Ok(output) = result else { continue };
        let output = output.map_err(|_| "Could not start ffprobe.")?;
        if !output.status.success() {
            continue;
        }
        let info: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        if let Some(track) = local_track(path, &info) {
            tracks.push(track);
        }
    }
    Ok(tracks)
}

fn tag<'a>(tags: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    tags.as_object()?.iter().find_map(|(key, value)| {
        let text = value.as_str()?.trim();
        (key.eq_ignore_ascii_case(name) && !text.is_empty()).then_some(text)
    })
}

fn local_track(path: PathBuf, info: &serde_json::Value) -> Option<Track> {
    let audio = info["streams"].get(0)?.as_object()?;
    let format = &info["format"];
    // Keep container tags when present. Ogg and Opus usually put them on
    // the audio stream, and some containers preserve uppercase tag names.
    let metadata =
        |name: &str| tag(&format["tags"], name).or_else(|| tag(audio.get("tags")?, name));
    let title = metadata("title")
        .or_else(|| path.file_stem()?.to_str())
        .unwrap_or("Untitled");
    Some(Track {
        title: title.into(),
        artist: metadata("artist").unwrap_or_default().into(),
        duration: format["duration"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .and_then(length),
        source: Source::File(path),
    })
}

#[cfg(test)]
mod local_tests {
    use super::*;
    use crate::radio::Radio;
    use serde_json::json;

    #[test]
    fn stream_and_container_tags_are_searchable() {
        let opus = json!({
            "streams": [{"tags": {"TITLE": "Road Trip", "ArTiSt": "First Artist"}}],
            "format": {"duration": "1.25"}
        });
        let webm = json!({
            "streams": [{"tags": {"title": "Backup Title", "artist": "Stream Artist"}}],
            "format": {"tags": {"title": "Nightfall", "ARTIST": "Second Artist"}}
        });
        let mut radio = Radio::default();
        radio.add(vec![
            local_track("a.opus".into(), &opus).unwrap(),
            local_track("b.webm".into(), &webm).unwrap(),
        ]);
        for (title, artist) in [
            ("Road Trip", "First Artist"),
            ("Nightfall", "Second Artist"),
        ] {
            assert_eq!(radio.find(title)[0].artist, artist);
            assert_eq!(radio.find(artist)[0].title, title);
            assert_eq!(radio.request_matches(artist)[0].title, title);
        }
        assert_eq!(radio.songs[0].duration, Some(Duration::from_millis(1250)));
    }

    #[test]
    fn blank_tags_fall_back_per_field_and_missing_audio_is_skipped() {
        let mut info = json!({
            "streams": [{"tags": {"title": "  Stream Title  "}}],
            "format": {"tags": {"title": "  ", "artist": "Container Artist"}}
        });
        let song = local_track("song.ogg".into(), &info).unwrap();
        assert_eq!(song.title, "Stream Title");
        assert_eq!(song.artist, "Container Artist");
        info["streams"][0]["tags"]["title"] = json!("");
        assert_eq!(local_track("song.ogg".into(), &info).unwrap().title, "song");
        info["streams"] = json!([]);
        assert!(local_track("video.mp4".into(), &info).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_video_and_search_exclude_private_entries() {
        let public = r#"{"id":"abcdefghijk","title":"Song"}"#;
        let private = r#"{"id":"01234567890","title":"Hidden","availability":"private"}"#;
        assert_eq!(parse_videos(public.as_bytes()).unwrap()[0].title, "Song");
        assert!(parse_videos(private.as_bytes()).is_err());
        let results = format!("{private}\n{public}");
        let videos = parse_videos(results.as_bytes()).unwrap();
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].title, "Song");
    }

    #[test]
    fn playlist_rejects_incomplete_or_invalid_rows() {
        for bad in [
            r#"{"_type":"playlist","playlist_count":2,"entries":[{"id":"abcdefghijk","title":"Song"}]}"#,
            r#"{"_type":"playlist","playlist_count":1,"entries":[{"id":"abcdefghijk"}]}"#,
            r#"{"_type":"playlist","playlist_count":1,"entries":[{"id":"bad","availability":"private"}]}"#,
            r#"{"_type":"video","playlist_count":0,"entries":[]}"#,
        ] {
            assert!(parse_playlist(bad.as_bytes()).is_err());
        }
    }

    #[test]
    fn playlist_counts_unavailable_rows_but_rejects_partial_results() {
        let first = r#"{"id":"abcdefghijk","title":"Song","playlist_count":2}"#;
        let complete = format!(
            "{first}\n{}",
            r#"{"id":"01234567890","title":null,"playlist_count":2}"#
        );
        assert_eq!(parse_videos(complete.as_bytes()).unwrap().len(), 1);
        for bad in [
            "",
            first,
            "{}",
            &format!("{first}\n{{"),
            &format!("{first}\nnull"),
        ] {
            assert!(parse_videos(bad.as_bytes()).is_err());
        }
    }

    #[test]
    fn source_errors_do_not_expose_temporary_links() {
        assert_eq!(
            youtube_problem(
                b"ERROR: HTTP Error 403: Forbidden https://example.com/?signature=private"
            )
            .to_string(),
            "YouTube denied the audio request (HTTP 403)."
        );
        assert!(
            youtube_problem(b"Sign in to confirm your age")
                .to_string()
                .contains("age verification")
        );
        assert!(
            !youtube_problem(b"private data")
                .to_string()
                .contains("private data")
        );
    }

    #[test]
    fn explicit_hosts_and_ids_only() {
        let canonical = "https://www.youtube.com/watch?v=abcdefghijk";
        for input in [
            "https://youtu.be/abcdefghijk?t=7",
            "<https://www.youtube.com/watch?v=abcdefghijk&list=x>",
        ] {
            assert_eq!(youtube_url(input, false).unwrap(), canonical);
        }
        for input in [
            "file:///etc/passwd",
            "--config",
            "https://youtube.com.example/watch?v=abcdefghijk",
            "https://127.0.0.1/watch?v=abcdefghijk",
            "https://youtu.be/bad",
        ] {
            assert!(youtube_url(input, false).is_err());
        }
        assert_eq!(
            youtube_url("https://youtube.com/watch?v=X&list=PL1234567890", true).unwrap(),
            "https://www.youtube.com/playlist?list=PL1234567890"
        );
    }
}
