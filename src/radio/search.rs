//! Rank library and YouTube suggestions without changing the rotation.
use super::{Radio, Track};
use icu_normalizer::{DecomposingNormalizer, properties::CanonicalCombiningClassMap};
use rapidfuzz::distance::osa;

// Keep the original spelling for display. Treat punctuation as word boundaries,
// except for apostrophes inside words such as "don't".
fn fold(text: &str) -> String {
    let marks = CanonicalCombiningClassMap::new();
    let decomposed = DecomposingNormalizer::new_nfkd().normalize(text);
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in decomposed.chars() {
        if matches!(c, '\'' | '’') || (!c.is_ascii() && marks.get_u8(c) != 0) {
            continue;
        }
        if c.is_alphanumeric() {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.extend(c.to_lowercase());
        } else {
            space = true;
        }
    }
    out
}

struct Term<'a> {
    text: &'a str,
    len: usize,
    allow_typos: bool,
    pattern: osa::BatchComparator<char>,
}

impl<'a> Term<'a> {
    fn new(text: &'a str, multi_word: bool) -> Self {
        let len = text.chars().count();
        Self {
            text,
            len,
            // Allow a missing letter in "daft pnk", but don't guess at short
            // names on their own, track numbers or years.
            allow_typos: (len >= 4 || (multi_word && len == 3))
                && !text.chars().any(char::is_numeric),
            pattern: osa::BatchComparator::new(text.chars()),
        }
    }

    // Compare whole words for typos. Missing, extra, replaced and swapped
    // adjacent letters each cost one edit. Literal fragments outrank guesses.
    fn cost(&self, word: &str) -> Option<(usize, usize)> {
        if word == self.text {
            return Some((0, 0));
        }
        if self.len >= 3 && word.starts_with(self.text) {
            return Some((0, 1));
        }
        if self.len >= 4 && word.contains(self.text) {
            return Some((0, 2));
        }
        if !self.allow_typos {
            return None;
        }
        let length = word.chars().count();
        // Allow one edit per four characters, capped at two per word.
        let budget = (self.len.max(length) / 4).min(2);
        if budget == 0 || self.len.abs_diff(length) > budget {
            return None;
        }
        let edits = self.pattern.distance(word.chars());
        (edits <= budget).then_some((edits, 0))
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Title,
    Artist,
    Phrase,
    Words,
    Partial(usize),
    Typo(usize, usize),
}

// Match "daftpunk" inside "Daft Punk - ...", but not "love" inside "all over".
fn phrase(field: &str, joined: &str) -> bool {
    let mut words = field.split_ascii_whitespace();
    while let Some(first) = words.next() {
        let mut remaining = joined;
        for word in std::iter::once(first).chain(words.clone()) {
            let Some(rest) = remaining.strip_prefix(word) else {
                break;
            };
            if rest.is_empty() {
                return true;
            }
            remaining = rest;
        }
    }
    false
}

fn rank(query: &str, joined: &str, terms: &[Term], title: &str, artist: &str) -> Option<Rank> {
    if title == query {
        return Some(Rank::Title);
    }
    if artist == query {
        return Some(Rank::Artist);
    }
    if phrase(title, joined) || phrase(artist, joined) {
        return Some(Rank::Phrase);
    }

    // Every term must be accounted for, even if the artist and song appear
    // in different fields or the listener entered them in reverse order.
    let words = title
        .split_ascii_whitespace()
        .chain(artist.split_ascii_whitespace());
    let mut edits = 0;
    let mut partial = 0;
    for term in terms {
        // One term can span several whole words within a field, as in
        // "DaftPunk Time". Check that literal match before charging for typos.
        if terms.len() > 1 && (phrase(title, term.text) || phrase(artist, term.text)) {
            continue;
        }
        let (distance, penalty) = words.clone().filter_map(|word| term.cost(word)).min()?;
        edits += distance;
        partial += penalty;
    }
    Some(if edits > 0 {
        Rank::Typo(edits, partial)
    } else if partial > 0 {
        Rank::Partial(partial)
    } else {
        Rank::Words
    })
}

fn ranker(query: &str) -> impl Fn(&str, &str) -> Option<Rank> + '_ {
    let joined = query.replace(' ', "");
    let multi_word = query.contains(' ');
    let terms: Vec<_> = query
        .split_ascii_whitespace()
        .map(|word| Term::new(word, multi_word))
        .collect();
    move |title, artist| rank(query, &joined, &terms, title, artist)
}

