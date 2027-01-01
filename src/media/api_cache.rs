//! Per-guild API snapshots. Never interpret CLI v2 rows as dated data.
//! Lock only short filesystem transactions, never an HTTP request.
use super::{CachePolicy, Library, PlaylistId, Result, Source, Track, VideoId};
use crate::youtube::DataApi;
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::task::spawn_blocking;

const STORAGE: &str = "Could not verify or save the API playlist cache.";
const SUPERSEDED: &str = "A newer playlist refresh has already finished.";
const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: VideoId,
    title: String,
    channel: String,
    duration: Option<Duration>,
}

impl Row {
    fn from_track(track: &Track) -> Result<Self> {
        let Source::Youtube(id) = &track.source else {
            return Err(STORAGE.into());
        };
        Ok(Self {
            id: id.clone(),
            title: track.title.clone(),
            channel: track.artist.clone(),
            duration: track.duration,
        })
    }

    fn track(self, fetched: i64) -> Track {
        Track {
            api_fetched: Some(fetched),
            source: Source::Youtube(self.id),
            title: self.title,
            artist: self.channel,
            duration: self.duration,
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
struct Identity {
    version: u8,
    provider: String,
    guild: u64,
    music: Option<String>,
    commercials: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    identity: Identity,
    generation: u64,
    fetched: i64,
    songs: Vec<Row>,
    spots: Vec<Row>,
}

impl Snapshot {
    fn valid(&self, now: i64) -> bool {
        self.generation != 0
            && super::retained(self.fetched, now)
            && (self.identity.music.is_some() || self.songs.is_empty())
            && (self.identity.commercials.is_some() || self.spots.is_empty())
            && self.songs.len() + self.spots.len() <= 3200
            && self.songs.iter().chain(&self.spots).all(|r| {
                super::valid_text(&r.title)
                    && super::valid_text(&r.channel)
                    && r.duration.is_none_or(|d| !d.is_zero())
            })
    }
}

#[derive(Clone)]
struct Store {
    path: PathBuf,
    identity: Identity,
    published: Arc<AtomicU64>,
    api: Arc<DataApi>,
}

enum Begin {
    Hit(Snapshot),
    Fetch(u64),
}

impl Store {
    fn new(lib: &Library, api: &Arc<DataApi>, dir: &Path, guild: u64) -> Self {
        let bare = |id: &PlaylistId| id.as_str().to_owned();
        Self {
            path: dir.join(format!("api-v3-{guild}.json")),
            identity: Identity {
                version: 3,
                provider: "youtube-data-api".into(),
                guild,
                music: lib.playlist.as_ref().map(bare),
                commercials: lib.commercials.as_ref().map(bare),
            },
            published: lib.published.clone(),
            api: api.clone(),
        }
    }

    fn lock(&self) -> io::Result<File> {
        let dir = File::open(self.path.parent().unwrap())?;
        // A simultaneous maintenance read should not spuriously fail a
        // refresh. Also bound the wait for an unrelated stalled writer.
        for attempt in 0..=100 {
            match flock(&dir, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => break,
                Err(rustix::io::Errno::AGAIN) if attempt < 100 => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => return Err(err.into()),
            }
        }
        // A killed process may have left an unpublished temporary file.
        let tmp = self.path.with_extension("pending");
        match fs::remove_file(tmp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        Ok(dir)
    }

    fn read(&self) -> Result<Option<Snapshot>> {
        let file = match File::open(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other.map_err(|_| STORAGE)?,
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| STORAGE)?;
        let now = self.api.now()?;
        if bytes.len() <= MAX_BYTES as usize
            && let Ok(saved) = serde_json::from_slice::<Snapshot>(&bytes)
        {
            // A clock rollback is not evidence that a good snapshot has
            // expired. Fail closed without destroying its original bytes.
            if saved.fetched > now {
                return Err(STORAGE.into());
            }
            if saved.valid(now) && serde_json::to_vec(&saved).map_err(|_| STORAGE)? == bytes {
                return Ok(Some(saved));
            }
        }
        fs::remove_file(&self.path).map_err(|_| STORAGE)?;
        Ok(None)
    }

    fn begin(&self, policy: CachePolicy) -> Result<Begin> {
        let parent = self.path.parent().unwrap();
        fs::create_dir_all(parent).map_err(|_| STORAGE)?;
        let _lock = self.lock().map_err(|_| STORAGE)?;
        let prior = self.read()?;
        if policy == CachePolicy::PreferCache
            && let Some(saved) = prior.as_ref()
            && saved.identity == self.identity
        {
            self.published.fetch_max(saved.generation, Ordering::SeqCst);
            return Ok(Begin::Hit(prior.unwrap()));
        }
        // Reserve a sequence number before dispatch. Equal clock readings
        // and independent station processes must still have a total order.
        let counter = self.path.with_extension("seq");
        let last: u64 = match fs::read_to_string(&counter) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            other => other.map_err(|_| STORAGE)?.parse().map_err(|_| STORAGE)?,
        };
        let next = last
            .max(prior.map_or(0, |s| s.generation))
            .max(self.published.load(Ordering::SeqCst))
            .checked_add(1)
            .ok_or(STORAGE)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|_| STORAGE)?;
        write!(tmp, "{next}").map_err(|_| STORAGE)?;
        tmp.persist(counter).map_err(|_| STORAGE)?;
        Ok(Begin::Fetch(next))
    }

    fn publish(&self, saved: Snapshot, alive: std::sync::Weak<()>) -> Result<()> {
        let bytes = serde_json::to_vec(&saved).map_err(|_| STORAGE)?;
        if bytes.len() > MAX_BYTES as usize {
            return Err(STORAGE.into());
        }
        let dir = self.lock().map_err(|_| STORAGE)?;
        if self
            .read()?
            .is_some_and(|s| s.generation >= saved.generation)
        {
            return Err(SUPERSEDED.into());
        }
        let pending = self.path.with_extension("pending");
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = File::options()
            .mode(0o600)
            .create_new(true)
            .write(true)
            .open(&pending)
            .map_err(|_| STORAGE)?;
        let pending = tempfile::TempPath::try_from_path(pending).map_err(|_| STORAGE)?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| STORAGE)?;
        // A dropped spawn_blocking handle alone does not cancel its job.
        // The rename is the commit point. Never report a post-commit error
        // as a failed refresh that supposedly preserved the old bytes.
        if !saved.valid(self.api.now()?) || alive.upgrade().is_none() {
            return Err(STORAGE.into());
        }
        pending.persist(&self.path).map_err(|_| STORAGE)?;
        self.published.fetch_max(saved.generation, Ordering::SeqCst);
        if dir.sync_all().is_err() {
            log_error!("Playlist published but directory sync failed.");
        }
        Ok(())
    }
}

pub(super) struct Pair {
    pub songs: Vec<Track>,
    pub spots: Vec<Track>,
    pub generation: u64,
    pub fresh: bool,
}

impl Library {
    pub(super) async fn api_pair(
        &self,
        api: &Arc<DataApi>,
        dir: &Path,
        guild: u64,
        policy: CachePolicy,
    ) -> Result<Pair> {
        let store = Store::new(self, api, dir, guild);
        let reader = store.clone();
        let generation = match spawn_blocking(move || reader.begin(policy))
            .await
            .map_err(|_| STORAGE)??
        {
            Begin::Hit(saved) => {
                let restore =
                    |rows: Vec<Row>| rows.into_iter().map(|r| r.track(saved.fetched)).collect();
                return Ok(Pair {
                    songs: restore(saved.songs),
                    spots: restore(saved.spots),
                    generation: saved.generation,
                    fresh: false,
                });
            }
            Begin::Fetch(n) => n,
        };
        let fetched = api.now()?;
        let (songs, spots) = api
            .playlists(self.playlist.as_ref(), self.commercials.as_ref(), fetched)
            .await?;
        let encode = |tracks: &[Track]| {
            tracks
                .iter()
                .map(Row::from_track)
                .collect::<Result<Vec<Row>>>()
        };
        let saved = Snapshot {
            generation,
            fetched,
            identity: store.identity.clone(),
            songs: encode(&songs)?,
            spots: encode(&spots)?,
        };
        let alive = Arc::new(());
        let guard = Arc::downgrade(&alive);
        spawn_blocking(move || store.publish(saved, guard))
            .await
            .map_err(|_| STORAGE)??;
        Ok(Pair {
            songs,
            spots,
            generation,
            fresh: true,
        })
    }

    pub(crate) async fn sweep_snapshot(&self, dir: &Path, guild: u64) -> Result<()> {
        let Some(api) = &self.api else { return Ok(()) };
        let store = Store::new(self, api, dir, guild);
        spawn_blocking(move || {
            if store
                .path
                .parent()
                .unwrap()
                .try_exists()
                .map_err(|_| STORAGE)?
            {
                let _lock = store.lock().map_err(|_| STORAGE)?;
                // Delete on the last scheduled pass *before* expiry. Leave
                // headroom for lock contention and scheduling delays.
                if let Some(snapshot) = store.read()? {
                    let next = store.api.now()? + super::SNAPSHOT_SWEEP.as_secs() as i64 + 5;
                    if !super::retained(snapshot.fetched, next) {
                        fs::remove_file(&store.path).map_err(|_| STORAGE)?;
                    }
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| STORAGE)?
    }
}
