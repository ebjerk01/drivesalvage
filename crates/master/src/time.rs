// SPDX-License-Identifier: GPL-3.0-or-later
//! Timestamps: a UTC instant, parsing (RFC 3339, Unix seconds,
//! `SOURCE_DATE_EPOCH`) and the on-disc date formats.
//!
//! # Provenance
//!
//! - ECMA-119 9.1.5 (seven-byte recording date: years since 1900, month, day,
//!   hour, minute, second, offset from GMT in 15-minute units) and 8.4.26.1
//!   (seventeen-byte volume dates: 16 ASCII digits `YYYYMMDDHHMMSScc` and the
//!   offset; all zero digits and offset 0 mean "not specified").
//! - ECMA-167 1/7.3 timestamp (type and time zone, year, month, day, hour, minute,
//!   second, centiseconds, hundreds of microseconds, microseconds); type 1 is local
//!   time with the offset in minutes in the low 12 bits.
//! - RFC 3339 (date-time syntax).
//! - The reproducible-builds.org `SOURCE_DATE_EPOCH` specification (a decimal
//!   count of seconds since 1970-01-01 00:00:00 UTC; tools clamp newer times to
//!   it).
//! - The days-from-civil / civil-from-days arithmetic for the proleptic Gregorian
//!   calendar is the well-known public-domain algorithm described by Howard
//!   Hinnant ("chrono-Compatible Low-Level Date Algorithms").
//!
//! All output is in UTC (offset 0). Original code.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// An instant in UTC, as seconds and nanoseconds since 1970-01-01 00:00:00.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Time {
    /// Seconds since the Unix epoch (negative before it).
    pub secs: i64,
    /// Nanoseconds, 0..1_000_000_000.
    pub nanos: u32,
}

/// A broken-down UTC date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Civil {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub nanos: u32,
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

fn digits(s: &str) -> Option<i64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

impl Time {
    /// Whole seconds since the Unix epoch.
    pub const fn from_unix(secs: i64) -> Time {
        Time { secs, nanos: 0 }
    }

    /// The current time (used only when the caller asks for it; the mastering
    /// code never reads the clock itself).
    pub fn now() -> Time {
        Self::from_system(SystemTime::now())
    }

    /// From a `SystemTime`.
    pub fn from_system(t: SystemTime) -> Time {
        match t.duration_since(UNIX_EPOCH) {
            Ok(d) => Time {
                secs: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                nanos: d.subsec_nanos(),
            },
            Err(e) => {
                let d = e.duration();
                let s = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
                if d.subsec_nanos() == 0 {
                    Time { secs: -s, nanos: 0 }
                } else {
                    Time {
                        secs: -s - 1,
                        nanos: 1_000_000_000 - d.subsec_nanos(),
                    }
                }
            }
        }
    }

    /// From a UTC calendar date and time; `None` when a field is out of range.
    pub fn from_civil(
        year: i64,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> Option<Time> {
        if !(1..=12).contains(&month)
            || day == 0
            || day > days_in_month(year, month)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return None;
        }
        let days = days_from_civil(year, month, day);
        Some(Time::from_unix(
            days * 86_400 + i64::from(hour * 3600 + minute * 60 + second),
        ))
    }

