//! Playlist decisions live here, independent of Discord, file I/O and timers.
mod search;
pub(crate) use search::rank_youtube;

use rand::seq::SliceRandom;
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    time::Duration,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    File(PathBuf),
    Youtube(crate::media::VideoId),
}

#[derive(Debug, Clone)]
pub struct Track {
    // Original API fetch start (Unix seconds), preserved by every clone.
    pub api_fetched: Option<i64>,
    pub source: Source,
    pub title: String,
    pub artist: String,
    pub duration: Option<Duration>,
}

impl Track {
    pub fn valid_at(&self, now: i64) -> bool {
        self.api_fetched
            .is_none_or(|at| crate::media::retained(at, now))
    }

    pub fn link(&self) -> Option<String> {
        match &self.source {
            Source::Youtube(id) => Some(id.url()),
            Source::File(_) => None,
        }
    }
}

/// The same source can play in rotation, by request, or on repeat.
/// Only a rotation selection can earn commercial credit.
pub enum Selection {
    Rotation(Track),
    Request(Track),
    Repeat(Track),
    Commercial(Track),
}

impl Selection {
    pub fn track(self) -> Track {
        match self {
            Self::Rotation(t) | Self::Request(t) | Self::Repeat(t) | Self::Commercial(t) => t,
        }
    }
}

fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[derive(Default)]
pub struct Radio {
    pub songs: Vec<Track>,
    pub queue: VecDeque<Track>,
    pub commercials: Vec<Track>,
    pub looping: bool,
    pub continuous: bool,
    pub last: Option<Track>,
    cursor: Option<usize>,
    session: HashSet<Source>,
    library_loaded: bool,
    shuffled: bool,
    interval: usize,
    songs_played: usize,
    rotation_pending: bool,
    spots: Vec<usize>,
}

impl Radio {
    /// A session can have songs before the first load, and a loaded library can be empty.
    pub fn library_loaded(&self) -> bool {
        self.library_loaded
    }

    /// Merge a successful scan of the configured library.
    pub fn add(&mut self, tracks: Vec<Track>) -> usize {
        let added = self.append_unique(tracks);
        self.library_loaded = true;
        added
    }

    fn append_unique(&mut self, tracks: Vec<Track>) -> usize {
        let mut seen: HashSet<_> = self.songs.iter().map(|s| s.source.clone()).collect();
        let before = self.songs.len();
        self.songs
            .extend(tracks.into_iter().filter(|s| seen.insert(s.source.clone())));
        self.songs.len() - before
    }

    pub fn add_session(&mut self, tracks: Vec<Track>) -> usize {
        let start = self.songs.len();
        let added = self.append_unique(tracks);
        self.session
            .extend(self.songs[start..].iter().map(|t| t.source.clone()));
        added
    }

    /// Replace configured tracks, preserving requests, session additions and
    /// the rotation position even if the current audio is a commercial.
    pub fn replace_library(&mut self, mut tracks: Vec<Track>) {
        let current = self.cursor.map(|i| self.songs[i].source.clone());
        tracks.extend(
            self.songs
                .drain(..)
                .filter(|t| self.session.contains(&t.source)),
        );
        self.add(tracks);
        if self.shuffled {
            self.songs.shuffle(&mut rand::rng());
        }
        self.cursor = current.and_then(|src| self.songs.iter().position(|t| t.source == src));
    }

    pub fn expire(&mut self, now: i64) {
        let current = self.cursor.map(|i| self.songs[i].source.clone());
        let before = (self.songs.len(), self.commercials.len());
        self.songs.retain(|t| t.valid_at(now));
        self.queue.retain(|t| t.valid_at(now));
        self.commercials.retain(|t| t.valid_at(now));
        if before.0 != self.songs.len() {
            self.session
                .retain(|src| self.songs.iter().any(|t| &t.source == src));
            self.cursor = current.and_then(|src| self.songs.iter().position(|t| t.source == src));
        }
        if before.1 != self.commercials.len() {
            self.spots.clear();
        }
        if before != (self.songs.len(), self.commercials.len()) {
            self.library_loaded = false;
        }
        if self.last.as_ref().is_some_and(|t| !t.valid_at(now)) {
            self.last = None;
        }
    }

