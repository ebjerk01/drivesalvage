// SPDX-License-Identifier: GPL-3.0-or-later
//! `mm:ss:ff` times as used in cue sheets (relative to a file) and in the TOC.
//!
//! # Provenance
//!
//! 75 frames (sectors) per second, ECMA-130 clause 21; the `mm:ss:ff` notation of
//! the CDRWIN cue sheet (INDEX, PREGAP, POSTGAP). Absolute TOC times are LBA + 150
//! (MMC: LBA 0 is MSF 00:02:00). Original code.

/// Frames (sectors) per second.
pub const FRAMES_PER_SECOND: u32 = 75;
/// Frames per minute.
pub const FRAMES_PER_MINUTE: u32 = 60 * FRAMES_PER_SECOND;
/// Absolute time of LBA 0, in frames (00:02:00).
pub const LBA_OFFSET: i64 = 150;
/// Most minutes accepted in a cue sheet time (three digits).
pub const MAX_MINUTES: u32 = 999;

/// Parses `mm:ss:ff` into frames. Minutes may have one to three digits; seconds
/// and frames one or two, below 60 and 75.
pub fn parse(s: &str) -> Option<u32> {
    let mut parts = s.split(':');
    let (m, sec, f) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let num = |t: &str, max_len: usize| -> Option<u32> {
        if t.is_empty() || t.len() > max_len || !t.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        t.parse().ok()
    };
    let (m, sec, f) = (num(m, 3)?, num(sec, 2)?, num(f, 2)?);
    if m > MAX_MINUTES || sec >= 60 || f >= FRAMES_PER_SECOND {
        return None;
    }
    Some(m * FRAMES_PER_MINUTE + sec * FRAMES_PER_SECOND + f)
}

/// Splits frames into (minutes, seconds, frames).
pub fn split(frames: u32) -> (u32, u32, u32) {
    (
        frames / FRAMES_PER_MINUTE,
        frames / FRAMES_PER_SECOND % 60,
        frames % FRAMES_PER_SECOND,
    )
}

/// Formats frames as `mm:ss:ff` (at least two digits per field).
pub fn format(frames: u32) -> String {
    let (m, s, f) = split(frames);
    format!("{m:02}:{s:02}:{f:02}")
}

/// Binary-coded decimal of `v` (0..=99).
pub fn bcd(v: u32) -> u8 {
    let v = v % 100;
    (((v / 10) << 4) | (v % 10)) as u8
}

/// The value of a BCD byte, if both digits are decimal.
pub fn from_bcd(b: u8) -> Option<u8> {
    let (hi, lo) = (b >> 4, b & 0x0F);
    (hi < 10 && lo < 10).then_some(hi * 10 + lo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format() {
        assert_eq!(parse("00:00:00"), Some(0));
        assert_eq!(parse("00:02:00"), Some(150));
        assert_eq!(parse("1:2:3"), Some(4500 + 150 + 3));
        assert_eq!(parse("100:00:00"), Some(100 * 4500));
        assert_eq!(format(4500 + 150 + 3), "01:02:03");
        assert_eq!(format(100 * 4500), "100:00:00");
        for bad in [
            "",
            "00:00",
            "00:60:00",
            "00:00:75",
            "a:00:00",
            "00:00:00:00",
            "-1:00:00",
            "1000:00:00",
            "00: 1:00",
            "+1:00:00",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
        for f in [0, 1, 74, 75, 4499, 4500, 449_999] {
            assert_eq!(parse(&format(f)), Some(f));
        }
    }

    #[test]
    fn bcd_round_trip() {
        for v in 0..100 {
            assert_eq!(from_bcd(bcd(v)), Some(v as u8));
        }
        assert_eq!(from_bcd(0x1A), None);
    }
}