    /// Parses Unix seconds (`1700000000`, optionally `@1700000000`) or an RFC 3339
    /// date-time (`2024-02-29T12:00:00Z`, `2024-02-29T12:00:00.5+01:00`, or just a
    /// date, taken as midnight UTC).
    pub fn parse(s: &str) -> Result<Time, String> {
        let s = s.trim();
        let bad = || format!("'{s}' is not an RFC 3339 date-time or a number of Unix seconds");
        let num = s.strip_prefix('@').unwrap_or(s);
        if let Some(rest) = num.strip_prefix('-') {
            if let Some(v) = digits(rest) {
                return Ok(Time::from_unix(-v));
            }
        } else if let Some(v) = digits(num) {
            return Ok(Time::from_unix(v));
        }
        let b = s.as_bytes();
        if !s.is_ascii() || b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
            return Err(bad());
        }
        let year = digits(&s[0..4]).ok_or_else(bad)?;
        let month = digits(&s[5..7]).ok_or_else(bad)? as u32;
        let day = digits(&s[8..10]).ok_or_else(bad)? as u32;
        if b.len() == 10 {
            return Time::from_civil(year, month, day, 0, 0, 0).ok_or_else(bad);
        }
        if b.len() < 20 || !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' || b[16] != b':' {
            return Err(bad());
        }
        let hour = digits(&s[11..13]).ok_or_else(bad)? as u32;
        let minute = digits(&s[14..16]).ok_or_else(bad)? as u32;
        let second = digits(&s[17..19]).ok_or_else(bad)? as u32;
        let mut rest = &s[19..];
        let mut nanos = 0u32;
        if let Some(frac) = rest.strip_prefix('.') {
            let n = frac.bytes().take_while(u8::is_ascii_digit).count();
            if n == 0 {
                return Err(bad());
            }
            let mut v = 0u32;
            for (i, c) in frac.bytes().take(n).enumerate() {
                if i < 9 {
                    v = v * 10 + u32::from(c - b'0');
                }
            }
            for _ in n..9 {
                v *= 10;
            }
            nanos = v;
            rest = &frac[n..];
        }
        let offset_secs: i64 = match rest {
            "Z" | "z" => 0,
            o if o.len() == 6 && (o.starts_with('+') || o.starts_with('-')) && &o[3..4] == ":" => {
                let h = digits(&o[1..3]).ok_or_else(bad)?;
                let m = digits(&o[4..6]).ok_or_else(bad)?;
                if h > 23 || m > 59 {
                    return Err(bad());
                }
                let v = h * 3600 + m * 60;
                if o.starts_with('-') {
                    -v
                } else {
                    v
                }
            }
            _ => return Err(bad()),
        };
        let t = Time::from_civil(year, month, day, hour, minute, second).ok_or_else(bad)?;
        Ok(Time {
            secs: t.secs - offset_secs,
            nanos,
        })
    }

    /// The `SOURCE_DATE_EPOCH` environment variable, when set.
    pub fn source_date_epoch() -> Result<Option<Time>, String> {
        match std::env::var("SOURCE_DATE_EPOCH") {
            Ok(v) => digits(v.trim())
                .map(|s| Some(Time::from_unix(s)))
                .ok_or_else(|| format!("SOURCE_DATE_EPOCH='{v}' is not a number of seconds")),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(e) => Err(format!("SOURCE_DATE_EPOCH: {e}")),
        }
    }

    /// The UTC calendar fields.
    pub(crate) fn civil(self) -> Civil {
        let days = self.secs.div_euclid(86_400);
        let rem = self.secs.rem_euclid(86_400) as u32;
        let (year, month, day) = civil_from_days(days);
        Civil {
            year,
            month,
            day,
            hour: rem / 3600,
            minute: rem / 60 % 60,
            second: rem % 60,
            nanos: self.nanos,
        }
    }

    /// The calendar fields clamped to the years `lo..=hi`.
    fn clamped(self, lo: i64, hi: i64) -> Civil {
        let c = self.civil();
        if c.year < lo {
            Civil {
                year: lo,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                nanos: 0,
            }
        } else if c.year > hi {
            Civil {
                year: hi,
                month: 12,
                day: 31,
                hour: 23,
                minute: 59,
                second: 59,
                nanos: 999_999_999,
            }
        } else {
            c
        }
    }

    /// ECMA-119 9.1.5 seven-byte recording date in UTC, clamped to 1900..=2155.
    pub(crate) fn iso7(self) -> [u8; 7] {
        let c = self.clamped(1900, 2155);
        [
            (c.year - 1900) as u8,
            c.month as u8,
            c.day as u8,
            c.hour as u8,
            c.minute as u8,
            c.second as u8,
            0,
        ]
    }

    /// ECMA-119 8.4.26.1 seventeen-byte date in UTC, clamped to 1..=9999.
    pub(crate) fn iso17(self) -> [u8; 17] {
        let c = self.clamped(1, 9999);
        let s = format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}{:02}",
            c.year,
            c.month,
            c.day,
            c.hour,
            c.minute,
            c.second,
            c.nanos / 10_000_000
        );
        let mut out = [0u8; 17];
        out[..16].copy_from_slice(&s.as_bytes()[..16]);
        out
    }

    /// ECMA-167 1/7.3 timestamp, type 1 with offset 0 (UTC), clamped to
    /// 1..=9999.
    pub(crate) fn udf(self) -> [u8; 12] {
        let c = self.clamped(1, 9999);
        let mut t = [0u8; 12];
        t[0..2].copy_from_slice(&0x1000u16.to_le_bytes());
        t[2..4].copy_from_slice(&(c.year as i16).to_le_bytes());
        t[4] = c.month as u8;
        t[5] = c.day as u8;
        t[6] = c.hour as u8;
        t[7] = c.minute as u8;
        t[8] = c.second as u8;
        t[9] = (c.nanos / 10_000_000) as u8;
        t[10] = (c.nanos / 100_000 % 100) as u8;
        t[11] = (c.nanos / 1000 % 100) as u8;
        t
    }
}

