// SPDX-License-Identifier: GPL-3.0-or-later
//! CD audio sample streams: shifting by a sample offset and finding the
//! shift between two copies of the same audio.
//!
//! A CD-DA sample is 4 bytes (left and right, 16-bit little-endian, as READ
//! CD returns them and a WAV file stores them); a sector holds 588 samples.
//!
//! Shift convention, used everywhere in drivesalvage: copy `b` is at shift
//! `S` from copy `a` when sample `p` of `a` appears as sample `p + S` of
//! `b`. A positive shift means the audio in `b` comes later; a negative one
//! that it comes early. A rip that is `-6` samples from its source starts 6
//! samples into the source.
//!
//! Provenance: original code. Sample layout from IEC 60908 (Red Book) as
//! described publicly (2352-byte sectors, 588 stereo 16-bit samples); the
//! offset terminology follows the public AccurateRip drive offset list and
//! the DAE Features write offset list.

/// Bytes per stereo sample.
pub const SAMPLE_BYTES: usize = 4;
/// Samples per CD sector.
pub const SECTOR_SAMPLES: usize = 588;
/// Bytes per CD-DA sector.
pub const SECTOR_BYTES: usize = 2352;

/// Whether a run of samples identifies its position: at least 32 distinct
/// sample values (silence, a constant or a short repeating pattern do not).
pub fn informative(pcm: &[u8]) -> bool {
    let mut seen: Vec<u32> = Vec::with_capacity(64);
    for s in pcm.as_chunks::<SAMPLE_BYTES>().0 {
        let v = u32::from_le_bytes(*s);
        if !seen.contains(&v) {
            seen.push(v);
            if seen.len() >= 32 {
                return true;
            }
        }
    }
    false
}

/// Finds the shift of `hay` against `needle`: `needle` holds samples from
/// position `needle_at`, `hay` from `hay_at` (both in the same sample
/// coordinates). Returns the shift `S` within `-max..=max` for which every
/// needle sample `p` equals hay sample `p + S`, trying shifts nearest to
/// `prefer` first, or `None` when no shift matches.
pub fn find_shift(
    needle: &[u8],
    needle_at: i64,
    hay: &[u8],
    hay_at: i64,
    max: i64,
    prefer: i64,
) -> Option<i64> {
    let n = (needle.len() / SAMPLE_BYTES) as i64;
    let h = (hay.len() / SAMPLE_BYTES) as i64;
    if n == 0 {
        return None;
    }
    let prefer = prefer.clamp(-max, max);
    let fits = |s: i64| {
        let first = needle_at + s - hay_at;
        first >= 0 && first + n <= h
    };
    let check = |s: i64| {
        let first = (needle_at + s - hay_at) as usize * SAMPLE_BYTES;
        hay[first..first + needle.len()] == needle[..]
    };
    (0..=2 * max)
        .flat_map(|d| {
            [prefer + d, prefer - d]
                .into_iter()
                .take(if d == 0 { 1 } else { 2 })
        })
        .find(|&s| s.abs() <= max && fits(s) && check(s))
}

/// Fills source block `i` into the buffer; false when `i` is outside the
/// stream.
pub type BlockSource<'a, E> = dyn FnMut(i64, &mut [u8]) -> Result<bool, E> + 'a;

/// Bytes of a stream shifted by `shift` samples: block `idx` of the result
/// holds the source bytes from `idx * block + shift * 4`. A positive shift
/// takes later source samples (the audio moves earlier); a negative one
/// delays the audio (zeros first). `get(i, buf)` fills source block `i` and
/// returns false when `i` is outside the stream (read as zeros). The last
/// two source blocks are cached, so a sequential walk reads each once.
#[derive(Debug)]
pub struct Shifter {
    shift_bytes: i64,
    block: usize,
    cache: [(i64, Vec<u8>); 2],
    next: usize,
}

impl Shifter {
    pub fn new(shift_samples: i64, block: usize) -> Shifter {
        Shifter {
            shift_bytes: shift_samples * SAMPLE_BYTES as i64,
            block,
            cache: [(i64::MIN, vec![0; block]), (i64::MIN, vec![0; block])],
            next: 0,
        }
    }

