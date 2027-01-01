//! Catalog only. No audio, credentials or live initialization.
use super::{Client, Error, Kind, Named, Operation, Result, Transport, budget::Budget};
use crate::{
    media::{Catalog, Suggestions, VideoId},
    radio::{Source, Track},
};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::time::Instant;
use url::Url;

const MAX_RESULTS: usize = 10;
const CACHE_ROWS: usize = 32;
const CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
struct SearchRow {
    id: SearchId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchId {
    video_id: VideoId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    id: VideoId,
    status: Named<Status>,
    snippet: Option<Named<Snippet>>,
    content_details: Option<Named<Content>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    privacy_status: String,
    upload_status: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snippet {
    title: String,
    channel_title: String,
}

#[derive(Deserialize)]
struct Content {
    duration: Option<String>,
}

pub(super) fn duration(text: &str) -> Option<Duration> {
    // Restrict Jiff's broader grammar to video lengths. A video day is
    // exactly 86400 seconds, independent of civil time or daylight saving.
    if !text.starts_with('P')
        || !text
            .bytes()
            .all(|b| b.is_ascii_digit() || b"PDTHMS.,".contains(&b))
    {
        return None;
    }
    let span: jiff::Span = text.parse().ok()?;
    let elapsed = span
        .to_duration(jiff::SpanRelativeTo::days_are_24_hours())
        .ok()?;
    Duration::try_from(elapsed).ok().filter(|d| !d.is_zero())
}

impl Detail {
    fn track(self, fetched: i64) -> Result<Option<Track>> {
        if !matches!(self.status.0.privacy_status.as_str(), "public" | "unlisted")
            || self.status.0.upload_status != "processed"
        {
            return Ok(None);
        }
        let snippet = self.snippet.ok_or(Error::Malformed)?.0;
        if !crate::media::valid_text(&snippet.title)
            || !crate::media::valid_text(&snippet.channel_title)
        {
            return Err(Error::Malformed);
        }
        Ok(Some(Track {
            api_fetched: Some(fetched),
            source: Source::Youtube(self.id),
            title: snippet.title,
            artist: snippet.channel_title,
            duration: self
                .content_details
                .and_then(|c| c.0.duration)
                .as_deref()
                .and_then(duration),
        }))
    }
}

#[derive(Default)]
struct Queries {
    // The fully encoded, credential-free request includes all options.
    rows: VecDeque<(Url, Instant, i64, Vec<Track>)>,
    pending: HashSet<Url>,
}

struct Pending<'a>(&'a Mutex<Queries>, &'a Url);

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().pending.remove(self.1);
    }
}

#[derive(Default)]
pub(super) struct Counts {
    pub searches: AtomicUsize,
    pub details: AtomicUsize,
    pub hits: AtomicUsize,
    pub blocked: AtomicUsize,
}

pub(crate) struct DataApi<T = reqwest::Client> {
    pub(super) client: Client<T>,
    pub(super) base: Url,
    budget: Budget,
    queries: Mutex<Queries>,
    pub(super) counts: Counts,
    details_closed: Mutex<Option<jiff::civil::Date>>,
}