impl fmt::Display for Time {
    /// RFC 3339 in UTC, whole seconds (`2024-02-29T12:00:00Z`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = self.civil();
        write!(
            f,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            c.year, c.month, c.day, c.hour, c.minute, c.second
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for secs in [
            0i64,
            951_782_400,
            1_709_164_800,
            -1,
            -2_208_988_800,
            4_102_444_799,
        ] {
            let c = Time::from_unix(secs).civil();
            let back = Time::from_civil(c.year, c.month, c.day, c.hour, c.minute, c.second);
            assert_eq!(back, Some(Time::from_unix(secs)), "{secs}");
        }
        assert_eq!(
            Time::from_unix(951_782_400).to_string(),
            "2000-02-29T00:00:00Z"
        );
        assert_eq!(Time::from_unix(-1).to_string(), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn parse_forms() {
        assert_eq!(
            Time::parse("1700000000"),
            Ok(Time::from_unix(1_700_000_000))
        );
        assert_eq!(Time::parse("@-5"), Ok(Time::from_unix(-5)));
        assert_eq!(
            Time::parse("2024-02-29T12:00:00Z"),
            Ok(Time::from_unix(1_709_208_000))
        );
        assert_eq!(
            Time::parse("2024-02-29T13:30:00+01:30"),
            Ok(Time::from_unix(1_709_208_000))
        );
        assert_eq!(
            Time::parse("2024-02-29t12:00:00.25z"),
            Ok(Time {
                secs: 1_709_208_000,
                nanos: 250_000_000
            })
        );
        assert_eq!(
            Time::parse("2024-02-29"),
            Ok(Time::from_unix(1_709_164_800))
        );
        for bad in [
            "",
            "2023-02-29",
            "2024-13-01T00:00:00Z",
            "2024-01-01T00:00:00",
            "2024-01-01T00:00:00+0100",
            "yesterday",
        ] {
            assert!(Time::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn disc_formats() {
        let t = Time {
            secs: 1_709_208_000 + 59,
            nanos: 123_456_789,
        };
        assert_eq!(t.iso7(), [124, 2, 29, 12, 0, 59, 0]);
        assert_eq!(&t.iso17()[..16], b"2024022912005912");
        assert_eq!(t.iso17()[16], 0);
        let u = t.udf();
        assert_eq!(u[0..2], [0x00, 0x10]);
        assert_eq!(i16::from_le_bytes([u[2], u[3]]), 2024);
        assert_eq!(u[4..12], [2, 29, 12, 0, 59, 12, 34, 56]);
        assert_eq!(
            Time::from_unix(-3_000_000_000).iso7(),
            [0, 1, 1, 0, 0, 0, 0]
        );
        assert_eq!(Time::from_unix(i64::from(u32::MAX) * 3).iso7()[0], 255);
    }
}
