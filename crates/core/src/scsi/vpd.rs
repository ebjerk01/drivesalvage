// SPDX-License-Identifier: GPL-3.0-or-later
//! Vital product data pages.
//!
//! Provenance: SPC-4 (T10/BSR INCITS 513 r37a) 7.8.1 VPD page header (byte 0
//! PERIPHERAL QUALIFIER/DEVICE TYPE, byte 1 PAGE CODE, bytes 2-3 PAGE LENGTH),
//! 7.8.16 Supported VPD Pages (00h), 7.8.17 Unit Serial Number (80h), 7.8.6
//! Device Identification (83h) with the designation descriptor of Table 589
//! (byte 0 PROTOCOL IDENTIFIER (7-4) and CODE SET (3-0), byte 1 PIV (7),
//! ASSOCIATION (5-4) and DESIGNATOR TYPE (3-0), byte 3 DESIGNATOR LENGTH) and
//! the designator types of Table 592; SBC-3 (T10/BSR INCITS 514 r35) 6.6.4
//! Block Limits (B0h, Table 199) and 6.6.2 Block Device Characteristics (B1h,
//! Table 196: MEDIUM ROTATION RATE, PRODUCT TYPE, NOMINAL FORM FACTOR); SAT-3
//! 12.4.2 ATA Information (89h, Table 162: SAT VENDOR/PRODUCT IDENTIFICATION,
//! SAT PRODUCT REVISION LEVEL, the ATA device signature, COMMAND CODE, and the
//! 512 bytes of IDENTIFY (PACKET) DEVICE data at byte 60).

use serde::Serialize;

use super::{ascii, be16, be32, be64, hex};
use crate::ata::IdentifyDevice;
use crate::parse::{need, ParseError};

/// VPD page codes this suite reads.
pub const SUPPORTED_PAGES: u8 = 0x00;
pub const UNIT_SERIAL: u8 = 0x80;
pub const DEVICE_ID: u8 = 0x83;
pub const ATA_INFORMATION: u8 = 0x89;
pub const BLOCK_LIMITS: u8 = 0xb0;
pub const BLOCK_CHARACTERISTICS: u8 = 0xb1;
/// Length of the ATA Information page (SAT-3: page length 0238h + 4).
pub const ATA_INFORMATION_LEN: usize = 572;

/// The payload of a VPD page after its 4-byte header, checked against the
/// expected page code and clamped to both the buffer and PAGE LENGTH.
pub fn payload<'a>(what: &'static str, b: &'a [u8], page: u8) -> Result<&'a [u8], ParseError> {
    need(what, b, 4)?;
    if b[1] != page {
        return Err(ParseError::Invalid {
            what,
            detail: format!("page code {:02x}h, expected {page:02x}h", b[1]),
        });
    }
    let len = usize::from(be16(b, 2));
    Ok(&b[4..(4 + len).min(b.len())])
}

/// Supported VPD Pages (00h): the page codes.
pub fn supported_pages(b: &[u8]) -> Result<Vec<u8>, ParseError> {
    Ok(payload("Supported VPD Pages", b, SUPPORTED_PAGES)?.to_vec())
}

/// Unit Serial Number (80h), trimmed; `None` when empty or blank.
pub fn unit_serial(b: &[u8]) -> Result<Option<String>, ParseError> {
    let p = payload("Unit Serial Number", b, UNIT_SERIAL)?;
    let s = ascii(p, 0, p.len());
    Ok((!s.is_empty()).then_some(s))
}

/// One designation descriptor of the Device Identification page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Designator {
    /// "logical unit", "target port" or "target device".
    pub association: &'static str,
    /// "NAA", "EUI-64", "T10 vendor ID", ...
    pub kind: &'static str,
    pub designator_type: u8,
    /// Protocol identifier when PIV is set (SPC-4 Table 589; 6 = SAS, 1 =
    /// SPI, 0 = Fibre Channel, ...).
    pub protocol: Option<&'static str>,
    /// The value as text: `naa.<hex>`, `eui.<hex>`, ASCII strings as they are,
    /// port numbers in decimal, anything else hex.
    pub value: String,
}

