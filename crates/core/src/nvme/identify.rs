// SPDX-License-Identifier: GPL-3.0-or-later
//! Identify Controller (CNS 01h) and Identify Namespace (CNS 00h) data, 4096 bytes.
//!
//! Provenance: NVM Express Base Specification 2.0, Identify Controller data
//! structure: bytes 0-1 VID (PCI vendor ID), 2-3 SSVID, 4-23 SN, 24-63 MN, 64-71 FR,
//! 72 RAB, 73-75 IEEE OUI (little-endian), 76 CMIC, 77 MDTS, 78-79 CNTLID, 80-83 VER,
//! 256-257 OACS, 260 FRMW (bit 0 slot 1 read-only, bits 3:1 number of slots, bit 4
//! activation without reset), 261 LPA, 262 ELPE (0's based), 280-295 TNVMCAP,
//! 516-519 NN, 768-1023 SUBNQN.
//! NVM Command Set Specification 1.0, Identify Namespace data structure: bytes 0-7
//! NSZE, 8-15 NCAP, 16-23 NUSE, 25 NLBAF (0's based), 26 FLBAS (bits 3:0 low index,
//! bit 4 extended metadata, bits 6:5 high index when NLBAF > 16), 120-127 EUI64,
//! 104-119 NGUID, 128 onwards LBA formats (bits 15:0 MS, 23:16 LBADS, 25:24 RP).

use serde::Serialize;

use super::IDENTIFY_LEN;
use crate::parse::{le128, le16, le32, le64, need, printable, ParseError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdentifyController {
    /// PCI vendor ID.
    pub vid: u16,
    /// PCI subsystem vendor ID.
    pub ssvid: u16,
    pub serial: String,
    pub model: String,
    pub firmware: String,
    /// IEEE OUI as a 24-bit number (most significant byte first when printed).
    pub ieee_oui: u32,
    pub cntlid: u16,
    /// (major, minor, tertiary), or None when VER is zero (NVMe 1.0 controllers).
    pub version: Option<(u16, u8, u8)>,
    /// Maximum data transfer size as a power of two of the minimum page size (0 = no limit).
    pub mdts: u8,
    pub oacs: u16,
    /// OACS bit 2.
    pub firmware_commands_supported: bool,
    pub frmw: FirmwareCaps,
    pub lpa: u8,
    /// Number of Error Information log entries the controller keeps (ELPE + 1).
    pub error_log_entries: u16,
    pub total_capacity_bytes: u128,
    pub namespaces: u32,
    pub subnqn: String,
    pub anomalies: Vec<String>,
}

/// FRMW: firmware updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FirmwareCaps {
    pub raw: u8,
    pub slot1_read_only: bool,
    pub slots: u8,
    pub activation_without_reset: bool,
}

impl IdentifyController {
    pub fn parse(buf: &[u8]) -> Result<IdentifyController, ParseError> {
        need("Identify Controller", buf, IDENTIFY_LEN)?;
        let b = &buf[..IDENTIFY_LEN];
        let mut anomalies = Vec::new();
        if b.iter().all(|&x| x == 0) {
            anomalies.push("all 4096 bytes are zero".to_string());
        }
        let ver = le32(b, 80);
        let version = (ver != 0).then_some(((ver >> 16) as u16, (ver >> 8) as u8, ver as u8));
        let frmw = b[260];
        let slots = (frmw >> 1) & 0x7;
        if slots == 0 && frmw != 0 {
            anomalies.push("FRMW reports zero firmware slots".to_string());
        }
        let oacs = le16(b, 256);
        Ok(IdentifyController {
            vid: le16(b, 0),
            ssvid: le16(b, 2),
            serial: printable(&b[4..24]),
            model: printable(&b[24..64]),
            firmware: printable(&b[64..72]),
            ieee_oui: u32::from(b[73]) | (u32::from(b[74]) << 8) | (u32::from(b[75]) << 16),
            cntlid: le16(b, 78),
            version,
            mdts: b[77],
            oacs,
            firmware_commands_supported: oacs & 0x0004 != 0,
            frmw: FirmwareCaps {
                raw: frmw,
                slot1_read_only: frmw & 0x01 != 0,
                slots,
                activation_without_reset: frmw & 0x10 != 0,
            },
            lpa: b[261],
            error_log_entries: u16::from(b[262]) + 1,
            total_capacity_bytes: le128(b, 280),
            namespaces: le32(b, 516),
            subnqn: printable(&b[768..1024]),
            anomalies,
        })
    }

    pub fn oui_string(&self) -> String {
        format!(
            "{:02X}-{:02X}-{:02X}",
            (self.ieee_oui >> 16) as u8,
            (self.ieee_oui >> 8) as u8,
            self.ieee_oui as u8
        )
    }

