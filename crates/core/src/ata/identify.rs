// SPDX-License-Identifier: GPL-3.0-or-later
//! IDENTIFY DEVICE data (512 bytes, 256 words).
//!
//! Provenance: ACS-4 (INCITS 529) 7.13 IDENTIFY DEVICE and the IDENTIFY DEVICE data
//! word table it references (words 0-255); SATA 3.x for words 76-77. Fields used:
//! - word 0 general configuration (bit 15: 0 for an ATA device);
//! - words 10-19 serial number, 23-26 firmware revision, 27-46 model number
//!   (ATA strings: two characters per word, first character in bits 15:8);
//! - word 49 bit 9 LBA supported; words 60-61 total addressable sectors (28-bit);
//! - word 69 bit 14 DRAT (deterministic data after TRIM), bit 5 RZAT (zeroes after TRIM);
//! - words 76-77 SATA capabilities and current negotiated speed (SATA 3.x);
//! - word 80 major version; words 82-87 command set supported/enabled
//!   (82.0 SMART, 83.10 48-bit, 84.0 SMART error logging, 84.1 SMART self-test,
//!   84.5 GPL, 84.8 WWN, 85.0 SMART enabled, 87.15:14 = 01b validity);
//! - words 100-103 48-bit addressable sectors;
//! - word 106 physical/logical sector size, words 117-118 logical sector size;
//! - words 108-111 world wide name;
//! - word 169 bit 0 TRIM supported (DATA SET MANAGEMENT);
//! - word 217 nominal media rotation rate;
//! - word 255 integrity word (bits 7:0 = A5h signature, bits 15:8 checksum).

use serde::Serialize;

use super::{byte_sum, SECTOR};
use crate::parse::{ata_string, le16, need, ParseError};

/// What IDENTIFY DEVICE says about firmware updates (ACS-4 7.12.7). Reported for
/// firmware identification only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DownloadMicrocode {
    /// Word 83 bit 0: DOWNLOAD MICROCODE supported.
    pub supported: bool,
    /// Word 69 bit 8: DOWNLOAD MICROCODE DMA supported.
    pub dma_supported: bool,
    /// Word 119 bit 4: the segmented download mode (03h) is supported.
    pub segmented_supported: bool,
    /// Word 234: minimum 512-byte blocks per segment (None if 0 or FFFFh).
    pub min_blocks: Option<u16>,
    /// Word 235: maximum 512-byte blocks per segment (None if 0 or FFFFh).
    pub max_blocks: Option<u16>,
}

/// Parsed IDENTIFY DEVICE data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdentifyDevice {
    pub model: String,
    pub serial: String,
    pub firmware: String,
    /// Word 0 bit 15 is zero: an ATA (not ATAPI) device.
    pub ata_device: bool,
    pub lba_supported: bool,
    /// Words 60-61.
    pub lba28_sectors: u32,
    /// Word 83 bit 10.
    pub lba48_supported: bool,
    /// Words 100-103 (zero if 48-bit addressing is not supported).
    pub lba48_sectors: u64,
    /// The capacity the drive reports, in logical sectors: the 48-bit value when
    /// supported and nonzero, otherwise the 28-bit value.
    pub capacity_sectors: u64,
    pub logical_sector_size: u32,
    pub physical_sector_size: u32,
    pub capacity_bytes: u128,
    pub rotation: Rotation,
    pub trim_supported: bool,
    /// Deterministic read data after TRIM (word 69 bit 14).
    pub drat: bool,
    /// Read zeroes after TRIM (word 69 bit 5).
    pub rzat: bool,
    /// World wide name (words 108-111) if word 84/87 bit 8 says it is supported.
    pub wwn: Option<u64>,
    pub sata: Option<SataInfo>,
    /// Highest ATA major version claimed in word 80.
    pub major_version: Option<&'static str>,
    pub smart_supported: bool,
    pub smart_enabled: bool,
    pub smart_error_log_supported: bool,
    pub smart_self_test_supported: bool,
    /// General Purpose Logging (READ LOG EXT) supported.
    pub gpl_supported: bool,
    pub integrity: Integrity,
    /// DOWNLOAD MICROCODE capabilities (ACS-4 words 69, 83, 119, 234, 235):
    /// firmware-update metadata only; drivesalvage never sends the command.
    pub download_microcode: DownloadMicrocode,
    /// Observations that suggest the data is not a normal identity (all zero, all
    /// ones, contradictory fields). Useful for recognising failed or ROM-mode drives.
    pub anomalies: Vec<String>,
}

