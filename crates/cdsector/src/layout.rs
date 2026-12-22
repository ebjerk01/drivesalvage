// SPDX-License-Identifier: GPL-3.0-or-later
//! Sector layout: sync, header, sector modes, Mode 2 subheader, addresses.
//!
//! # Provenance
//!
//! - ECMA-130 (2nd ed., 1996), clause 14 (figures 10-12): a sector is 2352 bytes; the
//!   sync (14.1) is one (00) byte, ten (FF) bytes and one (00) byte in positions 0..12;
//!   the header (14.2) holds the sector address as minute, second and fraction
//!   (bytes 12..15, BCD) and the sector mode byte (byte 15). Mode 0: bytes 16..2352
//!   are (00). Mode 1: user data 16..2064, EDC 2064..2068 (14.3), intermediate (00)
//!   bytes 2068..2076 (14.4), P-parity 2076..2248 (14.5), Q-parity 2248..2352 (14.6).
//!   Mode 2: bytes 16..2352 are user data, protected by CIRC only.
//! - Mode 2 Form 1 and Form 2 are the CD-ROM XA sub-formats of Mode 2, as tabulated
//!   for the READ CD command in MMC-6 (sector types and header/subheader fields):
//!   an 8-byte subheader (bytes 16..24: file number, channel number, submode, coding
//!   information, recorded twice); Form 1: user data 24..2072, EDC 2072..2076 over
//!   16..2072, then P and Q parity as in Mode 1, computed with the header taken as
//!   zero; Form 2: user data 24..2348 and an optional EDC 2348..2352 over 16..2348.
//!   The form is bit 5 of the submode byte.
//! - Addresses: 75 sectors per second (ECMA-130 clause 21); the user data area
//!   starts with a 150-sector (2 s) pause (20.2), and logical block address 0 is the
//!   sector at 00:02:00, as in MMC.

use std::fmt;
use std::ops::Range;

/// Bytes in a raw sector.
pub const SECTOR_SIZE: usize = 2352;
/// Bytes in the sync field.
pub const SYNC_LEN: usize = 12;
/// The sync pattern (ECMA-130 14.1).
pub const SYNC: [u8; SYNC_LEN] = [
    0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,
];
/// The header: minute, second, fraction (BCD) and mode byte (ECMA-130 14.2).
pub const HEADER: Range<usize> = 12..16;
/// Position of the sector mode byte.
pub const MODE_BYTE: usize = 15;
/// The two copies of the Mode 2 XA subheader.
pub const SUBHEADER_COPIES: [Range<usize>; 2] = [16..20, 20..24];

/// Mode 1 user data.
pub const MODE1_USER: Range<usize> = 16..2064;
/// Mode 1 EDC field.
pub const MODE1_EDC: Range<usize> = 2064..2068;
/// Mode 1 intermediate field, all (00).
pub const MODE1_INTERMEDIATE: Range<usize> = 2068..2076;
/// Mode 2 Form 1 user data.
pub const FORM1_USER: Range<usize> = 24..2072;
/// Mode 2 Form 1 EDC field.
pub const FORM1_EDC: Range<usize> = 2072..2076;
/// Mode 2 Form 2 user data.
pub const FORM2_USER: Range<usize> = 24..2348;
/// Mode 2 Form 2 EDC field (all zero when not recorded).
pub const FORM2_EDC: Range<usize> = 2348..2352;
/// Mode 2 formless user data (and the all-zero area of Mode 0).
pub const MODE2_USER: Range<usize> = 16..2352;
/// P-parity field (Mode 1 and Mode 2 Form 1).
pub const P_PARITY: Range<usize> = 2076..2248;
/// Q-parity field (Mode 1 and Mode 2 Form 1).
pub const Q_PARITY: Range<usize> = 2248..2352;

/// Sectors per second of absolute time (ECMA-130 clause 21).
pub const SECTORS_PER_SECOND: u32 = 75;
/// MSF 00:02:00 is LBA 0: the 150-sector pause before the first track.
pub const LBA_OFFSET: i32 = 150;
/// MSF values are two BCD digits per field: up to 99:59:74.
pub const MSF_LIMIT: i32 = 100 * 60 * 75;

