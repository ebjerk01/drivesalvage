// SPDX-License-Identifier: GPL-3.0-or-later
//! C2 error pointers: which bytes of a sector the drive's CIRC decoder could not
//! correct.
//!
//! # Provenance
//!
//! MMC-6, READ CD command, C2 error information field: with "C2 error flag data"
//! selected, the drive returns 2352 bits (294 bytes) after the main channel data, one
//! bit per main-channel byte, the most significant bit of the first byte flagging
//! byte 0. The "C2 and block error" variant (C2 Errors code 10b, MMC-6 6.19.2.7,
//! Table 355) is 296 bytes: *first* the Block Error Byte (the OR of all flag bytes),
//! then a zero pad byte, *then* the 294 flag bytes. Drives are known to differ from this in bit
//! order and in the alignment of the flags to the data, so [`C2Map::from_bytes_with`]
//! takes both as parameters; finding the right ones for a drive is a calibration step
//! (read a sector with known damage and compare).
//!
//! A flagged byte is used as an *erasure* by [`crate::repair()`]: its value is
//! untrusted but its position is known, which doubles what each RSPC codeword can
//! correct (two erasures instead of one error).

use std::fmt;

use crate::layout::SECTOR_SIZE;

/// Bytes of C2 flag data per sector.
pub const C2_LEN: usize = SECTOR_SIZE / 8;

/// How bits are ordered within each C2 byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BitOrder {
    /// Bit 7 of byte k flags sector byte 8k (MMC).
    #[default]
    MsbFirst,
    /// Bit 0 of byte k flags sector byte 8k.
    LsbFirst,
}

/// A C2 map of the wrong length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct C2LengthError {
    /// Length given.
    pub len: usize,
}

impl fmt::Display for C2LengthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "C2 data must be {C2_LEN} or {} bytes, got {}",
            C2_LEN + 2,
            self.len
        )
    }
}

impl std::error::Error for C2LengthError {}

/// One flag per byte of a 2352-byte sector.
#[derive(Clone, PartialEq, Eq)]
pub struct C2Map {
    flags: [bool; SECTOR_SIZE],
}

impl Default for C2Map {
    fn default() -> Self {
        C2Map::new()
    }
}

impl fmt::Debug for C2Map {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("C2Map")
            .field("flagged", &self.iter_flagged().collect::<Vec<_>>())
            .finish()
    }
}

impl C2Map {
    /// No byte flagged.
    pub fn new() -> C2Map {
        C2Map {
            flags: [false; SECTOR_SIZE],
        }
    }

    /// From the 294 bytes MMC defines, or the 296-byte "C2 and block error" field
    /// (block error byte and pad first, MMC-6 Table 355).
    pub fn from_mmc(bytes: &[u8]) -> Result<C2Map, C2LengthError> {
        C2Map::from_bytes_with(bytes, BitOrder::MsbFirst, 0)
    }

    /// From drive data with a drive-specific layout. Bit k of the map (in `order`)
    /// flags sector byte `k + shift`; flags that land outside the sector are dropped.
    /// A positive `shift` means the flags lag the data. A 296-byte field is the MMC
    /// "C2 and block error" layout: its first two bytes (block error byte and pad)
    /// are skipped and the 294 flag bytes after them are used.
    pub fn from_bytes_with(
        bytes: &[u8],
        order: BitOrder,
        shift: isize,
    ) -> Result<C2Map, C2LengthError> {
        let bytes = match bytes.len() {
            C2_LEN => bytes,
            n if n == C2_LEN + 2 => &bytes[2..],
            len => return Err(C2LengthError { len }),
        };
        let mut m = C2Map::new();
        for k in 0..SECTOR_SIZE {
            let byte = bytes[k / 8];
            let bit = match order {
                BitOrder::MsbFirst => (byte >> (7 - k % 8)) & 1,
                BitOrder::LsbFirst => (byte >> (k % 8)) & 1,
            };
            if bit == 0 {
                continue;
            }
            if let Some(pos) = k.checked_add_signed(shift).filter(|&p| p < SECTOR_SIZE) {
                m.flags[pos] = true;
            }
        }
        Ok(m)
    }

