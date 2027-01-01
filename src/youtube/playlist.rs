//! One operation owns both enumerations, empty checks, and the shared join.
use super::{DataApi, Error, Kind, Named, Operation, Result, Transport};
use crate::{
    media::{PlaylistId, VideoId},
    radio::{Source, Track},
};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

#[derive(Deserialize)]
struct Item {
    id: String,
    snippet: Named<Location>,
    #[serde(rename = "contentDetails")]
    content: Named<Video>,
    status: Named<Visibility>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Location {
    playlist_id: String,
    position: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Video {
    video_id: VideoId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Visibility {
    privacy_status: String,
}

#[derive(Deserialize)]
struct Playlist {
    id: String,
    #[serde(rename = "contentDetails")]
    content: Named<Count>,
    status: Named<Visibility>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    item_count: usize,
}

type Rows = Vec<Option<VideoId>>;

impl<T: Transport + Send + Sync> DataApi<T> {
    async fn confirm_empty(&self, op: &Operation<'_, T>, id: &str) -> Result<()> {
        // Unsupported collections can look empty. Only accept ordinary
        // user playlists in this offline adapter's empty-list contract.
        if !id.starts_with("PL") {
            return Err(Error::Rejected);
        }
        let mut url = self
            .base
            .join("/youtube/v3/playlists")
            .map_err(|_| Error::Rejected)?;
        url.query_pairs_mut()
            .append_pair("part", "contentDetails,status")
            .append_pair("id", id)
            .append_pair("fields", "nextPageToken,pageInfo/totalResults,items(id,contentDetails/itemCount,status/privacyStatus)");
        let page = op
            .page_with::<Named<Playlist>, _>(&url, || async { self.check_details() })
            .await?;
        let [Named(list)] = page.items.as_slice() else {
            return Err(Error::Denied);
        };
        if page.next_page_token.is_some()
            || page.page_info.ok_or(Error::Malformed)?.0.total_results != 1
            || list.id != id
            || list.content.0.item_count != 0
            || !matches!(list.status.0.privacy_status.as_str(), "public" | "unlisted")
        {
            return Err(Error::Malformed);
        }
        Ok(())
    }

    async fn items(&self, op: &Operation<'_, T>, source: Option<&PlaylistId>) -> Result<Rows> {
        let Some(id) = source.map(PlaylistId::as_str) else {
            return Ok(Vec::new());
        };
        let mut base = self
            .base
            .join("/youtube/v3/playlistItems")
            .map_err(|_| Error::Rejected)?;
        base.query_pairs_mut()
            .append_pair("part", "snippet,contentDetails,status")
            .append_pair("playlistId", id)
            .append_pair("maxResults", "50")
            .append_pair("fields", "nextPageToken,pageInfo/totalResults,items(id,snippet(playlistId,position),contentDetails/videoId,status/privacyStatus)");
        let mut url = base.clone();
        let mut tokens = HashSet::new();
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        let mut total = None;
        loop {
            let page = op
                .page_with::<Named<Item>, _>(&url, || async { self.check_details() })
                .await?;
            let count = page.page_info.ok_or(Error::Malformed)?.0.total_results;
            if *total.get_or_insert(count) != count
                || page.items.len() > 50
                || (page.items.is_empty() && count != 0)
                || rows.len() + page.items.len() > count
            {
                return Err(Error::Malformed);
            }
            for Named(item) in page.items {
                if item.id.trim().is_empty()
                    || !seen.insert(item.id)
                    || item.snippet.0.playlist_id != id
                    || item.snippet.0.position != rows.len()
                {
                    return Err(Error::Malformed);
                }
                // Keep one slot per raw item until the full sequence is proven.
                rows.push(match item.status.0.privacy_status.as_str() {
                    "public" | "unlisted" => Some(item.content.0.video_id),
                    "private" => None,
                    _ => return Err(Error::Malformed),
                });
            }
            match page.next_page_token {
                Some(token)
                    if rows.len() < count
                        && !token.trim().is_empty()
                        && tokens.insert(token.clone()) =>
                {
                    url = base.clone();
                    url.query_pairs_mut().append_pair("pageToken", &token);
                }
                None if rows.len() == count => break,
                _ => return Err(Error::Malformed),
            }
        }
        if rows.is_empty() {
            self.confirm_empty(op, id).await?;
        }
        Ok(rows)
    }

    pub(crate) async fn playlists(
        &self,
        music: Option<&PlaylistId>,
        spots: Option<&PlaylistId>,
        fetched: i64,
    ) -> Result<(Vec<Track>, Vec<Track>)> {
        let result = self
            .client
            .run(Kind::Refresh, async |op| {
                let (songs, ads) = tokio::try_join!(self.items(op, music), self.items(op, spots))?;
                let mut seen = HashSet::new();
                let ids: Vec<_> = songs
                    .iter()
                    .chain(&ads)
                    .flatten()
                    .filter(|id| seen.insert(*id))
                    .cloned()
                    .collect();
                let mut tracks = HashMap::new();
                for batch in ids.chunks(50) {
                    for track in self.details(op, batch, fetched).await? {
                        let Source::Youtube(id) = &track.source else {
                            return Err(Error::Malformed);
                        };
                        tracks.insert(id.clone(), track);
                    }
                }
                let restore = |rows: Rows| {
                    let empty = rows.is_empty();
                    let available: Vec<_> = rows
                        .into_iter()
                        .flatten()
                        .filter_map(|id| tracks.get(&id).cloned())
                        .collect();
                    if !empty && available.is_empty() {
                        return Err(Error::NoUsableRows);
                    }
                    Ok(available)
                };
                Ok((restore(songs)?, restore(ads)?))
            })
            .await;
        result.inspect_err(|err| self.note_general_limit(*err))
    }
}
