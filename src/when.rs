//! Date expressions in queries: `date:yesterday..`, `date:2w`, `date:7/31` (§8.5).

use crate::error::{Error, Result};
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use jiff::{SignedDuration, Span, ZonedDateTime};

/// Units from small to large. The smallest one mentioned is the span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Unit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Year,
}

#[derive(Default)]
struct Expr {
    year: Option<i32>,
    month: Option<u32>,
    day: Option<u32>,
    /// Days from Sunday.
    weekday: Option<u32>,
    hour: Option<u32>,
    minute: Option<u32>,
    second: Option<u32>,
    pm: Option<bool>,
    /// Minutes east of Greenwich.
    zone: Option<i64>,
    epoch: Option<i64>,
    /// How far back, per unit.
    back: Vec<(Unit, i64)>,
}

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];
const WEEKDAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];
const NUMBERS: [(&str, i64); 14] = [
    ("this", 0),
    ("last", 1),
    ("one", 1),
    ("two", 2),
    ("three", 3),
    ("four", 4),
    ("five", 5),
    ("six", 6),
    ("seven", 7),
    ("eight", 8),
    ("nine", 9),
    ("ten", 10),
    ("dozen", 12),
    ("hundred", 100),
];
/// Minutes east of Greenwich.
const ZONES: [(&str, i64); 24] = [
    ("utc", 0),
    ("gmt", 0),
    ("wet", 0),
    ("west", 60),
    ("bst", 60),
    ("cet", 60),
    ("cest", 120),
    ("met", 60),
    ("mest", 120),
    ("eet", 120),
    ("eest", 180),
    ("msk", 180),
    ("ist", 330),
    ("jst", 540),
    ("sgt", 480),
    ("est", -300),
    ("edt", -240),
    ("cst", -360),
    ("cdt", -300),
    ("mst", -420),
    ("mdt", -360),
    ("pst", -480),
    ("pdt", -420),
    ("akst", -540),
];
/// Larger than any real date needs, and small enough for the arithmetic.
const MAX_BACK: i64 = 1_000_000_000_000;

/// `since..until`, `expr`, and `since..!`: first and last second, inclusive.
pub fn range(text: &str, now: &ZonedDateTime) -> Result<(i64, i64)> {
    let (since, until) = match text.split_once("..") {
        Some((a, "!")) => (a, a),
        Some((a, b)) => (a, b),
        None => (text, text),
    };
    let one = |t: &str, end: usize, open: i64| {
        if t.is_empty() {
            return Ok(open);
        }
        span(t, now)
            .map(|s| [s.0, s.1][end])
            .ok_or_else(|| Error::msg(format!("Error: didn't understand date specification '{t}'")))
    };
    if text.is_empty() {
        return Err(Error::msg("Error: 'date:' needs a date."));
    }
    // Mail without a date has time 0. It is not "before" anything, or a rule
    // that deletes old mail would take it.
    Ok((one(since, 0, 1)?, one(until, 1, i64::MAX)?))
}

fn span(text: &str, now: &ZonedDateTime) -> Option<(i64, i64)> {
    let mut e = Expr::default();
    e.read(&text.to_ascii_lowercase(), text)?;
    e.resolve(now)
}

/// Whether `word` is `full` cut short to at least `min` letters.
fn short(word: &str, full: &str, min: usize) -> bool {
    word.len() >= min && full.starts_with(word)
}

fn unit(word: &str, original: &str) -> Option<Unit> {
    Some(match word {
        "m" if original == "M" => Unit::Month,
        "m" => Unit::Minute,
        "hr" | "hrs" => Unit::Hour,
        w if short(w, "years", 1) => Unit::Year,
        w if short(w, "months", 2) => Unit::Month,
        w if short(w, "weeks", 1) => Unit::Week,
        w if short(w, "days", 1) => Unit::Day,
        w if short(w, "hours", 1) => Unit::Hour,
        w if short(w, "minutes", 2) => Unit::Minute,
        w if short(w, "seconds", 1) => Unit::Second,
        "mins" | "secs" => {
            return Some(if word == "mins" {
                Unit::Minute
            } else {
                Unit::Second
            });
        }
        _ => return None,
    })
}