impl<T: Transport + Send + Sync> DataApi<T> {
    pub(super) fn new(client: Client<T>, base: Url, budget: Budget) -> Self {
        Self {
            client,
            base,
            budget,
            queries: Mutex::default(),
            counts: Counts::default(),
            details_closed: Mutex::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture_dir(&self) -> &std::path::Path {
        self.budget.path.parent().unwrap()
    }

    pub(crate) fn now(&self) -> Result<i64> {
        self.budget.now()
    }

    pub(crate) fn expire_queries(&self) {
        let now = self.now().ok();
        self.queries
            .lock()
            .unwrap()
            .rows
            .retain(|(_, at, wall, _)| {
                at.elapsed() < CACHE_TTL && now.is_some_and(|n| (0..300).contains(&(n - wall)))
            });
    }

    // Do not spend searches if we already know the separate general
    // bucket cannot provide details. Cache hits bypass this check.
    pub(super) fn check_details(&self) -> Result<()> {
        let closed = *self.details_closed.lock().unwrap();
        if let Some(until) = closed
            && self.budget.reset()? <= until
        {
            return Err(Error::Quota);
        }
        Ok(())
    }

    pub(super) fn note_general_limit(&self, error: Error) {
        if error == Error::Quota
            && let Ok(reset) = self.budget.reset()
        {
            *self.details_closed.lock().unwrap() = Some(reset);
        }
    }

    pub(super) async fn details(
        &self,
        op: &Operation<'_, T>,
        ids: &[VideoId],
        fetched: i64,
    ) -> Result<Vec<Track>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut url = self
            .base
            .join("/youtube/v3/videos")
            .map_err(|_| Error::Rejected)?;
        url.query_pairs_mut()
            .append_pair("part", "snippet,contentDetails,status")
            .append_pair("id", &ids.iter().map(ToString::to_string).collect::<Vec<_>>().join(","))
            .append_pair("fields", "items(id,snippet(title,channelTitle),contentDetails/duration,status(privacyStatus,uploadStatus))");
        let page = op
            .page_with::<Named<Detail>, _>(&url, || async {
                self.check_details()?;
                self.counts.details.fetch_add(1, Relaxed);
                Ok(())
            })
            .await
            .inspect_err(|err| self.note_general_limit(*err))?;
        let mut by_id = HashMap::new();
        if page.next_page_token.is_some() || page.items.len() > 50 {
            return Err(Error::Malformed);
        }
        for Named(row) in page.items {
            if matches!(op.kind, Kind::Refresh) && !ids.contains(&row.id) {
                return Err(Error::Malformed);
            }
            if ids.contains(&row.id) && by_id.insert(row.id.clone(), row.track(fetched)?).is_some()
            {
                // Conflicting availability or metadata cannot safely select a recording.
                return Err(Error::Malformed);
            }
        }
        Ok(ids
            .iter()
            .filter_map(|id| by_id.remove(id).flatten())
            .collect())
    }

    pub(super) async fn lookup(&self, id: &VideoId) -> Result<Track> {
        self.client
            .run(Kind::Lookup, async |op| {
                self.details(op, std::slice::from_ref(id), self.now()?)
                    .await?
                    .pop()
                    .ok_or(Error::Unavailable)
            })
            .await
    }

    pub(super) async fn suggestions(&self, query: &str) -> Result<Suggestions> {
        let fetched = Instant::now();
        let sent = OnceLock::new();
        let result = self
            .client
            .run(Kind::Search, async |op| {
                let wall = self.now()?;
                let mut url = self
                    .base
                    .join("/youtube/v3/search")
                    .map_err(|_| Error::Rejected)?;
                url.query_pairs_mut()
                    .append_pair("part", "snippet")
                    .append_pair("type", "video")
                    .append_pair("order", "relevance")
                    .append_pair("maxResults", &MAX_RESULTS.to_string())
                    .append_pair("q", query)
                    .append_pair("fields", "items(id/videoId)");
                {
                    self.expire_queries();
                    let mut cache = self.queries.lock().unwrap();
                    if let Some((_, _, _, tracks)) = cache.rows.iter().find(|(key, ..)| key == &url)
                    {
                        self.counts.hits.fetch_add(1, Relaxed);
                        return Ok(Suggestions {
                            tracks: tracks.clone(),
                            fetched: None,
                        });
                    }
                    if !cache.pending.insert(url.clone()) {
                        return Err(Error::Busy);
                    }
                }
                let _pending = Pending(&self.queries, &url);
                let page = op
                    .page_with::<SearchRow, _>(&url, || async {
                        self.check_details()?;
                        let slot = self.budget.reserve().await?;
                        // A sibling may have received a limit while the
                        // durable write was in progress.
                        self.client.wait_for_rate_limit(op.deadline).await?;
                        op.check_deadline()?;
                        self.check_details()?;
                        let _ = sent.set(slot.commit()?);
                        self.counts.searches.fetch_add(1, Relaxed);
                        Ok(())
                    })
                    .await;
                let page = match page {
                    Err(Error::Quota) => {
                        let Some(&reset) = sent.get() else {
                            return Err(Error::Quota);
                        };
                        if self.budget.exhaust(reset).await.is_err() {
                            log_error!("Could not persist YouTube search exhaustion.");
                        }
                        return Err(Error::SearchExhausted);
                    }
                    result => result?,
                };
                if page.items.len() > MAX_RESULTS {
                    return Err(Error::Malformed);
                }
                let mut ids = Vec::new();
                for row in page.items {
                    if !ids.contains(&row.id.video_id) {
                        ids.push(row.id.video_id);
                    }
                }
                let tracks = self.details(op, &ids, wall).await?;
                op.check_deadline()?;
                let mut cache = self.queries.lock().unwrap();
                if cache.rows.len() == CACHE_ROWS {
                    cache.rows.pop_front();
                }
                cache
                    .rows
                    .push_back((url.clone(), fetched, wall, tracks.clone()));
                Ok(Suggestions {
                    tracks,
                    fetched: Some(fetched),
                })
            })
            .await;
        if result.is_err() && sent.get().is_none() {
            self.counts.blocked.fetch_add(1, Relaxed);
        }
        result
    }
}

impl<T: Transport + Send + Sync> Catalog for DataApi<T> {
    async fn video(&self, id: &VideoId) -> crate::Result<Track> {
        Ok(self.lookup(id).await?)
    }

    async fn search(&self, query: &str) -> crate::Result<Suggestions> {
        Ok(self.suggestions(query).await?)
    }
}
