// SPDX-License-Identifier: GPL-3.0-or-later
//! READ CD field selection: which bytes of a sector the drive returns.
//!
//! Provenance: MMC-6 (T10/1836-D revision 2g) 6.19 READ CD: the CDB (Table 351),
//! expected sector types (Table 352), the main channel selection map (Table 354,
//! transcribed into [`FIELD_MAP`]), C2 error information (Table 355), sub-channel
//! selection (Table 356; raw P-W 001b from MMC-3 Table 151) and the formatted Q
//! layout (Table 357); field order per 6.19.2.6. Original code.

use std::ops::Range;

use drivesalvage_formats::subq;

use crate::medium::{RawSector, SectorKind, C2_LEN};
use crate::sense::Sense;

/// Marks a selection the map lists as invalid for a sector type.
const INV: u8 = 0xFF;

/// MMC-6 Table 354: for main channel selection `byte9 & F8h` (row `sel >> 3`), the
/// fields returned for CD-DA, Mode 1, formless Mode 2, Form 1 and Form 2.
pub const FIELD_MAP: [[u8; 5]; 32] = [
    [0x00, 0x00, 0x00, 0x00, 0x00], // 00 no fields
    [0x10, 0x08, 0x10, 0x08, 0x08], // 08 EDC/ECC
    [0x10, 0x10, 0x10, 0x10, 0x10], // 10 user data
    [0x10, 0x18, 0x10, 0x18, 0x18], // 18 user data + EDC/ECC
    [0x10, 0x20, 0x20, 0x20, 0x20], // 20 header
    [0x10, INV, INV, INV, INV],     // 28 header + EDC/ECC
    [0x10, 0x30, 0x30, INV, INV],   // 30 header, user data
    [0x10, 0x38, 0x30, INV, INV],   // 38 header, user data, EDC/ECC
    [0x10, 0x00, 0x00, 0x40, 0x40], // 40 sub-header
    [0x10, INV, INV, INV, INV],     // 48 sub-header + EDC/ECC
    [0x10, 0x10, 0x10, 0x50, 0x50], // 50 sub-header, user data
    [0x10, 0x18, 0x10, 0x58, 0x58], // 58 sub-header, user data, EDC/ECC
    [0x10, 0x20, 0x20, 0x60, 0x60], // 60 all headers
    [0x10, INV, INV, INV, INV],     // 68 all headers + EDC/ECC
    [0x10, 0x30, 0x30, 0x70, 0x70], // 70 all headers, user data
    [0x10, 0x38, 0x38, 0x78, 0x78], // 78 all headers, user data, EDC/ECC
    [0x10, 0x80, 0x80, 0x80, 0x80], // 80 sync
    [0x10, INV, INV, INV, INV],     // 88 sync + EDC/ECC
    [0x10, INV, INV, INV, INV],     // 90 sync, user data
    [0x10, INV, INV, INV, INV],     // 98 sync, user data, EDC/ECC
    [0x10, 0xA0, 0xA0, 0xA0, 0xA0], // A0 sync, header
    [0x10, INV, INV, INV, INV],     // A8 sync, header + EDC/ECC
    [0x10, 0xB0, 0xB0, INV, INV],   // B0 sync, header, user data
    [0x10, 0xB8, 0xB0, INV, INV],   // B8 sync, header, user data, EDC/ECC
    [0x10, INV, INV, INV, INV],     // C0 sync, sub-header
    [0x10, INV, INV, INV, INV],     // C8
    [0x10, INV, INV, INV, INV],     // D0
    [0x10, INV, INV, INV, INV],     // D8
    [0x10, 0xA0, 0xA0, 0xE0, 0xE0], // E0 sync, all headers
    [0x10, INV, INV, INV, INV],     // E8
    [0x10, 0xB0, 0xB0, 0xF0, 0xF0], // F0 sync, all headers, user data
    [0x10, 0xB8, 0xB0, 0xF8, 0xF8], // F8 everything
];

/// What a READ CD asks for per sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// Expected sector type (0 any, 1 CD-DA, 2 Mode 1, 3 formless, 4 Form 1,
    /// 5 Form 2).
    pub expected: u8,
    /// Main channel selection (byte 9 & F8h).
    pub main: u8,
    /// C2 error field (0 none, 1 pointers, 2 block error byte + pointers).
    pub c2: u8,
    /// Sub-channel selection (0 none, 1 raw P-W, 2 formatted Q, 4 R-W).
    pub sub: u8,
}

impl Selection {
    /// Decodes bytes 1, 9 and 10 of a READ CD or READ CD MSF CDB.
    pub fn from_cdb(cdb: &[u8]) -> Result<Selection, Sense> {
        let expected = (cdb[1] >> 2) & 0x07;
        let c2 = (cdb[9] >> 1) & 0x03;
        let sub = cdb[10] & 0x07;
        if expected > 5 || c2 == 3 || !matches!(sub, 0 | 1 | 2 | 4) {
            return Err(Sense::INVALID_FIELD);
        }
        Ok(Selection {
            expected,
            main: cdb[9] & 0xF8,
            c2,
            sub,
        })
    }

    /// Whether a sector of `kind` satisfies the expected sector type.
    pub fn accepts(&self, kind: SectorKind) -> bool {
        match self.expected {
            0 => true,
            1 => kind == SectorKind::CdDa,
            2 => kind == SectorKind::Mode1,
            3 => kind == SectorKind::Mode2Formless,
            4 => kind == SectorKind::Mode2Form1,
            5 => kind == SectorKind::Mode2Form2,
            _ => false,
        }
    }

