// SPDX-License-Identifier: GPL-3.0-or-later
//! SMART READ DATA (B0h/D0h) data structure, 512 bytes.
//!
//! Provenance:
//! - ACS-4 (INCITS 529), SMART READ DATA: the device SMART data structure. Bytes
//!   362-376 (off-line data collection status, self-test execution status, capability
//!   fields and polling times) and byte 511 (data structure checksum) are standard.
//!   Bytes 0-361 are vendor specific in ACS.
//! - SFF-8035i rev. 2 (public): the de facto attribute table in bytes 0-361: a 16-bit
//!   revision followed by 30 entries of 12 bytes (ID, 16-bit flags, normalized value,
//!   worst value, 6-byte raw value, reserved byte).
//!
//! Only the generic structure is decoded. Raw values are vendor specific and are
//! reported unchanged. Attribute names are limited to widely published IDs and are
//! labelled as conventional meanings, not facts about a particular drive.

use serde::Serialize;

use super::{Checksum, SECTOR};
use crate::parse::{le16, need, ParseError};

/// Number of attribute slots in the SFF-8035i table.
pub const ATTRIBUTE_SLOTS: usize = 30;

/// Parsed SMART data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SmartData {
    /// Bytes 0-1: attribute table revision (vendor-defined in ACS).
    pub revision: u16,
    /// Attribute slots with a nonzero ID, in table order.
    pub attributes: Vec<Attribute>,
    /// Byte 362.
    pub offline_collection_status: u8,
    /// Byte 363, bits 7:4.
    pub self_test_status: u8,
    pub self_test_status_text: &'static str,
    /// Byte 363, bits 3:0, in 10 % units (meaningful only while a test runs).
    pub self_test_percent_remaining: u8,
    /// Bytes 364-365, seconds.
    pub offline_collection_seconds: u16,
    /// Byte 367.
    pub offline_collection_capability: u8,
    /// Bytes 368-369.
    pub smart_capability: u16,
    /// Byte 370 bit 0.
    pub error_logging_supported: bool,
    /// Byte 372, minutes.
    pub short_self_test_minutes: u8,
    /// Byte 373, or bytes 375-376 when byte 373 is FFh, minutes.
    pub extended_self_test_minutes: u16,
    /// Byte 374, minutes.
    pub conveyance_self_test_minutes: u8,
    pub checksum: Checksum,
}

/// One SMART attribute slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Attribute {
    pub id: u8,
    pub flags: u16,
    /// Flags bit 0: a threshold crossing means imminent failure ("pre-fail").
    pub prefailure: bool,
    /// Flags bit 1: updated during normal operation.
    pub online: bool,
    pub value: u8,
    pub worst: u8,
    /// Bytes 5-10 as a little-endian 48-bit number. Vendor specific.
    pub raw: u64,
    /// Conventional meaning of the ID, when widely published. Vendors differ.
    pub conventional_name: Option<&'static str>,
}

/// Self-test execution status codes (ACS-4, bits 7:4 of the self-test execution
/// status byte). Shared with the self-test log.
pub fn self_test_status_text(code: u8) -> &'static str {
    match code {
        0x0 => "completed without error (or never run)",
        0x1 => "aborted by the host",
        0x2 => "interrupted by a reset",
        0x3 => "fatal error, unable to complete",
        0x4 => "failed, unknown element",
        0x5 => "failed, electrical element",
        0x6 => "failed, servo/seek element",
        0x7 => "failed, read element",
        0x8 => "failed, suspected handling damage",
        0xf => "in progress",
        _ => "reserved",
    }
}

/// Widely published conventional meanings. Deliberately short: anything a single
/// vendor defines is left unnamed.
pub fn conventional_name(id: u8) -> Option<&'static str> {
    Some(match id {
        1 => "read error rate",
        2 => "throughput performance",
        3 => "spin-up time",
        4 => "start/stop count",
        5 => "reallocated sector count",
        7 => "seek error rate",
        8 => "seek time performance",
        9 => "power-on hours",
        10 => "spin retry count",
        11 => "calibration retry count",
        12 => "power cycle count",
        184 => "end-to-end error count",
        187 => "reported uncorrectable errors",
        188 => "command timeout count",
        190 => "airflow temperature",
        191 => "shock sensor error rate",
        192 => "power-off retract count",
        193 => "load/unload cycle count",
        194 => "temperature",
        196 => "reallocation event count",
        197 => "current pending sector count",
        198 => "offline uncorrectable sector count",
        199 => "interface CRC error count",
        200 => "write error rate",
        240 => "head flying hours",
        241 => "total LBAs written",
        242 => "total LBAs read",
        _ => return None,
    })
}

