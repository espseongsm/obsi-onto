//! Calendar dates without a time zone database: validation and the current UTC time.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn valid_date(year: u32, month: u32, day: u32) -> bool {
    let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    year >= 1 && (1..=days).contains(&day)
}

/// `YYYY-MM-DD` for a valid `YYYY-MM-DD` or `YYYYMMDD` value; otherwise nothing.
pub fn iso_date(value: &str) -> Option<String> {
    let digits = match value.as_bytes() {
        [y @ .., b'-', m1, m2, b'-', d1, d2] if y.len() == 4 => {
            [y, &[*m1, *m2], &[*d1, *d2]].concat()
        }
        bytes if bytes.len() == 8 => bytes.to_vec(),
        _ => return None,
    };
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let number = |range: std::ops::Range<usize>| {
        digits[range]
            .iter()
            .fold(0, |sum, digit| sum * 10 + u32::from(digit - b'0'))
    };
    let (year, month, day) = (number(0..4), number(4..6), number(6..8));
    valid_date(year, month, day).then(|| format!("{year:04}-{month:02}-{day:02}"))
}

pub fn unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// The current UTC time, such as `2026-12-04T05:12:33.123456+00:00`.
pub fn now() -> String {
    stamp(SystemTime::now())
}

/// The UTC time `days` days ago, in the format of `now`.
pub fn days_ago(days: u64) -> String {
    stamp(SystemTime::now() - std::time::Duration::from_secs(days * 86_400))
}

pub fn stamp(time: SystemTime) -> String {
    let elapsed = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (seconds, micros) = (elapsed.as_secs() as i64, elapsed.subsec_micros());
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Days to a civil date (Howard Hinnant's algorithm).
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{micros:06}+00:00",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_valid_calendar_dates() {
        assert_eq!(iso_date("2026-09-21").as_deref(), Some("2026-09-21"));
        assert_eq!(iso_date("20240229").as_deref(), Some("2024-02-29"));
        for value in [
            "2026-02-29",
            "2026-13-01",
            "2026-9-1",
            "2026-09-21 10:00:00",
            "",
            "기록",
        ] {
            assert_eq!(iso_date(value), None, "{value}");
        }
    }

    #[test]
    fn the_current_time_has_the_stored_format() {
        let value = now();
        assert_eq!(value.len(), 32);
        assert!(value.ends_with("+00:00") && iso_date(&value[..10]).is_some());
        assert!(days_ago(30) < value && days_ago(31) < days_ago(30));
    }
}
