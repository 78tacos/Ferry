//! Points in time, stored as .NET ticks (100 ns since 0001-01-01 UTC) because that is what Ferry 1.0
//! wrote into packages, journals and reports. JSON uses the same ISO 8601 text .NET writes.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(pub i64);

pub const TICKS_PER_SECOND: i64 = 10_000_000;
pub const TICKS_PER_DAY: i64 = 86_400 * TICKS_PER_SECOND;
const UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
const FILETIME_EPOCH_TICKS: i64 = 504_911_232_000_000_000;
/// Days from 0001-01-01 to 1970-01-01.
const UNIX_EPOCH_DAYS: i64 = 719_162;

/// A calendar date and time of day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[derive(Default)]
pub struct Civil {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    /// Sub-second part in ticks (0..10_000_000).
    pub fraction: u32,
}

impl Timestamp {
    pub const MIN: Timestamp = Timestamp(0);

    pub fn now() -> Self {
        Self::from_system_time(SystemTime::now())
    }

    pub fn ticks(self) -> i64 {
        self.0
    }

    pub fn from_system_time(t: SystemTime) -> Self {
        match t.duration_since(UNIX_EPOCH) {
            Ok(d) => Timestamp(UNIX_EPOCH_TICKS + (d.as_nanos() / 100) as i64),
            Err(e) => Timestamp(UNIX_EPOCH_TICKS - (e.duration().as_nanos() / 100) as i64),
        }
    }

    pub fn to_system_time(self) -> SystemTime {
        let delta = self.0 - UNIX_EPOCH_TICKS;
        if delta >= 0 {
            UNIX_EPOCH + Duration::from_nanos(delta as u64 * 100)
        } else {
            UNIX_EPOCH.checked_sub(Duration::from_nanos(delta.unsigned_abs() * 100)).unwrap_or(UNIX_EPOCH)
        }
    }

    /// From a Windows FILETIME (100 ns since 1601-01-01 UTC).
    pub fn from_filetime(ft: i64) -> Self {
        Timestamp(ft + FILETIME_EPOCH_TICKS)
    }

    pub fn to_filetime(self) -> i64 {
        (self.0 - FILETIME_EPOCH_TICKS).max(0)
    }

    pub fn from_unix_seconds(secs: i64) -> Self {
        Timestamp(UNIX_EPOCH_TICKS + secs * TICKS_PER_SECOND)
    }

    pub fn add_seconds(self, secs: f64) -> Self {
        Timestamp(self.0 + (secs * TICKS_PER_SECOND as f64) as i64)
    }

    /// Seconds from `earlier` to `self` (negative if `earlier` is later).
    pub fn seconds_since(self, earlier: Timestamp) -> f64 {
        (self.0 - earlier.0) as f64 / TICKS_PER_SECOND as f64
    }

    pub fn from_civil(c: Civil) -> Self {
        let days = days_from_civil(c.year, c.month, c.day) + UNIX_EPOCH_DAYS;
        Timestamp(
            days * TICKS_PER_DAY
                + (c.hour as i64 * 3600 + c.minute as i64 * 60 + c.second as i64) * TICKS_PER_SECOND
                + c.fraction as i64,
        )
    }

    pub fn civil(self) -> Civil {
        let days = self.0.div_euclid(TICKS_PER_DAY);
        let rem = self.0.rem_euclid(TICKS_PER_DAY);
        let (year, month, day) = civil_from_days(days - UNIX_EPOCH_DAYS);
        let secs = rem / TICKS_PER_SECOND;
        Civil {
            year,
            month,
            day,
            hour: (secs / 3600) as u32,
            minute: (secs / 60 % 60) as u32,
            second: (secs % 60) as u32,
            fraction: (rem % TICKS_PER_SECOND) as u32,
        }
    }

    /// ISO 8601 the way .NET's JSON writer does it: "2026-10-17T08:30:00.1234567Z", trailing zeros of the
    /// fraction dropped (and the fraction entirely when it is zero).
    pub fn to_iso(self) -> String {
        let c = self.civil();
        let mut s = format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", c.year, c.month, c.day, c.hour, c.minute, c.second);
        if c.fraction != 0 {
            let f = format!("{:07}", c.fraction);
            s.push('.');
            s.push_str(f.trim_end_matches('0'));
        }
        s.push('Z');
        s
    }