    /// The fields actually returned for a sector of `kind` (Table 354), or
    /// INVALID FIELD IN CDB.
    pub fn mapped(&self, kind: SectorKind) -> Result<u8, Sense> {
        let col = match kind {
            SectorKind::CdDa => 0,
            SectorKind::Mode1 => 1,
            SectorKind::Mode0 | SectorKind::Mode2Formless => 2,
            SectorKind::Mode2Form1 => 3,
            SectorKind::Mode2Form2 => 4,
        };
        match FIELD_MAP[usize::from(self.main >> 3)][col] {
            INV => Err(Sense::INVALID_FIELD),
            v => Ok(v),
        }
    }

    /// Byte ranges of the main channel returned for a sector of `kind`, in
    /// transfer order.
    pub fn main_ranges(&self, kind: SectorKind) -> Result<Vec<Range<usize>>, Sense> {
        let m = self.mapped(kind)?;
        let mut r = Vec::new();
        if kind == SectorKind::CdDa {
            if m != 0 {
                r.push(kind.user_range());
            }
            return Ok(r);
        }
        if m & 0x80 != 0 {
            r.push(0..12);
        }
        if m & 0x20 != 0 {
            r.push(12..16);
        }
        if m & 0x40 != 0 {
            r.push(16..24);
        }
        if m & 0x10 != 0 {
            r.push(kind.user_range());
        }
        if m & 0x08 != 0 {
            r.push(kind.edc_ecc_range());
        }
        Ok(r)
    }

    /// Appends the bytes returned for `s` to `out`: main channel fields, C2
    /// information, then sub-channel.
    pub fn append(&self, s: &RawSector, out: &mut Vec<u8>) -> Result<(), Sense> {
        for r in self.main_ranges(s.kind)? {
            out.extend_from_slice(&s.data[r]);
        }
        let c2 = s.c2.as_deref().copied().unwrap_or([0u8; C2_LEN]);
        match self.c2 {
            1 => out.extend_from_slice(&c2),
            2 => {
                let block = c2.iter().fold(0u8, |a, &b| a | b);
                out.push(block);
                out.push(0);
                out.extend_from_slice(&c2);
            }
            _ => {}
        }
        match self.sub {
            1 => out.extend_from_slice(&subq::interleave(&s.sub)),
            2 => out.extend_from_slice(&formatted_q(&s.sub)),
            4 => out.extend(subq::interleave(&s.sub).iter().map(|b| b & 0x3F)),
            _ => {}
        }
        Ok(())
    }
}

/// The 16-byte formatted Q of MMC-6 Table 357 from de-interleaved P-W: the ten
/// Q bytes and their CRC, three pad bytes, then P in bit 7 of the last byte.
pub fn formatted_q(sub: &[u8; 96]) -> [u8; 16] {
    let mut q = [0u8; 16];
    q[..12].copy_from_slice(&sub[12..24]);
    if sub[..12].iter().any(|&b| b != 0) {
        q[15] = 0x80;
    }
    q
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(main: u8) -> Selection {
        Selection {
            expected: 0,
            main,
            c2: 0,
            sub: 0,
        }
    }

    fn len(main: u8, kind: SectorKind) -> Option<usize> {
        sel(main)
            .main_ranges(kind)
            .ok()
            .map(|r| r.iter().map(|r| r.len()).sum())
    }

    #[test]
    fn field_lengths_follow_the_map() {
        use SectorKind::*;
        assert_eq!(len(0xF8, Mode1), Some(2352));
        assert_eq!(len(0xF8, Mode2Form1), Some(2352));
        assert_eq!(len(0xF8, Mode2Form2), Some(2352));
        assert_eq!(len(0xF8, Mode2Formless), Some(2352));
        assert_eq!(len(0xF8, CdDa), Some(2352));
        assert_eq!(len(0x08, CdDa), Some(2352));
        assert_eq!(len(0x10, Mode1), Some(2048));
        assert_eq!(len(0x10, Mode2Form1), Some(2048));
        assert_eq!(len(0x10, Mode2Form2), Some(2324));
        assert_eq!(len(0x10, Mode2Formless), Some(2336));
        assert_eq!(len(0x18, Mode1), Some(2336));
        assert_eq!(len(0x58, Mode2Form1), Some(2336));
        assert_eq!(len(0x08, Mode2Form2), Some(4));
        assert_eq!(len(0x20, Mode1), Some(4));
        assert_eq!(len(0x40, Mode1), Some(0));
        assert_eq!(len(0x00, Mode1), Some(0));
        assert_eq!(len(0xA0, Mode1), Some(16));
        assert_eq!(len(0xE0, Mode2Form1), Some(24));
        assert_eq!(len(0xB8, Mode1), Some(2352));
        assert_eq!(len(0x28, Mode1), None);
        assert_eq!(len(0x30, Mode2Form1), None);
        assert_eq!(len(0x90, Mode2Formless), None);
    }

    #[test]
    fn cdb_fields() {
        let mut cdb = [0u8; 12];
        cdb[0] = 0xBE;
        cdb[1] = 4 << 2;
        cdb[9] = 0xF8 | (2 << 1);
        cdb[10] = 1;
        let s = Selection::from_cdb(&cdb).unwrap();
        assert_eq!((s.expected, s.main, s.c2, s.sub), (4, 0xF8, 2, 1));
        cdb[1] = 6 << 2;
        assert_eq!(Selection::from_cdb(&cdb), Err(Sense::INVALID_FIELD));
        cdb[1] = 0;
        cdb[9] = 0xF8 | (3 << 1);
        assert_eq!(Selection::from_cdb(&cdb), Err(Sense::INVALID_FIELD));
        cdb[9] = 0xF8;
        cdb[10] = 3;
        assert_eq!(Selection::from_cdb(&cdb), Err(Sense::INVALID_FIELD));
    }
}
