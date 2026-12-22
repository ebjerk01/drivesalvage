// SPDX-License-Identifier: GPL-3.0-or-later
//! SMART self-test log (log address 06h, one 512-byte page), read with
//! SMART READ LOG (B0h/D5h).
//!
//! Provenance: ACS-4 (INCITS 529), SMART self-test log: bytes 0-1 revision, 21
//! descriptors of 24 bytes from byte 2 (byte 0 test number = the LBA(7:0) value of
//! the SMART EXECUTE OFF-LINE IMMEDIATE that started it, byte 1 self-test execution
//! status, bytes 2-3 life timestamp in power-on hours, byte 4 checkpoint, bytes 5-8
//! failing LBA (28-bit), bytes 9-23 vendor specific), byte 508 self-test index (most
//! recent descriptor, 1-based, 0 = empty log), byte 511 checksum.

use serde::Serialize;

use super::smart::self_test_status_text;
use super::{Checksum, SECTOR};
use crate::parse::{le16, le32, need, ParseError};

pub const DESCRIPTORS: usize = 21;
const DESCRIPTOR_LEN: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelfTestLog {
    pub revision: u16,
    /// Byte 508.
    pub index: u8,
    /// Non-empty descriptors, most recent first.
    pub entries: Vec<SelfTestEntry>,
    pub checksum: Checksum,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelfTestEntry {
    pub test: u8,
    pub test_name: &'static str,
    pub status: u8,
    pub status_text: &'static str,
    pub percent_remaining: u8,
    pub lifetime_hours: u16,
    pub checkpoint: u8,
    /// Failing LBA; meaningful only when the status reports a failure.
    pub failing_lba: u32,
}

/// Test numbers: the SMART EXECUTE OFF-LINE IMMEDIATE subcommand that ran.
pub fn test_name(t: u8) -> &'static str {
    match t {
        0x00 => "off-line data collection",
        0x01 => "short (off-line)",
        0x02 => "extended (off-line)",
        0x03 => "conveyance (off-line)",
        0x04 => "selective (off-line)",
        0x81 => "short (captive)",
        0x82 => "extended (captive)",
        0x83 => "conveyance (captive)",
        0x84 => "selective (captive)",
        0x40..=0x7e | 0x90..=0xff => "vendor specific",
        _ => "reserved",
    }
}

impl SelfTestLog {
    pub fn parse(buf: &[u8]) -> Result<SelfTestLog, ParseError> {
        need("SMART self-test log", buf, SECTOR)?;
        let b = &buf[..SECTOR];
        let index = b[508];
        if usize::from(index) > DESCRIPTORS {
            return Err(ParseError::Invalid {
                what: "SMART self-test log",
                detail: format!("self-test index {index} exceeds {DESCRIPTORS}"),
            });
        }
        // Walk backwards from the most recent descriptor, wrapping around.
        let mut entries = Vec::new();
        if index != 0 {
            for k in 0..DESCRIPTORS {
                let slot = (usize::from(index) - 1 + DESCRIPTORS - k) % DESCRIPTORS;
                let d = &b[2 + slot * DESCRIPTOR_LEN..2 + (slot + 1) * DESCRIPTOR_LEN];
                if d.iter().all(|&x| x == 0) {
                    continue;
                }
                let st = d[1];
                entries.push(SelfTestEntry {
                    test: d[0],
                    test_name: test_name(d[0]),
                    status: st >> 4,
                    status_text: self_test_status_text(st >> 4),
                    percent_remaining: (st & 0x0f) * 10,
                    lifetime_hours: le16(d, 2),
                    checkpoint: d[4],
                    failing_lba: le32(d, 5) & 0x0fff_ffff,
                });
            }
        }
        Ok(SelfTestLog {
            revision: le16(b, 0),
            index,
            entries,
            checksum: Checksum::of_page(b),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ata::testbuf::seal;

    fn put(b: &mut [u8], slot: usize, test: u8, st: u8, hours: u16, lba: u32) {
        let o = 2 + slot * DESCRIPTOR_LEN;
        b[o] = test;
        b[o + 1] = st;
        b[o + 2..o + 4].copy_from_slice(&hours.to_le_bytes());
        b[o + 5..o + 9].copy_from_slice(&lba.to_le_bytes());
    }

    #[test]
    fn most_recent_first_with_wraparound() {
        let mut b = [0u8; 512];
        b[0] = 1;
        put(&mut b, 0, 0x02, 0x00, 300, 0); // newest (index 1, wrapped)
        put(&mut b, 20, 0x01, 0x70, 200, 0x0123_4567); // older: read failure
        put(&mut b, 19, 0x01, 0x00, 100, 0);
        b[508] = 1;
        seal(&mut b);
        let log = SelfTestLog::parse(&b).unwrap();
        assert_eq!(log.index, 1);
        assert!(log.checksum.is_valid());
        let hours: Vec<u16> = log.entries.iter().map(|e| e.lifetime_hours).collect();
        assert_eq!(hours, vec![300, 200, 100]);
        assert_eq!(log.entries[0].test_name, "extended (off-line)");
        assert_eq!(log.entries[1].status, 7);
        assert_eq!(log.entries[1].status_text, "failed, read element");
        assert_eq!(log.entries[1].failing_lba, 0x0123_4567);
    }

    #[test]
    fn empty_log_and_errors() {
        let log = SelfTestLog::parse(&[0u8; 512]).unwrap();
        assert!(log.entries.is_empty());
        let mut b = [0u8; 512];
        b[508] = 22;
        assert!(matches!(
            SelfTestLog::parse(&b),
            Err(ParseError::Invalid { .. })
        ));
        assert!(SelfTestLog::parse(&b[..100]).is_err());
    }
}
