//! Never retain a URL, provider message, parse error or reqwest error.
use reqwest::{StatusCode, header::HeaderValue};
use serde::Deserialize;
use std::{fmt, time::Duration};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Error {
    Busy,
    Deadline,
    ReadTimeout,
    Transport,
    TooLarge,
    PageLimit,
    Malformed,
    Denied,
    Quota,
    SearchExhausted,
    Accounting,
    Unavailable,
    NoUsableRows,
    Throttled,
    Server,
    Rejected,
}

impl Error {
    pub(super) fn transport(error: reqwest::Error) -> Self {
        if error.is_timeout() && !error.is_connect() {
            Self::ReadTimeout
        } else {
            Self::Transport
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Busy => "Too many pending catalog requests.",
            Self::Deadline => "The catalog operation timed out.",
            Self::ReadTimeout => "The catalog stopped responding.",
            Self::Transport => "Could not contact the catalog.",
            Self::TooLarge => "The catalog response was too large.",
            Self::PageLimit => "Too many catalog pages.",
            Self::Malformed => "Invalid catalog response.",
            Self::Denied => "Catalog access denied.",
            Self::Quota => "The catalog quota is exhausted.",
            Self::Throttled => "YouTube is busy. Try again shortly.",
            Self::SearchExhausted => {
                "YouTube search is out of requests for today. Paste a YouTube link or try `.find`."
            }
            Self::Accounting => "Cannot verify the YouTube search allowance. Try again later.",
            Self::NoUsableRows => "No accessible videos in a nonempty playlist.",
            Self::Unavailable => "That YouTube video is unavailable.",
            Self::Server => "The catalog is temporarily unavailable.",
            Self::Rejected => "The catalog rejected the request.",
        })
    }
}

impl std::error::Error for Error {}

#[derive(Deserialize)]
struct Envelope {
    error: Failure,
}

#[derive(Deserialize)]
struct Failure {
    #[serde(default)]
    errors: Vec<Reason>,
}

#[derive(Deserialize)]
struct Reason {
    reason: String,
}

pub(super) fn classify(status: StatusCode, body: Result<&[u8], &Error>) -> Error {
    match status.as_u16() {
        403 | 429 => {
            let reasons = body
                .ok()
                .and_then(|data| super::decode_object::<Envelope>(data).ok());
            if let Some(Envelope { error }) = reasons {
                if error.errors.iter().any(|e| {
                    matches!(
                        e.reason.as_str(),
                        "quotaExceeded" | "dailyLimitExceeded" | "dailyLimitExceededUnreg"
                    )
                }) {
                    return Error::Quota;
                }
                if error.errors.iter().any(|e| {
                    matches!(
                        e.reason.as_str(),
                        "rateLimitExceeded" | "userRateLimitExceeded"
                    )
                }) {
                    return Error::Throttled;
                }
            }
            if status == StatusCode::FORBIDDEN {
                Error::Denied
            } else {
                Error::Throttled
            }
        }
        401 => Error::Denied,
        500 | 502 | 503 | 504 => body.err().copied().unwrap_or(Error::Server),
        _ => Error::Rejected,
    }
}

// Keep the wait relative to Tokio's monotonic clock after parsing the header.
pub(super) fn retry_after(value: &HeaderValue) -> Duration {
    if let Ok(text) = value.to_str() {
        if !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit()) {
            return Duration::from_secs(text.parse().unwrap_or(1));
        }
        if let Ok(date) = jiff::fmt::rfc2822::parse(text) {
            let until = std::time::SystemTime::from(date.timestamp());
            return until
                .duration_since(std::time::SystemTime::now())
                .unwrap_or_default();
        }
    }
    Duration::from_secs(1)
}
