// SPDX-License-Identifier: GPL-3.0-or-later
//! Sequential-access (tape) data: READ BLOCK LIMITS, the MODE SENSE (6)
//! header with its block descriptor and the Data Compression page, REPORT
//! DENSITY SUPPORT, READ POSITION and READ ATTRIBUTE (medium auxiliary
//! memory).
//!
//! Provenance: SSC-3 (T10/1611-D revision 05) 7.6 READ BLOCK LIMITS (Table
//! 30: byte 0 GRANULARITY (4-0), bytes 1-3 MAXIMUM BLOCK LENGTH LIMIT, bytes
//! 4-5 MINIMUM BLOCK LENGTH LIMIT); 8.3 mode parameters: the device-specific
//! byte of the mode parameter header (WP (7), BUFFERED MODE (6-4), SPEED
//! (3-0)), the block descriptor (DENSITY CODE, NUMBER OF BLOCKS, BLOCK LENGTH;
//! length 0 = variable) and 8.3.2 Data Compression page (0Fh: DCE, DCC, DDE,
//! RED, COMPRESSION/DECOMPRESSION ALGORITHM); 6.7 REPORT DENSITY SUPPORT
//! (density support data block descriptor of Table 26, 52 bytes: PRIMARY and
//! SECONDARY DENSITY CODE, WRTOK/DUP/DEFLT, BITS PER MM, MEDIA WIDTH, TRACKS,
//! CAPACITY in megabytes, ASSIGNING ORGANIZATION, DENSITY NAME, DESCRIPTION);
//! 7.7 READ POSITION short form (Table 34: BOP, EOP, LOCU, BYCU, LOLU, PERR,
//! BPEW; PARTITION NUMBER; FIRST/LAST LOGICAL OBJECT LOCATION; objects and
//! bytes in the buffer); SPC-4 (r37a) 6.16 READ ATTRIBUTE and 7.4 attribute
//! format (bytes 0-1 ATTRIBUTE IDENTIFIER, byte 2 READ ONLY (7) and FORMAT
//! (1-0: binary, ASCII, text), bytes 3-4 ATTRIBUTE LENGTH) with the device,
//! medium and host type attribute identifiers of Tables 333-337 (for example
//! 0003h LOAD COUNT, 0220h-0223h TOTAL MBYTES WRITTEN/READ, 0400h MEDIUM
//! MANUFACTURER, 0401h MEDIUM SERIAL NUMBER, 0406h MEDIUM MANUFACTURE DATE,
//! 0800h-0806h application and barcode attributes). The LTO density codes
//! (40h LTO-1, 42h LTO-2, 44h LTO-3, 46h LTO-4, 58h LTO-5, 5Ah LTO-6, 5Ch
//! LTO-7, 5Dh LTO-M8, 5Eh LTO-8, 60h LTO-9) are those the public SSC density
//! code registry and the drives' REPORT DENSITY SUPPORT list.

use serde::Serialize;

use super::{ascii, be, be16, be32, hex};
use crate::parse::{need, ParseError};

/// READ BLOCK LIMITS data (6 bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockLimits {
    /// Block lengths must be a multiple of 2^granularity.
    pub granularity: u8,
    pub max_block_len: u32,
    pub min_block_len: u16,
}

impl BlockLimits {
    pub fn parse(b: &[u8]) -> Result<BlockLimits, ParseError> {
        need("READ BLOCK LIMITS data", b, 6)?;
        Ok(BlockLimits {
            granularity: b[0] & 0x1f,
            max_block_len: be(b, 1, 3) as u32,
            min_block_len: be16(b, 4),
        })
    }
}

/// Name of a density code (LTO and a few common older formats).
pub fn density_name(code: u8) -> Option<&'static str> {
    Some(match code {
        0x00 => "default",
        0x13 => "DDS (DAT-60m)",
        0x24 => "DDS-2",
        0x25 => "DDS-3",
        0x26 => "DDS-4",
        0x30 => "AIT-1",
        0x40 => "LTO-1",
        0x42 => "LTO-2",
        0x44 => "LTO-3",
        0x46 => "LTO-4",
        0x47 => "DAT-72",
        0x58 => "LTO-5",
        0x5a => "LTO-6",
        0x5c => "LTO-7",
        0x5d => "LTO-7 type M (M8)",
        0x5e => "LTO-8",
        0x60 => "LTO-9",
        0x7f => "no change",
        _ => return None,
    })
}

