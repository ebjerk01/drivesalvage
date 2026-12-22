// SPDX-License-Identifier: GPL-3.0-or-later
//! The simple spare-area FTL record used by the synthetic generator and the rebuild.
//!
//! # Provenance
//!
//! The idea that a page's spare area records which logical page it holds, plus a
//! sequence or age number so that the newest copy wins, is the textbook description of
//! log-structured flash translation (e.g. Breeuwsma et al., "Forensic Data Recovery
//! from Flash Memory", SSDDFJ 2007, section on translation tables; E. Gal and
//! S. Toledo, "Algorithms and data structures for flash memories", ACM Computing
//! Surveys 37(2), 2005). The byte format below is our own, not any controller's.
//!
//! # Format
//!
//! The first [`RECORD_LEN`] bytes of a page's metadata (the concatenated meta spans of
//! its chunks): logical page number as u32 little-endian, then sequence number as u32
//! little-endian. An LPN of `0xFFFF_FFFF` (as in an erased spare area) means "no
//! logical page". Remaining metadata bytes are 0xFF.

/// Bytes of metadata the record occupies.
pub const RECORD_LEN: usize = 8;

/// The LPN value meaning "not a data page".
pub const NO_LPN: u32 = u32::MAX;

/// A logical page number and the global write sequence number of this copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpareRecord {
    /// Logical page number.
    pub lpn: u32,
    /// Write sequence number; the highest one is the current copy.
    pub seq: u32,
}

impl SpareRecord {
    /// Writes the record to the start of `meta` (at least [`RECORD_LEN`] bytes).
    pub fn write(&self, meta: &mut [u8]) {
        meta[..4].copy_from_slice(&self.lpn.to_le_bytes());
        meta[4..8].copy_from_slice(&self.seq.to_le_bytes());
    }

    /// Reads a record; `None` if `meta` is too short or holds no LPN.
    pub fn read(meta: &[u8]) -> Option<SpareRecord> {
        if meta.len() < RECORD_LEN {
            return None;
        }
        let lpn = u32::from_le_bytes(meta[..4].try_into().ok()?);
        let seq = u32::from_le_bytes(meta[4..8].try_into().ok()?);
        (lpn != NO_LPN).then_some(SpareRecord { lpn, seq })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_erased() {
        let mut meta = [0xFFu8; 10];
        assert_eq!(SpareRecord::read(&meta), None);
        let r = SpareRecord {
            lpn: 7,
            seq: 0x0102_0304,
        };
        r.write(&mut meta);
        assert_eq!(SpareRecord::read(&meta), Some(r));
        assert_eq!(SpareRecord::read(&meta[..4]), None);
    }
}
