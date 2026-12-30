use std::time::Duration;

/// Show whole minutes and seconds, as in index.ts's make_duration_str.
pub fn format_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    format!("{minutes:02}:{seconds:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_fractional_seconds_at_the_minute_boundary() {
        assert_eq!(format_duration(Duration::ZERO), "00:00");
        assert_eq!(format_duration(Duration::from_millis(59_999)), "00:59");
        assert_eq!(format_duration(Duration::from_secs(60)), "01:00");
        assert_eq!(format_duration(Duration::from_secs(65)), "01:05");
    }

    #[test]
    fn keeps_counting_minutes_past_an_hour() {
        assert_eq!(format_duration(Duration::from_secs(3_601)), "60:01");
        assert_eq!(format_duration(Duration::from_secs(6_005)), "100:05");
    }
}

/// Keep the marker inside the bar even at EOF. Unknown lengths stay at the start.
pub fn progress_bar(elapsed: Duration, total: Duration, marker: &str) -> String {
    const WIDTH: usize = 40;
    let pos = if total.is_zero() {
        0
    } else {
        ((elapsed.min(total).as_nanos() * WIDTH as u128 / total.as_nanos()) as usize).min(WIDTH - 1)
    };
    format!("{}{marker}{}", "-".repeat(pos), "-".repeat(WIDTH - 1 - pos))
}

/// Bound user-sourced text by Discord's UTF-16 limit, without splitting a code point.
pub fn safe_text(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for ch in text.chars() {
        let ch = match ch {
            '@' => '＠',
            '\n' | '\r' => ' ',
            _ => ch,
        };
        units += ch.len_utf16();
        if units > limit {
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod bar_tests {
    use super::*;
    #[test]
    fn bar_never_loses_the_marker() {
        for (elapsed, total, pos) in [
            (0, 0, 0),
            (1, 0, 0),
            (0, 10, 0),
            (5, 10, 20),
            (10, 10, 39),
            (50, 10, 39),
        ] {
            let bar = progress_bar(
                Duration::from_secs(elapsed),
                Duration::from_secs(total),
                "⚪",
            );
            assert_eq!(bar.chars().count(), 40);
            assert_eq!(bar.chars().nth(pos), Some('⚪'));
        }
    }
    #[test]
    fn truncation_preserves_unicode_and_silences_mentions() {
        assert_eq!(safe_text("@a🎧b", 4), "＠a🎧");
        assert_eq!(safe_text("a🎧", 2), "a");
    }
}