/// MODE SENSE (6) data of a tape drive: the header, the first block
/// descriptor and, when present, the Data Compression page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TapeMode {
    pub medium_type: u8,
    pub write_protected: bool,
    pub buffered_mode: u8,
    pub speed: u8,
    pub density_code: Option<u8>,
    pub density_name: Option<&'static str>,
    /// Fixed block length; 0 means variable-length blocks.
    pub block_len: Option<u32>,
    pub compression: Option<Compression>,
}

/// Data Compression mode page (0Fh).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Compression {
    /// Data compression enabled for writing (DCE).
    pub enabled: bool,
    /// The drive can compress (DCC).
    pub capable: bool,
    /// Decompression enabled for reading (DDE).
    pub decompression: bool,
    pub algorithm: u32,
    pub decompression_algorithm: u32,
}

impl TapeMode {
    pub fn parse(b: &[u8]) -> Result<TapeMode, ParseError> {
        need("MODE SENSE (6) data", b, 4)?;
        let end = (usize::from(b[0]) + 1).min(b.len());
        let bd_len = usize::from(b[3]);
        let (density_code, block_len) = if bd_len >= 8 && 4 + 8 <= end {
            (Some(b[4]), Some(be(b, 9, 3) as u32))
        } else {
            (None, None)
        };
        let mut compression = None;
        let mut o = 4 + bd_len;
        while o + 2 <= end {
            let code = b[o] & 0x3f;
            let len = usize::from(b[o + 1]);
            if code == 0x0f && o + 16 <= end && len >= 14 {
                compression = Some(Compression {
                    enabled: b[o + 2] & 0x80 != 0,
                    capable: b[o + 2] & 0x40 != 0,
                    decompression: b[o + 3] & 0x80 != 0,
                    algorithm: be32(b, o + 4),
                    decompression_algorithm: be32(b, o + 8),
                });
            }
            o += 2 + len;
        }
        Ok(TapeMode {
            medium_type: b[1],
            write_protected: b[2] & 0x80 != 0,
            buffered_mode: (b[2] >> 4) & 0x07,
            speed: b[2] & 0x0f,
            density_code,
            density_name: density_code.and_then(density_name),
            block_len,
            compression,
        })
    }
}

/// One REPORT DENSITY SUPPORT descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Density {
    pub primary_code: u8,
    pub secondary_code: u8,
    /// The drive can write this density.
    pub writable: bool,
    pub default: bool,
    pub bits_per_mm: u32,
    /// Media width, tenths of a millimetre.
    pub width_tenths_mm: u16,
    pub tracks: u16,
    pub capacity_mb: u32,
    pub organization: String,
    pub name: String,
    pub description: String,
}

/// REPORT DENSITY SUPPORT data (density support data block descriptors).
pub fn densities(b: &[u8]) -> Result<Vec<Density>, ParseError> {
    need("REPORT DENSITY SUPPORT data", b, 4)?;
    let end = (2 + usize::from(be16(b, 0))).min(b.len());
    let mut out = Vec::new();
    let mut o = 4;
    while o + 52 <= end {
        let d = &b[o..o + 52];
        out.push(Density {
            primary_code: d[0],
            secondary_code: d[1],
            writable: d[2] & 0x80 != 0,
            default: d[2] & 0x20 != 0,
            bits_per_mm: be(d, 5, 3) as u32,
            width_tenths_mm: be16(d, 8),
            tracks: be16(d, 10),
            capacity_mb: be32(d, 12),
            organization: ascii(d, 16, 8),
            name: ascii(d, 24, 8),
            description: ascii(d, 32, 20),
        });
        o += 52;
    }
    Ok(out)
}

/// READ POSITION short form data (20 bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Position {
    pub beginning_of_partition: bool,
    pub end_of_partition: bool,
    /// The position is not known (LOCU).
    pub unknown: bool,
    pub partition: u8,
    /// Logical object (block) number, when known.
    pub block: Option<u32>,
    pub last_block: Option<u32>,
    pub objects_in_buffer: Option<u32>,
    pub bytes_in_buffer: Option<u32>,
    /// Beyond the programmable early warning (BPEW).
    pub early_warning: bool,
}