impl SmartData {
    pub fn parse(buf: &[u8]) -> Result<SmartData, ParseError> {
        need("SMART READ DATA", buf, SECTOR)?;
        let b = &buf[..SECTOR];
        let mut attributes = Vec::new();
        for slot in 0..ATTRIBUTE_SLOTS {
            let e = &b[2 + slot * 12..2 + (slot + 1) * 12];
            let id = e[0];
            if id == 0 {
                continue;
            }
            let flags = u16::from_le_bytes([e[1], e[2]]);
            let raw = e[5..11]
                .iter()
                .rev()
                .fold(0u64, |acc, &x| (acc << 8) | u64::from(x));
            attributes.push(Attribute {
                id,
                flags,
                prefailure: flags & 0x0001 != 0,
                online: flags & 0x0002 != 0,
                value: e[3],
                worst: e[4],
                raw,
                conventional_name: conventional_name(id),
            });
        }
        let st = b[363];
        let ext_short = b[373];
        let extended_self_test_minutes = if ext_short == 0xff {
            le16(b, 375)
        } else {
            u16::from(ext_short)
        };
        Ok(SmartData {
            revision: le16(b, 0),
            attributes,
            offline_collection_status: b[362],
            self_test_status: st >> 4,
            self_test_status_text: self_test_status_text(st >> 4),
            self_test_percent_remaining: (st & 0x0f) * 10,
            offline_collection_seconds: le16(b, 364),
            offline_collection_capability: b[367],
            smart_capability: le16(b, 368),
            error_logging_supported: b[370] & 0x01 != 0,
            short_self_test_minutes: b[372],
            extended_self_test_minutes,
            conveyance_self_test_minutes: b[374],
            checksum: Checksum::of_page(b),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ata::testbuf::seal;

    fn put_attr(b: &mut [u8], slot: usize, id: u8, flags: u16, val: u8, worst: u8, raw: u64) {
        let o = 2 + slot * 12;
        b[o] = id;
        b[o + 1..o + 3].copy_from_slice(&flags.to_le_bytes());
        b[o + 3] = val;
        b[o + 4] = worst;
        b[o + 5..o + 11].copy_from_slice(&raw.to_le_bytes()[..6]);
    }

    fn sample() -> [u8; 512] {
        let mut b = [0u8; 512];
        b[0] = 0x10;
        put_attr(&mut b, 0, 5, 0x0033, 100, 100, 0);
        put_attr(&mut b, 1, 9, 0x0032, 95, 95, 0x0000_1234_5678);
        put_attr(&mut b, 3, 173, 0x0032, 99, 99, 0xffff_ffff_ffff);
        b[362] = 0x82;
        b[363] = 0xf3; // in progress, 30 % remaining
        b[364..366].copy_from_slice(&120u16.to_le_bytes());
        b[367] = 0x7b;
        b[368..370].copy_from_slice(&0x0003u16.to_le_bytes());
        b[370] = 0x01;
        b[372] = 2;
        b[373] = 0xff;
        b[375..377].copy_from_slice(&600u16.to_le_bytes());
        b[374] = 5;
        seal(&mut b);
        b
    }

    #[test]
    fn parses_attribute_table() {
        let s = SmartData::parse(&sample()).unwrap();
        assert_eq!(s.revision, 0x10);
        assert_eq!(s.attributes.len(), 3, "empty slot 2 must be skipped");
        let a5 = &s.attributes[0];
        assert_eq!((a5.id, a5.value, a5.worst, a5.raw), (5, 100, 100, 0));
        assert!(a5.prefailure && a5.online);
        assert_eq!(a5.conventional_name, Some("reallocated sector count"));
        let a9 = &s.attributes[1];
        assert_eq!(a9.raw, 0x1234_5678);
        assert!(!a9.prefailure);
        let a173 = &s.attributes[2];
        assert_eq!(a173.raw, 0xffff_ffff_ffff);
        assert_eq!(
            a173.conventional_name, None,
            "vendor-specific ID stays unnamed"
        );
    }

    #[test]
    fn parses_standard_trailer() {
        let s = SmartData::parse(&sample()).unwrap();
        assert_eq!(s.offline_collection_status, 0x82);
        assert_eq!(s.self_test_status, 0xf);
        assert_eq!(s.self_test_status_text, "in progress");
        assert_eq!(s.self_test_percent_remaining, 30);
        assert_eq!(s.offline_collection_seconds, 120);
        assert!(s.error_logging_supported);
        assert_eq!(s.short_self_test_minutes, 2);
        assert_eq!(s.extended_self_test_minutes, 600);
        assert_eq!(s.conveyance_self_test_minutes, 5);
        assert!(s.checksum.is_valid());
    }

    #[test]
    fn bad_checksum_and_short_buffer() {
        let mut b = sample();
        b[100] ^= 0x55;
        let s = SmartData::parse(&b).unwrap();
        assert!(!s.checksum.is_valid());
        assert!(SmartData::parse(&b[..361]).is_err());
    }

    #[test]
    fn all_ff_buffer_does_not_panic() {
        let s = SmartData::parse(&[0xff; 512]).unwrap();
        assert_eq!(s.attributes.len(), ATTRIBUTE_SLOTS);
        assert_eq!(s.self_test_status_text, "in progress");
    }
}
