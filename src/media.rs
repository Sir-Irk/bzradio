//! Only the station operator supplies filesystem paths. Chat input is matched
//! against the library, or converted to a canonical YouTube ID before use.
use crate::{
    Result,
    radio::{Source, Track},
};
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};
use url::Url;

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Library {
    pub directory: PathBuf,
    #[serde(default)]
    pub youtube: bool,
    pub playlist: Option<String>,
    pub commercials: Option<String>,
}

#[derive(Deserialize)]
struct Video {
    id: String,
    title: String,
    channel: Option<String>,
    uploader: Option<String>,
    duration: Option<f64>,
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

// Never echo raw tool output into Discord. It can contain temporary media URLs.
pub fn youtube_problem(stderr: &[u8]) -> &'static str {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if text.contains("confirm your age") || text.contains("age-restricted") {
        "YouTube requires age verification for this video."
    } else if text.contains("private video") || text.contains("video unavailable") {
        "That YouTube video is private or unavailable."
    } else if text.contains("http error 403") {
        "YouTube denied the audio request (HTTP 403)."
    } else if text.contains("http error 429") {
        "YouTube is rate-limiting requests. Try again later."
    } else if text.contains("sign in") {
        "YouTube requires a signed-in session for this request."
    } else if text.contains("requested format is not available") {
        "YouTube offered no playable audio format."
    } else if text.contains("timed out") {
        "The YouTube request timed out."
    } else {
        "yt-dlp could not load the YouTube source."
    }
}

impl Library {
    async fn fetch(&self, target: String) -> Result<Vec<Track>> {
        if !self.youtube {
            return Err("YouTube is disabled for this station.".into());
        }
        let output = timeout(
            Duration::from_secs(90),
            youtube()
                .args([
                    "--flat-playlist",
                    "--skip-download",
                    "--dump-json",
                    "--",
                    &target,
                ])
                .output(),
        )
        .await
        .map_err(|_| "YouTube metadata timed out.")?
        .map_err(|_| "Could not start yt-dlp.")?;
        let tracks: Vec<_> = output
            .stdout
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice::<Video>(line).ok())
            .filter(|v| valid_id(&v.id) && v.id.len() == 11)
            .map(|v| Track {
                source: Source::Youtube(v.id),
                title: v.title,
                artist: v.channel.or(v.uploader).unwrap_or_default(),
                duration: v.duration.and_then(length),
            })
            .collect();
        if tracks.is_empty() && !output.status.success() {
            return Err(youtube_problem(&output.stderr).into());
        }
        if tracks.is_empty() {
            return Err("No accessible YouTube tracks found.".into());
        }
        Ok(tracks)
    }

    pub async fn video(&self, url: &str) -> Result<Track> {
        self.fetch(youtube_url(url, false)?)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| "No video found.".into())
    }

    pub async fn playlist(&self, url: &str) -> Result<Vec<Track>> {
        self.fetch(youtube_url(url, true)?).await
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Track>> {
        self.fetch(format!("ytsearch10:{query}")).await
    }

    pub async fn load(&self) -> Result<(Vec<Track>, Vec<Track>)> {
        let mut songs = scan(&self.directory).await?;
        let mut spots = scan(&self.directory.join("commercials")).await?;
        if let Some(url) = &self.playlist {
            songs.extend(self.playlist(url).await?);
        }
        if let Some(url) = &self.commercials {
            spots.extend(self.playlist(url).await?);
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
                    "stream=index:format=duration:format_tags=artist,title",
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
        if info["streams"][0].is_null() {
            continue;
        }
        let format = &info["format"];
        let tags = &format["tags"];
        let title = tags["title"]
            .as_str()
            .or_else(|| path.file_stem()?.to_str())
            .unwrap_or("Untitled");
        tracks.push(Track {
            title: title.into(),
            artist: tags["artist"].as_str().unwrap_or_default().into(),
            duration: format["duration"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .and_then(length),
            source: Source::File(path),
        });
    }
    Ok(tracks)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_errors_do_not_expose_temporary_links() {
        assert_eq!(
            youtube_problem(
                b"ERROR: HTTP Error 403: Forbidden https://example.com/?signature=private"
            ),
            "YouTube denied the audio request (HTTP 403)."
        );
        assert!(youtube_problem(b"Sign in to confirm your age").contains("age verification"));
        assert!(!youtube_problem(b"private data").contains("private data"));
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
