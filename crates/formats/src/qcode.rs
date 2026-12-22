// SPDX-License-Identifier: GPL-3.0-or-later
//! Q sub-channel frames of mode 2 (media catalog number) and mode 3 (ISRC), and
//! decoding of every Q mode from the 12 Q bytes.
//!
//! # Provenance
//!
//! ECMA-130 (2nd ed., 1996) clause 22.3: the Q channel's CONTROL and ADR nibbles,
//! mode 1 (position), mode 2 (catalogue number: 13 BCD digits N1-N13, 12 zero
//! bits, AFRAME) and mode 3 (ISRC: I1-I5 as 6-bit characters, two zero bits,
//! I6-I12 as BCD digits, four zero bits, AFRAME), with the 6-bit character set
//! 0-9 = 00h-09h and A-Z = 11h-2Ah; the CRC of [`crate::subq`]. MMC-6 Table 357
//! (formatted Q from READ CD). Original code.

use serde::Serialize;

use crate::msf::{bcd, from_bcd};
use crate::subq::{q_crc_ok, with_crc, Q_LEN};

/// A decoded Q frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum QFrame {
    /// Mode 1: position. `rel` counts frames within the track (counting down in
    /// index 00); `abs` is the absolute LBA.
    Position {
        control: u8,
        track: u8,
        index: u8,
        rel: u32,
        abs: i64,
    },
    /// Mode 2: media catalog number (13 ASCII digits).
    Catalog { control: u8, mcn: [u8; 13] },
    /// Mode 3: ISRC (12 ASCII characters).
    Isrc { control: u8, isrc: [u8; 12] },
    /// Another mode (or the lead-in), not decoded.
    Other { control: u8, adr: u8 },
}

fn digit(n: u8) -> Option<u8> {
    (n <= 9).then_some(b'0' + n)
}

fn six_bit(v: u8) -> Option<u8> {
    match v {
        0x00..=0x09 => Some(b'0' + v),
        0x11..=0x2A => Some(b'A' + v - 0x11),
        _ => None,
    }
}

fn to_six_bit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'Z' => Some(c - b'A' + 0x11),
        b'a'..=b'z' => Some(c - b'a' + 0x11),
        _ => None,
    }
}

/// Decodes 12 Q bytes. `None` if the CRC is wrong or a field is malformed.
pub fn decode(q: &[u8; Q_LEN]) -> Option<QFrame> {
    if !q_crc_ok(q) {
        return None;
    }
    decode_unchecked(q)
}

/// Decodes 12 Q bytes without checking the CRC (some drives zero it in
/// formatted Q).
pub fn decode_unchecked(q: &[u8; Q_LEN]) -> Option<QFrame> {
    let control = q[0] >> 4;
    let adr = q[0] & 0x0F;
    match adr {
        1 => {
            let track = from_bcd(q[1])?;
            let index = from_bcd(q[2])?;
            let (m, s, f) = (from_bcd(q[3])?, from_bcd(q[4])?, from_bcd(q[5])?);
            let (am, asec, af) = (from_bcd(q[7])?, from_bcd(q[8])?, from_bcd(q[9])?);
            if q[1] == 0 {
                return Some(QFrame::Other { control, adr });
            }
            Some(QFrame::Position {
                control,
                track,
                index,
                rel: (u32::from(m) * 60 + u32::from(s)) * 75 + u32::from(f),
                abs: crate::layout::msf_to_lba(am, asec, af),
            })
        }
        2 => {
            let mut mcn = [0u8; 13];
            for (i, d) in mcn.iter_mut().enumerate() {
                let byte = q[1 + i / 2];
                let nib = if i % 2 == 0 { byte >> 4 } else { byte & 0x0F };
                *d = digit(nib)?;
            }
            Some(QFrame::Catalog { control, mcn })
        }
        3 => {
            let bits = u32::from_be_bytes([q[1], q[2], q[3], q[4]]);
            let mut isrc = [0u8; 12];
            for (i, c) in isrc.iter_mut().take(5).enumerate() {
                *c = six_bit(((bits >> (26 - 6 * i)) & 0x3F) as u8)?;
            }
            for i in 0..7 {
                let byte = q[5 + i / 2];
                let nib = if i % 2 == 0 { byte >> 4 } else { byte & 0x0F };
                isrc[5 + i] = digit(nib)?;
            }
            Some(QFrame::Isrc { control, isrc })
        }
        _ => Some(QFrame::Other { control, adr }),
    }
}

