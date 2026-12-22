// SPDX-License-Identifier: GPL-3.0-or-later
//! Local wall-clock timestamps for disc folder names and catalogue dates, in
//! the same formats as the desktop app's job folders and work logs:
//! `YYYYMMDD-HHMMSS` and RFC 3339 with the local UTC offset (whole seconds).
//!
//! Provenance: original code; RFC 3339 section 5.6 (date-time). The local
//! time zone is the `jiff` crate's.

use jiff::ZonedDateTime;

/// The current local time.
pub fn now() -> ZonedDateTime {
    ZonedDateTime::now()
}

/// `YYYYMMDD-HHMMSS`.
pub fn stamp(t: &ZonedDateTime) -> String {
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.year(),
        t.month(),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// RFC 3339 to the second, e.g. `2026-12-22T09:05:03+01:00`.
pub fn rfc3339(t: &ZonedDateTime) -> String {
    let off = t.offset().seconds();
    let sign = if off < 0 { '-' } else { '+' };
    let off = off.unsigned_abs();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{sign}{:02}:{:02}",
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

/// [`rfc3339`] of now.
pub fn now_rfc3339() -> String {
    rfc3339(&now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let t: ZonedDateTime = "2026-01-02T03:04:05.5+01:00[+01:00]".parse().unwrap();
        assert_eq!(stamp(&t), "20260102-030405");
        assert_eq!(rfc3339(&t), "2026-01-02T03:04:05+01:00");
        let t: ZonedDateTime = "2026-12-22T09:05:03-03:30[-03:30]".parse().unwrap();
        assert_eq!(rfc3339(&t), "2026-12-22T09:05:03-03:30");
    }
}