impl Position {
    pub fn parse(b: &[u8]) -> Result<Position, ParseError> {
        need("READ POSITION data", b, 20)?;
        let unknown = b[0] & 0x04 != 0; // LOLU: logical object location unknown
        let bycu = b[0] & 0x10 != 0;
        let locu = b[0] & 0x20 != 0;
        Ok(Position {
            beginning_of_partition: b[0] & 0x80 != 0,
            end_of_partition: b[0] & 0x40 != 0,
            unknown,
            partition: b[1],
            block: (!unknown).then(|| be32(b, 4)),
            last_block: (!unknown).then(|| be32(b, 8)),
            objects_in_buffer: (!locu).then(|| be(b, 13, 3) as u32),
            bytes_in_buffer: (!bycu).then(|| be32(b, 16)),
            early_warning: b[0] & 0x01 != 0,
        })
    }
}

/// One medium auxiliary memory attribute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Attribute {
    pub id: u16,
    pub name: &'static str,
    pub read_only: bool,
    /// Text for ASCII/text attributes, decimal for binary ones of up to 8
    /// bytes, hex otherwise.
    pub value: String,
}

/// Name of an attribute identifier (SPC-4 Tables 333, 335, 337).
pub fn attribute_name(id: u16) -> &'static str {
    match id {
        0x0000 => "remaining capacity in partition (MiB)",
        0x0001 => "maximum capacity in partition (MiB)",
        0x0002 => "TapeAlert flags",
        0x0003 => "load count",
        0x0004 => "MAM space remaining",
        0x0005 => "assigning organization",
        0x0006 => "formatted density code",
        0x0007 => "initialization count",
        0x0008 => "volume identifier",
        0x0009 => "volume change reference",
        0x020a => "device at last load",
        0x020b => "device at load -1",
        0x020c => "device at load -2",
        0x020d => "device at load -3",
        0x0220 => "total MiB written in medium life",
        0x0221 => "total MiB read in medium life",
        0x0222 => "total MiB written in current/last load",
        0x0223 => "total MiB read in current/last load",
        0x0224 => "logical position of first encrypted block",
        0x0225 => "logical position of first unencrypted block after first encrypted block",
        0x0340 => "medium usage history",
        0x0341 => "partition usage history",
        0x0400 => "medium manufacturer",
        0x0401 => "medium serial number",
        0x0402 => "medium length (m)",
        0x0403 => "medium width (0.1 mm)",
        0x0404 => "assigning organization",
        0x0405 => "medium density code",
        0x0406 => "medium manufacture date",
        0x0407 => "MAM capacity",
        0x0408 => "medium type",
        0x0409 => "medium type information",
        0x040a => "numeric medium serial number",
        0x0800 => "application vendor",
        0x0801 => "application name",
        0x0802 => "application version",
        0x0803 => "user medium text label",
        0x0804 => "date and time last written",
        0x0805 => "text localization identifier",
        0x0806 => "barcode",
        0x0807 => "owning host textual name",
        0x0808 => "media pool",
        0x080b => "application format version",
        0x080c => "volume coherency information",
        _ => "other",
    }
}

/// READ ATTRIBUTE (ATTRIBUTE VALUES service action) data.
pub fn attributes(b: &[u8]) -> Result<Vec<Attribute>, ParseError> {
    need("READ ATTRIBUTE data", b, 4)?;
    let end = (4usize.saturating_add(be32(b, 0) as usize)).min(b.len());
    let mut out = Vec::new();
    let mut o = 4;
    while o + 5 <= end {
        let id = be16(b, o);
        let format = b[o + 2] & 0x03;
        let len = usize::from(be16(b, o + 3));
        let Some(v) = b.get(o + 5..o + 5 + len).filter(|_| o + 5 + len <= end) else {
            break;
        };
        let value = match format {
            1 | 2 => ascii(v, 0, v.len()),
            _ if v.len() <= 8 => be(v, 0, v.len()).to_string(),
            _ if id == 0x020a || (0x020b..=0x020d).contains(&id) => ascii(v, 0, v.len()),
            _ => hex(v),
        };
        out.push(Attribute {
            id,
            name: attribute_name(id),
            read_only: b[o + 2] & 0x80 != 0,
            value,
        });
        o += 5 + len;
    }
    Ok(out)
}

/// The medium serial number, manufacturer and load count, when present.
pub fn attribute(attrs: &[Attribute], id: u16) -> Option<&str> {
    attrs.iter().find(|a| a.id == id).map(|a| a.value.as_str())
}

/// Builds READ ATTRIBUTE data from `(id, format, value)`, for simulated
/// devices and tests.
pub fn build_attributes(attrs: &[(u16, u8, &[u8])]) -> Vec<u8> {
    let mut b = vec![0u8; 4];
    for (id, f, v) in attrs {
        b.extend_from_slice(&id.to_be_bytes());
        b.push(0x80 | (f & 3));
        b.extend_from_slice(&(v.len() as u16).to_be_bytes());
        b.extend_from_slice(v);
    }
    let n = (b.len() - 4) as u32;
    b[..4].copy_from_slice(&n.to_be_bytes());
    b
}

