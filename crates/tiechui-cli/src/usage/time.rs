//! Local calendar date conversion and ISO-8601 timestamp parsing without extra crates.

use std::fmt;

/// Host-local calendar date (`YYYY-MM-DD`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl LocalDate {
    pub const fn new(year: i32, month: u8, day: u8) -> Self {
        Self { year, month, day }
    }

    /// Convert Unix milliseconds to the host's local calendar date.
    pub fn from_unix_ms(unix_ms: u64) -> Self {
        let secs = (unix_ms / 1_000) as i64;
        if let Some(local) = unix_secs_to_local_date(secs) {
            return local;
        }
        Self::from_days_since_epoch(secs.div_euclid(86_400))
    }

    /// Convert a civil date to days since 1970-01-01 (Howard Hinnant's algorithm).
    pub fn to_days_since_epoch(self) -> i64 {
        let y = i64::from(self.year) - i64::from(self.month <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let m = i64::from(self.month);
        let d = i64::from(self.day);
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// Convert days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    pub fn from_days_since_epoch(days: i64) -> Self {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = y + i64::from(m <= 2);
        Self {
            year: year as i32,
            month: m as u8,
            day: d as u8,
        }
    }

    pub fn shift_days(self, delta: i64) -> Self {
        Self::from_days_since_epoch(self.to_days_since_epoch().saturating_add(delta))
    }

    pub fn days_since(self, earlier: Self) -> i64 {
        self.to_days_since_epoch() - earlier.to_days_since_epoch()
    }
}

impl fmt::Display for LocalDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

fn unix_secs_to_local_date(secs: i64) -> Option<LocalDate> {
    let time_t = libc::time_t::try_from(secs).ok()?;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    #[cfg(unix)]
    // SAFETY: `localtime_r` initializes `tm` before returning non-null.
    let ok = !unsafe { libc::localtime_r(&time_t, tm.as_mut_ptr()) }.is_null();
    #[cfg(windows)]
    // SAFETY: `localtime_s` initializes `tm` before returning 0.
    let ok = unsafe { libc::localtime_s(tm.as_mut_ptr(), &time_t) } == 0;
    if !ok {
        return None;
    }
    // SAFETY: `ok` guarantees `tm` was fully initialized by the OS call.
    let tm = unsafe { tm.assume_init() };
    let year = tm.tm_year.checked_add(1900)?;
    let month = u8::try_from(tm.tm_mon.checked_add(1)?).ok()?;
    let day = u8::try_from(tm.tm_mday).ok()?;
    Some(LocalDate::new(year, month, day))
}

/// Parse an RFC 3339 / ISO-8601 timestamp string into Unix milliseconds.
/// Supports `Z`, `±HH:MM`, `±HHMM`, and optional fractional seconds.
pub fn parse_iso8601_to_unix_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 19 || !s.is_ascii() {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i32 = s[0..4].parse().ok()?;
    let month: u8 = s[5..7].parse().ok()?;
    let day: u8 = s[8..10].parse().ok()?;
    let hour: u32 = s[11..13].parse().ok()?;
    let minute: u32 = s[14..16].parse().ok()?;
    let second: u32 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = &s[19..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        let frac = &after_dot[..frac_len];
        millis = match frac.len() {
            1 => frac.parse::<i64>().ok()? * 100,
            2 => frac.parse::<i64>().ok()? * 10,
            _ => frac[..3].parse::<i64>().ok()?,
        };
        rest = &after_dot[frac_len..];
    }

    let offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if let Some(sign) = rest.as_bytes().first().copied()
        && matches!(sign, b'+' | b'-')
    {
        let tz = &rest[1..];
        let (off_h, off_m) = if tz.len() == 5 && tz.as_bytes()[2] == b':' {
            (tz[0..2].parse::<i64>().ok()?, tz[3..5].parse::<i64>().ok()?)
        } else if tz.len() == 4 {
            (tz[0..2].parse::<i64>().ok()?, tz[2..4].parse::<i64>().ok()?)
        } else {
            return None;
        };
        if off_h > 23 || off_m > 59 {
            return None;
        }
        let mag = off_h * 3_600 + off_m * 60;
        if sign == b'+' { mag } else { -mag }
    } else {
        return None;
    };

    let days = LocalDate::new(year, month, day).to_days_since_epoch();
    let clamped_sec = second.min(59) as i64;
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + clamped_sec)?
        .checked_sub(offset_secs)?;
    let total_ms = total_secs.checked_mul(1_000)?.checked_add(millis)?;
    u64::try_from(total_ms).ok()
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn civil_date_roundtrip_and_shift_across_leap_years() {
        let leap = LocalDate::new(2024, 2, 29);
        assert_eq!(
            LocalDate::from_days_since_epoch(leap.to_days_since_epoch()),
            leap
        );
        assert_eq!(leap.shift_days(1), LocalDate::new(2024, 3, 1));
        assert_eq!(leap.shift_days(-1), LocalDate::new(2024, 2, 28));

        let dec = LocalDate::new(2026, 12, 3);
        let start = dec.shift_days(-41);
        assert_eq!(dec.days_since(start), 41);
        assert_eq!(start.to_string(), "2026-10-23");
    }

    #[test]
    fn parses_iso8601_variants() {
        assert_eq!(parse_iso8601_to_unix_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso8601_to_unix_ms("2026-12-03T10:15:30.456Z"),
            Some(1_796_292_930_456)
        );
        assert_eq!(
            parse_iso8601_to_unix_ms("2026-12-03T18:15:30.456789+08:00"),
            Some(1_796_292_930_456)
        );
        assert_eq!(
            parse_iso8601_to_unix_ms("2026-12-03T05:15:30.5-0500"),
            Some(1_796_292_930_500)
        );
        assert_eq!(parse_iso8601_to_unix_ms("2025-02-29T00:00:00Z"), None);
        assert_eq!(parse_iso8601_to_unix_ms("not-a-timestamp"), None);
    }
}