fn set<T>(slot: &mut Option<T>, v: T) -> Option<()> {
    slot.is_none().then(|| *slot = Some(v))
}

fn full_year(digits: &str) -> Option<i32> {
    let n: i32 = digits.parse().ok()?;
    match digits.len() {
        4 => Some(n),
        2 => Some(if n < 70 { n + 2000 } else { n + 1900 }),
        _ => None,
    }
}

/// Splits off the leading characters that `f` accepts.
fn lead(s: &str, f: impl Fn(char) -> bool) -> (&str, &str) {
    s.split_at(s.find(|c| !f(c)).unwrap_or(s.len()))
}

impl Expr {
    fn read(&mut self, lower: &str, original: &str) -> Option<()> {
        // Same bytes, as only ASCII letters differ.
        let mut rest = lower;
        let mut any = false;
        // A number word or bare number waiting for its unit or month.
        let mut number: Option<(i64, usize)> = None;
        loop {
            let (blank, tail) = lead(rest, |c| matches!(c, ' ' | '_' | ',' | '-'));
            // A sign can belong to a zone: `10:00-0200`, `2025-02-28_+02:00`. But
            // `2025-02-28+02:00` gives a time, as in notmuch (Q5).
            let from = rest.len() - tail.len() - usize::from(blank.ends_with('-'));
            let signed = &rest[from..];
            if number.is_none()
                && signed.starts_with(['+', '-'])
                && (self.hour.is_some() || from > 0 || !any)
                && let Some((zone, after)) = read_zone(signed)
                && !after.starts_with(|c: char| c.is_ascii_alphanumeric())
                && !(after.starts_with('-') && after[1..].starts_with(|c: char| c.is_ascii_digit()))
            {
                set(&mut self.zone, zone)?;
                any = true;
                rest = after;
                continue;
            }
            rest = tail.strip_prefix('+').unwrap_or(tail);
            let Some(first) = rest.chars().next() else {
                break;
            };
            any = true;
            if first == '@' {
                let (digits, after) = lead(&rest[1..], |c| c.is_ascii_digit());
                set(&mut self.epoch, digits.parse().ok()?)?;
                rest = after;
            } else if first.is_ascii_digit() {
                if number.is_some() {
                    self.bare(number.take()?)?;
                }
                rest = self.digits(rest, &mut number)?;
            } else if first.is_ascii_alphabetic() {
                let (word, after) = lead(rest, |c| c.is_ascii_alphabetic());
                let at = original.len() - rest.len();
                self.word(word, &original[at..at + word.len()], &mut number)?;
                rest = after;
            } else {
                return None;
            }
        }
        if let Some(n) = number {
            self.bare(n)?;
        }
        any.then_some(())
    }

    /// A number with nothing after it that says what it is.
    fn bare(&mut self, (n, len): (i64, usize)) -> Option<()> {
        match len {
            // `Aug 5 2026`
            4 if (1900..=9999).contains(&n) => set(&mut self.year, n as i32),
            1 | 2 if self.month.is_some() && (1..=31).contains(&n) => set(&mut self.day, n as u32),
            6 => {
                let (h, m, s) = (n / 10000, n / 100 % 100, n % 100);
                self.time(h as u32, Some(m as u32), Some(s as u32))
            }
            _ => None,
        }
    }

    fn time(&mut self, h: u32, m: Option<u32>, s: Option<u32>) -> Option<()> {
        if h > 24 || m.is_some_and(|m| m > 59) || s.is_some_and(|s| s > 60) {
            return None;
        }
        set(&mut self.hour, h)?;
        if let Some(m) = m {
            set(&mut self.minute, m)?;
        }
        if let Some(s) = s {
            set(&mut self.second, s)?;
        }
        Some(())
    }

    fn date(&mut self, y: Option<i32>, m: u32, d: Option<u32>) -> Option<()> {
        if !(1..=12).contains(&m) || d.is_some_and(|d| !(1..=31).contains(&d)) {
            return None;
        }
        set(&mut self.month, m)?;
        if let Some(y) = y {
            set(&mut self.year, y)?;
        }
        if let Some(d) = d {
            set(&mut self.day, d)?;
        }
        Some(())
    }

