//! UTC dates without a date library: run ids, timestamps and ages.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::{SystemTime, UNIX_EPOCH};

const SECS_PER_DAY: u64 = 86_400;

/// Seconds since the Unix epoch. Clocks set before 1970 count as 1970.
pub fn unix_seconds(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Year, month and day of a day number counted from 1970-01-01.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    // Years start in March here, so that the leap day is the last day of a year.
    // See https://howardhinnant.github.io/date_algorithms.html
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
    (year_of_era + era * 400 + u64::from(month <= 2), month, day)
}

/// Inverse of [`civil_from_days`] for dates from 1970 on.
fn days_from_civil(year: u64, month: u64, day: u64) -> Option<u64> {
    let y = if month <= 2 { year.checked_sub(1)? } else { year };
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day.checked_sub(1)?;
    let year_of_era = y % 400;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    (y / 400 * 146_097 + day_of_era).checked_sub(719_468)
}

/// `2027-01-01T14:25:30Z`.
pub fn rfc3339(unix: u64) -> String {
    let (y, mo, d) = civil_from_days(unix / SECS_PER_DAY);
    let s = unix % SECS_PER_DAY;
    format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

/// Reads exactly what [`rfc3339`] writes.
pub fn parse_rfc3339(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    let separators = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':'), (19, b'Z')];
    if b.len() != 20 || separators.iter().any(|&(i, c)| b[i] != c) {
        return None;
    }
    let number = |from: usize, to: usize| {
        b[from..to]
            .iter()
            .try_fold(0u64, |n, c| c.is_ascii_digit().then(|| n * 10 + u64::from(c - b'0')))
    };
    let days = days_from_civil(number(0, 4)?, number(5, 7)?, number(8, 10)?)?;
    let unix =
        days * SECS_PER_DAY + number(11, 13)? * 3600 + number(14, 16)? * 60 + number(17, 19)?;
    // Formatting it again exposes impossible values such as February 30th.
    (rfc3339(unix) == text).then_some(unix)
}

/// `20270101-142530-3f9a`: sorts by time and is safe in file names.
pub fn run_id(unix: u64, salt: u16) -> String {
    let compact: String = rfc3339(unix)
        .chars()
        .filter_map(|c| match c {
            'T' => Some('-'),
            c => c.is_ascii_digit().then_some(c),
        })
        .collect();
    format!("{compact}-{salt:04x}")
}

/// Whether `text` has the shape of a [`run_id`].
pub fn is_run_id(text: &str) -> bool {
    text.len() == 20
        && text.bytes().enumerate().all(|(i, b)| match i {
            8 | 15 => b == b'-',
            16.. => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
            _ => b.is_ascii_digit(),
        })
}

/// Tells runs apart that start within the same second.
pub fn random_salt() -> u16 {
    // The standard library seeds its hash maps from the OS random number generator.
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.finish() as u16
}

/// `12s ago`, `5m ago`, `3h ago`, `2d ago`.
pub fn age(now: u64, then: u64) -> String {
    match now.saturating_sub(then) {
        0 => "just now".to_string(),
        s @ 1..60 => format!("{s}s ago"),
        s @ 60..3_600 => format!("{}m ago", s / 60),
        s @ 3_600..SECS_PER_DAY => format!("{}h ago", s / 3_600),
        s => format!("{}d ago", s / SECS_PER_DAY),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        for (unix, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_399, "2000-02-28T23:59:59Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (951_868_800, "2000-03-01T00:00:00Z"),
            (1_709_164_800, "2024-02-29T00:00:00Z"),
            (1_735_689_599, "2024-12-31T23:59:59Z"),
            (1_740_787_199, "2025-02-28T23:59:59Z"),
            (1_740_787_200, "2025-03-01T00:00:00Z"),
            (1_798_813_530, "2027-01-01T14:25:30Z"),
            // 2100 is not a leap year.
            (4_107_542_400, "2100-03-01T00:00:00Z"),
            (4_107_542_399, "2100-02-28T23:59:59Z"),
        ] {
            assert_eq!(rfc3339(unix), text);
            assert_eq!(parse_rfc3339(text), Some(unix), "{text}");
        }
    }

    #[test]
    fn every_day_follows_the_previous_one() {
        let is_leap = |y: u64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
        let (mut y, mut m, mut d) = (1970, 1, 1);
        // Two full 400 year cycles.
        for days in 0..2 * 146_097 {
            assert_eq!(civil_from_days(days), (y, m, d));
            assert_eq!(days_from_civil(y, m, d), Some(days));
            let length = match m {
                2 if is_leap(y) => 29,
                2 => 28,
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            d += 1;
            if d > length {
                (m, d) = (m + 1, 1);
            }
            if m > 12 {
                (y, m) = (y + 1, 1);
            }
        }
    }

    #[test]
    fn rejects_other_timestamps() {
        for text in [
            "",
            "2027-01-01",
            "2027-01-01T14:25:30+00:00",
            "2027-02-30T00:00:00Z",
            "2027-13-01T00:00:00Z",
            "2027-00-10T00:00:00Z",
            "2027-01-00T00:00:00Z",
            "2027-01-01T24:00:00Z",
            "2027-01-01T00:60:00Z",
            "1969-12-31T23:59:59Z",
            "0000-01-01T00:00:00Z",
            "2027-01-01T14:25:+0Z",
            "2027-01-0éT14:25:30",
        ] {
            assert_eq!(parse_rfc3339(text), None, "{text:?}");
        }
    }

    #[test]
    fn run_ids() {
        assert_eq!(run_id(1_798_813_530, 0x3f9a), "20270101-142530-3f9a");
        assert_eq!(run_id(1_798_813_530, 7), "20270101-142530-0007");
        assert!(is_run_id(&run_id(0, u16::MAX)));
        for bad in [
            "",
            "20270101-142530-3F9A",
            "20270101-142530-3f9",
            "20270101-142530-3f9a0",
            "20270101_142530-3f9a",
            "2027010x-142530-3f9a",
            "../../../../../etc/x",
        ] {
            assert!(!is_run_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn salts_differ() {
        let salts: std::collections::HashSet<u16> = (0..50).map(|_| random_salt()).collect();
        assert!(salts.len() > 40, "only {} different salts", salts.len());
    }

    #[test]
    fn ages() {
        assert_eq!(age(100, 100), "just now");
        assert_eq!(age(100, 200), "just now");
        assert_eq!(age(159, 100), "59s ago");
        assert_eq!(age(160, 100), "1m ago");
        assert_eq!(age(3_699, 100), "59m ago");
        assert_eq!(age(3_700, 100), "1h ago");
        assert_eq!(age(86_399, 0), "23h ago");
        assert_eq!(age(86_400 * 3 + 5, 0), "3d ago");
    }
}
