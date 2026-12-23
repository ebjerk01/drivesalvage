// SPDX-License-Identifier: GPL-3.0-or-later
//! Dates: MS-DOS date/time (zip) and ISO 8601 / RFC 3339 times (LTFS) to
//! Unix seconds.
//!
//! Provenance: the days-from-civil algorithm from H. Hinnant, "chrono-
//! Compatible Low-Level Date Algorithms" (public article); the DOS field
//! layout from PKWARE APPNOTE.TXT 4.4.6; the time format from RFC 3339 and
//! the SNIA LTFS Format Specification 2.5, 7.5 ("time" values).

/// Days since 1970-01-01 of a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// An MS-DOS date and time (local time, taken as UTC).
pub fn dos(date: u16, time: u16) -> Option<i64> {
    let y = 1980 + (date >> 9) as i64;
    let m = ((date >> 5) & 15) as u32;
    let d = (date & 31) as u32;
    if !(1..=12).contains(&m) || d == 0 {
        return None;
    }
    let h = (time >> 11) as i64;
    let mi = ((time >> 5) & 63) as i64;
    let s = ((time & 31) * 2) as i64;
    Some(days_from_civil(y, m, d) * 86400 + h * 3600 + mi * 60 + s)
}

/// `YYYY-MM-DDTHH:MM:SS[.fraction](Z|±HH:MM)` to Unix seconds.
pub fn iso8601(s: &str) -> Option<i64> {
    let b = s.trim().as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        std::str::from_utf8(b.get(r)?).ok()?.parse::<i64>().ok()
    };
    let y = num(0..4)?;
    let mo = num(5..7)? as u32;
    let d = num(8..10)? as u32;
    let h = num(11..13)?;
    let mi = num(14..16)?;
    let se = num(17..19)?;
    if b[4] != b'-' || b[7] != b'-' || !(b[10] == b'T' || b[10] == b' ') {
        return None;
    }
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(|c| c.is_ascii_digit()) {
            i += 1;
        }
    }
    let off = match b.get(i) {
        None | Some(b'Z') | Some(b'z') => 0,
        Some(&c) if c == b'+' || c == b'-' => {
            let oh = num(i + 1..i + 3)?;
            let om = num(i + 4..i + 6)?;
            let o = oh * 3600 + om * 60;
            if c == b'+' {
                o
            } else {
                -o
            }
        }
        _ => return None,
    };
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se - off)
}

#[cfg(test)]
mod t {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11017);
        assert_eq!(iso8601("2026-12-23T10:00:00.123456789Z"), Some(1798020000));
        assert_eq!(iso8601("2026-12-23T11:00:00+01:00"), Some(1798020000));
        // 2026-12-23 10:00:00
        let date = ((2026 - 1980) << 9) | (12 << 5) | 23;
        let time = 10 << 11;
        assert_eq!(dos(date, time), Some(1798020000));
        assert_eq!(iso8601("garbage"), None);
    }
}