    /// Parses ISO 8601 date-times: "2026-10-17", "2026-10-17T08:30:00", optional fraction (up to 7 digits
    /// are kept), optional "Z" or "+hh:mm" offset. Times without an offset are taken as UTC.
    pub fn parse_iso(text: &str) -> Option<Self> {
        let s = text.trim().as_bytes();
        let num = |b: &[u8]| -> Option<i64> {
            if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
                return None;
            }
            std::str::from_utf8(b).ok()?.parse().ok()
        };
        if s.len() < 10 || s[4] != b'-' || s[7] != b'-' {
            return None;
        }
        let year = num(&s[0..4])?;
        let month = num(&s[5..7])? as u32;
        let day = num(&s[8..10])? as u32;
        if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
            return None;
        }
        let mut c = Civil { year, month, day, hour: 0, minute: 0, second: 0, fraction: 0 };
        let mut i = 10;
        let mut offset_minutes = 0i64;
        if i < s.len() && (s[i] == b'T' || s[i] == b't' || s[i] == b' ') {
            i += 1;
            if s.len() < i + 5 || s[i + 2] != b':' {
                return None;
            }
            c.hour = num(&s[i..i + 2])? as u32;
            c.minute = num(&s[i + 3..i + 5])? as u32;
            i += 5;
            if i < s.len() && s[i] == b':' {
                if s.len() < i + 3 {
                    return None;
                }
                c.second = num(&s[i + 1..i + 3])? as u32;
                i += 3;
            }
            if i < s.len() && (s[i] == b'.' || s[i] == b',') {
                i += 1;
                let start = i;
                while i < s.len() && s[i].is_ascii_digit() {
                    i += 1;
                }
                if i == start {
                    return None;
                }
                let digits = &s[start..i.min(start + 7)];
                let mut f = num(digits)?;
                for _ in digits.len()..7 {
                    f *= 10;
                }
                c.fraction = f as u32;
            }
            if c.hour > 23 || c.minute > 59 || c.second > 59 {
                return None;
            }
            if i < s.len() {
                match s[i] {
                    b'Z' | b'z' => i += 1,
                    b'+' | b'-' => {
                        let sign = if s[i] == b'-' { -1 } else { 1 };
                        let rest = &s[i + 1..];
                        let (h, m, used) = if rest.len() >= 5 && rest[2] == b':' {
                            (num(&rest[0..2])?, num(&rest[3..5])?, 5)
                        } else if rest.len() >= 4 {
                            (num(&rest[0..2])?, num(&rest[2..4])?, 4)
                        } else if rest.len() >= 2 {
                            (num(&rest[0..2])?, 0, 2)
                        } else {
                            return None;
                        };
                        offset_minutes = sign * (h * 60 + m);
                        i += 1 + used;
                    }
                    _ => return None,
                }
            }
        }
        if i != s.len() {
            return None;
        }
        let t = Timestamp::from_civil(c);
        Some(Timestamp(t.0 - offset_minutes * 60 * TICKS_PER_SECOND))
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_iso())
    }
}

impl serde::Serialize for Timestamp {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_iso())
    }
}

impl<'de> serde::Deserialize<'de> for Timestamp {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        Timestamp::parse_iso(&text).ok_or_else(|| serde::de::Error::custom(format!("not a date and time: \"{text}\"")))
    }
}

pub fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

pub fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_dotnet_ticks_and_text() {
        // new DateTime(2024, 3, 1, 8, 30, 0, DateTimeKind.Utc).Ticks
        let t =
            Timestamp::from_civil(Civil { year: 2024, month: 3, day: 1, hour: 8, minute: 30, second: 0, fraction: 0 });
        assert_eq!(t.0, 638_448_786_000_000_000);
        assert_eq!(t.to_iso(), "2024-03-01T08:30:00Z");
        assert_eq!(Timestamp(t.0 + 1_234_500).to_iso(), "2024-03-01T08:30:00.12345Z");
        assert_eq!(Timestamp::parse_iso("2024-03-01T08:30:00.12345Z"), Some(Timestamp(t.0 + 1_234_500)));
        assert_eq!(Timestamp::parse_iso("2024-03-01T10:30:00+02:00"), Some(t));
        assert_eq!(Timestamp::parse_iso("2024-03-01T08:30:00"), Some(t));
        assert_eq!(Timestamp::parse_iso("2024-02-30T08:30:00"), None);
        assert_eq!(Timestamp::from_unix_seconds(0).0, UNIX_EPOCH_TICKS);
        let now = Timestamp::now();
        assert!((Timestamp::from_system_time(now.to_system_time()).0 - now.0).abs() < 10);
    }
}
