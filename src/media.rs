//! Only the station operator supplies filesystem paths. Chat input is matched
//! against the library, or converted to a canonical YouTube ID before use.
use crate::{
    Result,
    radio::{Source, Track},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    process::Command,
    time::{Instant, timeout},
};

mod id;
mod yt_dlp;
pub use id::{PlaylistId, VideoId};
pub use yt_dlp::{youtube, youtube_problem};

mod api_cache;
mod cache;
pub use cache::CachePolicy;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
pub enum Provider {
    #[default]
    #[serde(rename = "yt-dlp")]
    YtDlp,
}

// Interactive operations share a track interface. Each provider owns its playlist format.
pub(crate) trait Catalog {
    fn video(&self, id: &VideoId) -> impl Future<Output = Result<Track>> + Send;
    fn search(&self, query: &str) -> impl Future<Output = Result<Suggestions>> + Send;
}

pub(crate) struct Suggestions {
    pub tracks: Vec<Track>,
    // Query hits must never refresh or reinsert exact-ID rows.
    pub fetched: Option<Instant>,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Library {
    pub directory: PathBuf,
    #[serde(default)]
    pub youtube: bool,
    #[serde(default)]
    pub provider: Provider,
    pub playlist: Option<PlaylistId>,
    pub commercials: Option<PlaylistId>,
    #[serde(skip)]
    recent: Arc<Mutex<VecDeque<(Instant, Track)>>>,
    #[serde(skip)]
    api: Option<Arc<crate::youtube::DataApi>>,
    #[serde(skip)]
    published: Arc<std::sync::atomic::AtomicU64>,
}

// Only these metadata fields can reach the cache. Never store stream URLs or file paths.
#[derive(Deserialize, Serialize)]
struct Video {
    id: VideoId,
    title: String,
    channel: Option<String>,
    uploader: Option<String>,
    duration: Option<f64>,
}

impl Video {
    fn valid(&self) -> bool {
        !self.title.trim().is_empty()
    }

