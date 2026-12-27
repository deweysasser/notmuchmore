//! Dates in mail headers. Old and broken programs write many forms, and a
//! message whose date is not understood sorts as if it were from 1970.

use jiff::civil::DateTime;

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// Longer than any real date with comments.
const MAX_LENGTH: usize = 1000;

#[derive(Default)]
struct Found {
    year: Option<i32>,
    month: Option<u32>,
    day: Option<u32>,
    /// Hour, minute, second.
    time: Option<(u32, u32, u32)>,
    pm: Option<bool>,
    /// Minutes east of Greenwich.
    zone: Option<i64>,
}

/// Seconds since the epoch, or `None` if this is not a possible date. A date
/// without a zone counts as UTC (RFC 5322's `-0000`).
pub fn parse(text: &str) -> Option<i64> {
    parse_zoned(text).map(|(seconds, _)| seconds)
}

/// The same, with the zone in minutes east of Greenwich.
pub fn parse_zoned(text: &str) -> Option<(i64, i64)> {
    if text.len() > MAX_LENGTH {
        return None;
    }
    let mut f = Found::default();
    for word in without_comments(text).split(|c: char| c.is_whitespace() || c == ',') {
        f.word(word)?;
    }
    let (mut hour, minute, second) = f.time.unwrap_or_default();
    if let Some(pm) = f.pm {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12 + if pm { 12 } else { 0 };
    }
    // A leap second counts as the second after it.
    let small = |n: u32| i8::try_from(n).ok();
    let time = DateTime::new(
        i16::try_from(f.year?).ok()?,
        small(f.month?)?,
        small(f.day?)?,
        small(hour)?,
        small(minute)?,
        small(second.min(59))?,
        0,
    )
    .ok()?;
    let extra = match second {
        0..=59 => 0,
        60 => 1,
        _ => return None,
    };
    let zone = f.zone.unwrap_or(0);
    Some((seconds(time) + extra - zone * 60, zone))
}

/// Seconds since the epoch of `t` read as UTC. Plain arithmetic, as jiff's
/// timestamps stop short of the last day of year 9999.
pub(crate) fn seconds(t: DateTime) -> i64 {
    // Days from 1970-01-01 in the proleptic Gregorian calendar (H. Hinnant).
    let (m, d) = (i64::from(t.month()), i64::from(t.day()));
    let y = i64::from(t.year()) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86400 + i64::from(t.hour()) * 3600 + i64::from(t.minute()) * 60 + i64::from(t.second())
}

fn without_comments(text: &str) -> String {
    let mut depth = 0;
    text.chars()
        .filter(|c| match c {
            '(' => {
                depth += 1;
                false
            }
            ')' if depth > 0 => {
                depth -= 1;
                false
            }
            _ => depth == 0,
        })
        .collect()
}

fn month(word: &str) -> Option<u32> {
    let start = word.get(..3)?.to_ascii_lowercase();
    MONTHS
        .iter()
        .position(|m| *m == start)
        .map(|n| n as u32 + 1)
}

/// Years below 50 are after 2000 and other short ones after 1900, also if
/// written with zeros in front.
fn year(word: &str) -> Option<i32> {
    let n: i32 = word.parse().ok()?;
    Some(match n {
        0..50 => n + 2000,
        50..1000 => n + 1900,
        _ => n,
    })
}

/// `+hhmm`, `+hh:mm` or `+hh`, in minutes.
fn offset(word: &str) -> Option<i64> {
    let sign = match word.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits = word[1..].replace(':', "");
    if !matches!(digits.len(), 1..=4) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i64 = digits.parse().ok()?;
    Some(
        sign * if digits.len() < 3 {
            n * 60
        } else {
            n / 100 * 60 + n % 100
        },
    )
}