/// The data layout of a sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Mode {
    /// Mode 0: bytes 16..2352 are zero.
    Mode0,
    /// Mode 1: 2048 bytes of user data with EDC and RSPC ECC.
    Mode1,
    /// Mode 2 without XA structure: 2336 bytes of user data, no EDC or ECC.
    Mode2Formless,
    /// Mode 2 XA Form 1: subheader, 2048 bytes of user data, EDC and RSPC ECC.
    Mode2Form1,
    /// Mode 2 XA Form 2: subheader, 2324 bytes of user data, optional EDC, no ECC.
    Mode2Form2,
}

impl Mode {
    /// All modes, for iteration and counting.
    pub const ALL: [Mode; 5] = [
        Mode::Mode0,
        Mode::Mode1,
        Mode::Mode2Formless,
        Mode::Mode2Form1,
        Mode::Mode2Form2,
    ];

    /// The value of the header's mode byte.
    pub fn mode_byte(self) -> u8 {
        match self {
            Mode::Mode0 => 0,
            Mode::Mode1 => 1,
            _ => 2,
        }
    }

    /// Where the user data is. Mode 0 has none (an empty range at 16).
    pub fn user_range(self) -> Range<usize> {
        match self {
            Mode::Mode0 => 16..16,
            Mode::Mode2Formless => MODE2_USER,
            Mode::Mode1 => MODE1_USER,
            Mode::Mode2Form1 => FORM1_USER,
            Mode::Mode2Form2 => FORM2_USER,
        }
    }

    /// User data bytes per sector.
    pub fn user_len(self) -> usize {
        self.user_range().len()
    }

    /// The bytes the EDC covers and the EDC field, when the mode has one.
    pub fn edc_layout(self) -> Option<(Range<usize>, Range<usize>)> {
        match self {
            Mode::Mode1 => Some((0..2064, MODE1_EDC)),
            Mode::Mode2Form1 => Some((16..2072, FORM1_EDC)),
            Mode::Mode2Form2 => Some((16..2348, FORM2_EDC)),
            Mode::Mode0 | Mode::Mode2Formless => None,
        }
    }

    /// Whether the mode carries RSPC P and Q parity.
    pub fn has_ecc(self) -> bool {
        matches!(self, Mode::Mode1 | Mode::Mode2Form1)
    }

    /// Whether the mode has the XA subheader.
    pub fn has_subheader(self) -> bool {
        matches!(self, Mode::Mode2Form1 | Mode::Mode2Form2)
    }

    /// A short stable name (`mode1`, `mode2_form1`, ...), used in JSON output.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Mode0 => "mode0",
            Mode::Mode1 => "mode1",
            Mode::Mode2Formless => "mode2_formless",
            Mode::Mode2Form1 => "mode2_form1",
            Mode::Mode2Form2 => "mode2_form2",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Mode::Mode0 => "Mode 0",
            Mode::Mode1 => "Mode 1",
            Mode::Mode2Formless => "Mode 2 (formless)",
            Mode::Mode2Form1 => "Mode 2 Form 1",
            Mode::Mode2Form2 => "Mode 2 Form 2",
        })
    }
}

/// A sector address as minute, second and fraction (binary values, not BCD).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Msf {
    /// Minutes, 0..=99.
    pub minute: u8,
    /// Seconds, 0..=59.
    pub second: u8,
    /// Fraction (sector within the second), 0..=74.
    pub frame: u8,
}

fn bcd_decode(b: u8) -> Option<u8> {
    let (hi, lo) = (b >> 4, b & 0x0F);
    (hi < 10 && lo < 10).then_some(hi * 10 + lo)
}

fn bcd_encode(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

impl Msf {
    /// An address, if the fields are in range.
    pub fn new(minute: u8, second: u8, frame: u8) -> Option<Msf> {
        (minute < 100 && second < 60 && u32::from(frame) < SECTORS_PER_SECOND).then_some(Msf {
            minute,
            second,
            frame,
        })
    }

    /// The address of logical block `lba` (LBA 0 = 00:02:00). `None` outside
    /// 00:00:00..=99:59:74 (LBA -150..=449849).
    pub fn from_lba(lba: i32) -> Option<Msf> {
        let abs = lba.checked_add(LBA_OFFSET)?;
        if !(0..MSF_LIMIT).contains(&abs) {
            return None;
        }
        let f = abs % 75;
        let s = (abs / 75) % 60;
        let m = abs / (75 * 60);
        Some(Msf {
            minute: m as u8,
            second: s as u8,
            frame: f as u8,
        })
    }

    /// The logical block address (00:02:00 = 0; the pause before it is negative).
    pub fn to_lba(self) -> i32 {
        (i32::from(self.minute) * 60 + i32::from(self.second)) * 75 + i32::from(self.frame)
            - LBA_OFFSET
    }

    /// Decodes the three BCD header bytes. `None` if a digit is not BCD or a field
    /// is out of range.
    pub fn from_bcd(b: [u8; 3]) -> Option<Msf> {
        Msf::new(bcd_decode(b[0])?, bcd_decode(b[1])?, bcd_decode(b[2])?)
    }

    /// The three BCD header bytes.
    pub fn to_bcd(self) -> [u8; 3] {
        [
            bcd_encode(self.minute),
            bcd_encode(self.second),
            bcd_encode(self.frame),
        ]
    }
}

impl fmt::Display for Msf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}:{:02}", self.minute, self.second, self.frame)
    }
}