fn protocol_name(p: u8) -> &'static str {
    match p {
        0x0 => "Fibre Channel",
        0x1 => "parallel SCSI",
        0x2 => "SSA",
        0x3 => "IEEE 1394",
        0x4 => "SCSI RDMA",
        0x5 => "iSCSI",
        0x6 => "SAS",
        0x7 => "ADT",
        0x8 => "ATA/ATAPI",
        0x9 => "UAS",
        0xa => "SOP",
        0xb => "PCIe",
        _ => "other",
    }
}

/// Device Identification (83h).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeviceIdentification {
    pub designators: Vec<Designator>,
}

impl DeviceIdentification {
    pub fn parse(b: &[u8]) -> Result<DeviceIdentification, ParseError> {
        let p = payload("Device Identification", b, DEVICE_ID)?;
        let mut designators = Vec::new();
        let mut o = 0;
        while o + 4 <= p.len() {
            let len = usize::from(p[o + 3]);
            let Some(v) = p.get(o + 4..o + 4 + len) else {
                break;
            };
            let code_set = p[o] & 0x0f;
            let piv = p[o + 1] & 0x80 != 0;
            let assoc = (p[o + 1] >> 4) & 0x03;
            let t = p[o + 1] & 0x0f;
            let text = || {
                if matches!(code_set, 2 | 3) {
                    ascii(v, 0, v.len())
                } else {
                    hex(v)
                }
            };
            let (kind, value) = match t {
                0x0 => ("vendor specific", text()),
                0x1 => ("T10 vendor ID", text()),
                0x2 => ("EUI-64", format!("eui.{}", hex(v))),
                0x3 => ("NAA", format!("naa.{}", hex(v))),
                0x4 => ("relative target port", be16(v, 2).to_string()),
                0x5 => ("target port group", be16(v, 2).to_string()),
                0x6 => ("logical unit group", be16(v, 2).to_string()),
                0x7 => ("MD5 logical unit identifier", hex(v)),
                0x8 => ("SCSI name string", text()),
                0x9 => ("protocol specific port identifier", hex(v)),
                0xa => ("UUID", hex(v)),
                _ => ("reserved", hex(v)),
            };
            designators.push(Designator {
                association: match assoc {
                    0 => "logical unit",
                    1 => "target port",
                    2 => "target device",
                    _ => "reserved",
                },
                kind,
                designator_type: t,
                protocol: (piv && assoc != 0).then(|| protocol_name(p[o] >> 4)),
                value,
            });
            o += 4 + len;
        }
        Ok(DeviceIdentification { designators })
    }

    /// The logical unit's world wide name: its first NAA designator, else its
    /// first EUI-64 or SCSI name string.
    pub fn lu_name(&self) -> Option<&str> {
        let lu = |t: u8| {
            self.designators
                .iter()
                .find(|d| d.association == "logical unit" && d.designator_type == t)
                .map(|d| d.value.as_str())
        };
        lu(3).or_else(|| lu(2)).or_else(|| lu(8))
    }

    /// Stable designators of the logical unit (NAA, EUI-64, SCSI name, UUID,
    /// T10 vendor ID), as `kind:value`, for recognising the same unit again.
    pub fn lu_identity(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .designators
            .iter()
            .filter(|d| d.association == "logical unit")
            .filter(|d| matches!(d.designator_type, 1 | 2 | 3 | 8 | 0xa))
            .map(|d| format!("{}:{}", d.kind, d.value))
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// Target port identifiers (SAS addresses and the like).
    pub fn target_ports(&self) -> Vec<&Designator> {
        self.designators
            .iter()
            .filter(|d| d.association == "target port")
            .collect()
    }
}

/// Block Limits (B0h). Zero means "not reported" for every field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockLimits {
    pub max_compare_and_write: u8,
    pub optimal_transfer_granularity: u16,
    pub max_transfer_blocks: u32,
    pub optimal_transfer_blocks: u32,
    pub max_prefetch_blocks: u32,
    pub max_unmap_lba_count: u32,
    pub max_unmap_descriptors: u32,
    pub optimal_unmap_granularity: u32,
    pub max_write_same_blocks: u64,
}