    pub fn clear(&mut self) {
        self.songs.clear();
        self.session.clear();
        self.library_loaded = false;
        self.shuffled = false;
        self.commercials.clear();
        self.spots.clear();
        self.songs_played = 0;
        self.rotation_pending = false;
        self.cursor = None;
    }

    pub fn shuffle(&mut self) {
        self.shuffled = true;
        let current = self.cursor.map(|i| self.songs[i].source.clone());
        self.songs.shuffle(&mut rand::rng());
        self.cursor = current.and_then(|src| self.songs.iter().position(|s| s.source == src));
    }

    pub fn set_rate(&mut self, every: usize) {
        self.interval = every;
        self.songs_played = 0;
        self.rotation_pending = false;
    }

    pub fn set_commercials(&mut self, tracks: Vec<Track>) {
        self.commercials = tracks;
        self.spots.clear();
    }

    /// Direct play and queue requests must never select a guessed spelling.
    pub fn request_matches(&self, text: &str) -> Vec<&Track> {
        let query = normalized(text);
        let exact: Vec<_> = self
            .songs
            .iter()
            .filter(|t| normalized(&t.title) == query)
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        self.songs
            .iter()
            .filter(|t| {
                normalized(&t.title).contains(&query) || normalized(&t.artist).contains(&query)
            })
            .collect()
    }

    // With no cursor, offset 1 points at the first song, as in the list command.
    fn index(&self, by: usize, back: bool) -> Option<usize> {
        let n = self.songs.len();
        if n == 0 {
            return None;
        }
        let start = self.cursor.unwrap_or(if back { 0 } else { n - 1 });
        let step = by % n;
        Some((start + if back { n - step } else { step }) % n)
    }

    pub fn relative(&self, by: usize, back: bool) -> Option<&Track> {
        self.index(by, back).map(|i| &self.songs[i])
    }

    pub fn jump(&mut self, by: usize, back: bool) -> Option<Selection> {
        let i = self.index(by, back)?;
        self.cursor = Some(i);
        Some(Selection::Rotation(self.songs[i].clone()))
    }

    // A skip can select the next track before the old stream stops. Keep
    // credit with the stream that is actually playing until it finishes.
    pub fn begin(&mut self, selection: Selection) -> Track {
        self.rotation_pending = matches!(selection, Selection::Rotation(_));
        let track = selection.track();
        self.last = Some(track.clone());
        track
    }

    pub fn finish(&mut self, elapsed: Duration) {
        if std::mem::take(&mut self.rotation_pending) && !elapsed.is_zero() {
            self.songs_played = self.songs_played.saturating_add(1);
        }
    }

    fn ad_due(&self, played: usize) -> bool {
        !self.songs.is_empty()
            && !self.commercials.is_empty()
            && self.interval > 0
            && played >= self.interval
    }

    pub fn preview(&mut self) -> Option<&Track> {
        if self.looping && self.last.is_some() {
            return self.last.as_ref();
        }
        if !self.queue.is_empty() {
            return self.queue.front();
        }
        if !self.continuous {
            return None;
        }
        // Predict the next track assuming the current song plays. Only
        // finish() can commit that song to the commercial interval.
        let projected = self
            .songs_played
            .saturating_add(usize::from(self.rotation_pending));
        if self.ad_due(projected) {
            if self.spots.is_empty() {
                self.spots = (0..self.commercials.len()).collect();
                self.spots.shuffle(&mut rand::rng());
            }
            return self.spots.last().map(|&i| &self.commercials[i]);
        }
        self.relative(1, false)
    }

