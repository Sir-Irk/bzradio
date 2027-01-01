//! CLI-specific flags and output decoding stay inside this adapter.
use super::{Catalog, PlaylistId, Result, SourceError, Suggestions, Track, Video, VideoId};
use serde::Deserialize;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

pub(super) struct YtDlp;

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
    if unavailable
        && row["id"]
            .as_str()
            .is_some_and(|s| VideoId::try_from(s.to_owned()).is_ok())
    {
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

impl YtDlp {
    async fn fetch(&self, target: &str, playlist: bool) -> Result<Vec<Video>> {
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

    pub(super) async fn playlist(&self, id: &PlaylistId) -> Result<Vec<Video>> {
        self.fetch(&id.url(), true).await
    }
}

impl Catalog for YtDlp {
    async fn video(&self, id: &VideoId) -> Result<Track> {
        let mut videos = self.fetch(&id.url(), false).await?;
        if videos.len() != 1 || videos[0].id != *id {
            return Err("YouTube did not return the requested video.".into());
        }
        Ok(videos.remove(0).into_track())
    }

    async fn search(&self, query: &str) -> Result<Suggestions> {
        let fetched = tokio::time::Instant::now();
        let mut target = format!("ytsearch10:{query}");
        if !query
            .split_whitespace()
            .any(|word| word.eq_ignore_ascii_case("music"))
        {
            target.push_str(" music");
        }
        let mut tracks = self
            .fetch(&target, false)
            .await?
            .into_iter()
            .map(Video::into_track)
            .collect();
        crate::radio::rank_youtube(query, &mut tracks);
        Ok(Suggestions {
            tracks,
            fetched: Some(fetched),
        })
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
}
