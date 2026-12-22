// SPDX-License-Identifier: GPL-3.0-or-later
//! Numbers for people: byte sizes, counts with digit groups, durations.
//! Figures are shown in a monospace font, so these keep a stable width.
//!
//! Provenance: original code (SI prefixes per the BIPM SI brochure).
#![forbid(unsafe_code)]

/// A byte count with an SI unit: "4.38 GB", "512 B".
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "kB", "MB", "GB", "TB", "PB"];
    if n < 1000 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else if v >= 10.0 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.2} {}", UNITS[u])
    }
}

/// A count with digit groups of three separated by a thin space: "359 999".
pub fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3 * 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push('\u{2009}');
        }
        out.push(c);
    }
    out
}

/// A duration in seconds: "38 s", "4 min 12 s", "1 h 02 min"; "–" when
/// unknown (not finite or negative).
pub fn duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "–".into();
    }
    let s = seconds.round() as u64;
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min {:02} s", s / 60, s % 60)
    } else {
        format!("{} h {:02} min", s / 3600, (s % 3600) / 60)
    }
}

/// A rate in bytes per second: "10.6 MB/s".
pub fn rate(bytes_per_s: f64) -> String {
    if !bytes_per_s.is_finite() || bytes_per_s < 0.0 {
        return "–".into();
    }
    format!("{}/s", bytes(bytes_per_s as u64))
}

/// "1 sector" / "2 sectors".
pub fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", count(n), if n == 1 { one } else { many })
}

/// Local wall-clock stamps (jiff, the system time zone).
pub mod clock {
    use jiff::ZonedDateTime;

    /// `HH:MM:SS`.
    pub fn time() -> String {
        let t = ZonedDateTime::now();
        format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
    }

    /// `YYYYMMDD-HHMMSS`.
    pub fn stamp() -> String {
        let t = ZonedDateTime::now();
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

    /// `YYYYMMDD-HHMMSS-mmm`.
    pub fn stamp_ms() -> String {
        let t = ZonedDateTime::now();
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
            t.year(),
            t.month(),
            t.day(),
            t.hour(),
            t.minute(),
            t.second(),
            t.millisecond()
        )
    }

    /// RFC 3339 to the second, e.g. `2026-12-22T09:05:03+01:00`.
    pub fn rfc3339() -> String {
        let t = ZonedDateTime::now();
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn figures() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(4_380_000_000), "4.38 GB");
        assert_eq!(bytes(737_280_000), "737 MB");
        assert_eq!(bytes(u64::MAX), "18447 PB");
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1\u{2009}000");
        assert_eq!(count(359_999), "359\u{2009}999");
        assert_eq!(duration(38.4), "38 s");
        assert_eq!(duration(252.0), "4 min 12 s");
        assert_eq!(duration(3720.0), "1 h 02 min");
        assert_eq!(duration(f64::NAN), "–");
        assert_eq!(rate(10_600_000.0), "10.6 MB/s");
        assert_eq!(plural(1, "file", "files"), "1 file");
    }
}