    fn source<E>(&mut self, i: i64, get: &mut BlockSource<'_, E>) -> Result<usize, E> {
        if let Some(k) = self.cache.iter().position(|c| c.0 == i) {
            return Ok(k);
        }
        let k = self.next;
        self.next ^= 1;
        let buf = &mut self.cache[k].1;
        if !get(i, buf)? {
            buf.fill(0);
        }
        self.cache[k].0 = i;
        Ok(k)
    }

    /// Fills `out` (one block) with block `idx` of the shifted stream.
    pub fn fill<E>(
        &mut self,
        idx: i64,
        out: &mut [u8],
        get: &mut BlockSource<'_, E>,
    ) -> Result<(), E> {
        let b = self.block as i64;
        let start = idx * b + self.shift_bytes;
        let first = start.div_euclid(b);
        let inner = start.rem_euclid(b) as usize;
        let k = self.source(first, get)?;
        let head = self.block - inner;
        out[..head].copy_from_slice(&self.cache[k].1[inner..]);
        if inner > 0 {
            let k = self.source(first + 1, get)?;
            out[head..].copy_from_slice(&self.cache[k].1[..inner]);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed;
        (0..n * SAMPLE_BYTES)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn shifting_delays_or_advances_by_whole_samples() {
        let src = noise(588 * 3, 1);
        let get = |i: i64, b: &mut [u8]| -> Result<bool, ()> {
            if !(0..3).contains(&i) {
                return Ok(false);
            }
            b.copy_from_slice(&src[i as usize * 2352..(i as usize + 1) * 2352]);
            Ok(true)
        };
        // Delay by 6 samples: 24 zero bytes, then the source.
        let mut s = Shifter::new(-6, SECTOR_BYTES);
        let mut out = vec![0u8; 2352];
        let mut g = get;
        s.fill(0, &mut out, &mut g).unwrap();
        assert!(out[..24].iter().all(|&b| b == 0));
        assert_eq!(out[24..], src[..2328]);
        s.fill(1, &mut out, &mut g).unwrap();
        assert_eq!(out[..], src[2352 - 24..2 * 2352 - 24]);
        // The last block drops the source's last 6 samples.
        s.fill(2, &mut out, &mut g).unwrap();
        assert_eq!(out[..], src[2 * 2352 - 24..3 * 2352 - 24]);
        // Advance by 6 samples: the end is padded with zeros.
        let mut s = Shifter::new(6, SECTOR_BYTES);
        s.fill(2, &mut out, &mut g).unwrap();
        assert_eq!(out[..2328], src[2 * 2352 + 24..]);
        assert!(out[2328..].iter().all(|&b| b == 0));
        // Whole-block shifts and zero.
        let mut s = Shifter::new(588, SECTOR_BYTES);
        s.fill(0, &mut out, &mut g).unwrap();
        assert_eq!(out[..], src[2352..4704]);
        let mut s = Shifter::new(0, SECTOR_BYTES);
        s.fill(1, &mut out, &mut g).unwrap();
        assert_eq!(out[..], src[2352..4704]);
    }

    #[test]
    fn the_shift_is_found_and_prefers_the_expected_one() {
        let src = noise(20_000, 7);
        // hay = src delayed by 6 samples (hay sample p+6 == src sample p).
        let mut hay = vec![0u8; 24];
        hay.extend_from_slice(&src[..src.len() - 24]);
        let needle = &src[4000 * 4..4588 * 4];
        assert_eq!(find_shift(needle, 4000, &hay, 0, 3000, 0), Some(6));
        // Advanced by 667 samples.
        let hay2 = &src[667 * 4..];
        assert_eq!(find_shift(needle, 4000, hay2, 0, 3000, 0), Some(-667));
        assert_eq!(find_shift(needle, 4000, hay2, 0, 100, 0), None);
        // A constant needle matches everywhere: the preferred shift wins.
        let flat = vec![0u8; 588 * 4];
        let hay3 = vec![0u8; 3000 * 4];
        assert_eq!(find_shift(&flat, 1000, &hay3, 0, 500, 12), Some(12));
        assert!(!informative(&flat));
        assert!(informative(needle));
        // Hostile sizes do not panic.
        assert_eq!(find_shift(&[], 0, &hay, 0, 10, 0), None);
        assert_eq!(find_shift(needle, 0, &[1, 2, 3], 0, 10, 0), None);
        assert_eq!(find_shift(needle, i64::MAX / 8, &hay, 0, 10, 0), None);
    }
}
