// SPDX-License-Identifier: GPL-3.0-or-later
//! Device Statistics log (log address 04h), read page by page with READ LOG EXT.
//!
//! Provenance: ACS-4 (INCITS 529), Device Statistics log:
//! - every page starts with an 8-byte header: bytes 0-1 revision (0001h), byte 2 page
//!   number, bytes 3-7 reserved;
//! - page 00h (list of supported pages): byte 8 is the number of entries, followed by
//!   one page number per byte;
//! - other pages hold 8-byte statistics from byte 8. Bits 63:56 are the statistic
//!   flags (63 supported, 62 valid value, 61 normalized, 60 DSN supported,
//!   59 monitored condition met), bits 55:0 the value;
//! - page numbers: 01h general, 02h free-fall, 03h rotating media, 04h general
//!   errors, 05h temperature, 06h transport, 07h solid state device, FFh vendor
//!   specific. Statistic names and offsets follow the ACS-4 page tables.

use serde::Serialize;

use super::SECTOR;
use crate::parse::{le16, le64, need, ParseError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeviceStatisticsPage {
    pub page: u8,
    pub name: &'static str,
    pub revision: u16,
    /// Statistics whose "supported" flag is set.
    pub statistics: Vec<DeviceStatistic>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeviceStatistic {
    /// Byte offset within the page.
    pub offset: u16,
    pub name: Option<&'static str>,
    /// Bits 63:56 (statistic flags).
    pub flags: u8,
    pub valid: bool,
    pub normalized: bool,
    pub monitored_condition_met: bool,
    /// Bits 55:0.
    pub value: u64,
    /// For temperature statistics: bits 7:0 as a signed value in degrees Celsius.
    pub celsius: Option<i8>,
}

pub fn page_name(page: u8) -> &'static str {
    match page {
        0x00 => "supported pages",
        0x01 => "general statistics",
        0x02 => "free-fall statistics",
        0x03 => "rotating media statistics",
        0x04 => "general errors statistics",
        0x05 => "temperature statistics",
        0x06 => "transport statistics",
        0x07 => "solid state device statistics",
        0xff => "vendor specific statistics",
        _ => "reserved",
    }
}

/// ACS-4 statistic name for `(page, offset)`.
pub fn statistic_name(page: u8, offset: u16) -> Option<&'static str> {
    Some(match (page, offset) {
        (0x01, 8) => "lifetime power-on resets",
        (0x01, 16) => "power-on hours",
        (0x01, 24) => "logical sectors written",
        (0x01, 32) => "number of write commands",
        (0x01, 40) => "logical sectors read",
        (0x01, 48) => "number of read commands",
        (0x01, 56) => "date and time timestamp",
        (0x01, 64) => "pending error count",
        (0x01, 72) => "workload utilization",
        (0x01, 80) => "utilization usage rate",
        (0x01, 88) => "resource availability",
        (0x01, 96) => "random write resources used",
        (0x02, 8) => "number of free-fall events detected",
        (0x02, 16) => "overlimit shock events",
        (0x03, 8) => "spindle motor power-on hours",
        (0x03, 16) => "head flying hours",
        (0x03, 24) => "head load events",
        (0x03, 32) => "number of reallocated logical sectors",
        (0x03, 40) => "read recovery attempts",
        (0x03, 48) => "number of mechanical start failures",
        (0x03, 56) => "number of reallocation candidate logical sectors",
        (0x03, 64) => "number of high priority unload events",
        (0x04, 8) => "number of reported uncorrectable errors",
        (0x04, 16) => "resets between command acceptance and completion",
        (0x04, 24) => "physical element status changed",
        (0x05, 8) => "current temperature",
        (0x05, 16) => "average short term temperature",
        (0x05, 24) => "average long term temperature",
        (0x05, 32) => "highest temperature",
        (0x05, 40) => "lowest temperature",
        (0x05, 48) => "highest average short term temperature",
        (0x05, 56) => "lowest average short term temperature",
        (0x05, 64) => "highest average long term temperature",
        (0x05, 72) => "lowest average long term temperature",
        (0x05, 80) => "time in over-temperature (minutes)",
        (0x05, 88) => "specified maximum operating temperature",
        (0x05, 96) => "time in under-temperature (minutes)",
        (0x05, 104) => "specified minimum operating temperature",
        (0x06, 8) => "number of hardware resets",
        (0x06, 16) => "number of ASR events",
        (0x06, 24) => "number of interface CRC errors",
        (0x07, 8) => "percentage used endurance indicator",
        _ => return None,
    })
}

/// Temperature page offsets whose value is a signed byte in degrees Celsius.
fn is_celsius(page: u8, offset: u16) -> bool {
    page == 0x05 && matches!(offset, 8..=72 | 88 | 104)
}