    /// Reads what starts with a digit, and returns the rest.
    fn digits<'a>(&mut self, text: &'a str, number: &mut Option<(i64, usize)>) -> Option<&'a str> {
        let (a, after) = lead(text, |c| c.is_ascii_digit());
        if a.len() == 8 {
            // 20261231
            let part = |r: std::ops::Range<usize>| a[r].parse::<u32>().ok();
            self.date(a[..4].parse().ok(), part(4..6)?, part(6..8))?;
            return Some(after);
        }
        let mark = after.chars().next();
        let is_digit = |s: &str| s.starts_with(|c: char| c.is_ascii_digit());
        if let Some(sep @ (':' | '-' | '/' | '.')) = mark
            && is_digit(&after[1..])
        {
            let (b, after_b) = lead(&after[1..], |c| c.is_ascii_digit());
            let (c, end) = match after_b.strip_prefix(sep) {
                Some(t) if is_digit(t) => {
                    let (c, end) = lead(t, |c| c.is_ascii_digit());
                    (Some(c), end)
                }
                _ => (None, after_b),
            };
            let num = |s: &str| s.parse::<u32>().ok().filter(|_| s.len() <= 2);
            match (sep, a.len(), b.len()) {
                (':', 1 | 2, 2) if c.is_none_or(|c| c.len() == 2) => {
                    self.time(num(a)?, num(b), c.and_then(num))?;
                }
                // YYYY-MM[-DD]
                ('-', 4, _) => {
                    let day = c.map(|c| num(c).ok_or(())).transpose().ok()?;
                    self.date(full_year(a), num(b)?, day)?;
                    // ISO 8601 (DTE-6).
                    if let Some(t) = end.strip_prefix('t')
                        && is_digit(t)
                    {
                        return Some(t);
                    }
                }
                // MM-YYYY, M/YYYY
                ('-' | '/', _, 4) if c.is_none() => self.date(full_year(b), num(a)?, None)?,
                // M/D[/Y]
                ('/', ..) => {
                    let y = c.map(|c| full_year(c).ok_or(())).transpose().ok()?;
                    self.date(y, num(a)?, Some(num(b)?))?;
                }
                // D-M[-Y], D.M[.Y]
                ('-' | '.', ..) => {
                    let y = c.map(|c| full_year(c).ok_or(())).transpose().ok()?;
                    self.date(y, num(b)?, Some(num(a)?))?;
                }
                _ => return None,
            }
            return Some(end.strip_prefix('.').unwrap_or(end));
        }
        let n: i64 = a.parse().ok()?;
        let (word, end) = lead(after, |c| c.is_ascii_alphabetic());
        if matches!(word, "st" | "nd" | "rd" | "th") && (1..=31).contains(&n) {
            set(&mut self.day, n as u32)?;
            return Some(end);
        }
        if matches!(word, "am" | "pm") && a.len() <= 2 {
            self.time(n as u32, None, None)?;
            set(&mut self.pm, word == "pm")?;
            return Some(end);
        }
        *number = Some((n, a.len()));
        Some(after)
    }

    fn word(&mut self, w: &str, original: &str, number: &mut Option<(i64, usize)>) -> Option<()> {
        if number.is_none() {
            if let Some((_, n)) = NUMBERS.iter().find(|x| x.0 == w) {
                *number = Some((*n, 0));
                return Some(());
            }
            match w {
                "now" => {
                    self.back.push((Unit::Second, 0));
                    return Some(());
                }
                "today" => {
                    self.back.push((Unit::Day, 0));
                    return Some(());
                }
                "yesterday" => {
                    self.back.push((Unit::Day, 1));
                    return Some(());
                }
                "noon" => return self.time(12, Some(0), Some(0)),
                "midnight" => return self.time(0, Some(0), Some(0)),
                "am" | "pm" if self.hour.is_some() => return set(&mut self.pm, w == "pm"),
                _ => {}
            }
            if let Some(n) = WEEKDAYS.iter().position(|d| short(w, d, 3)) {
                return set(&mut self.weekday, n as u32);
            }
        }
        if let Some(n) = MONTHS.iter().position(|m| short(w, m, 3))
            && number.is_none_or(|(_, len)| len > 0)
        {
            if number.is_some_and(|(_, len)| len == 4) {
                self.bare(number.take()?)?;
            }
            if let Some(day) = number.take() {
                (1..=31).contains(&day.0).then_some(())?;
                set(&mut self.day, day.0 as u32)?;
            }
            return set(&mut self.month, n as u32 + 1);
        }
        if let Some(u) = unit(w, original) {
            let n = number.take().map_or(1, |n| n.0);
            self.back.push((u, n));
            return Some(());
        }
        if number.is_none()
            && let Some((_, z)) = ZONES.iter().find(|z| z.0 == w)
        {
            return set(&mut self.zone, *z);
        }
        None
    }

    #[allow(clippy::too_many_lines)]
    fn resolve(&self, now: &ZonedDateTime) -> Option<(i64, i64)> {
        if let Some(t) = self.epoch {
            return Some((t, t));
        }
        // Compute in the zone of the expression, as if it were UTC.
        let mut t = match self.zone {
            Some(z) => offset(z)?.to_datetime(now.timestamp()),
            None => now.datetime(),
        };
        let mut smallest = Unit::Year;
        let mut saw = |u: Unit| smallest = smallest.min(u);
        let back = |unit: Unit| {
            let mut sum = 0i64;
            for (_, n) in self.back.iter().filter(|b| b.0 == unit) {
                sum = sum.checked_add(*n).filter(|n| *n <= MAX_BACK)?;
            }
            Some(sum)
        };
        for (u, _) in &self.back {
            saw(*u);
        }
        for (u, is_set) in [
            (Unit::Year, self.year.is_some()),
            (Unit::Month, self.month.is_some()),
            (Unit::Day, self.day.is_some() || self.weekday.is_some()),
            (Unit::Hour, self.hour.is_some()),
            (Unit::Minute, self.minute.is_some()),
            (Unit::Second, self.second.is_some()),
        ] {
            if is_set {
                saw(u);
            }
        }
        let mut hour = self.hour;
        if let (Some(h), Some(pm)) = (hour, self.pm) {
            (1..=12).contains(&h).then_some(())?;
            hour = Some(h % 12 + if pm { 12 } else { 0 });
            // `5pm` is an exact time.
            smallest = Unit::Second;
            t = with_minute(t, self.minute.unwrap_or(0))?;
            t = with_second(t, self.second.unwrap_or(0))?;
        }
        let year = self.year.map_or(i64::from(t.year()), i64::from) - back(Unit::Year)?;
        let month = self.month.map_or(i64::from(t.month()), i64::from) - back(Unit::Month)?;
        // Days that do not exist count on into the next month, unless only
        // the month matters.
        let day = match smallest {
            Unit::Month | Unit::Year => 1,
            _ => self.day.map_or(i64::from(t.day()), i64::from),
        };
        let months = year.checked_mul(12)?.checked_add(month - 1)?;
        let first = Date::new(
            i16::try_from(months.div_euclid(12)).ok()?,
            months.rem_euclid(12) as i8 + 1,
            1,
        )
        .ok()?;
        let mut date = add_days(first, day - 1)?;
        if let Some(w) = self.weekday {
            // An explicit date wins over the name of its day.
            if self.day.is_none() {
                let sunday = i64::from(date.weekday().to_sunday_zero_offset());
                date = add_days(date, -((sunday + 6 - i64::from(w)) % 7 + 1))?;
            }
        }
        let mut t = date.to_datetime(t.time());
        if let Some(h) = hour {
            // 24:00 is the start of the next day.
            let clock = i64::from(h) * 3600 + i64::from(t.minute()) * 60 + i64::from(t.second());
            t = date
                .to_datetime(Time::midnight())
                .checked_add(SignedDuration::from_secs(clock))
                .ok()?;
        }
        if let Some(m) = self.minute {
            t = with_minute(t, m)?;
        }
        if let Some(s) = self.second {
            t = with_second(t, s.min(59))?;
        }
        let days = back(Unit::Week)?
            .checked_mul(7)?
            .checked_add(back(Unit::Day)?)?;
        let secs = back(Unit::Hour)?
            .checked_mul(3600)?
            .checked_add(back(Unit::Minute)?.checked_mul(60)?)?
            .checked_add(back(Unit::Second)?)?
            .checked_add(days.checked_mul(86400)?)?;
        t = t.checked_sub(SignedDuration::from_secs(secs)).ok()?;
        t = t.with().subsec_nanosecond(0).build().ok()?;
        let start = match smallest {
            Unit::Second => t,
            Unit::Minute => with_second(t, 0)?,
            Unit::Hour => with_minute(with_second(t, 0)?, 0)?,
            Unit::Day => t.date().to_datetime(Time::midnight()),
            Unit::Week => {
                let sunday = i64::from(t.date().weekday().to_sunday_zero_offset());
                add_days(t.date(), -sunday)?.to_datetime(Time::midnight())
            }
            Unit::Month => t.date().first_of_month().to_datetime(Time::midnight()),
            Unit::Year => t.date().first_of_year().to_datetime(Time::midnight()),
        };
        // The last span of year 9999 ends with the calendar.
        let Ok(next) = (match smallest {
            Unit::Second => start.checked_add(SignedDuration::from_secs(1)),
            Unit::Minute => start.checked_add(SignedDuration::from_mins(1)),
            Unit::Hour => start.checked_add(SignedDuration::from_hours(1)),
            Unit::Day => start.checked_add(Span::new().days(1)),
            Unit::Week => start.checked_add(Span::new().days(7)),
            Unit::Month => start.checked_add(Span::new().months(1)),
            Unit::Year => start.checked_add(Span::new().years(1)),
        }) else {
            let last = DateTime::MAX.with().subsec_nanosecond(0).build().ok()?;
            return Some((self.seconds(start)?, self.seconds(last)?));
        };
        Some((self.seconds(start)?, self.seconds(next)? - 1))
    }

    fn seconds(&self, t: DateTime) -> Option<i64> {
        let offset = match self.zone {
            Some(z) => offset(z)?,
            // As notmuch does: a repeated hour is the second one, and in an
            // hour that is missing, the clock counts on from before it.
            None => match TimeZone::system().to_ambiguous_timestamp(t).offset() {
                AmbiguousOffset::Unambiguous { offset }
                | AmbiguousOffset::Gap { before: offset, .. }
                | AmbiguousOffset::Fold { after: offset, .. } => offset,
            },
        };
        Some(crate::date::seconds(t) - i64::from(offset.seconds()))
    }
}