    pub fn version_string(&self) -> Option<String> {
        self.version.map(|(ma, mi, te)| format!("{ma}.{mi}.{te}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdentifyNamespace {
    pub nsze: u64,
    pub ncap: u64,
    pub nuse: u64,
    /// Number of LBA formats (NLBAF + 1).
    pub lba_format_count: u8,
    pub active_format_index: u8,
    pub active_format: Option<LbaFormat>,
    /// Bytes of user data in the namespace (NSZE times the active LBA size).
    pub size_bytes: Option<u128>,
    pub eui64: Option<u64>,
    pub nguid: Option<u128>,
    pub anomalies: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LbaFormat {
    pub metadata_size: u16,
    /// LBADS: log2 of the LBA data size.
    pub lbads: u8,
    /// LBA data size in bytes, if LBADS is a usable value (9 or more).
    pub lba_size: Option<u32>,
    pub relative_performance: u8,
}

impl LbaFormat {
    fn from_dword(d: u32) -> LbaFormat {
        let lbads = (d >> 16) as u8;
        LbaFormat {
            metadata_size: d as u16,
            lbads,
            lba_size: (9..32).contains(&lbads).then(|| 1u32 << lbads),
            relative_performance: ((d >> 24) & 0x3) as u8,
        }
    }
}

impl IdentifyNamespace {
    pub fn parse(buf: &[u8]) -> Result<IdentifyNamespace, ParseError> {
        need("Identify Namespace", buf, IDENTIFY_LEN)?;
        let b = &buf[..IDENTIFY_LEN];
        let mut anomalies = Vec::new();
        let nsze = le64(b, 0);
        let ncap = le64(b, 8);
        let nuse = le64(b, 16);
        let nlbaf = b[25];
        let flbas = b[26];
        if nlbaf >= 64 {
            anomalies.push(format!("NLBAF {nlbaf} exceeds the 64 formats allowed"));
        }
        let lba_format_count = nlbaf.saturating_add(1).min(64);
        let mut idx = flbas & 0x0f;
        if lba_format_count > 16 {
            idx |= ((flbas >> 5) & 0x3) << 4;
        }
        let active_format = if idx < lba_format_count {
            Some(LbaFormat::from_dword(le32(b, 128 + 4 * usize::from(idx))))
        } else {
            anomalies.push(format!(
                "FLBAS selects format {idx}, but only {lba_format_count} exist"
            ));
            None
        };
        if let Some(f) = active_format {
            if f.lba_size.is_none() {
                anomalies.push(format!("active LBA format has unusable LBADS {}", f.lbads));
            }
        }
        if ncap > nsze {
            anomalies.push("NCAP is larger than NSZE".to_string());
        }
        if nsze == 0 {
            anomalies.push("namespace size is zero (inactive namespace?)".to_string());
        }
        let size_bytes = active_format
            .and_then(|f| f.lba_size)
            .map(|s| u128::from(nsze) * u128::from(s));
        let eui = u64::from_be_bytes(b[120..128].try_into().unwrap_or([0; 8]));
        let nguid = u128::from_be_bytes(b[104..120].try_into().unwrap_or([0; 16]));
        Ok(IdentifyNamespace {
            nsze,
            ncap,
            nuse,
            lba_format_count,
            active_format_index: idx,
            active_format,
            size_bytes,
            eui64: (eui != 0).then_some(eui),
            nguid: (nguid != 0).then_some(nguid),
            anomalies,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_str(b: &mut [u8], at: usize, len: usize, s: &str) {
        let mut v: Vec<u8> = s.bytes().collect();
        v.resize(len, b' ');
        b[at..at + len].copy_from_slice(&v);
    }

    fn controller() -> Vec<u8> {
        let mut b = vec![0u8; 4096];
        b[0..2].copy_from_slice(&0x1987u16.to_le_bytes());
        b[2..4].copy_from_slice(&0x1b96u16.to_le_bytes());
        put_str(&mut b, 4, 20, "SN0000TEST");
        put_str(&mut b, 24, 40, "Example NVMe SSD 512GB");
        put_str(&mut b, 64, 8, "EXFW1.0");
        b[73..76].copy_from_slice(&[0x38, 0x25, 0x00]);
        b[77] = 5;
        b[78..80].copy_from_slice(&1u16.to_le_bytes());
        b[80..84].copy_from_slice(&0x0001_0400u32.to_le_bytes());
        b[256..258].copy_from_slice(&0x0017u16.to_le_bytes());
        b[260] = 0x16; // 3 slots, activation without reset
        b[261] = 0x0f;
        b[262] = 63;
        b[280..296].copy_from_slice(&512_110_190_592u128.to_le_bytes());
        b[516..520].copy_from_slice(&1u32.to_le_bytes());
        put_str(&mut b, 768, 32, "nqn.2014.08.org.nvmexpress:test");
        b
    }

    #[test]
    fn parses_controller() {
        let c = IdentifyController::parse(&controller()).unwrap();
        assert_eq!((c.vid, c.ssvid), (0x1987, 0x1b96));
        assert_eq!(c.serial, "SN0000TEST");
        assert_eq!(c.model, "Example NVMe SSD 512GB");
        assert_eq!(c.firmware, "EXFW1.0");
        assert_eq!(c.oui_string(), "00-25-38");
        assert_eq!(c.version_string().as_deref(), Some("1.4.0"));
        assert_eq!(c.mdts, 5);
        assert!(c.firmware_commands_supported);
        assert_eq!(c.frmw.slots, 3);
        assert!(!c.frmw.slot1_read_only);
        assert!(c.frmw.activation_without_reset);
        assert_eq!(c.error_log_entries, 64);
        assert_eq!(c.total_capacity_bytes, 512_110_190_592);
        assert_eq!(c.namespaces, 1);
        assert_eq!(c.subnqn, "nqn.2014.08.org.nvmexpress:test");
        assert!(c.anomalies.is_empty());
    }

    #[test]
    fn controller_zero_and_short() {
        let c = IdentifyController::parse(&[0u8; 4096]).unwrap();
        assert_eq!(c.version, None);
        assert_eq!(c.error_log_entries, 1);
        assert!(!c.anomalies.is_empty());
        assert!(IdentifyController::parse(&[0u8; 4095]).is_err());
        assert!(IdentifyController::parse(&[0u8; 512]).is_err());
    }

    fn namespace(nlbaf: u8, flbas: u8) -> Vec<u8> {
        let mut b = vec![0u8; 4096];
        b[0..8].copy_from_slice(&1_000_215_216u64.to_le_bytes());
        b[8..16].copy_from_slice(&1_000_215_216u64.to_le_bytes());
        b[16..24].copy_from_slice(&12_345u64.to_le_bytes());
        b[25] = nlbaf;
        b[26] = flbas;
        b[120..128].copy_from_slice(&[0x00, 0x25, 0x38, 0x01, 0x02, 0x03, 0x04, 0x05]);
        // Format 0: 512 B, rp 2. Format 1: 4096 B, rp 0. Format 17: 4096 B + 8 B metadata.
        b[128..132].copy_from_slice(&0x0209_0000u32.to_le_bytes());
        b[132..136].copy_from_slice(&0x000c_0000u32.to_le_bytes());
        b[128 + 17 * 4..132 + 17 * 4].copy_from_slice(&0x000c_0008u32.to_le_bytes());
        b
    }

    #[test]
    fn parses_namespace_formats() {
        let n = IdentifyNamespace::parse(&namespace(1, 0)).unwrap();
        assert_eq!(n.nsze, 1_000_215_216);
        assert_eq!(n.nuse, 12_345);
        assert_eq!(n.lba_format_count, 2);
        let f = n.active_format.unwrap();
        assert_eq!(f.lba_size, Some(512));
        assert_eq!(f.relative_performance, 2);
        assert_eq!(n.size_bytes, Some(1_000_215_216u128 * 512));
        assert_eq!(n.eui64, Some(0x0025_3801_0203_0405));
        assert_eq!(n.nguid, None);
        assert!(n.anomalies.is_empty());

        let n4k = IdentifyNamespace::parse(&namespace(1, 1)).unwrap();
        assert_eq!(n4k.active_format.unwrap().lba_size, Some(4096));
    }

    #[test]
    fn high_format_index_needs_more_than_16_formats() {
        // FLBAS = 0x21: low index 1, high bits 01b -> index 17.
        let n = IdentifyNamespace::parse(&namespace(17, 0x21)).unwrap();
        assert_eq!(n.active_format_index, 17);
        assert_eq!(n.active_format.unwrap().metadata_size, 8);
        // With 16 or fewer formats the high bits are ignored.
        let n = IdentifyNamespace::parse(&namespace(1, 0x21)).unwrap();
        assert_eq!(n.active_format_index, 1);
    }

    #[test]
    fn malformed_namespace() {
        let n = IdentifyNamespace::parse(&namespace(0, 5)).unwrap();
        assert!(n.active_format.is_none());
        assert!(n.size_bytes.is_none());
        assert!(!n.anomalies.is_empty());
        let z = IdentifyNamespace::parse(&[0u8; 4096]).unwrap();
        assert!(z.active_format.unwrap().lba_size.is_none());
        assert!(z.anomalies.iter().any(|a| a.contains("zero")));
        let ff = IdentifyNamespace::parse(&[0xffu8; 4096]).unwrap();
        assert_eq!(ff.lba_format_count, 64);
        assert!(IdentifyNamespace::parse(&[0u8; 100]).is_err());
    }
}