fn check_header(buf: &[u8], expected_page: u8) -> Result<u16, ParseError> {
    need("device statistics page", buf, SECTOR)?;
    let revision = le16(buf, 0);
    let page = buf[2];
    if page != expected_page {
        return Err(ParseError::Invalid {
            what: "device statistics page",
            detail: format!("header says page {page:02X}h, expected {expected_page:02X}h"),
        });
    }
    if revision == 0 {
        return Err(ParseError::Invalid {
            what: "device statistics page",
            detail: "revision is zero (page not implemented)".to_string(),
        });
    }
    Ok(revision)
}

/// Parse page 00h and return the list of supported page numbers (excluding 00h).
pub fn parse_supported_pages(buf: &[u8]) -> Result<Vec<u8>, ParseError> {
    check_header(buf, 0x00)?;
    // At most 255 entries, so the list always fits in the 512-byte page.
    let n = usize::from(buf[8]);
    let mut pages: Vec<u8> = buf[9..9 + n].iter().copied().filter(|&p| p != 0).collect();
    pages.dedup();
    Ok(pages)
}

impl DeviceStatisticsPage {
    /// Parse one statistics page (not page 00h).
    pub fn parse(buf: &[u8], expected_page: u8) -> Result<DeviceStatisticsPage, ParseError> {
        let revision = check_header(buf, expected_page)?;
        let mut statistics = Vec::new();
        for offset in (8..SECTOR).step_by(8) {
            let q = le64(buf, offset);
            let flags = (q >> 56) as u8;
            if flags & 0x80 == 0 {
                continue;
            }
            let offset = offset as u16;
            let value = q & 0x00ff_ffff_ffff_ffff;
            statistics.push(DeviceStatistic {
                offset,
                name: statistic_name(expected_page, offset),
                flags,
                valid: flags & 0x40 != 0,
                normalized: flags & 0x20 != 0,
                monitored_condition_met: flags & 0x08 != 0,
                value,
                celsius: (is_celsius(expected_page, offset) && flags & 0x40 != 0)
                    .then_some(value as u8 as i8),
            });
        }
        Ok(DeviceStatisticsPage {
            page: expected_page,
            name: page_name(expected_page),
            revision,
            statistics,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(page: u8) -> [u8; 512] {
        let mut b = [0u8; 512];
        b[0] = 1;
        b[2] = page;
        b
    }

    fn put_stat(b: &mut [u8], offset: usize, flags: u8, value: u64) {
        let q = (u64::from(flags) << 56) | (value & 0x00ff_ffff_ffff_ffff);
        b[offset..offset + 8].copy_from_slice(&q.to_le_bytes());
    }

    #[test]
    fn supported_page_list() {
        let mut b = header(0);
        b[8] = 4;
        b[9..13].copy_from_slice(&[0x00, 0x01, 0x05, 0x07]);
        assert_eq!(parse_supported_pages(&b).unwrap(), vec![1, 5, 7]);
        b[8] = 0;
        assert!(parse_supported_pages(&b).unwrap().is_empty());
    }

    #[test]
    fn general_statistics_with_flags() {
        let mut b = header(1);
        put_stat(&mut b, 8, 0xc0, 1234); // supported + valid
        put_stat(&mut b, 16, 0xc0, 0x00ab_cdef_0123_4567);
        put_stat(&mut b, 24, 0x80, 0); // supported, not valid
        put_stat(&mut b, 32, 0x00, 99); // not supported: skipped
        let p = DeviceStatisticsPage::parse(&b, 1).unwrap();
        assert_eq!(p.name, "general statistics");
        assert_eq!(p.statistics.len(), 3);
        assert_eq!(p.statistics[0].name, Some("lifetime power-on resets"));
        assert_eq!(p.statistics[0].value, 1234);
        assert_eq!(p.statistics[1].value, 0x00ab_cdef_0123_4567);
        assert!(!p.statistics[2].valid);
        assert_eq!(p.statistics[2].celsius, None);
    }

    #[test]
    fn signed_temperatures() {
        let mut b = header(5);
        put_stat(&mut b, 8, 0xc0, 41);
        put_stat(&mut b, 40, 0xc0, 0xfb); // -5 C
        put_stat(&mut b, 80, 0xc0, 300); // minutes, not a temperature
        let p = DeviceStatisticsPage::parse(&b, 5).unwrap();
        assert_eq!(p.statistics[0].celsius, Some(41));
        assert_eq!(p.statistics[1].celsius, Some(-5));
        assert_eq!(p.statistics[2].celsius, None);
        assert_eq!(p.statistics[2].value, 300);
    }

    #[test]
    fn malformed_pages() {
        let b = header(3);
        assert!(matches!(
            DeviceStatisticsPage::parse(&b, 4),
            Err(ParseError::Invalid { .. })
        ));
        assert!(DeviceStatisticsPage::parse(&[0u8; 512], 0).is_err());
        assert!(DeviceStatisticsPage::parse(&b[..64], 3).is_err());
        assert!(parse_supported_pages(&[]).is_err());
    }
}
