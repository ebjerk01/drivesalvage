// SPDX-License-Identifier: GPL-3.0-or-later
//! The data model: one read attempt of one sector is a [`ReadSample`].
//!
//! # Provenance
//!
//! C2 error pointers follow the public MMC-6 draft (T10/1836-D), READ CD command,
//! "Error Field" = 01b: 294 bytes, one bit per byte of the 2352-byte main channel,
//! most significant bit first, a set bit marking a byte the drive's CIRC decoder
//! could not correct. Sense key / ASC / ASCQ follow SPC. Everything else is our own
//! design.

use serde::Serialize;

/// Where a sample came from: which drive, at which speed, with which read method.
///
/// The merge engine treats all sources alike; the fields are for reports and for
/// planning retry passes on a different drive or speed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct SourceId {
    /// Drive identity, e.g. vendor + product + revision + serial. Free text.
    pub drive: String,
    /// Requested read speed in kB/s (MMC SET CD SPEED units); 0 = unknown or maximum.
    pub speed_kbps: u32,
    /// Read method, e.g. `"read-cd-raw-c2"` or `"read10"`. Free text.
    pub method: String,
}

impl SourceId {
    /// Convenience constructor.
    pub fn new(drive: impl Into<String>, speed_kbps: u32, method: impl Into<String>) -> Self {
        SourceId {
            drive: drive.into(),
            speed_kbps,
            method: method.into(),
        }
    }
}

/// What one read attempt returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    /// The drive returned data.
    Data {
        /// Exactly one sector of the store's sector size.
        bytes: Vec<u8>,
        /// C2 error pointers, one bit per byte of `bytes`, most significant bit first
        /// (`ceil(sector_size / 8)` bytes), or `None` if the read did not ask for them.
        c2: Option<Vec<u8>>,
    },
    /// The read failed.
    Failed {
        /// Sense key, additional sense code and qualifier, if the drive gave them.
        sense: Option<(u8, u8, u8)>,
    },
}

/// One read attempt of one sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadSample {
    /// Logical block address. Negative values are allowed (CD lead-in pregap).
    pub lba: i64,
    /// Pass number chosen by the reader. Rescue statistics group samples by it.
    pub pass: u32,
    /// Drive, speed and method.
    pub source: SourceId,
    /// Data or failure.
    pub outcome: ReadOutcome,
}

impl ReadSample {
    /// A data sample.
    pub fn data(
        lba: i64,
        pass: u32,
        source: SourceId,
        bytes: Vec<u8>,
        c2: Option<Vec<u8>>,
    ) -> Self {
        ReadSample {
            lba,
            pass,
            source,
            outcome: ReadOutcome::Data { bytes, c2 },
        }
    }

    /// A failed sample.
    pub fn failed(lba: i64, pass: u32, source: SourceId, sense: Option<(u8, u8, u8)>) -> Self {
        ReadSample {
            lba,
            pass,
            source,
            outcome: ReadOutcome::Failed { sense },
        }
    }

    /// The sector bytes, if this is a data sample.
    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.outcome {
            ReadOutcome::Data { bytes, .. } => Some(bytes),
            ReadOutcome::Failed { .. } => None,
        }
    }

    /// The C2 bitmap, if this is a data sample with C2 pointers.
    pub fn c2(&self) -> Option<&[u8]> {
        match &self.outcome {
            ReadOutcome::Data { c2, .. } => c2.as_deref(),
            ReadOutcome::Failed { .. } => None,
        }
    }

    /// Checks that a data sample has `sector_size` bytes and a C2 bitmap of
    /// [`c2_len`]`(sector_size)` bytes. Failed samples are always well formed.
    pub fn validate(&self, sector_size: usize) -> Result<(), String> {
        if let ReadOutcome::Data { bytes, c2 } = &self.outcome {
            if bytes.len() != sector_size {
                return Err(format!(
                    "data is {} bytes, sector size is {sector_size}",
                    bytes.len()
                ));
            }
            if let Some(c2) = c2 {
                if c2.len() != c2_len(sector_size) {
                    return Err(format!(
                        "C2 bitmap is {} bytes, expected {}",
                        c2.len(),
                        c2_len(sector_size)
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Length of a C2 bitmap for `sector_size` bytes: one bit per byte, rounded up.
pub fn c2_len(sector_size: usize) -> usize {
    sector_size.div_ceil(8)
}

/// Whether byte `i` is flagged in a C2 bitmap (MSB-first). Out-of-range is unflagged.
pub fn c2_flagged(c2: &[u8], i: usize) -> bool {
    c2.get(i / 8).is_some_and(|b| b & (0x80 >> (i % 8)) != 0)
}

/// Sets or clears byte `i` in a C2 bitmap (MSB-first). Panics if out of range.
pub fn c2_set(c2: &mut [u8], i: usize, flagged: bool) {
    let mask = 0x80 >> (i % 8);
    if flagged {
        c2[i / 8] |= mask;
    } else {
        c2[i / 8] &= !mask;
    }
}

/// Number of flagged bytes among the first `sector_size` bits of a C2 bitmap.
pub fn c2_count(c2: &[u8], sector_size: usize) -> usize {
    (0..sector_size).filter(|&i| c2_flagged(c2, i)).count()
}

/// Expands a C2 bitmap to one `bool` per byte (`true` = flagged).
pub fn c2_to_erasures(c2: Option<&[u8]>, sector_size: usize) -> Vec<bool> {
    match c2 {
        Some(c2) => (0..sector_size).map(|i| c2_flagged(c2, i)).collect(),
        None => vec![false; sector_size],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c2_bits_are_msb_first() {
        let mut c2 = vec![0u8; c2_len(2352)];
        assert_eq!(c2.len(), 294);
        c2_set(&mut c2, 0, true);
        c2_set(&mut c2, 9, true);
        assert_eq!(c2[0], 0x80);
        assert_eq!(c2[1], 0x40);
        assert!(c2_flagged(&c2, 0) && c2_flagged(&c2, 9) && !c2_flagged(&c2, 1));
        assert_eq!(c2_count(&c2, 2352), 2);
        c2_set(&mut c2, 9, false);
        assert_eq!(c2_count(&c2, 2352), 1);
        assert!(!c2_flagged(&c2, 100_000));
        assert_eq!(c2_len(2048), 256);
        assert_eq!(c2_len(2050), 257);
    }

    #[test]
    fn validate_sizes() {
        let s = SourceId::new("d", 0, "m");
        assert!(
            ReadSample::data(0, 1, s.clone(), vec![0; 16], Some(vec![0; 2]))
                .validate(16)
                .is_ok()
        );
        assert!(ReadSample::data(0, 1, s.clone(), vec![0; 15], None)
            .validate(16)
            .is_err());
        assert!(
            ReadSample::data(0, 1, s.clone(), vec![0; 16], Some(vec![0; 3]))
                .validate(16)
                .is_err()
        );
        assert!(ReadSample::failed(0, 1, s, None).validate(16).is_ok());
    }
}