/// Nominal media rotation rate, word 217.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Rotation {
    NotReported,
    /// 0001h: non-rotating media (solid state).
    NonRotating,
    Rpm(u16),
    /// 0002h-0400h and FFFFh are reserved.
    Reserved(u16),
}

/// SATA capabilities from words 76-77.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SataInfo {
    /// Highest supported generation (1 = 1.5 Gb/s, 2 = 3.0 Gb/s, 3 = 6.0 Gb/s).
    pub max_gen: Option<u8>,
    pub gen1: bool,
    pub gen2: bool,
    pub gen3: bool,
    /// Current negotiated generation from word 77 bits 3:1, if reported.
    pub current_gen: Option<u8>,
}

/// Integrity word 255.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Integrity {
    /// Signature A5h present and the 512-byte sum is zero.
    Valid { checksum: u8 },
    /// Signature present, sum is not zero.
    Invalid { stored: u8, expected: u8 },
    /// Bits 7:0 are not A5h: the device does not provide a checksum.
    NotProvided { signature: u8 },
}

/// Generation number for a SATA speed code in word 77 bits 3:1.
fn sata_gen_name(g: u8) -> &'static str {
    match g {
        1 => "1.5 Gb/s",
        2 => "3.0 Gb/s",
        3 => "6.0 Gb/s",
        _ => "unknown",
    }
}

impl SataInfo {
    pub fn max_speed(&self) -> Option<&'static str> {
        self.max_gen.map(sata_gen_name)
    }
    pub fn current_speed(&self) -> Option<&'static str> {
        self.current_gen.map(sata_gen_name)
    }
}

