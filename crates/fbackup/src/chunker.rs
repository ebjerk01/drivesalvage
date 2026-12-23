// SPDX-License-Identifier: GPL-3.0-or-later
//! Content-defined chunking (FastCDC): files are cut where the content says,
//! not at fixed offsets, so an insertion only changes the chunks around it
//! and everything else deduplicates.
//!
//! Provenance: original code after the public paper W. Xia et al.,
//! "FastCDC: a Fast and Efficient Content-Defined Chunking Approach for Data
//! Deduplication", USENIX ATC 2016: the Gear rolling hash
//! (`fp = (fp << 1) + Gear[byte]`), cut-point skipping below the minimum
//! size, and normalized chunking (a stricter mask before the normal size, a
//! looser one after it). Our Gear table and masks are our own and are fixed
//! by the repository format (docs/FBACKUP-FORMAT.md, "Chunking").

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Chunk size limits (bytes). Stored in the repository's `config.json`:
/// all backups into one repository must cut the same way to deduplicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkerParams {
    pub min: u32,
    /// The normal size; a power of two.
    pub avg: u32,
    pub max: u32,
}

impl Default for ChunkerParams {
    fn default() -> Self {
        ChunkerParams {
            min: 256 << 10,
            avg: 1 << 20,
            max: 4 << 20,
        }
    }
}

impl ChunkerParams {
    /// Limits around a normal size `avg` (a power of two, 4 KiB to 16 MiB):
    /// min = avg/4, max = avg*4.
    pub fn with_avg(avg: u32) -> Result<ChunkerParams, String> {
        if !avg.is_power_of_two() || !(4096..=(16 << 20)).contains(&avg) {
            return Err(format!(
                "chunk size {avg}: a power of two from 4 KiB to 16 MiB"
            ));
        }
        Ok(ChunkerParams {
            min: avg / 4,
            avg,
            max: avg * 4,
        })
    }

    /// Whether the limits are usable (a hostile `config.json` must not make
    /// the chunker misbehave).
    pub fn validate(&self) -> Result<(), String> {
        if !self.avg.is_power_of_two()
            || !(4096..=(16 << 20)).contains(&self.avg)
            || self.min == 0
            || self.min > self.avg
            || self.max < self.avg
            || self.max > (64 << 20)
        {
            return Err(format!("unusable chunk sizes {self:?}"));
        }
        Ok(())
    }

    fn bits(&self) -> u32 {
        self.avg.trailing_zeros()
    }
}

/// The Gear table: 256 pseudo-random 64-bit words, the first 8 bytes
/// (little-endian) of SHA-256("drivesalvage-fbackup gear v1" || i).
pub fn gear() -> &'static [u64; 256] {
    static G: OnceLock<[u64; 256]> = OnceLock::new();
    G.get_or_init(|| {
        let mut g = [0u64; 256];
        for (i, v) in g.iter_mut().enumerate() {
            let mut h = Sha256::new();
            h.update(b"drivesalvage-fbackup gear v1");
            h.update([i as u8]);
            let d = h.finalize();
            *v = u64::from_le_bytes(d[..8].try_into().unwrap_or_default());
        }
        g
    })
}

/// A mask of the `n` highest bits (where the Gear hash has seen the most
/// bytes).
fn high_mask(n: u32) -> u64 {
    if n == 0 {
        0
    } else {
        !0u64 << (64 - n.min(63))
    }
}

/// Where the first chunk of `data` ends. `data` holds at least `max` bytes
/// unless it is the end of the file; the result is in `1..=data.len()` for
/// non-empty data.
pub fn cut(data: &[u8], p: &ChunkerParams) -> usize {
    let n = data.len();
    let min = p.min as usize;
    if n <= min {
        return n;
    }
    let g = gear();
    // Normalization level 2: two more mask bits before the normal size, two
    // fewer after it.
    let mask_s = high_mask(p.bits() + 2);
    let mask_l = high_mask(p.bits().saturating_sub(2));
    let normal = (p.avg as usize).min(n);
    let end = (p.max as usize).min(n);
    let mut fp = 0u64;
    let mut i = min;
    while i < normal {
        fp = (fp << 1).wrapping_add(g[usize::from(data[i])]);
        if fp & mask_s == 0 {
            return i + 1;
        }
        i += 1;
    }
    while i < end {
        fp = (fp << 1).wrapping_add(g[usize::from(data[i])]);
        if fp & mask_l == 0 {
            return i + 1;
        }
        i += 1;
    }
    end
}

/// Splits a whole buffer into chunk lengths (for tests and small inputs).
pub fn split(data: &[u8], p: &ChunkerParams) -> Vec<usize> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let n = cut(&data[pos..], p);
        out.push(n);
        pos += n;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::noise;

    fn small() -> ChunkerParams {
        ChunkerParams::with_avg(8192).unwrap()
    }

    #[test]
    fn limits_and_average() {
        let p = small();
        let data = noise(1, 4 << 20);
        let cuts = split(&data, &p);
        assert_eq!(cuts.iter().sum::<usize>(), data.len());
        for c in &cuts[..cuts.len() - 1] {
            assert!(*c >= p.min as usize && *c <= p.max as usize, "{c}");
        }
        let avg = data.len() / cuts.len();
        // Normalized chunking keeps the mean near the normal size.
        assert!((6000..16000).contains(&avg), "mean chunk {avg}");
    }

    #[test]
    fn insertion_only_changes_nearby_chunks() {
        let p = small();
        let a = noise(2, 1 << 20);
        let mut b = a[..300_000].to_vec();
        b.extend_from_slice(b"an insertion in the middle");
        b.extend_from_slice(&a[300_000..]);
        let ids = |d: &[u8]| {
            let mut pos = 0;
            let mut v = std::collections::HashSet::new();
            for n in split(d, &p) {
                v.insert(crate::Id::of(&d[pos..pos + n]));
                pos += n;
            }
            v
        };
        let (x, y) = (ids(&a), ids(&b));
        let shared = x.intersection(&y).count();
        assert!(shared + 3 >= x.len(), "{shared} of {}", x.len());
    }

    #[test]
    fn zeros_cut_at_max_and_params_validate() {
        let p = small();
        let z = vec![0u8; 100_000];
        // A run of zeros never matches the mask: cut at the maximum.
        assert_eq!(cut(&z, &p), p.max as usize);
        assert_eq!(cut(&z[..10], &p), 10);
        assert!(p.validate().is_ok());
        assert!(ChunkerParams::default().validate().is_ok());
        assert!(ChunkerParams::with_avg(1000).is_err());
        assert!(ChunkerParams {
            min: 0,
            avg: 8192,
            max: 9000
        }
        .validate()
        .is_err());
        assert_eq!(gear()[0], gear()[0]);
        assert_ne!(gear()[0], gear()[1]);
    }
}
