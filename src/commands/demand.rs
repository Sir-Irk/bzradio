//! One aggregate per Pacific date, shared by the bot's command workers.
//! No arguments from the listener ever enter the counter.
use crate::Result;
use jiff::Timestamp;
use std::{fs, io::Write, path::Path, sync::Mutex};

pub(super) async fn record() {
    let now = Timestamp::now();
    let saved =
        tokio::task::spawn_blocking(move || increment(Path::new(".search-demand"), now)).await;
    if !matches!(saved, Ok(Ok(()))) {
        log_error!("Could not record search demand. Check tzdata and .search-demand permissions.");
    }
}

fn increment(directory: &Path, now: Timestamp) -> Result<()> {
    static WRITER: Mutex<()> = Mutex::new(());
    let day = now.in_tz("America/Los_Angeles")?.date();
    let _guard = WRITER.lock().map_err(|_| "counter unavailable")?;
    fs::create_dir_all(directory)?;
    let file = directory.join(day.to_string());
    let previous = match fs::read_to_string(&file) {
        Ok(value) => value.trim().parse::<u64>()?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
        Err(err) => return Err(err.into()),
    };
    let mut tmp = tempfile::NamedTempFile::new_in(directory)?;
    writeln!(tmp, "{}", previous.saturating_add(1))?;
    tmp.persist(file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacific_midnight_tracks_standard_and_daylight_time_without_a_cap() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        for (before, after, first, second) in [
            (
                "2026-12-31T07:59:59Z",
                "2026-12-31T08:00:00Z",
                "2026-12-30",
                "2026-12-31",
            ),
            (
                "2026-07-01T06:59:59Z",
                "2026-07-01T07:00:00Z",
                "2026-06-30",
                "2026-07-01",
            ),
        ] {
            fs::write(tmp.path().join(first), "100\n")?;
            increment(tmp.path(), before.parse()?)?;
            increment(tmp.path(), after.parse()?)?;
            assert_eq!(fs::read_to_string(tmp.path().join(first))?, "101\n");
            assert_eq!(fs::read_to_string(tmp.path().join(second))?, "1\n");
        }
        Ok(())
    }
}
