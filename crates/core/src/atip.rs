// SPDX-License-Identifier: GPL-3.0-or-later
//! The ATIP of a recordable CD (READ TOC/PMA/ATIP format 0100b): disc type,
//! lead-in start (the disc maker's code), the last possible lead-out start
//! (the capacity) and the dye type it implies.
//!
//! Provenance: MMC-3 (T10/1363-D revision 10g) 5.23 READ TOC/PMA/ATIP,
//! format 0100b, Table 239 (ATIP descriptor: indicative target writing
//! power, URU, disc type and sub-type, A1/A2/A3 valid, ATIP start time of
//! lead-in, ATIP last possible start time of lead-out). The maker names and
//! the dye rule (the units digit of the lead-in start frame: 0-4 long
//! strategy, cyanine or azo; 5-9 short strategy, phthalocyanine) are taken
//! from the per-disc ATIP reports published at
//! <https://schmadalla.dyndns.org/Museum/blanks.html> (read 2026-12-22),
//! where every listed disc follows the rule. Original code.

use serde::Serialize;

use crate::parse::{need, ParseError};

/// A decoded ATIP descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Atip {
    /// Indicative target writing power (0-7).
    pub writing_power: u8,
    /// Unrestricted use (not a consumer audio-only disc).
    pub unrestricted_use: bool,
    /// CD-RW (else CD-R).
    pub rewritable: bool,
    pub sub_type: u8,
    /// ATIP start time of lead-in, MSF.
    pub leadin_start: [u8; 3],
    /// The same as an LBA (negative).
    pub leadin_start_lba: i64,
    /// ATIP last possible start time of lead-out, MSF.
    pub leadout_start: [u8; 3],
    /// The same as an LBA: the disc's capacity in blocks.
    pub leadout_start_lba: i64,
    /// "long strategy (cyanine, azo or similar)" or "short strategy
    /// (phthalocyanine or similar)".
    pub dye: &'static str,
    /// The disc maker, when the lead-in code is in the public list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<&'static str>,
}

impl Atip {
    /// The lead-in code as cdrecord-style tools print it (`97m15s17f`).
    pub fn code(&self) -> String {
        let [m, s, f] = self.leadin_start;
        format!("{m:02}m{s:02}s{f:02}f")
    }
}

fn msf_lba(m: u8, s: u8, f: u8) -> i64 {
    let a = (i64::from(m) * 60 + i64::from(s)) * 75 + i64::from(f);
    if m >= 90 {
        a - 450_150
    } else {
        a - 150
    }
}

/// Disc makers by lead-in start minute, second and tens of frames (public
/// per-disc reports, see the module note).
const MAKERS: &[(u8, u8, u8, &str)] = &[
    (97, 24, 0, "Taiyo Yuden"),
    (97, 24, 1, "Sony"),
    (97, 24, 6, "Harmonic Hall Optical Disc"),
    (97, 25, 2, "Hitachi Maxell"),
    (97, 25, 5, "AMS Technology"),
    (97, 25, 6, "Xcitek"),
    (97, 26, 1, "Postech"),
    (97, 26, 4, "Fuji Photo Film"),
    (97, 26, 5, "Lead Data"),
    (97, 26, 6, "CMC Magnetics"),
    (97, 27, 4, "Kodak Japan"),
    (97, 27, 5, "Mitsui Toatsu Chemicals"),
    (97, 27, 6, "Ricoh"),
    (97, 28, 1, "Gigastorage"),
    (97, 30, 1, "CDA Datentraeger Albrechts"),
    (97, 31, 0, "Ritek"),
    (97, 32, 0, "TDK"),
    (97, 34, 2, "Mitsubishi Chemical"),
];

/// The disc maker for a lead-in start time, if listed.
pub fn manufacturer(m: u8, s: u8, f: u8) -> Option<&'static str> {
    MAKERS
        .iter()
        .find(|e| e.0 == m && e.1 == s && e.2 == f / 10)
        .map(|e| e.3)
}

/// Parses the READ TOC/PMA/ATIP format 0100b response (at least 4 + 12
/// bytes).
pub fn parse_atip(b: &[u8]) -> Result<Atip, ParseError> {
    need("ATIP", b, 16)?;
    let d = &b[4..];
    let li = [d[4], d[5], d[6]];
    let lo = [d[8], d[9], d[10]];
    if li.iter().chain(lo.iter()).any(|&x| x > 99) || li[1] > 59 || lo[1] > 59 {
        return Err(ParseError::Invalid {
            what: "ATIP",
            detail: format!("start times {li:?} / {lo:?} are not MSF"),
        });
    }
    Ok(Atip {
        writing_power: (d[0] >> 4) & 0x07,
        unrestricted_use: d[1] & 0x40 != 0,
        rewritable: d[2] & 0x40 != 0,
        sub_type: (d[2] >> 3) & 0x07,
        leadin_start: li,
        leadin_start_lba: msf_lba(li[0], li[1], li[2]),
        leadout_start: lo,
        leadout_start_lba: msf_lba(lo[0], lo[1], lo[2]),
        dye: if li[2] % 10 < 5 {
            "long strategy (cyanine, azo or similar)"
        } else {
            "short strategy (phthalocyanine or similar)"
        },
        manufacturer: manufacturer(li[0], li[1], li[2]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atip(li: [u8; 3], lo: [u8; 3], rw: bool) -> Vec<u8> {
        let mut b = vec![0, 26, 0, 0];
        let mut d = [0u8; 24];
        d[0] = 0x80 | (5 << 4);
        d[1] = 0x40;
        d[2] = if rw { 0x40 } else { 0 };
        d[4..7].copy_from_slice(&li);
        d[8..11].copy_from_slice(&lo);
        b.extend_from_slice(&d);
        b
    }

    #[test]
    fn an_80_minute_cd_r() {
        let a = parse_atip(&atip([97, 31, 5], [79, 59, 70], false)).unwrap();
        assert_eq!(a.leadout_start_lba, 359_845);
        assert_eq!(a.leadin_start_lba, -11_320);
        assert_eq!(a.manufacturer, Some("Ritek"));
        assert!(a.dye.starts_with("short"));
        assert_eq!(a.code(), "97m31s05f");
        assert!(!a.rewritable && a.unrestricted_use);
        assert_eq!(a.writing_power, 5);
        let b = parse_atip(&atip([97, 24, 1], [74, 39, 0], true)).unwrap();
        assert_eq!(b.manufacturer, Some("Taiyo Yuden"));
        assert!(b.dye.starts_with("long") && b.rewritable);
        assert_eq!(
            parse_atip(&atip([97, 16, 6], [79, 59, 70], false))
                .unwrap()
                .manufacturer,
            None
        );
    }

    #[test]
    fn hostile_input_is_refused() {
        assert!(parse_atip(&[0, 2, 0, 0]).is_err());
        assert!(parse_atip(&atip([97, 99, 5], [79, 59, 70], false)).is_err());
        for n in 0..40 {
            let mut v = atip([97, 31, 5], [79, 59, 70], false);
            v.truncate(n);
            let _ = parse_atip(&v);
        }
    }
}
