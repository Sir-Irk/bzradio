//! One snapshot per server. Publish it only after both lists have loaded.
use super::{Library, PlaylistId, Result, Video};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    PreferCache,
    Fetch,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Playlists {
    music: Option<String>,
    commercials: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Snapshot {
    sources: Playlists,
    pub(super) songs: Vec<Video>,
    pub(super) spots: Vec<Video>,
}

impl Snapshot {
    fn read(path: &Path, sources: &Playlists) -> Option<Self> {
        let saved: Self = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        if saved.sources != *sources
            || (sources.music.is_none() && !saved.songs.is_empty())
            || (sources.commercials.is_none() && !saved.spots.is_empty())
            || !saved.songs.iter().chain(&saved.spots).all(Video::valid)
        {
            return None;
        }
        Some(saved)
    }

    fn save(&self, path: &Path, alive: std::sync::Weak<()>) -> Result<()> {
        let dir = path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&serde_json::to_vec(self)?)?;
        tmp.as_file().sync_all()?;
        if alive.upgrade().is_none() {
            return Err("Cancelled playlist save.".into());
        }
        tmp.persist(path)?;
        Ok(())
    }
}

impl Library {
    async fn fetch_list(&self, id: Option<&PlaylistId>) -> Result<Vec<Video>> {
        match id {
            Some(id) => self.cli()?.playlist(id).await,
            None => Ok(Vec::new()),
        }
    }

    pub(super) async fn configured_playlists(
        &self,
        path: &Path,
        policy: CachePolicy,
    ) -> Result<(Snapshot, bool)> {
        self.cli()?;
        let sources = Playlists {
            music: self.playlist.as_ref().map(PlaylistId::url),
            commercials: self.commercials.as_ref().map(PlaylistId::url),
        };
        let sources = if policy == CachePolicy::PreferCache {
            let file = path.to_owned();
            let (saved, sources) =
                tokio::task::spawn_blocking(move || (Snapshot::read(&file, &sources), sources))
                    .await?;
            if let Some(saved) = saved {
                log_info!("Loaded cached playlists from {}", path.display());
                return Ok((saved, false));
            }
            sources
        } else {
            sources
        };

        let fresh = Snapshot {
            songs: self.fetch_list(self.playlist.as_ref()).await?,
            spots: self.fetch_list(self.commercials.as_ref()).await?,
            sources,
        };
        let file = path.to_owned();
        let alive = std::sync::Arc::new(());
        let guard = std::sync::Arc::downgrade(&alive);
        let (saved, fresh) =
            tokio::task::spawn_blocking(move || (fresh.save(&file, guard), fresh)).await?;
        if let Err(err) = saved {
            log_error!("Could not save playlist cache {}: {err}", path.display());
            // Allow a cold start on read-only storage, but never claim a manual
            // refresh succeeded if the old snapshot would return on restart.
            if policy == CachePolicy::Fetch {
                return Err(
                    "Could not save the playlist cache. Check disk space and permissions.".into(),
                );
            }
        } else {
            log_info!("Saved fresh playlists to {}", path.display());
        }
        Ok((fresh, true))
    }
}
