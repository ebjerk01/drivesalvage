// SPDX-License-Identifier: GPL-3.0-or-later
//! Local wall-clock timestamps for job folder names and work logs.
//!
//! The formats are fixed, because folders sort by name and tools parse the
//! logs: `YYYYMMDD`, `YYYYMMDD-HHMMSS`, `YYYYMMDD-HHMMSS-mmm` (milliseconds),
//! and RFC 3339 with the local UTC offset, e.g.
//! `2026-12-22T09:05:03.007+01:00`. The RFC 3339 fraction has 3, 6 or 9
//! digits, the fewest that hold the time exactly, and is left out when the
//! time is a whole second.
//!
//! Provenance: original code; RFC 3339 section 5.6 (date-time). The local
//! time zone (TZ, /etc/localtime, the system tz database) is the `jiff`
//! crate's.

use jiff::ZonedDateTime;

/// The current local time.
pub fn now() -> ZonedDateTime {
    ZonedDateTime::now()
}

/// `YYYYMMDD`.
pub fn date(t: &ZonedDateTime) -> String {
    format!("{:04}{:02}{:02}", t.year(), t.month(), t.day())
}

/// `YYYYMMDD-HHMMSS`.
pub fn stamp(t: &ZonedDateTime) -> String {
    format!(
        "{}-{:02}{:02}{:02}",
        date(t),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// `YYYYMMDD-HHMMSS-mmm`.
pub fn stamp_ms(t: &ZonedDateTime) -> String {
    format!("{}-{:03}", stamp(t), t.millisecond())
}

/// RFC 3339, e.g. `2026-12-22T09:05:03.007+01:00`.
pub fn rfc3339(t: &ZonedDateTime) -> String {
    let ns = t.subsec_nanosecond();
    let frac = if ns == 0 {
        String::new()
    } else if ns % 1_000_000 == 0 {
        format!(".{:03}", ns / 1_000_000)
    } else if ns % 1_000 == 0 {
        format!(".{:06}", ns / 1_000)
    } else {
        format!(".{ns:09}")
    };
    let off = t.offset().seconds();
    let sign = if off < 0 { '-' } else { '+' };
    let off = off.unsigned_abs();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{frac}{sign}{:02}:{:02}",
        t.year(),
        t.month(),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        off / 3600,
        off / 60 % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> ZonedDateTime {
        s.parse().unwrap()
    }

    // Fixed offsets, so the test needs no time zone database. Expected
    // strings are what the earlier chrono-based code printed
    // (`format("%Y%m%d")`, `"%Y%m%d-%H%M%S"`, `"%Y%m%d-%H%M%S-%3f"`,
    // `to_rfc3339()`) for the same instants.
    #[test]
    fn formats_match_the_previous_output() {
        let t = at("2026-01-02T03:04:05.006007008+01:00[+01:00]");
        assert_eq!(date(&t), "20260102");
        assert_eq!(stamp(&t), "20260102-030405");
        assert_eq!(stamp_ms(&t), "20260102-030405-006");
        assert_eq!(rfc3339(&t), "2026-01-02T03:04:05.006007008+01:00");

        let t = at("2026-07-31T23:59:59.5+02:00[+02:00]");
        assert_eq!(stamp_ms(&t), "20260731-235959-500");
        assert_eq!(rfc3339(&t), "2026-07-31T23:59:59.500+02:00");

        let t = at("2026-12-22T09:05:03.000123+00:00[+00:00]");
        assert_eq!(stamp_ms(&t), "20261222-090503-000");
        assert_eq!(rfc3339(&t), "2026-12-22T09:05:03.000123+00:00");

        let t = at("2026-12-22T09:05:03-03:30[-03:30]");
        assert_eq!(rfc3339(&t), "2026-12-22T09:05:03-03:30");

        let t = at("2026-12-22T09:05:03.000000001+05:45[+05:45]");
        assert_eq!(rfc3339(&t), "2026-12-22T09:05:03.000000001+05:45");
    }
}
