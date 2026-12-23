// SPDX-License-Identifier: GPL-3.0-or-later
//! Standard INQUIRY data.
//!
//! Provenance: SPC-4 (T10/BSR INCITS 513 r37a) 6.6.2 Standard INQUIRY data,
//! Table 139: byte 0 PERIPHERAL QUALIFIER (7-5) and PERIPHERAL DEVICE TYPE
//! (4-0), byte 1 RMB (7), byte 2 VERSION, byte 3 NORMACA (5), HISUP (4) and
//! RESPONSE DATA FORMAT (3-0), byte 4 ADDITIONAL LENGTH, byte 5 SCCS (7), ACC
//! (6), TPGS (5-4), 3PC (3), PROTECT (0), byte 6 ENCSERV (6), MULTIP (4),
//! byte 7 CMDQUE (1), bytes 8-15 T10 VENDOR IDENTIFICATION, 16-31 PRODUCT
//! IDENTIFICATION, 32-35 PRODUCT REVISION LEVEL, 36-55 vendor specific, 58-73
//! VERSION DESCRIPTORS.

use serde::Serialize;

use super::{ascii, be16, peripheral_type_name, version_name};
use crate::parse::{need, ParseError};

/// Bytes the standard data occupies up to the product revision.
pub const MIN_LEN: usize = 36;

/// Standard INQUIRY data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StandardInquiry {
    /// 0: a device is connected to this logical unit; 1: capable but not
    /// connected; 3: not capable.
    pub peripheral_qualifier: u8,
    pub peripheral_type: u8,
    pub peripheral_type_name: &'static str,
    pub removable: bool,
    pub version: u8,
    pub version_name: &'static str,
    pub response_data_format: u8,
    pub vendor: String,
    pub product: String,
    pub revision: String,
    /// Bytes 36-55 (vendor specific; old drives put a serial number here).
    pub vendor_specific: String,
    /// The logical unit supports protection information (PROTECT).
    pub protect: bool,
    /// Enclosure services (ENCSERV), multi-port (MULTIP), command queuing.
    pub enclosure_services: bool,
    pub multi_port: bool,
    pub command_queuing: bool,
    /// VERSION DESCRIPTORS (nonzero ones).
    pub version_descriptors: Vec<u16>,
    /// Total length the device says it has (ADDITIONAL LENGTH + 5).
    pub available_len: usize,
}

impl StandardInquiry {
    /// Parses standard INQUIRY data (at least 36 bytes).
    pub fn parse(b: &[u8]) -> Result<StandardInquiry, ParseError> {
        need("standard INQUIRY data", b, MIN_LEN)?;
        let available_len = usize::from(b[4]) + 5;
        let end = available_len.min(b.len());
        let mut version_descriptors = Vec::new();
        let mut o = 58;
        while o + 2 <= end && o < 74 {
            let v = be16(b, o);
            if v != 0 {
                version_descriptors.push(v);
            }
            o += 2;
        }
        Ok(StandardInquiry {
            peripheral_qualifier: b[0] >> 5,
            peripheral_type: b[0] & 0x1f,
            peripheral_type_name: peripheral_type_name(b[0]),
            removable: b[1] & 0x80 != 0,
            version: b[2],
            version_name: version_name(b[2]),
            response_data_format: b[3] & 0x0f,
            vendor: ascii(b, 8, 8),
            product: ascii(b, 16, 16),
            revision: ascii(b, 32, 4),
            vendor_specific: if end > 36 {
                ascii(b, 36, (end - 36).min(20))
            } else {
                String::new()
            },
            protect: b[5] & 0x01 != 0,
            enclosure_services: b[6] & 0x40 != 0,
            multi_port: b[6] & 0x10 != 0,
            command_queuing: b[7] & 0x02 != 0,
            version_descriptors,
            available_len,
        })
    }

    /// A disk (direct access or zoned block device).
    pub fn is_disk(&self) -> bool {
        matches!(self.peripheral_type, 0x00 | 0x0e | 0x14)
    }

    /// A tape drive (sequential access device).
    pub fn is_tape(&self) -> bool {
        self.peripheral_type == 0x01
    }

    /// "VENDOR PRODUCT" with the empty parts left out.
    pub fn model(&self) -> String {
        [self.vendor.as_str(), self.product.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Builds standard INQUIRY data, for simulated devices in tests and the
/// mock transport.
pub fn build(pdt: u8, vendor: &str, product: &str, rev: &str, version: u8) -> Vec<u8> {
    let mut b = vec![0u8; 96];
    b[0] = pdt & 0x1f;
    b[2] = version;
    b[3] = 0x12; // HISUP, response data format 2
    b[4] = 91;
    b[7] = 0x02;
    let put = |b: &mut [u8], o: usize, n: usize, s: &str| {
        for (i, c) in s.bytes().chain(std::iter::repeat(b' ')).take(n).enumerate() {
            b[o + i] = c;
        }
    };
    put(&mut b, 8, 8, vendor);
    put(&mut b, 16, 16, product);
    put(&mut b, 32, 4, rev);
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::fuzz;

    #[test]
    fn parses_built_data() {
        let mut b = build(0, "SEAGATE", "ST373455LW", "0003", 5);
        b[1] = 0x80;
        b[58] = 0x00;
        b[59] = 0x60;
        let q = StandardInquiry::parse(&b).unwrap();
        assert_eq!(q.vendor, "SEAGATE");
        assert_eq!(q.product, "ST373455LW");
        assert_eq!(q.revision, "0003");
        assert_eq!(q.version_name, "SPC-3");
        assert!(q.removable && q.is_disk() && !q.is_tape() && q.command_queuing);
        assert_eq!(q.version_descriptors, vec![0x0060]);
        assert_eq!(q.model(), "SEAGATE ST373455LW");
        let t = StandardInquiry::parse(&build(1, "TANDBERG", "LTO-4 HH", "T3", 4)).unwrap();
        assert!(t.is_tape());
        assert!(StandardInquiry::parse(&b[..35]).is_err());
    }

    #[test]
    fn survives_fuzzing() {
        let b = build(0, "Linux", "scsi_debug", "0191", 7);
        fuzz::run(&b, 300, &mut |x| {
            let _ = StandardInquiry::parse(x);
        });
    }
}