    fn into_track(self) -> Track {
        Track {
            api_fetched: None,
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

// Worker lookups use cloned station handles. Share just this bounded list,
// never the voice state or a lock held across an await.
const FRESH_FOR: Duration = Duration::from_secs(3600);
const MAX_RECENT: usize = 4096;

pub(crate) const RETENTION: i64 = 30 * 86400;
pub(crate) const SNAPSHOT_SWEEP: Duration = Duration::from_secs(60);

pub(crate) fn retained(fetched: i64, now: i64) -> bool {
    fetched > 0 && fetched <= now && now - fetched < RETENTION
}

pub(crate) fn valid_text(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 1024 && !s.contains("://")
}

pub(crate) struct Loaded {
    pub songs: Vec<Track>,
    pub spots: Vec<Track>,
    pub warning: bool,
    generation: Option<u64>,
}

impl Library {
    pub(crate) fn current(&self, loaded: &Loaded) -> Result<()> {
        if let Some(n) = loaded.generation {
            let now = self.api.as_ref().unwrap().now()?;
            if self.published.load(std::sync::atomic::Ordering::SeqCst) != n
                || !loaded
                    .songs
                    .iter()
                    .chain(&loaded.spots)
                    .all(|track| track.valid_at(now))
            {
                return Err("Playlist refresh expired or superseded.".into());
            }
        }
        Ok(())
    }

    pub(crate) fn expire(&self) -> Option<i64> {
        let api = self.api.as_ref()?;
        let now = api.now().unwrap_or_default();
        api.expire_queries();
        self.recent.lock().unwrap().retain(|(at, track)| {
            at.elapsed() < FRESH_FOR
                && track.api_fetched.is_some_and(|wall| {
                    retained(wall, now) && now - wall < FRESH_FOR.as_secs() as i64
                })
        });
        Some(now)
    }

    fn enabled(&self) -> Result<()> {
        if !self.youtube {
            return Err("YouTube is disabled for this station.".into());
        }
        Ok(())
    }

    fn cli(&self) -> Result<yt_dlp::YtDlp> {
        self.enabled()?;
        if self.api.is_some() {
            return Err("CLI unavailable for this catalog.".into());
        }
        Ok(match self.provider {
            Provider::YtDlp => yt_dlp::YtDlp,
        })
    }

    #[cfg(test)]
    pub(crate) fn inject_offline(&mut self, api: Arc<crate::youtube::DataApi>) {
        // Isolate this station from any CLI rows, even on a cloned handle.
        self.recent = Arc::default();
        self.published = Arc::default();
        self.api = Some(api);
    }

    #[cfg(test)]
    pub(crate) fn fixture_dir(&self) -> Option<&Path> {
        self.api.as_ref().map(|api| api.fixture_dir())
    }

    pub(crate) fn uses_api(&self) -> bool {
        self.api.is_some()
    }

    pub fn clear_recent(&self) {
        self.recent.lock().unwrap().clear();
    }

    fn remember(&self, tracks: &[Track], fetched: Instant) {
        let mut recent = self.recent.lock().unwrap();
        for track in tracks {
            if recent.len() == MAX_RECENT {
                recent.pop_back();
            }
            recent.push_front((fetched, track.clone()));
        }
    }

    pub async fn video(&self, url: &str) -> Result<Track> {
        self.enabled()?;
        let id: VideoId = url.parse()?;
        self.expire();
        let now = Instant::now();
        {
            let recent = self.recent.lock().unwrap();
            if let Some((_, track)) = recent.iter().find(|(at, track)| {
                matches!(&track.source, Source::Youtube(key) if key == &id)
                    && now.duration_since(*at) < FRESH_FOR
            }) {
                return Ok(track.clone());
            }
        }
        let track = match &self.api {
            Some(api) => api.video(&id).await?,
            None => self.cli()?.video(&id).await?,
        };
        self.remember(std::slice::from_ref(&track), now);
        Ok(track)
    }

    pub async fn playlist(&self, url: &str) -> Result<Vec<Track>> {
        self.enabled()?;
        let id = PlaylistId::try_from(url.to_owned())?;
        let now = Instant::now();
        let tracks = if let Some(api) = &self.api {
            api.playlists(Some(&id), None, api.now()?).await?.0
        } else {
            self.cli()?
                .playlist(&id)
                .await?
                .into_iter()
                .map(Video::into_track)
                .collect()
        };
        self.remember(&tracks, now);
        Ok(tracks)
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Track>> {
        self.enabled()?;
        let results = match &self.api {
            Some(api) => api.search(query).await?,
            None => self.cli()?.search(query).await?,
        };
        if let Some(fetched) = results.fetched {
            self.remember(&results.tracks, fetched);
        }
        Ok(results.tracks)
    }

    pub(crate) async fn load(&self, dir: &Path, guild: u64, policy: CachePolicy) -> Result<Loaded> {
        let mut loaded = Loaded {
            songs: scan(&self.directory).await?,
            spots: scan(&self.directory.join("commercials")).await?,
            generation: None,
            warning: false,
        };
        if self.playlist.is_none() && self.commercials.is_none() {
            if policy == CachePolicy::Fetch {
                self.clear_recent();
            }
            return Ok(loaded);
        }
        self.enabled()?;
        let now = Instant::now();
        let song_start = loaded.songs.len();
        let spot_start = loaded.spots.len();
        let fresh = if let Some(api) = &self.api {
            match Box::pin(self.api_pair(api, dir, guild, policy)).await {
                Ok(pair) => {
                    loaded.generation = Some(pair.generation);
                    loaded.songs.extend(pair.songs);
                    loaded.spots.extend(pair.spots);
                    pair.fresh
                }
                Err(_) if policy == CachePolicy::PreferCache && !loaded.songs.is_empty() => {
                    loaded.warning = true;
                    return Ok(loaded);
                }
                Err(err) => return Err(err),
            }
        } else {
            let path = dir.join(format!("v2-{guild}.json"));
            let (lists, fetched) = match self.configured_playlists(&path, policy).await {
                Ok(pair) => pair,
                Err(_) if policy == CachePolicy::PreferCache && !loaded.songs.is_empty() => {
                    loaded.warning = true;
                    return Ok(loaded);
                }
                Err(err) => return Err(err),
            };
            loaded
                .songs
                .extend(lists.songs.into_iter().map(Video::into_track));
            loaded
                .spots
                .extend(lists.spots.into_iter().map(Video::into_track));
            fetched
        };
        // No disk hit seeds fresh lookups. Check publication order while
        // replacing the shared cache, and again at the worker's live swap.
        if fresh {
            let recent = loaded.spots[spot_start..]
                .iter()
                .chain(&loaded.songs[song_start..])
                .rev()
                .take(MAX_RECENT)
                .map(|track| (now, track.clone()))
                .collect();
            let mut cache = self.recent.lock().unwrap();
            self.current(&loaded)?;
            *cache = recent;
        }
        self.current(&loaded)?;
        Ok(loaded)
    }
}

fn audio_files(dir: &Path) -> Result<Vec<PathBuf>> {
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
    Ok(files)
}

async fn scan(dir: &Path) -> Result<Vec<Track>> {
    let path = dir.to_owned();
    let files = tokio::task::spawn_blocking(move || audio_files(&path)).await??;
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
        api_fetched: None,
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
    fn existing_configs_default_to_the_cli_and_reject_unknown_providers() -> Result<()> {
        let existing: Library =
            serde_json::from_value(json!({"directory": "test", "youtube": true}))?;
        assert_eq!(existing.provider, Provider::YtDlp);
        let unknown =
            serde_json::from_value::<Library>(json!({"directory": "test", "provider": "native"}));
        let error = unknown.err().unwrap().to_string();
        assert!(error.contains("native") && error.contains("yt-dlp"));
        let local: Library = serde_json::from_value(json!({"directory": "test"}))?;
        assert!(!local.youtube && local.cli().is_err());
        Ok(())
    }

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