    /// A manual skip bypasses repeat and commercials. An explicit jump also bypasses requests.
    pub fn advance(&mut self, manual: bool) -> Option<Selection> {
        if !manual && self.looping && self.last.is_some() {
            return self.last.clone().map(Selection::Repeat);
        }
        if let Some(track) = self.queue.pop_front() {
            return Some(Selection::Request(track));
        }
        if !manual && !self.continuous {
            return None;
        }
        if !manual && self.ad_due(self.songs_played) {
            let spot = self.preview().cloned();
            self.spots.pop();
            self.songs_played = 0;
            return spot.map(Selection::Commercial);
        }
        self.jump(1, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(name: &str) -> Track {
        Track {
            api_fetched: None,
            source: Source::File(name.into()),
            title: name.into(),
            artist: "DJ Test".into(),
            duration: None,
        }
    }
    fn library() -> Radio {
        let mut radio = Radio {
            continuous: true,
            ..Default::default()
        };
        radio.add(vec![song("A"), song("B"), song("C")]);
        radio
    }

    fn play(r: &mut Radio, manual: bool) -> Track {
        let selection = r.advance(manual).unwrap();
        let track = r.begin(selection);
        r.finish(Duration::from_secs(1));
        track
    }

    #[test]
    fn session_tracks_and_requests_do_not_mark_the_library_loaded() {
        let mut r = Radio::default();
        r.queue.push_back(song("Request"));
        assert!(!r.library_loaded());
        assert_eq!(r.add_session(vec![song("Extra"), song("Extra")]), 1);
        assert!(!r.library_loaded());

        assert_eq!(r.add(vec![song("Extra"), song("A")]), 1);
        assert!(r.library_loaded());
        assert_eq!(r.add_session(vec![song("B")]), 1);
        assert!(r.library_loaded());

        r.clear();
        assert!(!r.library_loaded());
        assert!(r.songs.is_empty());
        assert_eq!(r.advance(true).unwrap().track().title, "Request");
    }

    #[test]
    fn empty_scans_and_forced_updates_count_as_library_loads() {
        let mut r = Radio::default();
        assert_eq!(r.add(Vec::new()), 0);
        assert!(r.library_loaded());
        r.clear();
        r.replace_library(Vec::new());
        assert!(r.library_loaded());
        assert!(r.songs.is_empty());

        r.clear();
        r.add_session(vec![song("Extra")]);
        r.replace_library(vec![song("A")]);
        assert!(r.library_loaded());
        assert_eq!(r.songs.len(), 2);
        assert_eq!(r.songs[1].title, "Extra");
    }

    #[test]
    fn queue_and_loop_precede_commercials_and_rotation() {
        let mut r = library();
        r.set_rate(1);
        r.set_commercials(vec![song("Spot")]);
        assert_eq!(play(&mut r, false).title, "A");
        r.queue.extend([song("First"), song("Second")]);
        r.looping = true;
        assert_eq!(play(&mut r, false).title, "A");
        assert_eq!(play(&mut r, true).title, "First");
        r.looping = false;
        for expected in ["Second", "Spot", "B", "Spot", "C", "Spot", "A"] {
            assert_eq!(r.preview().unwrap().title, expected);
            assert_eq!(play(&mut r, false).title, expected);
        }
    }

    #[test]
    fn failed_and_immediately_skipped_songs_do_not_earn_credit() {
        let mut r = library();
        r.set_rate(2);
        r.set_commercials(vec![song("Spot")]);
        let failed = r.advance(true).unwrap();
        assert_eq!(r.begin(failed).title, "A");
        r.finish(Duration::ZERO);
        assert_eq!(play(&mut r, true).title, "B");
        assert_eq!(r.preview().unwrap().title, "C");

        let skipped = r.advance(false).unwrap();
        assert_eq!(r.begin(skipped).title, "C");
        assert_eq!(r.preview().unwrap().title, "Spot");
        // Manual skips choose a successor before the old stream is stopped.
        let next = r.advance(true).unwrap();
        r.finish(Duration::ZERO);
        assert_eq!(r.preview().unwrap().title, "B");
        assert_eq!(r.begin(next).title, "A");
        r.finish(Duration::from_millis(20));
        assert_eq!(play(&mut r, false).title, "Spot");
    }

    #[test]
    fn partial_play_counts_once_even_when_the_same_song_repeats_or_is_requested() {
        let mut r = library();
        r.set_rate(2);
        r.set_commercials(vec![song("Spot")]);
        let first = r.advance(false).unwrap();
        r.begin(first);
        r.finish(Duration::from_millis(20));
        r.finish(Duration::from_millis(20));
        r.looping = true;
        assert_eq!(play(&mut r, false).title, "A");
        r.looping = false;
        r.queue.push_back(song("A"));
        assert_eq!(play(&mut r, false).title, "A");
        assert_eq!(play(&mut r, false).title, "B");
        assert_eq!(play(&mut r, false).title, "Spot");
    }

    #[test]
    fn resetting_the_interval_discards_credit_for_the_current_rotation() {
        let mut r = library();
        r.set_rate(1);
        r.set_commercials(vec![song("Spot")]);
        let first = r.advance(false).unwrap();
        r.begin(first);
        r.set_rate(1);
        r.finish(Duration::from_secs(1));
        let second = r.advance(false).unwrap();
        assert_eq!(r.begin(second).title, "B");
        r.clear();
        r.add(vec![song("New")]);
        r.set_commercials(vec![song("Spot")]);
        r.finish(Duration::from_secs(1));
        assert_eq!(play(&mut r, false).title, "New");
        assert_eq!(play(&mut r, false).title, "Spot");
    }

    #[test]
    fn jumps_wrap_and_shuffle_preserves_cursor() {
        let mut r = library();
        assert_eq!(r.relative(1, false).unwrap().title, "A");
        r.jump(1, false);
        assert_eq!(r.jump(7, true).unwrap().track().title, "C");
        r.shuffle();
        assert_eq!(r.relative(0, false).unwrap().title, "C");
        assert!(r.jump(usize::MAX, true).is_some());
        r.clear();
        assert!(r.jump(1, true).is_none());
        assert!(r.advance(false).is_none());
    }

    #[test]
    fn dedup_by_source_and_search_by_artist_or_title() {
        let mut r = library();
        assert_eq!(r.add(vec![song("A"), song("A b"), song("A b")]), 1);
        assert_eq!(r.request_matches(" a  ").len(), 1);
        assert_eq!(r.find(" a  ").len(), 2);
        assert_eq!(r.request_matches("DJ    test").len(), 4);
    }

    #[test]
    fn full_update_keeps_the_cursor_queue_and_session_additions() {
        let mut r = library();
        let current = r.jump(2, false).unwrap();
        r.begin(current);
        r.queue.push_back(song("Request"));
        r.add_session(vec![song("Extra"), song("B")]);
        let mut renamed = song("B");
        renamed.title = "Renamed".into();
        r.replace_library(vec![renamed, song("D"), song("D")]);
        assert_eq!(r.songs.len(), 3);
        assert_eq!(r.relative(0, false).unwrap().title, "Renamed");
        assert_eq!(r.last.as_ref().unwrap().title, "B");
        r.finish(Duration::from_secs(1));
        assert_eq!(play(&mut r, false).title, "Request");
        assert_eq!(play(&mut r, false).title, "D");
        assert_eq!(play(&mut r, false).title, "Extra");
        r.clear();
        r.replace_library(vec![song("New")]);
        assert_eq!(r.songs.len(), 1);
    }

    #[test]
    fn full_update_handles_removed_current_track_and_replaces_spots() {
        let mut r = library();
        r.set_rate(1);
        r.set_commercials(vec![song("Old spot")]);
        r.shuffle();
        let current = r.jump(3, false).unwrap();
        r.begin(current);
        assert_eq!(r.preview().unwrap().title, "Old spot");
        r.replace_library(vec![song("New")]);
        r.set_commercials(vec![song("New spot")]);
        r.finish(Duration::from_secs(1));
        assert_eq!(play(&mut r, false).title, "New spot");
        assert_eq!(play(&mut r, false).title, "New");
    }

    #[test]
    fn missing_or_disabled_spots_cannot_stall_playback() {
        let mut r = library();
        r.set_rate(1);
        play(&mut r, false);
        assert_eq!(play(&mut r, false).title, "B");
        r.set_commercials(vec![song("Spot")]);
        r.set_rate(0);
        assert_eq!(play(&mut r, false).title, "C");
        r.clear();
        r.queue.push_back(song("Solo"));
        assert_eq!(play(&mut r, false).title, "Solo");
        assert!(r.advance(false).is_none());
    }
}
