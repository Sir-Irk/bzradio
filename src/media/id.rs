//! Only validated IDs cross the catalog, disk snapshot and playback boundaries.
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};
use url::Url;

const INVALID: &str = "Invalid YouTube link or ID.";

fn valid(id: &str) -> bool {
    id.bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn extract(text: &str, playlist: bool) -> Result<String, &'static str> {
    let text = text
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(text);
    if valid(text) {
        return Ok(text.to_owned());
    }
    if !text.starts_with("https://")
        || text.contains(['\\', '<', '>'])
        || text.chars().any(char::is_whitespace)
    {
        return Err("Use a YouTube HTTPS link.");
    }
    let url = Url::parse(text).map_err(|_| INVALID)?;
    let host = url.host_str().ok_or(INVALID)?;
    if !matches!(
        host,
        "youtube.com" | "www.youtube.com" | "music.youtube.com" | "m.youtube.com" | "youtu.be"
    ) || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err("Use a YouTube HTTPS link.");
    }
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    let short = if host == "youtu.be" {
        path.strip_prefix('/')
    } else {
        path.strip_prefix("/shorts/")
    };
    if let Some(id) = short {
        if id.len() != 11 || !valid(id) || url.query_pairs().any(|(k, _)| k == "v") {
            return Err(INVALID);
        }
        if !playlist {
            return Ok(id.into());
        }
    } else if path != "/watch" && !(playlist && path == "/playlist") {
        return Err(INVALID);
    }
    let key = if playlist { "list" } else { "v" };
    let mut values = url.query_pairs().filter(|(k, _)| k == key);
    let (_, value) = values.next().ok_or("Missing YouTube ID.")?;
    if values.next().is_some() {
        return Err(INVALID);
    }
    Ok(value.into_owned())
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct VideoId(String);

impl TryFrom<String> for VideoId {
    type Error = &'static str;

    // Provider and disk rows must contain bare IDs, never URLs.
    fn try_from(id: String) -> Result<Self, Self::Error> {
        if id.len() != 11 || !valid(&id) {
            return Err(INVALID);
        }
        Ok(Self(id))
    }
}

impl FromStr for VideoId {
    type Err = &'static str;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::try_from(extract(input, false)?)
    }
}

impl fmt::Display for VideoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl VideoId {
    pub fn url(&self) -> String {
        format!("https://www.youtube.com/watch?v={self}")
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
pub struct PlaylistId(String);

impl TryFrom<String> for PlaylistId {
    type Error = &'static str;

    fn try_from(input: String) -> Result<Self, Self::Error> {
        let id = extract(&input, true)?;
        if !(10..=100).contains(&id.len()) || !valid(&id) {
            return Err(INVALID);
        }
        Ok(Self(id))
    }
}

impl PlaylistId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub fn url(&self) -> String {
        format!("https://www.youtube.com/playlist?list={}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equivalent_links_have_one_case_sensitive_identity() {
        let canonical = "https://www.youtube.com/watch?v=abcdefghijk";
        for input in [
            "abcdefghijk",
            "https://youtu.be/abcdefghijk?t=7",
            "<https://www.youtube.com/watch?v=abcdefghijk&list=x>",
            "https://m.youtube.com/watch?feature=share&v=abcdefghijk",
            "https://music.youtube.com/watch?v=abcdefghijk",
            "https://youtube.com/shorts/abcdefghijk?si=example",
        ] {
            assert_eq!(input.parse::<VideoId>().unwrap().url(), canonical);
        }
        assert_ne!(
            "Abcdefghijk".parse::<VideoId>().unwrap(),
            canonical.parse().unwrap()
        );
        assert_eq!(
            PlaylistId::try_from("https://youtube.com/watch?v=X&list=PL1234567890".to_owned())
                .unwrap()
                .url(),
            "https://www.youtube.com/playlist?list=PL1234567890"
        );
    }

    #[test]
    fn reject_malformed_links_and_ambiguous_ids() {
        for input in [
            "file:///etc/passwd",
            "--config",
            "https://youtube.com.example/watch?v=abcdefghijk",
            "https://127.0.0.1/watch?v=abcdefghijk",
            "https://youtu.be/bad",
            "https://youtu.be/a/abcdefghijk",
            "https://youtu.be/abcdefghijk?v=00000000000",
            "https://youtube.com/shorts/extra/abcdefghijk",
            "https://youtube.com/not-watch?v=abcdefghijk",
            "https://youtube.com/watch?v=abcdefghijk&v=abcdefghijk",
            "https://user@youtube.com/watch?v=abcdefghijk",
            "http://youtube.com/watch?v=abcdefghijk",
            "https://youtube.com/watch?list=PL1234567890",
            "https://youtube.com/watch?v=abcdefghij%2F",
            "https://youtube.com/watch?v=abcde\nfghijk",
        ] {
            assert!(input.parse::<VideoId>().is_err(), "{input}");
        }
        for input in [
            "PLshort",
            "https://youtube.com/playlist?list=PL1234567890&list=PL0000000000",
        ] {
            assert!(PlaylistId::try_from(input.to_owned()).is_err());
        }
    }
}