impl BlockLimits {
    pub fn parse(b: &[u8]) -> Result<BlockLimits, ParseError> {
        let p = payload("Block Limits", b, BLOCK_LIMITS)?;
        // Offsets below are within the payload (page byte - 4).
        Ok(BlockLimits {
            max_compare_and_write: p.get(1).copied().unwrap_or(0),
            optimal_transfer_granularity: be16(p, 2),
            max_transfer_blocks: be32(p, 4),
            optimal_transfer_blocks: be32(p, 8),
            max_prefetch_blocks: be32(p, 12),
            max_unmap_lba_count: be32(p, 16),
            max_unmap_descriptors: be32(p, 20),
            optimal_unmap_granularity: be32(p, 24),
            max_write_same_blocks: be64(p, 32),
        })
    }
}

/// Block Device Characteristics (B1h).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockCharacteristics {
    /// 0 not reported, 1 non-rotating (solid state), else revolutions per
    /// minute.
    pub rotation_rate: u16,
    pub rotation: String,
    pub product_type: u8,
    pub form_factor: &'static str,
    /// ZONED field: 0 not reported, 1 host aware, 2 device managed.
    pub zoned: u8,
}

impl BlockCharacteristics {
    pub fn parse(b: &[u8]) -> Result<BlockCharacteristics, ParseError> {
        let p = payload("Block Device Characteristics", b, BLOCK_CHARACTERISTICS)?;
        need("Block Device Characteristics", p, 4)?;
        let rate = be16(p, 0);
        Ok(BlockCharacteristics {
            rotation_rate: rate,
            rotation: match rate {
                0 => "not reported".into(),
                1 => "non-rotating (solid state)".into(),
                0x0401..=0xfffe => format!("{rate} rpm"),
                _ => "reserved value".into(),
            },
            product_type: p[2],
            form_factor: match p[3] & 0x0f {
                0 => "not reported",
                1 => "5.25 inch",
                2 => "3.5 inch",
                3 => "2.5 inch",
                4 => "1.8 inch",
                5 => "less than 1.8 inch",
                _ => "reserved",
            },
            zoned: p.get(4).map_or(0, |z| (z >> 4) & 0x03),
        })
    }
}

/// ATA Information (89h): the SAT layer and the ATA device behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AtaInformation {
    pub sat_vendor: String,
    pub sat_product: String,
    pub sat_revision: String,
    /// COMMAND CODE: ECh (IDENTIFY DEVICE), A1h (IDENTIFY PACKET DEVICE) or
    /// 0 (no data).
    pub command_code: u8,
    /// The IDENTIFY data the SATL keeps, decoded.
    pub identify: Option<IdentifyDevice>,
}

impl AtaInformation {
    pub fn parse(b: &[u8]) -> Result<AtaInformation, ParseError> {
        let p = payload("ATA Information", b, ATA_INFORMATION)?;
        need("ATA Information", p, 32)?;
        // Page bytes 8.., payload bytes 4..
        let command_code = p.get(52).copied().unwrap_or(0);
        let identify = match p.get(56..56 + 512) {
            Some(id) if command_code == 0xec && id.iter().any(|&x| x != 0) => {
                IdentifyDevice::parse(id).ok()
            }
            _ => None,
        };
        Ok(AtaInformation {
            sat_vendor: ascii(p, 4, 8),
            sat_product: ascii(p, 12, 16),
            sat_revision: ascii(p, 28, 4),
            command_code,
            identify,
        })
    }
}

/// Builds a VPD page with `payload`, for simulated devices and tests.
pub fn build(pdt: u8, page: u8, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![pdt & 0x1f, page];
    b.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    b.extend_from_slice(payload);
    b
}