impl Found {
    /// Takes in one word. `None` if it rules out a date.
    fn word(&mut self, word: &str) -> Option<()> {
        let Some(first) = word.chars().next() else {
            return Some(());
        };
        if !word.is_ascii() {
            return Some(());
        }
        if let Some(z) = offset(word) {
            self.zone = Some(z);
        } else if first.is_ascii_digit() {
            // `2026-12-01T10:00:00Z` is two words.
            if let Some((date, time)) = word.split_once(['T', 't'])
                && date.len() == 10
                && time.starts_with(|c: char| c.is_ascii_digit())
            {
                self.number_or_date(date)?;
                return self.time(time);
            }
            if word.contains(':') {
                return self.time(word);
            }
            self.number_or_date(word)?;
        } else if first.is_ascii_alphabetic() {
            self.name(word);
        }
        Some(())
    }

    fn time(&mut self, word: &str) -> Option<()> {
        let end = word
            .find(|c: char| !(c.is_ascii_digit() || c == ':' || c == '.'))
            .unwrap_or(word.len());
        let mut parts = word[..end].split(':');
        let mut next = || -> Option<u32> {
            let part = parts.next().unwrap_or("0");
            // Fractions of a second do not matter.
            part.split('.').next()?.parse().ok()
        };
        self.time = Some((next()?, next()?, next()?));
        self.word(&word[end..])
    }

    fn number_or_date(&mut self, word: &str) -> Option<()> {
        let parts: Vec<&str> = word.split(['-', '/']).collect();
        let small = |s: &str| s.parse::<u32>().ok();
        match parts[..] {
            [y, m, d] if y.len() == 4 => {
                self.year = year(y);
                self.month = small(m).or_else(|| month(m));
                self.day = small(d);
            }
            // With digits only, the American order.
            [m, d, y] if small(d).is_some() => {
                self.month = small(m);
                self.day = small(d);
                self.year = year(y);
            }
            [d, m, y] => {
                self.day = small(d);
                self.month = month(m);
                self.year = year(y);
            }
            [n] if n.bytes().all(|b| b.is_ascii_digit()) => {
                if n.len() <= 2 && self.day.is_none() {
                    self.day = small(n);
                } else if self.year.is_none() {
                    self.year = Some(year(n)?);
                }
            }
            _ => {}
        }
        Some(())
    }

    fn name(&mut self, word: &str) {
        // `GMT+0100`
        if let Some(n) = word.find(['+', '-'])
            && let Some(z) = offset(&word[n..])
        {
            self.zone = Some(z);
            return;
        }
        let hours = match word.to_ascii_uppercase().as_str() {
            "AM" => return self.pm = Some(false),
            "PM" => return self.pm = Some(true),
            "GMT" | "UT" | "UTC" | "Z" => 0,
            "EDT" => -4,
            "EST" | "CDT" => -5,
            "CST" | "MDT" => -6,
            "MST" | "PDT" => -7,
            "PST" => -8,
            _ => {
                if self.month.is_none() {
                    self.month = month(word);
                }
                return;
            }
        };
        // `EST -0500` says it twice, and the number is more reliable.
        self.zone.get_or_insert(hours * 60);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_cover_the_calendar() {
        let s = |y, m, d, h| seconds(jiff::civil::date(y, m, d).at(h, 0, 0, 0));
        assert_eq!(s(1970, 1, 1, 0), 0);
        assert_eq!(s(1969, 12, 31, 23), -3600);
        assert_eq!(s(2000, 2, 29, 12), 951_825_600);
        assert_eq!(s(2026, 12, 24, 0), 1_798_070_400);
        assert_eq!(s(9999, 12, 31, 23) + 3599, 253_402_300_799);
        assert_eq!(s(-9999, 1, 1, 0), -377_705_116_800);
    }

    #[test]
    fn hostile_dates_are_harmless() {
        // An abort here would stop indexing at the same message every time.
        let small_stack = std::thread::Builder::new().stack_size(256 << 10);
        let done = small_stack.spawn(|| {
            for unit in [
                "1234567890T",
                "1:1",
                "+",
                "(",
                "1-",
                "GMT+",
                "1:1:1Z",
                "Jan ",
            ] {
                assert_eq!(parse(&unit.repeat(90_000)), None, "{unit}");
            }
            for odd in [
                "é1 Dec 2026",
                "1 Dec 99999999999",
                "1 Dec 2026 +é",
                "0-0-0",
                "::",
                "1 Dec 262143 23:59:60",
            ] {
                parse(odd);
            }
        });
        done.unwrap().join().unwrap();
    }
}