/// A mode 2 frame for a 13-digit catalog number, at absolute frame `aframe`
/// (0-74). `None` unless `mcn` is 13 digits.
pub fn catalog_q(control: u8, mcn: &str, aframe: u8) -> Option<[u8; Q_LEN]> {
    let d = mcn.as_bytes();
    if d.len() != 13 || !d.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut b = [0u8; 10];
    b[0] = (control << 4) | 2;
    for (i, &c) in d.iter().enumerate() {
        let n = c - b'0';
        b[1 + i / 2] |= if i % 2 == 0 { n << 4 } else { n };
    }
    b[9] = bcd(u32::from(aframe % 75));
    Some(with_crc(b))
}

/// A mode 3 frame for a 12-character ISRC (CCOOOYYSSSSS), at absolute frame
/// `aframe`. `None` unless the first five are letters or digits and the last
/// seven digits.
pub fn isrc_q(control: u8, isrc: &str, aframe: u8) -> Option<[u8; Q_LEN]> {
    let s = isrc.as_bytes();
    if s.len() != 12 || !s[5..].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut bits = 0u32;
    for (i, &c) in s[..5].iter().enumerate() {
        bits |= u32::from(to_six_bit(c)?) << (26 - 6 * i);
    }
    let mut b = [0u8; 10];
    b[0] = (control << 4) | 3;
    b[1..5].copy_from_slice(&bits.to_be_bytes());
    for (i, &c) in s[5..].iter().enumerate() {
        let n = c - b'0';
        b[5 + i / 2] |= if i % 2 == 0 { n << 4 } else { n };
    }
    b[9] = bcd(u32::from(aframe % 75));
    Some(with_crc(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subq::position_q;

    #[test]
    fn catalog_and_isrc_round_trip() {
        let q = catalog_q(0, "0123456789012", 33).unwrap();
        assert_eq!(q[0], 0x02);
        assert_eq!(&q[1..8], &[0x01, 0x23, 0x45, 0x67, 0x89, 0x01, 0x20]);
        assert_eq!(q[9], 0x33);
        assert_eq!(
            decode(&q),
            Some(QFrame::Catalog {
                control: 0,
                mcn: *b"0123456789012"
            })
        );
        let q = isrc_q(0x1, "USRC17607839", 74).unwrap();
        assert_eq!(q[0], 0x13);
        assert_eq!(
            decode(&q),
            Some(QFrame::Isrc {
                control: 1,
                isrc: *b"USRC17607839"
            })
        );
        // 'U' = 25h, 'S' = 23h: the first 12 bits are 100101 100011.
        assert_eq!(q[1], 0b1001_0110);
        assert!(isrc_q(0, "US-RC1760783", 0).is_none());
        assert!(catalog_q(0, "12345", 0).is_none());
        let mut bad = q;
        bad[2] ^= 4;
        assert_eq!(decode(&bad), None);
    }

    #[test]
    fn position_frames() {
        let q = position_q(0x0, 3, 0, 149, 1000);
        assert_eq!(
            decode(&q),
            Some(QFrame::Position {
                control: 0,
                track: 3,
                index: 0,
                rel: 149,
                abs: 1000
            })
        );
    }

    #[test]
    fn garbage_never_panics() {
        let mut x = 0x1234_5678u64;
        for _ in 0..20000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut q = [0u8; Q_LEN];
            for (i, b) in q.iter_mut().enumerate() {
                *b = (x >> (i * 5)) as u8;
            }
            let _ = decode_unchecked(&q);
            let _ = decode(&q);
        }
    }
}