/// Tape medium totals in bytes from attributes 0220h/0221h (MiB).
pub fn lifetime_bytes(attrs: &[Attribute]) -> (Option<u64>, Option<u64>) {
    let mib = |id| {
        attribute(attrs, id)
            .and_then(|v| v.parse::<u64>().ok())
            .map(|m| m.saturating_mul(1 << 20))
    };
    (mib(0x0220), mib(0x0221))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::fuzz;

    fn mode() -> Vec<u8> {
        let mut b = vec![0u8; 4 + 8 + 16];
        b[0] = (b.len() - 1) as u8;
        b[2] = 0x10;
        b[3] = 8;
        b[4] = 0x46;
        b[9..12].copy_from_slice(&[0, 0x02, 0]); // 512-byte fixed blocks
        b[12] = 0x0f;
        b[13] = 14;
        b[14] = 0xc0;
        b[15] = 0x80;
        b[16..20].copy_from_slice(&1u32.to_be_bytes());
        b
    }

    fn density_data() -> Vec<u8> {
        let mut d = vec![0u8; 52];
        d[0] = 0x42;
        d[1] = 0x42;
        d[2] = 0xa0;
        d[8..10].copy_from_slice(&127u16.to_be_bytes());
        d[10..12].copy_from_slice(&512u16.to_be_bytes());
        d[12..16].copy_from_slice(&200_000u32.to_be_bytes());
        d[16..24].copy_from_slice(b"LTO-CVE ");
        d[24..32].copy_from_slice(b"U-28    ");
        d[32..52].copy_from_slice(b"Ultrium 2/8T        ");
        let mut b = vec![0u8; 4];
        b.extend(&d);
        let n = (b.len() - 2) as u16;
        b[..2].copy_from_slice(&n.to_be_bytes());
        b
    }

    fn attr_data() -> Vec<u8> {
        build_attributes(&[
            (0x0003, 0, &[0, 0, 0, 0, 0, 0, 0, 42]),
            (0x0220, 0, &100u64.to_be_bytes()),
            (0x0400, 1, b"FUJIFILM"),
            (0x0401, 1, b"HA1234567               "),
            (0x0406, 1, b"20080315"),
            (0x0340, 0, &[1u8; 12]),
        ])
    }

    #[test]
    fn tape_data() {
        let l = BlockLimits::parse(&[0, 0x04, 0, 0, 0, 1]).unwrap();
        assert_eq!((l.max_block_len, l.min_block_len), (0x40000, 1));
        let m = TapeMode::parse(&mode()).unwrap();
        assert_eq!(m.density_name, Some("LTO-4"));
        assert_eq!(m.block_len, Some(512));
        assert_eq!(m.buffered_mode, 1);
        let c = m.compression.unwrap();
        assert!(c.enabled && c.capable && c.decompression);
        let d = densities(&density_data()).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].name, "U-28");
        assert!(d[0].writable && d[0].default);
        assert_eq!(d[0].capacity_mb, 200_000);
        let mut p = [0u8; 20];
        p[0] = 0x80;
        p[4..8].copy_from_slice(&7u32.to_be_bytes());
        let pos = Position::parse(&p).unwrap();
        assert!(pos.beginning_of_partition);
        assert_eq!(pos.block, Some(7));
        p[0] = 0x04;
        assert_eq!(Position::parse(&p).unwrap().block, None);
        let a = attributes(&attr_data()).unwrap();
        assert_eq!(attribute(&a, 0x0003), Some("42"));
        assert_eq!(attribute(&a, 0x0401), Some("HA1234567"));
        assert_eq!(
            attribute(&a, 0x0340).unwrap().len(),
            24,
            "long binary as hex"
        );
        assert_eq!(lifetime_bytes(&a).0, Some(100 << 20));
    }

    #[test]
    fn survives_fuzzing() {
        let mut all = |x: &[u8]| {
            let _ = BlockLimits::parse(x);
            let _ = TapeMode::parse(x);
            let _ = densities(x);
            let _ = Position::parse(x);
            let _ = attributes(x);
        };
        fuzz::run(&mode(), 200, &mut all);
        fuzz::run(&density_data(), 200, &mut all);
        fuzz::run(&attr_data(), 300, &mut all);
    }
}
