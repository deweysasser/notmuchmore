//! Dates as search results show them (§11.3).

use jiff::{Timestamp, ZonedDateTime};

const DAY: i64 = 24 * 60 * 60;

/// Formats `then` relative to `now`, in the time zone of `now`.
pub fn format(then: i64, now: &ZonedDateTime) -> String {
    let Ok(t) = Timestamp::from_second(then) else {
        return "unknown date".to_owned();
    };
    let t = ZonedDateTime::new(t, now.time_zone().clone());
    let age = now.timestamp().as_second() - then;
    let days = now
        .date()
        .since(t.date())
        .map_or(i64::MAX, |s| i64::from(s.get_days()));
    if age < 0 {
        "the future".to_owned()
    } else if age < 60 * 60 {
        format!("{} mins. ago", age / 60)
    } else if days == 0 {
        t.strftime("Today %R").to_string()
    } else if days == 1 {
        t.strftime("Yest. %R").to_string()
    } else if age < 7 * DAY {
        t.strftime("%a. %R").to_string()
    } else if age < 180 * DAY {
        t.strftime("%B %d").to_string()
    } else {
        t.strftime("%F").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use jiff::tz::{Offset, TimeZone};

    #[test]
    fn observed_formats() {
        let now = date(2026, 12, 24)
            .at(3, 34, 46, 0)
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap();
        let secs = now.timestamp().as_second();
        let ago = |s: i64| format(secs - s, &now);
        assert_eq!(ago(-5), "the future");
        assert_eq!(ago(5 * 60 + 3), "5 mins. ago");
        assert_eq!(ago(3 * 3600), "Today 00:34");
        assert_eq!(ago(13 * 3600), "Yest. 14:34");
        assert_eq!(ago(3 * DAY), "Mon. 03:34");
        assert_eq!(ago(40 * DAY), "November 14");
        assert_eq!(ago(200 * DAY), "2026-06-07");
        assert_eq!(format(0, &now), "1970-01-01");
        assert_eq!(format(i64::MAX, &now), "unknown date");
        let west = now.with_time_zone(TimeZone::fixed(Offset::constant(-5)));
        assert_eq!(format(secs - 3 * 3600, &west), "Today 19:34");
    }
}