    /// The 294 bytes in MMC order (MSB first, no shift).
    pub fn to_mmc(&self) -> [u8; C2_LEN] {
        let mut out = [0u8; C2_LEN];
        for pos in self.iter_flagged() {
            out[pos / 8] |= 0x80 >> (pos % 8);
        }
        out
    }

    /// Flags sector byte `pos`. Panics if `pos >= 2352`.
    pub fn set(&mut self, pos: usize) {
        self.flags[pos] = true;
    }

    /// Clears the flag of sector byte `pos`. Panics if `pos >= 2352`.
    pub fn clear(&mut self, pos: usize) {
        self.flags[pos] = false;
    }

    /// Whether sector byte `pos` is flagged. False for `pos >= 2352`.
    pub fn is_set(&self, pos: usize) -> bool {
        self.flags.get(pos).copied().unwrap_or(false)
    }

    /// Number of flagged bytes.
    pub fn count(&self) -> usize {
        self.flags.iter().filter(|&&f| f).count()
    }

    /// Whether no byte is flagged.
    pub fn is_empty(&self) -> bool {
        !self.flags.contains(&true)
    }

    /// Flagged positions, ascending.
    pub fn iter_flagged(&self) -> impl Iterator<Item = usize> + '_ {
        self.flags
            .iter()
            .enumerate()
            .filter_map(|(i, &f)| f.then_some(i))
    }

    /// The flags as an array, one per sector byte.
    pub fn as_flags(&self) -> &[bool; SECTOR_SIZE] {
        &self.flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mmc_bit_order_round_trip() {
        let mut raw = [0u8; C2_LEN];
        raw[0] = 0x80; // byte 0
        raw[1] = 0x01; // byte 15
        raw[293] = 0x01; // byte 2351
        let m = C2Map::from_mmc(&raw).unwrap();
        assert_eq!(m.iter_flagged().collect::<Vec<_>>(), vec![0, 15, 2351]);
        assert_eq!(m.to_mmc(), raw);
        // MMC-6 Table 355, code 10b: block error byte, pad, then the 294 flag bytes.
        let mut with_block = vec![0xFF, 0x00];
        with_block.extend_from_slice(&raw);
        assert_eq!(C2Map::from_mmc(&with_block).unwrap(), m);
        // The old (wrong) reading, flags first, must not give the same map.
        let mut flags_first = raw.to_vec();
        flags_first.extend_from_slice(&[0xFF, 0x00]);
        assert_ne!(C2Map::from_mmc(&flags_first).unwrap(), m);
    }

    #[test]
    fn lsb_first_and_shift() {
        let mut raw = [0u8; C2_LEN];
        raw[0] = 0x01; // LSB first: byte 0
        raw[2] = 0x80; // LSB first: byte 23
        let m = C2Map::from_bytes_with(&raw, BitOrder::LsbFirst, 0).unwrap();
        assert_eq!(m.iter_flagged().collect::<Vec<_>>(), vec![0, 23]);
        let m = C2Map::from_bytes_with(&raw, BitOrder::LsbFirst, 4).unwrap();
        assert_eq!(m.iter_flagged().collect::<Vec<_>>(), vec![4, 27]);
        // A negative shift drops flags before byte 0.
        let m = C2Map::from_bytes_with(&raw, BitOrder::LsbFirst, -1).unwrap();
        assert_eq!(m.iter_flagged().collect::<Vec<_>>(), vec![22]);
        let mut last = [0u8; C2_LEN];
        last[293] = 0x01;
        let m = C2Map::from_bytes_with(&last, BitOrder::MsbFirst, 1).unwrap();
        assert!(m.is_empty());
    }

    #[test]
    fn rejects_wrong_lengths_and_counts() {
        assert_eq!(
            C2Map::from_mmc(&[0u8; 293]).unwrap_err(),
            C2LengthError { len: 293 }
        );
        assert!(C2Map::from_mmc(&[0u8; 295]).is_err());
        let mut m = C2Map::new();
        m.set(100);
        m.set(101);
        assert_eq!(m.count(), 2);
        m.clear(100);
        assert!(m.is_set(101) && !m.is_set(100) && !m.is_set(5000));
    }
}
