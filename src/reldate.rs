//! Dates as search results show them (§11.3).

use chrono::{DateTime, Datelike, TimeZone};

const DAY: i64 = 24 * 60 * 60;

/// Formats `then` relative to `now`, in the time zone of `now`.
pub fn format<Z: TimeZone>(then: i64, now: &DateTime<Z>) -> String
where
    Z::Offset: std::fmt::Display,
{
    let Some(t) = now.timezone().timestamp_opt(then, 0).single() else {
        return "unknown date".to_owned();
    };
    let age = now.timestamp() - then;
    let days = now.num_days_from_ce() - t.num_days_from_ce();
    if age < 0 {
        "the future".to_owned()
    } else if age < 60 * 60 {
        format!("{} mins. ago", age / 60)
    } else if days == 0 {
        t.format("Today %R").to_string()
    } else if days == 1 {
        t.format("Yest. %R").to_string()
    } else if age < 7 * DAY {
        t.format("%a. %R").to_string()
    } else if age < 180 * DAY {
        t.format("%B %d").to_string()
    } else {
        t.format("%F").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, Utc};

    #[test]
    fn observed_formats() {
        let now = Utc.with_ymd_and_hms(2026, 12, 24, 3, 34, 46).unwrap();
        let ago = |s: i64| format(now.timestamp() - s, &now);
        assert_eq!(ago(-5), "the future");
        assert_eq!(ago(5 * 60 + 3), "5 mins. ago");
        assert_eq!(ago(3 * 3600), "Today 00:34");
        assert_eq!(ago(13 * 3600), "Yest. 14:34");
        assert_eq!(ago(3 * DAY), "Mon. 03:34");
        assert_eq!(ago(40 * DAY), "November 14");
        assert_eq!(ago(200 * DAY), "2026-06-07");
        assert_eq!(format(0, &now), "1970-01-01");
        assert_eq!(format(i64::MAX, &now), "unknown date");
        let west = now.with_timezone(&FixedOffset::west_opt(5 * 3600).unwrap());
        assert_eq!(format(now.timestamp() - 3 * 3600, &west), "Today 19:34");
    }
}