impl Radio {
    pub fn find(&self, text: &str) -> Vec<&Track> {
        let query = fold(text);
        if query.is_empty() {
            return Vec::new();
        }
        let score = ranker(&query);
        let mut hits = Vec::new();
        for song in &self.songs {
            let title = fold(&song.title);
            let artist = fold(&song.artist);
            if let Some(rank) = score(&title, &artist) {
                hits.push(((rank, title, artist), song));
            }
        }
        // When the query already matched literally, don't pad the results
        // with similar words (e.g. "Live" for "Love").
        if hits.iter().any(|((rank, ..), _)| *rank <= Rank::Partial(1)) {
            hits.retain(|((rank, ..), _)| !matches!(rank, Rank::Typo(..)));
        }
        hits.sort_by(|a, b| a.0.cmp(&b.0));
        hits.into_iter().map(|(_, song)| song).collect()
    }
}

// YouTube can mix music with interviews and unrelated videos using the same
// phrase. Break ties with the provider's original order and keep alternate takes.
pub(crate) fn rank_youtube(text: &str, tracks: &mut Vec<Track>) {
    let mut seen = std::collections::HashSet::new();
    tracks.retain(|track| seen.insert(track.source.clone()));
    let query = fold(text);
    if query.is_empty() {
        return;
    }
    let score = ranker(&query);
    tracks.sort_by_cached_key(|song| {
        let title = fold(&song.title);
        let artist = fold(&song.artist);
        let relevance = score(&title, &artist);
        let music = artist.ends_with(" topic")
            || artist.ends_with("vevo")
            || title.split_ascii_whitespace().any(|word| {
                matches!(
                    word,
                    "music"
                        | "lyrics"
                        | "lyric"
                        | "audio"
                        | "visualizer"
                        | "remix"
                        | "instrumental"
                )
            });
        (relevance.is_none(), relevance, !music)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radio::Source;

    fn station(entries: &[(&str, &str)]) -> Radio {
        let mut radio = Radio::default();
        radio.add(
            entries
                .iter()
                .enumerate()
                .map(|(i, &(title, artist))| Track {
                    api_fetched: None,
                    source: Source::File(format!("{i}.wav").into()),
                    title: title.into(),
                    artist: artist.into(),
                    duration: None,
                })
                .collect(),
        );
        radio
    }

    fn titles<'a>(radio: &'a Radio, text: &str) -> Vec<&'a str> {
        radio
            .find(text)
            .into_iter()
            .map(|t| t.title.as_str())
            .collect()
    }

    #[test]
    fn rank_youtube_prefers_matching_music_and_keeps_distinct_versions() {
        let mut tracks = station(&[
            ("Indianapolis travel guide", "Visit"),
            ("MR Indianapolis-North: Recruiters Listen", "Recruiters"),
            ("Keiser B - \"Mr. Indianapolis\" (Music Video)", "Keiser B"),
            ("Mr Indianapolis (Live)", "Keiser B - Topic"),
            ("Unrelated official audio", "Elsewhere"),
            ("Mr. Indianapolis", "Keiser B"),
        ])
        .songs;
        for (i, track) in tracks.iter_mut().enumerate() {
            track.source = Source::Youtube(format!("{i:011}").parse().unwrap());
        }
        tracks.push(tracks[2].clone());
        rank_youtube("mr indianapolis", &mut tracks);
        let order: Vec<_> = tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(
            order,
            [
                "Mr. Indianapolis",
                "Keiser B - \"Mr. Indianapolis\" (Music Video)",
                "Mr Indianapolis (Live)",
                "MR Indianapolis-North: Recruiters Listen",
                "Unrelated official audio",
                "Indianapolis travel guide",
            ]
        );
    }

    #[test]
    fn corrects_typos_for_suggestions_without_changing_direct_matches() {
        let radio = station(&[
            ("Graffiti", "CHVRCHES"),
            ("CHVRCHES - Bury It", "Uploader"),
            ("Elsewhere", "Unrelated"),
        ]);
        for query in ["CHVCHES", "chvrrches", "churches", "chrvches", "chvr"] {
            assert_eq!(
                titles(&radio, query),
                ["CHVRCHES - Bury It", "Graffiti"],
                "{query}"
            );
        }
        assert_eq!(titles(&radio, "grafiti CHVCHES"), ["Graffiti"]);
        assert!(radio.request_matches("CHVCHES").is_empty());
        assert!(radio.find("chvches unrelated").is_empty());
        assert!(radio.queue.is_empty());
        assert!(radio.last.is_none());
    }

    #[test]
    fn handles_accents_punctuation_and_spacing_across_fields() {
        let radio = station(&[
            ("Déjà Vu", "Beyoncé"),
            ("blink-182 - What's My Age Again?", "Uploader"),
            ("One More Time", "Daft Punk"),
            ("All Over", "Someone"),
        ]);
        for (text, expected) in [
            ("BEYONCE   deja", "Déjà Vu"),
            ("vu beyonce\u{301}", "Déjà Vu"),
            ("blink182", "blink-182 - What's My Age Again?"),
            ("whats age", "blink-182 - What's My Age Again?"),
            ("DaftPunk", "One More Time"),
            ("daft pnk", "One More Time"),
        ] {
            assert_eq!(titles(&radio, text), [expected], "{text}");
        }
        assert!(radio.find("love").is_empty());
    }

    #[test]
    fn compact_terms_match_whole_words_in_one_field_at_a_time() {
        let radio = station(&[
            ("One More Time", "Daft Punk"),
            ("What's My Age Again?", "blink-182"),
            ("All Over", "Someone"),
        ]);
        for text in [
            "DaftPunk Time",
            "Time DaftPunk",
            "DaftPunk One More Time",
            "OneMoreTime DaftPunk",
            "DaftPunk Tmie",
        ] {
            assert_eq!(titles(&radio, text), ["One More Time"], "{text}");
        }
        assert_eq!(titles(&radio, "blink182 age"), ["What's My Age Again?"]);
        for text in [
            "blink183 age",
            "TimeDaft more",
            "love someone",
            "DaftPunk age",
        ] {
            assert!(radio.find(text).is_empty(), "{text}");
        }
        assert!(radio.request_matches("DaftPunk Time").is_empty());
    }

    #[test]
    fn ranks_titles_artists_phrases_and_partials_without_adding_noise() {
        let mut radio = station(&[
            ("Lovers", "DJ"),
            ("Live", "DJ"),
            ("All My Love", "DJ"),
            ("Another Song", "Love"),
            ("Love", "DJ"),
        ]);
        let expected = ["Love", "Another Song", "All My Love", "Lovers"];
        assert_eq!(titles(&radio, "love"), expected);
        radio.songs.reverse();
        assert_eq!(titles(&radio, "love"), expected);
    }

    #[test]
    fn avoids_guesses_for_short_or_numeric_queries_and_empty_input() {
        let radio = station(&[("Peg", "Steely Dan"), ("1999", "Prince"), ("Intro", "U2")]);
        for text in ["", " ** ", "leg", "1998", "u3", "zzzzzzzzzzzz"] {
            assert!(radio.find(text).is_empty(), "{text}");
        }
        assert_eq!(titles(&radio, "u2"), ["Intro"]);
        assert_eq!(titles(&radio, "peg stely dan"), ["Peg"]);
    }
}
