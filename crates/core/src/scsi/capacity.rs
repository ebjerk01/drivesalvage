// SPDX-License-Identifier: GPL-3.0-or-later
//! READ CAPACITY (10) and (16) parameter data.
//!
//! Provenance: SBC-3 (T10/BSR INCITS 514 r35) 5.16.2 READ CAPACITY (10)
//! parameter data (bytes 0-3 RETURNED LOGICAL BLOCK ADDRESS, FFFFFFFFh when
//! the capacity needs READ CAPACITY (16); bytes 4-7 LOGICAL BLOCK LENGTH IN
//! BYTES) and 5.17.2 READ CAPACITY (16) parameter data, Table 66: bytes 0-7
//! RETURNED LOGICAL BLOCK ADDRESS, 8-11 LOGICAL BLOCK LENGTH IN BYTES, byte 12
//! P_TYPE (3-1) and PROT_EN (0), byte 13 P_I_EXPONENT (7-4) and LOGICAL
//! BLOCKS PER PHYSICAL BLOCK EXPONENT (3-0), bytes 14-15 LBPME (bit 15),
//! LBPRZ (bit 14) and LOWEST ALIGNED LOGICAL BLOCK ADDRESS (13-0); protection
//! types from SBC-3 4.22.2 (P_TYPE 0: type 1, 1: type 2, 2: type 3).

use serde::Serialize;

use super::{be16, be32, be64};
use crate::parse::{need, ParseError};

/// The capacity of a block device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Capacity {
    /// Which command it came from: 10 or 16.
    pub source: u8,
    /// Number of logical blocks (returned LBA + 1).
    pub blocks: u64,
    pub block_len: u32,
    /// `blocks` x `block_len`.
    pub bytes: u128,
    /// READ CAPACITY (10) said the capacity needs READ CAPACITY (16).
    pub needs_16: bool,
    /// Protection information (READ CAPACITY (16) only).
    pub protection: Option<Protection>,
    /// Logical blocks per physical block (2^exponent); 16 only.
    pub logical_per_physical: Option<u32>,
    /// Physical block size in bytes, when known.
    pub physical_block_len: Option<u64>,
    pub lowest_aligned_lba: Option<u16>,
    /// Logical block provisioning management enabled (thin provisioning).
    pub lbpme: Option<bool>,
    /// Unmapped blocks read as zero.
    pub lbprz: Option<bool>,
}

/// Protection information settings (SBC-3 4.22).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Protection {
    pub enabled: bool,
    /// Type 1, 2 or 3 when enabled.
    pub kind: Option<u8>,
    /// Protection information intervals per logical block (2^P_I_EXPONENT).
    pub intervals_per_block: u32,
}

impl Capacity {
    /// READ CAPACITY (10) data (8 bytes).
    pub fn parse10(b: &[u8]) -> Result<Capacity, ParseError> {
        need("READ CAPACITY (10) data", b, 8)?;
        let last = be32(b, 0);
        let block_len = be32(b, 4);
        let needs_16 = last == u32::MAX;
        let blocks = if needs_16 { 0 } else { u64::from(last) + 1 };
        Ok(Capacity {
            source: 10,
            blocks,
            block_len,
            bytes: u128::from(blocks) * u128::from(block_len),
            needs_16,
            protection: None,
            logical_per_physical: None,
            physical_block_len: None,
            lowest_aligned_lba: None,
            lbpme: None,
            lbprz: None,
        })
    }

    /// READ CAPACITY (16) data (at least 16 bytes; 32 normally).
    pub fn parse16(b: &[u8]) -> Result<Capacity, ParseError> {
        need("READ CAPACITY (16) data", b, 16)?;
        let last = be64(b, 0);
        let block_len = be32(b, 8);
        let blocks = last.saturating_add(1);
        let prot_en = b[12] & 0x01 != 0;
        let p_type = (b[12] >> 1) & 0x07;
        let lpp_exp = u32::from(b[13] & 0x0f);
        let logical_per_physical = 1u32 << lpp_exp;
        Ok(Capacity {
            source: 16,
            blocks,
            block_len,
            bytes: u128::from(blocks) * u128::from(block_len),
            needs_16: false,
            protection: Some(Protection {
                enabled: prot_en,
                kind: prot_en.then_some(p_type + 1),
                intervals_per_block: 1u32 << u32::from(b[13] >> 4),
            }),
            logical_per_physical: Some(logical_per_physical),
            physical_block_len: Some(u64::from(block_len) * u64::from(logical_per_physical)),
            lowest_aligned_lba: Some(be16(b, 14) & 0x3fff),
            lbpme: Some(b[14] & 0x80 != 0),
            lbprz: Some(b[14] & 0x40 != 0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::fuzz;

    #[test]
    fn ten_and_sixteen() {
        let c = Capacity::parse10(&[0, 0x01, 0xff, 0xff, 0, 0, 2, 0]).unwrap();
        assert_eq!(c.blocks, 0x20000);
        assert_eq!(c.bytes, 0x20000 * 512);
        assert!(!c.needs_16);
        let big = Capacity::parse10(&[0xff; 8]).unwrap();
        assert!(big.needs_16);
        let mut b = [0u8; 32];
        b[..8].copy_from_slice(&0x1_0000_0000u64.to_be_bytes());
        b[8..12].copy_from_slice(&512u32.to_be_bytes());
        b[12] = 0x03; // P_TYPE 1 (type 2), PROT_EN
        b[13] = 0x03; // 8 logical per physical
        b[14] = 0xc0;
        b[15] = 0x07;
        let c = Capacity::parse16(&b).unwrap();
        assert_eq!(c.blocks, 0x1_0000_0001);
        assert_eq!(c.physical_block_len, Some(4096));
        assert_eq!(c.lowest_aligned_lba, Some(7));
        assert_eq!(c.protection.as_ref().unwrap().kind, Some(2));
        assert_eq!(c.lbpme, Some(true));
        let mut ff = [0xffu8; 32];
        ff[13] = 0xff;
        let c = Capacity::parse16(&ff).unwrap();
        assert_eq!(c.blocks, u64::MAX, "saturates, no overflow");
    }

    #[test]
    fn survives_fuzzing() {
        fuzz::run(&[0u8; 32], 200, &mut |x| {
            let _ = Capacity::parse10(x);
            let _ = Capacity::parse16(x);
        });
    }
}