impl IdentifyDevice {
    /// Parse 512 bytes of IDENTIFY DEVICE data as returned by the device
    /// (little-endian words).
    pub fn parse(buf: &[u8]) -> Result<IdentifyDevice, ParseError> {
        need("IDENTIFY DEVICE", buf, SECTOR)?;
        let b = &buf[..SECTOR];
        let w = |i: usize| le16(b, i * 2);
        let mut anomalies = Vec::new();

        if b.iter().all(|&x| x == 0) {
            anomalies.push("all 512 bytes are zero".to_string());
        } else if b.iter().all(|&x| x == 0xff) {
            anomalies.push("all 512 bytes are FFh".to_string());
        }

        let ata_device = w(0) & 0x8000 == 0;
        if !ata_device {
            anomalies.push("word 0 bit 15 set: not an ATA device (ATAPI?)".to_string());
        }

        // Words 82-84 and 85-87 are valid only if bits 15:14 of word 83 / 84 / 87 are 01b.
        let valid_83 = w(83) & 0xc000 == 0x4000;
        let valid_84 = w(84) & 0xc000 == 0x4000;
        let valid_87 = w(87) & 0xc000 == 0x4000;
        let w82 = if valid_83 { w(82) } else { 0 };
        let w83 = if valid_83 { w(83) } else { 0 };
        let w84 = if valid_84 { w(84) } else { 0 };
        let w85 = if valid_83 { w(85) } else { 0 };
        let w87 = if valid_87 { w(87) } else { 0 };

        let lba_supported = w(49) & 0x0200 != 0;
        let lba28_sectors = u32::from(w(60)) | (u32::from(w(61)) << 16);
        let lba48_supported = w83 & 0x0400 != 0;
        let lba48_sectors = if lba48_supported {
            (0..4).fold(0u64, |acc, i| acc | (u64::from(w(100 + i)) << (16 * i)))
        } else {
            0
        };
        let capacity_sectors = if lba48_sectors != 0 {
            lba48_sectors
        } else {
            u64::from(lba28_sectors)
        };
        if capacity_sectors == 0 && !anomalies.iter().any(|a| a.starts_with("all")) {
            anomalies.push("reported capacity is zero sectors".to_string());
        }

        // Word 106: valid when bits 15:14 are 01b.
        let w106 = w(106);
        let w106_valid = w106 & 0xc000 == 0x4000;
        let mut logical_sector_size = 512u32;
        let mut physical_sector_size = 512u32;
        if w106_valid {
            if w106 & 0x1000 != 0 {
                // Words 117-118: logical sector size in 16-bit words.
                let words = u32::from(w(117)) | (u32::from(w(118)) << 16);
                match words.checked_mul(2) {
                    Some(bytes) if bytes >= 512 => logical_sector_size = bytes,
                    _ => anomalies.push(format!(
                        "word 106 claims a long logical sector but words 117-118 hold {words}"
                    )),
                }
            }
            physical_sector_size = logical_sector_size;
            if w106 & 0x2000 != 0 {
                let exp = u32::from(w106 & 0x000f);
                physical_sector_size = logical_sector_size.checked_shl(exp).unwrap_or(0);
            }
        }
        let capacity_bytes = u128::from(capacity_sectors) * u128::from(logical_sector_size);

        let rotation = match w(217) {
            0 => Rotation::NotReported,
            1 => Rotation::NonRotating,
            r @ 0x0401..=0xfffe => Rotation::Rpm(r),
            r => Rotation::Reserved(r),
        };

        let trim_supported = w(169) & 0x0001 != 0;
        let drat = w(69) & 0x4000 != 0;
        let rzat = w(69) & 0x0020 != 0;

        let wwn_supported = (w84 | w87) & 0x0100 != 0;
        let wwn = if wwn_supported {
            let v = (0..4).fold(0u64, |acc, i| (acc << 16) | u64::from(w(108 + i)));
            (v != 0).then_some(v)
        } else {
            None
        };

        let w76 = w(76);
        let sata = if w76 == 0 || w76 == 0xffff {
            None
        } else {
            let gen1 = w76 & 0x0002 != 0;
            let gen2 = w76 & 0x0004 != 0;
            let gen3 = w76 & 0x0008 != 0;
            let max_gen = if gen3 {
                Some(3)
            } else if gen2 {
                Some(2)
            } else if gen1 {
                Some(1)
            } else {
                None
            };
            let w77 = w(77);
            let cur = ((w77 >> 1) & 0x7) as u8;
            let current_gen = (w77 != 0xffff && cur != 0).then_some(cur);
            Some(SataInfo {
                max_gen,
                gen1,
                gen2,
                gen3,
                current_gen,
            })
        };

        let w80 = w(80);
        let major_version = if w80 == 0 || w80 == 0xffff {
            None
        } else {
            const NAMES: [(u16, &str); 8] = [
                (12, "ACS-5"),
                (11, "ACS-4"),
                (10, "ACS-3"),
                (9, "ACS-2"),
                (8, "ATA8-ACS"),
                (7, "ATA/ATAPI-7"),
                (6, "ATA/ATAPI-6"),
                (5, "ATA/ATAPI-5"),
            ];
            NAMES
                .iter()
                .find(|(bit, _)| w80 & (1 << bit) != 0)
                .map(|&(_, n)| n)
        };

        let smart_supported = w82 & 0x0001 != 0;
        let smart_enabled = w85 & 0x0001 != 0;
        let smart_error_log_supported = (w84 | w87) & 0x0001 != 0;
        let smart_self_test_supported = (w84 | w87) & 0x0002 != 0;
        let gpl_supported = (w84 | w87) & 0x0020 != 0;

        let w119 = w(119);
        let blocks = |v: u16| (v != 0 && v != 0xffff).then_some(v);
        let download_microcode = DownloadMicrocode {
            supported: w83 & 0x0001 != 0,
            dma_supported: w(69) & 0x0100 != 0,
            segmented_supported: w119 & 0xc000 == 0x4000 && w119 & 0x0010 != 0,
            min_blocks: blocks(w(234)),
            max_blocks: blocks(w(235)),
        };

        let w255 = w(255);
        let integrity = if w255 & 0x00ff == 0x00a5 {
            let stored = (w255 >> 8) as u8;
            let expected = 0u8.wrapping_sub(byte_sum(&b[..SECTOR - 1]));
            if stored == expected {
                Integrity::Valid { checksum: stored }
            } else {
                anomalies.push("integrity word checksum mismatch".to_string());
                Integrity::Invalid { stored, expected }
            }
        } else {
            Integrity::NotProvided {
                signature: w255 as u8,
            }
        };

        Ok(IdentifyDevice {
            model: ata_string(b, 27, 20),
            serial: ata_string(b, 10, 10),
            firmware: ata_string(b, 23, 4),
            ata_device,
            lba_supported,
            lba28_sectors,
            lba48_supported,
            lba48_sectors,
            capacity_sectors,
            logical_sector_size,
            physical_sector_size,
            capacity_bytes,
            rotation,
            trim_supported,
            drat,
            rzat,
            wwn,
            sata,
            major_version,
            smart_supported,
            smart_enabled,
            smart_error_log_supported,
            smart_self_test_supported,
            gpl_supported,
            integrity,
            download_microcode,
            anomalies,
        })
    }