/// An offset of `minutes` east of Greenwich.
fn offset(minutes: i64) -> Option<Offset> {
    Offset::from_seconds(i32::try_from(minutes.checked_mul(60)?).ok()?).ok()
}

/// `n` days later, counting each day as it comes (no time zones here).
fn add_days(d: Date, n: i64) -> Option<Date> {
    d.checked_add(SignedDuration::from_secs(n.checked_mul(86400)?))
        .ok()
}

fn with_minute(t: DateTime, m: u32) -> Option<DateTime> {
    t.with().minute(i8::try_from(m).ok()?).build().ok()
}

fn with_second(t: DateTime, s: u32) -> Option<DateTime> {
    t.with().second(i8::try_from(s).ok()?).build().ok()
}

/// `+HH:MM`, `+HHMM` or `+HH`, and what follows.
fn read_zone(text: &str) -> Option<(i64, &str)> {
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let (a, rest) = lead(text.get(1..)?, |c| c.is_ascii_digit());
    let (h, m, rest) = match (a.len(), rest.strip_prefix(':')) {
        (2, Some(r)) if r.len() >= 2 && r.as_bytes()[..2].iter().all(u8::is_ascii_digit) => {
            (a, &r[..2], &r[2..])
        }
        (4, _) => (&a[..2], &a[2..], rest),
        (2, _) => (a, "0", rest),
        _ => return None,
    };
    let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some((sign * (h * 60 + m), rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;

    /// Thu 2026-12-24 03:34:46, wherever the test runs.
    fn at(text: &str) -> Option<(String, String)> {
        let now = jiff::civil::date(2026, 12, 24)
            .at(3, 34, 46, 0)
            .to_zoned_datetime(TimeZone::system())
            .unwrap();
        let show = |t: i64| {
            let t = ZonedDateTime::new(Timestamp::from_second(t).unwrap(), TimeZone::system());
            t.strftime("%F %T").to_string()
        };
        range(text, &now).ok().map(|(a, b)| (show(a), show(b)))
    }

    #[test]
    fn observed_vectors() {
        for (text, since, until) in [
            ("today", "2026-12-24 00:00:00", "2026-12-24 23:59:59"),
            ("yesterday", "2026-12-23 00:00:00", "2026-12-23 23:59:59"),
            ("monday", "2026-12-21 00:00:00", "2026-12-21 23:59:59"),
            ("Thu", "2026-12-17 00:00:00", "2026-12-17 23:59:59"),
            ("this_week", "2026-12-20 00:00:00", "2026-12-26 23:59:59"),
            ("last_week", "2026-12-13 00:00:00", "2026-12-19 23:59:59"),
            ("2w", "2026-12-06 00:00:00", "2026-12-12 23:59:59"),
            ("this_month", "2026-12-01 00:00:00", "2026-12-31 23:59:59"),
            ("1M", "2026-11-01 00:00:00", "2026-11-30 23:59:59"),
            ("1y", "2025-01-01 00:00:00", "2025-12-31 23:59:59"),
            ("1m", "2026-12-24 03:33:00", "2026-12-24 03:33:59"),
            ("hour", "2026-12-24 02:00:00", "2026-12-24 02:59:59"),
            ("1d2h", "2026-12-23 01:00:00", "2026-12-23 01:59:59"),
            ("5M2d", "2026-07-22 00:00:00", "2026-07-22 23:59:59"),
            ("yesterday_1h", "2026-12-23 02:00:00", "2026-12-23 02:59:59"),
            ("noon", "2026-12-24 12:00:00", "2026-12-24 12:00:00"),
            ("5pm", "2026-12-24 17:00:00", "2026-12-24 17:00:00"),
            ("10:30", "2026-12-24 10:30:00", "2026-12-24 10:30:59"),
            ("7/31", "2026-07-31 00:00:00", "2026-07-31 23:59:59"),
            ("August", "2026-08-01 00:00:00", "2026-08-31 23:59:59"),
            ("2025-02-30", "2025-03-02 00:00:00", "2025-03-02 23:59:59"),
            ("2024-Dec", "2024-12-01 00:00:00", "2024-12-31 23:59:59"),
            ("2026", "2026-01-01 00:00:00", "2026-12-31 23:59:59"),
            (
                "2025-02-28+02:00",
                "2025-02-28 02:00:00",
                "2025-02-28 02:00:59",
            ),
            (
                "2025-07-31T10:00",
                "2025-07-31 10:00:00",
                "2025-07-31 10:00:59",
            ),
            ("monday..!", "2026-12-21 00:00:00", "2026-12-21 23:59:59"),
            (
                "2025..yesterday",
                "2025-01-01 00:00:00",
                "2026-12-23 23:59:59",
            ),
        ] {
            assert_eq!(at(text), Some((since.into(), until.into())), "{text}");
        }
    }

    #[test]
    fn zones_epochs_and_open_ends() {
        let now = ZonedDateTime::now();
        let r = |t: &str| range(t, &now).unwrap();
        assert_eq!(r("2025-02-28_10:00_+0200"), (1_740_729_600, 1_740_729_659));
        assert_eq!(r("2025-02-28_EET"), (1_740_693_600, 1_740_779_999));
        assert_eq!(r("UTC_9999"), (253_370_764_800, 253_402_300_799));
        assert_eq!(r("@5..@7"), (5, 7));
        assert_eq!(r("@5.."), (5, i64::MAX));
        assert_eq!(r("..@7"), (1, 7));
    }

    #[test]
    fn dates_without_separators() {
        assert_eq!(at("20251231"), at("2025-12-31"));
        assert_eq!(at("20251331"), None);
    }

    #[test]
    fn nonsense_is_an_error() {
        for text in [
            "",
            "garbage",
            "last_monday",
            "one_dozen_days",
            "1_fortnight",
            "25:00",
            "13/13/2025",
            "é",
            "5é",
            "@",
            "2025-02-28é",
            "99999999999999999999d",
            "999999999999y",
            "999999999999999d",
            "10:3é",
            "+",
            "-",
            "_",
            "1/2/3",
            "@99999999999999999999",
        ] {
            assert!(range(text, &ZonedDateTime::now()).is_err(), "{text}");
        }
    }
}
