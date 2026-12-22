// SPDX-License-Identifier: GPL-3.0-or-later
//! General Purpose Log Directory (log address 00h), read with READ LOG EXT (2Fh).
//!
//! Provenance: ACS-4 (INCITS 529), General Purpose Log Directory: word 0 is the
//! General Purpose Logging version (0001h); word N (N = 1..255) is the number of
//! 512-byte pages in the log at address N, zero meaning the log is not supported.
//! Log address names below are the standard ones from the ACS-4 log address table.

use serde::Serialize;

use super::SECTOR;
use crate::parse::{le16, need, ParseError};

/// Log address of the device statistics log.
pub const DEVICE_STATISTICS: u8 = 0x04;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogDirectory {
    pub version: u16,
    /// Logs with a nonzero page count, in address order.
    pub logs: Vec<LogEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogEntry {
    pub address: u8,
    pub pages: u16,
    pub name: &'static str,
}

/// Standard names for log addresses (ACS-4 log address definitions).
pub fn log_name(addr: u8) -> &'static str {
    match addr {
        0x00 => "log directory",
        0x01 => "summary SMART error log",
        0x02 => "comprehensive SMART error log",
        0x03 => "extended comprehensive SMART error log",
        0x04 => "device statistics",
        0x06 => "SMART self-test log",
        0x07 => "extended SMART self-test log",
        0x08 => "power conditions",
        0x09 => "selective self-test log",
        0x0a => "device statistics notification",
        0x0d => "LPS mis-alignment log",
        0x0f => "sense data for successful NCQ commands",
        0x10 => "NCQ command error log",
        0x11 => "SATA Phy event counters log",
        0x12 => "SATA NCQ queue management log",
        0x13 => "SATA NCQ send and receive log",
        0x18 => "rebuild assist log",
        0x19 => "LBA status",
        0x1a => "stream error log",
        0x21 => "write stream error log",
        0x22 => "read stream error log",
        0x24 => "current device internal status data log",
        0x25 => "saved device internal status data log",
        0x2f => "sector configuration log",
        0x30 => "IDENTIFY DEVICE data",
        0x80..=0x9f => "host specific",
        0xa0..=0xdf => "vendor specific",
        _ => "reserved",
    }
}

impl LogDirectory {
    pub fn parse(buf: &[u8]) -> Result<LogDirectory, ParseError> {
        need("GP log directory", buf, SECTOR)?;
        let version = le16(buf, 0);
        let logs = (1u8..=255)
            .filter_map(|a| {
                let pages = le16(buf, usize::from(a) * 2);
                (pages != 0).then_some(LogEntry {
                    address: a,
                    pages,
                    name: log_name(a),
                })
            })
            .collect();
        Ok(LogDirectory { version, logs })
    }

    /// Number of pages in the log at `addr` (0 = not supported).
    pub fn pages(&self, addr: u8) -> u16 {
        self.logs
            .iter()
            .find(|e| e.address == addr)
            .map_or(0, |e| e.pages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ata::testbuf::put_word;

    #[test]
    fn lists_supported_logs() {
        let mut b = [0u8; 512];
        put_word(&mut b, 0, 1);
        put_word(&mut b, 0x04, 8);
        put_word(&mut b, 0x30, 9);
        put_word(&mut b, 0xe0, 1);
        put_word(&mut b, 0xff, 2);
        let d = LogDirectory::parse(&b).unwrap();
        assert_eq!(d.version, 1);
        assert_eq!(d.logs.len(), 4);
        assert_eq!(d.pages(DEVICE_STATISTICS), 8);
        assert_eq!(d.pages(0x07), 0);
        assert_eq!(d.logs[0].name, "device statistics");
        assert_eq!(d.logs[3].address, 0xff);
    }

    #[test]
    fn short_buffer() {
        assert!(LogDirectory::parse(&[0u8; 510]).is_err());
    }
}
