//! Playlist decisions live here, independent of Discord, file I/O and timers.
use rand::seq::SliceRandom;
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    time::Duration,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    File(PathBuf),
    Youtube(String),
}

#[derive(Debug, Clone)]
pub struct Track {
    pub source: Source,
    pub title: String,
    pub artist: String,
    pub duration: Option<Duration>,
}

impl Track {
    pub fn link(&self) -> Option<String> {
        match &self.source {
            Source::Youtube(id) => Some(format!("https://www.youtube.com/watch?v={id}")),
            Source::File(_) => None,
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
    interval: usize,
    songs_played: usize,
    spots: Vec<usize>,
}

impl Radio {
    pub fn add(&mut self, tracks: Vec<Track>) -> usize {
        let mut seen: HashSet<_> = self.songs.iter().map(|s| s.source.clone()).collect();
        let before = self.songs.len();
        self.songs
            .extend(tracks.into_iter().filter(|s| seen.insert(s.source.clone())));
        self.songs.len() - before
    }

    pub fn clear(&mut self) {
        self.songs.clear();
        self.commercials.clear();
        self.spots.clear();
        self.songs_played = 0;
        self.cursor = None;
    }

    pub fn shuffle(&mut self) {
        let current = self.cursor.map(|i| self.songs[i].source.clone());
        self.songs.shuffle(&mut rand::rng());
        self.cursor = current.and_then(|src| self.songs.iter().position(|s| s.source == src));
    }

    pub fn set_rate(&mut self, every: usize) {
        self.interval = every;
        self.songs_played = 0;
    }

    pub fn set_commercials(&mut self, tracks: Vec<Track>) {
        self.commercials = tracks;
        self.spots.clear();
    }

    pub fn matches(&self, text: &str, prefer_exact: bool) -> Vec<&Track> {
        let query = normalized(text);
        if prefer_exact {
            let exact: Vec<_> = self
                .songs
                .iter()
                .filter(|t| normalized(&t.title) == query)
                .collect();
            if !exact.is_empty() {
                return exact;
            }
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

    pub fn jump(&mut self, by: usize, back: bool) -> Option<Track> {
        let i = self.index(by, back)?;
        self.cursor = Some(i);
        self.songs_played = self.songs_played.saturating_add(1);
        Some(self.songs[i].clone())
    }

    fn ad_due(&self) -> bool {
        !self.songs.is_empty()
            && !self.commercials.is_empty()
            && self.interval > 0
            && self.songs_played >= self.interval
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
        if self.ad_due() {
            if self.spots.is_empty() {
                self.spots = (0..self.commercials.len()).collect();
                self.spots.shuffle(&mut rand::rng());
            }
            return self.spots.last().map(|&i| &self.commercials[i]);
        }
        self.relative(1, false)
    }

    /// A manual skip bypasses repeat and commercials. An explicit jump also bypasses requests.
    pub fn advance(&mut self, manual: bool) -> Option<Track> {
        if !manual && self.looping && self.last.is_some() {
            return self.last.clone();
        }
        if let Some(track) = self.queue.pop_front() {
            return Some(track);
        }
        if !manual && !self.continuous {
            return None;
        }
        if !manual && self.ad_due() {
            let spot = self.preview().cloned();
            self.spots.pop();
            self.songs_played = 0;
            return spot;
        }
        self.jump(1, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(name: &str) -> Track {
        Track {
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

    #[test]
    fn queue_and_loop_precede_commercials_and_rotation() {
        let mut r = library();
        r.set_rate(1);
        r.set_commercials(vec![song("Spot")]);
        r.last = r.advance(false);
        assert_eq!(r.last.as_ref().unwrap().title, "A");
        r.queue.extend([song("First"), song("Second")]);
        r.looping = true;
        assert_eq!(r.advance(false).unwrap().title, "A");
        assert_eq!(r.advance(true).unwrap().title, "First");
        r.looping = false;
        for expected in ["Second", "Spot", "B", "Spot", "C", "Spot", "A"] {
            assert_eq!(r.preview().unwrap().title, expected);
            assert_eq!(r.advance(false).unwrap().title, expected);
        }
    }

    #[test]
    fn jumps_wrap_and_shuffle_preserves_cursor() {
        let mut r = library();
        assert_eq!(r.relative(1, false).unwrap().title, "A");
        r.jump(1, false);
        assert_eq!(r.jump(7, true).unwrap().title, "C");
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
        assert_eq!(r.matches(" a  ", true).len(), 1);
        assert_eq!(r.matches(" a  ", false).len(), 2);
        assert_eq!(r.matches("DJ    test", false).len(), 4);
    }

    #[test]
    fn missing_or_disabled_spots_cannot_stall_playback() {
        let mut r = library();
        r.set_rate(1);
        r.advance(false);
        assert_eq!(r.advance(false).unwrap().title, "B");
        r.set_commercials(vec![song("Spot")]);
        r.set_rate(0);
        assert_eq!(r.advance(false).unwrap().title, "C");
        r.clear();
        r.queue.push_back(song("Solo"));
        assert_eq!(r.advance(false).unwrap().title, "Solo");
        assert!(r.advance(false).is_none());
    }
}