/// Submode bit 5: Form 2.
pub const SUBMODE_FORM2: u8 = 0x20;
/// Submode bit 3: data.
pub const SUBMODE_DATA: u8 = 0x08;

/// One copy of the Mode 2 XA subheader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Subheader {
    /// File number.
    pub file: u8,
    /// Channel number.
    pub channel: u8,
    /// Submode flags (bit 5 = Form 2).
    pub submode: u8,
    /// Coding information.
    pub coding: u8,
}

impl Subheader {
    /// A plain data subheader for the given form.
    pub fn data(form2: bool) -> Subheader {
        Subheader {
            submode: if form2 { SUBMODE_FORM2 } else { SUBMODE_DATA },
            ..Subheader::default()
        }
    }

    /// Whether the submode says Form 2.
    pub fn is_form2(self) -> bool {
        self.submode & SUBMODE_FORM2 != 0
    }

    /// The four recorded bytes.
    pub fn to_bytes(self) -> [u8; 4] {
        [self.file, self.channel, self.submode, self.coding]
    }

    /// From four recorded bytes.
    pub fn from_bytes(b: [u8; 4]) -> Subheader {
        Subheader {
            file: b[0],
            channel: b[1],
            submode: b[2],
            coding: b[3],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lba_msf_round_trip() {
        assert_eq!(Msf::from_lba(0), Msf::new(0, 2, 0));
        assert_eq!(Msf::from_lba(-150), Msf::new(0, 0, 0));
        assert_eq!(Msf::from_lba(16), Msf::new(0, 2, 16));
        assert_eq!(Msf::from_lba(75 * 60 - 150), Msf::new(1, 0, 0));
        assert_eq!(Msf::from_lba(449_849), Msf::new(99, 59, 74));
        assert_eq!(Msf::from_lba(449_850), None);
        assert_eq!(Msf::from_lba(-151), None);
        assert_eq!(Msf::from_lba(i32::MAX), None);
        for lba in (-150..449_850).step_by(997) {
            assert_eq!(Msf::from_lba(lba).unwrap().to_lba(), lba);
        }
    }

    #[test]
    fn bcd() {
        let m = Msf::new(79, 59, 74).unwrap();
        assert_eq!(m.to_bcd(), [0x79, 0x59, 0x74]);
        assert_eq!(Msf::from_bcd([0x79, 0x59, 0x74]), Some(m));
        assert_eq!(Msf::from_bcd([0x00, 0x60, 0x00]), None); // second 60
        assert_eq!(Msf::from_bcd([0x00, 0x00, 0x75]), None); // frame 75
        assert_eq!(Msf::from_bcd([0x0A, 0x00, 0x00]), None); // not BCD
        assert_eq!(m.to_string(), "79:59:74");
    }

    #[test]
    fn layouts_partition_the_sector() {
        assert_eq!(MODE1_USER.len(), 2048);
        assert_eq!(FORM1_USER.len(), 2048);
        assert_eq!(FORM2_USER.len(), 2324);
        assert_eq!(MODE2_USER.len(), 2336);
        assert_eq!(P_PARITY.len(), 172);
        assert_eq!(Q_PARITY.len(), 104);
        assert_eq!(MODE1_INTERMEDIATE.end, P_PARITY.start);
        assert_eq!(FORM1_EDC.end, P_PARITY.start);
        assert_eq!(Q_PARITY.end, SECTOR_SIZE);
        assert_eq!(FORM2_EDC.end, SECTOR_SIZE);
        assert!(Subheader::data(true).is_form2());
        assert!(!Subheader::data(false).is_form2());
    }
}