    /// True for solid-state media as reported in word 217.
    pub fn is_solid_state(&self) -> bool {
        self.rotation == Rotation::NonRotating
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ata::testbuf::{put_ata_string, put_word, seal};

    /// A plausible SSD identity, built field by field from the ACS-4 word table.
    fn ssd() -> [u8; 512] {
        let mut b = [0u8; 512];
        put_word(&mut b, 0, 0x0040);
        put_ata_string(&mut b, 10, 10, "      S0METEST123");
        put_ata_string(&mut b, 23, 4, "FW01ABCD");
        put_ata_string(&mut b, 27, 20, "Example SSD 1TB");
        put_word(&mut b, 49, 0x0200);
        // 28-bit capacity saturates at 0x0FFFFFFF for large drives.
        put_word(&mut b, 60, 0xffff);
        put_word(&mut b, 61, 0x0fff);
        put_word(&mut b, 69, 0x4020); // DRAT + RZAT
        put_word(&mut b, 76, 0x000e); // Gen1..Gen3
        put_word(&mut b, 77, 0x0006); // current: Gen3
        put_word(&mut b, 80, 0x0ff0); // up to ACS-4
        put_word(&mut b, 82, 0x0001); // SMART
        put_word(&mut b, 83, 0x4400); // valid + 48-bit
        put_word(&mut b, 84, 0x4123); // valid + WWN + GPL + self-test + error log
        put_word(&mut b, 85, 0x0001); // SMART enabled
        put_word(&mut b, 87, 0x4123);
        // 1_953_525_168 sectors = 0x7470_C06B0
        let cap: u64 = 1_953_525_168;
        for i in 0..4 {
            put_word(&mut b, 100 + i, (cap >> (16 * i)) as u16);
        }
        put_word(&mut b, 106, 0x6003); // valid, 8 logical per physical
        put_word(&mut b, 108, 0x5002);
        put_word(&mut b, 109, 0x5381);
        put_word(&mut b, 110, 0x1234);
        put_word(&mut b, 111, 0x5678);
        put_word(&mut b, 169, 0x0001); // TRIM
        put_word(&mut b, 217, 0x0001); // non-rotating
        put_word(&mut b, 255, 0x00a5);
        seal(&mut b);
        b
    }

    #[test]
    fn parses_ssd_identity() {
        let id = IdentifyDevice::parse(&ssd()).unwrap();
        assert_eq!(id.model, "Example SSD 1TB");
        assert_eq!(id.serial, "S0METEST123");
        assert_eq!(id.firmware, "FW01ABCD");
        assert!(id.ata_device);
        assert!(id.lba_supported);
        assert_eq!(id.lba28_sectors, 0x0fff_ffff);
        assert!(id.lba48_supported);
        assert_eq!(id.capacity_sectors, 1_953_525_168);
        assert_eq!(id.capacity_bytes, 1_953_525_168 * 512);
        assert_eq!(id.logical_sector_size, 512);
        assert_eq!(id.physical_sector_size, 4096);
        assert_eq!(id.rotation, Rotation::NonRotating);
        assert!(id.is_solid_state());
        assert!(id.trim_supported && id.drat && id.rzat);
        assert_eq!(id.wwn, Some(0x5002_5381_1234_5678));
        let sata = id.sata.as_ref().unwrap();
        assert_eq!(sata.max_gen, Some(3));
        assert_eq!(sata.current_speed(), Some("6.0 Gb/s"));
        assert_eq!(id.major_version, Some("ACS-4"));
        assert!(id.smart_supported && id.smart_enabled);
        assert!(id.smart_self_test_supported && id.smart_error_log_supported);
        assert!(id.gpl_supported);
        assert!(matches!(id.integrity, Integrity::Valid { .. }));
        assert!(id.anomalies.is_empty(), "{:?}", id.anomalies);
    }

    #[test]
    fn hdd_rotation_and_lba28_only() {
        let mut b = [0u8; 512];
        put_ata_string(&mut b, 27, 20, "OLD DISK");
        put_word(&mut b, 49, 0x0200);
        put_word(&mut b, 60, 0x1000);
        put_word(&mut b, 61, 0x0001); // 0x11000 sectors
        put_word(&mut b, 83, 0x4000); // valid, no 48-bit
        put_word(&mut b, 100, 0xffff); // must be ignored without 48-bit support
        put_word(&mut b, 217, 7200);
        let id = IdentifyDevice::parse(&b).unwrap();
        assert!(!id.lba48_supported);
        assert_eq!(id.lba48_sectors, 0);
        assert_eq!(id.capacity_sectors, 0x11000);
        assert_eq!(id.rotation, Rotation::Rpm(7200));
        assert!(id.sata.is_none());
        assert_eq!(id.wwn, None);
        assert!(matches!(
            id.integrity,
            Integrity::NotProvided { signature: 0 }
        ));
    }

    #[test]
    fn long_logical_sectors() {
        let mut b = ssd();
        put_word(&mut b, 106, 0x5000); // valid, long logical, 1:1
        put_word(&mut b, 117, 2048); // 2048 words = 4096 bytes
        put_word(&mut b, 118, 0);
        seal(&mut b);
        let id = IdentifyDevice::parse(&b).unwrap();
        assert_eq!(id.logical_sector_size, 4096);
        assert_eq!(id.physical_sector_size, 4096);
        assert_eq!(id.capacity_bytes, 1_953_525_168u128 * 4096);
    }

    #[test]
    fn download_microcode_fields() {
        let id = IdentifyDevice::parse(&ssd()).unwrap();
        assert!(!id.download_microcode.supported);
        assert_eq!(id.download_microcode.min_blocks, None);
        let mut b = ssd();
        put_word(&mut b, 83, 0x4401); // valid, LBA48, DOWNLOAD MICROCODE
        put_word(&mut b, 69, 0x0100);
        put_word(&mut b, 119, 0x4010);
        put_word(&mut b, 234, 1);
        put_word(&mut b, 235, 0xffff);
        let d = IdentifyDevice::parse(&b).unwrap().download_microcode;
        assert!(d.supported && d.dma_supported && d.segmented_supported);
        assert_eq!((d.min_blocks, d.max_blocks), (Some(1), None));
        put_word(&mut b, 119, 0x0010); // bits 15:14 not 01b
        assert!(
            !IdentifyDevice::parse(&b)
                .unwrap()
                .download_microcode
                .segmented_supported
        );
    }

    #[test]
    fn bad_checksum_is_reported() {
        let mut b = ssd();
        b[0] ^= 0x01;
        let id = IdentifyDevice::parse(&b).unwrap();
        assert!(matches!(id.integrity, Integrity::Invalid { .. }));
        assert!(id.anomalies.iter().any(|a| a.contains("checksum")));
    }

    #[test]
    fn invalid_word_83_ignores_feature_bits() {
        let mut b = ssd();
        put_word(&mut b, 83, 0x0400); // bits 15:14 not 01b
        seal(&mut b);
        let id = IdentifyDevice::parse(&b).unwrap();
        assert!(!id.lba48_supported);
        assert!(!id.smart_supported);
        assert_eq!(id.capacity_sectors, 0x0fff_ffff);
    }

    #[test]
    fn all_zero_and_all_ones_are_anomalies() {
        let z = IdentifyDevice::parse(&[0u8; 512]).unwrap();
        assert!(z.anomalies.iter().any(|a| a.contains("zero")));
        assert_eq!(z.model, "");
        let f = IdentifyDevice::parse(&[0xffu8; 512]).unwrap();
        assert!(f.anomalies.iter().any(|a| a.contains("FFh")));
        assert!(!f.ata_device);
        assert!(matches!(f.rotation, Rotation::Reserved(0xffff)));
    }

    #[test]
    fn non_ascii_identity_is_escaped() {
        let mut b = ssd();
        b[27 * 2] = 0x01; // low byte of word 27 = second character
        let id = IdentifyDevice::parse(&b).unwrap();
        assert!(id.model.starts_with("E\\x01"), "{}", id.model);
    }

    #[test]
    fn short_buffer_is_an_error() {
        assert!(matches!(
            IdentifyDevice::parse(&[0u8; 511]),
            Err(ParseError::TooShort { need: 512, .. })
        ));
        assert!(IdentifyDevice::parse(&[]).is_err());
    }

    #[test]
    fn oversized_buffer_uses_first_sector() {
        let mut big = vec![0u8; 1024];
        big[..512].copy_from_slice(&ssd());
        let id = IdentifyDevice::parse(&big).unwrap();
        assert_eq!(id.model, "Example SSD 1TB");
        assert!(matches!(id.integrity, Integrity::Valid { .. }));
    }
}