/// A Device Identification designator for [`build`]: code set, association,
/// type and value.
pub fn designator(code_set: u8, assoc: u8, t: u8, v: &[u8]) -> Vec<u8> {
    let mut d = vec![
        code_set & 0x0f,
        ((assoc & 3) << 4) | (t & 0x0f),
        0,
        v.len() as u8,
    ];
    d.extend_from_slice(v);
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::fuzz;

    fn devid() -> Vec<u8> {
        let mut p = designator(1, 0, 3, &[0x53, 0x33, 0x33, 0x33, 0x01, 0x02, 0x03, 0x04]);
        p.extend(designator(2, 0, 1, b"Linux   scsi_debug      2000"));
        let mut port = designator(1, 1, 3, &[0x52, 0x22, 0x22, 0x20, 0, 0, 0, 1]);
        port[0] |= 0x60;
        port[1] |= 0x80;
        p.extend(port);
        p.extend(designator(1, 1, 4, &[0, 0, 0, 1]));
        build(0, DEVICE_ID, &p)
    }

    #[test]
    fn pages() {
        assert_eq!(
            supported_pages(&build(0, 0, &[0, 0x80, 0x83, 0xb0])).unwrap(),
            vec![0, 0x80, 0x83, 0xb0]
        );
        assert_eq!(
            unit_serial(&build(0, 0x80, b"  3KT0ABCD   "))
                .unwrap()
                .as_deref(),
            Some("3KT0ABCD")
        );
        assert_eq!(unit_serial(&build(0, 0x80, b"    ")).unwrap(), None);
        assert!(unit_serial(&build(0, 0x83, b"x")).is_err());
        let id = DeviceIdentification::parse(&devid()).unwrap();
        assert_eq!(id.designators.len(), 4);
        assert_eq!(id.lu_name(), Some("naa.5333333301020304"));
        assert_eq!(id.target_ports().len(), 2);
        assert_eq!(id.target_ports()[0].protocol, Some("SAS"));
        assert_eq!(id.target_ports()[1].value, "1");
        assert_eq!(
            id.lu_identity(),
            vec![
                "NAA:naa.5333333301020304".to_string(),
                "T10 vendor ID:Linux   scsi_debug      2000".to_string()
            ]
        );
        let mut bl = vec![0u8; 0x3c];
        bl[4..8].copy_from_slice(&0xffffu32.to_be_bytes());
        bl[8..12].copy_from_slice(&1024u32.to_be_bytes());
        let l = BlockLimits::parse(&build(0, 0xb0, &bl)).unwrap();
        assert_eq!(
            (l.max_transfer_blocks, l.optimal_transfer_blocks),
            (0xffff, 1024)
        );
        let c = BlockCharacteristics::parse(&build(0, 0xb1, &[0x1c, 0x20, 0, 2, 0, 0])).unwrap();
        assert_eq!(c.rotation, "7200 rpm");
        assert_eq!(c.form_factor, "3.5 inch");
        let s = BlockCharacteristics::parse(&build(0, 0xb1, &[0, 1, 0, 3])).unwrap();
        assert!(s.rotation.contains("solid"));
    }

    #[test]
    fn ata_information() {
        let mut p = vec![0u8; ATA_INFORMATION_LEN - 4];
        p[4..12].copy_from_slice(b"linux   ");
        p[12..28].copy_from_slice(b"libata          ");
        p[28..32].copy_from_slice(b"3.00");
        p[52] = 0xec;
        // IDENTIFY: word 27.. model "ABCD" (byte-swapped words).
        let id = &mut p[56..56 + 512];
        id[54..58].copy_from_slice(b"BADC");
        for b in &mut id[58..94] {
            *b = b' ';
        }
        let a = AtaInformation::parse(&build(0, 0x89, &p)).unwrap();
        assert_eq!(a.sat_vendor, "linux");
        assert_eq!(a.sat_product, "libata");
        assert_eq!(a.identify.unwrap().model, "ABCD");
        // Without IDENTIFY data.
        let a = AtaInformation::parse(&build(0, 0x89, &p[..40])).unwrap();
        assert!(a.identify.is_none());
    }

    #[test]
    fn survives_fuzzing() {
        let mut all = |x: &[u8]| {
            let _ = supported_pages(x);
            let _ = unit_serial(x);
            let _ = DeviceIdentification::parse(x);
            let _ = BlockLimits::parse(x);
            let _ = BlockCharacteristics::parse(x);
            let _ = AtaInformation::parse(x);
        };
        fuzz::run(&devid(), 300, &mut all);
        fuzz::run(&build(0, 0xb1, &[0, 1, 0, 3, 0, 0]), 100, &mut all);
        let mut p = vec![0x20u8; ATA_INFORMATION_LEN - 4];
        p[52] = 0xec;
        fuzz::run(&build(0, 0x89, &p), 50, &mut all);
    }
}
