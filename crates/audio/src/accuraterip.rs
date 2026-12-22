// SPDX-License-Identifier: GPL-3.0-or-later
//! AccurateRip: track checksums (v1 and v2), disc identifiers, the database
//! URL and the response format.
//!
//! # Provenance
//!
//! From the public descriptions of the algorithm only:
//! - the AccurateRip CRC as published by its author (Andre Wiethoff / "Spoon")
//!   on the dBpoweramp forum ("AccurateRip CRC calculation", and the v2
//!   announcement "AccurateRip CRC v2"), and the Hydrogenaudio Knowledgebase
//!   article "AccurateRip": each stereo sample is taken as a 32-bit word (left
//!   in the low 16 bits) and multiplied by its 1-based position in the track;
//!   v1 sums the 32-bit products, v2 sums the high and low halves of the 64-bit
//!   products, both modulo 2^32. The first track skips its first five sectors
//!   less one sample (positions below 2940) and the last track its last five
//!   sectors (2940 samples).
//! - the disc identifiers and the database file name (`dBAR-NNN-ID1-ID2-CDDB`)
//!   and the binary response layout (per disc: track count, the three IDs
//!   little-endian; per track: confidence, CRC, frame-450 CRC) as described in
//!   the same Hydrogenaudio article and public write-ups of the protocol;
//! - the freedb/CDDB disc ID from the public freedb/CDDB documentation.
//!
//! No other ripper's code was read. Lookups are opt-in and send only the disc
//! identifiers (in the URL) to www.accuraterip.com.

use serde::Serialize;

/// Samples per sector.
pub const SAMPLES_PER_SECTOR: u32 = 588;
/// Samples skipped at the start of the first and the end of the last track.
pub const SKIP: u32 = 5 * SAMPLES_PER_SECTOR;

/// Running AccurateRip v1/v2 checksums of one track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArCrc {
    /// 1-based position of the next sample.
    pos: u32,
    from: u32,
    to: u32,
    v1: u32,
    v2: u32,
}

impl ArCrc {
    /// A track of `samples` stereo samples; `first`/`last`: the first or last
    /// track of the disc's AccurateRip track list.
    pub fn new(samples: u32, first: bool, last: bool) -> ArCrc {
        ArCrc {
            pos: 1,
            from: if first { SKIP } else { 0 },
            to: if last {
                samples.saturating_sub(SKIP)
            } else {
                samples
            },
            v1: 0,
            v2: 0,
        }
    }

    /// Adds 16-bit little-endian stereo PCM (a multiple of 4 bytes; a trailing
    /// partial sample is ignored).
    pub fn update(&mut self, pcm: &[u8]) {
        for s in pcm.as_chunks::<4>().0 {
            let w = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
            if self.pos >= self.from && self.pos <= self.to {
                self.v1 = self.v1.wrapping_add(w.wrapping_mul(self.pos));
                let p = u64::from(w) * u64::from(self.pos);
                self.v2 = self
                    .v2
                    .wrapping_add(p as u32)
                    .wrapping_add((p >> 32) as u32);
            }
            self.pos = self.pos.wrapping_add(1);
        }
    }

    /// `(v1, v2)`.
    pub fn finish(&self) -> (u32, u32) {
        (self.v1, self.v2)
    }
}

/// The AccurateRip checksums of a whole track.
pub fn track_crcs(pcm: &[u8], first: bool, last: bool) -> (u32, u32) {
    let mut c = ArCrc::new((pcm.len() / 4) as u32, first, last);
    c.update(pcm);
    c.finish()
}

/// AccurateRip and freedb disc identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DiscId {
    /// Tracks in the TOC (audio and data).
    pub tracks: u8,
    pub id1: u32,
    pub id2: u32,
    /// freedb/CDDB disc ID.
    pub cddb: u32,
}

fn digit_sum(mut n: u32) -> u32 {
    let mut s = 0;
    while n > 0 {
        s += n % 10;
        n /= 10;
    }
    s
}

impl DiscId {
    /// From the start LBAs of every TOC track (in order) and the lead-out LBA.
    pub fn new(starts: &[i64], leadout: i64) -> DiscId {
        let n = starts.len() as u32;
        let mut id1 = 0u32;
        let mut id2 = 0u32;
        let mut sum = 0u32;
        for (i, &s) in starts.iter().enumerate() {
            let s = s.max(0) as u32;
            id1 = id1.wrapping_add(s);
            id2 = id2.wrapping_add(s.max(1).wrapping_mul(i as u32 + 1));
            sum += digit_sum((s + 150) / 75);
        }
        let lo = leadout.max(0) as u32;
        id1 = id1.wrapping_add(lo);
        id2 = id2.wrapping_add(lo.wrapping_mul(n + 1));
        let first = starts.first().map_or(0, |&s| s.max(0) as u32);
        let secs = (lo + 150) / 75 - (first + 150) / 75;
        let cddb = ((sum % 255) << 24) | ((secs & 0xFFFF) << 8) | (n & 0xFF);
        DiscId {
            tracks: n as u8,
            id1,
            id2,
            cddb,
        }
    }

    /// The database file name.
    pub fn file_name(&self) -> String {
        format!(
            "dBAR-{:03}-{:08x}-{:08x}-{:08x}.bin",
            self.tracks, self.id1, self.id2, self.cddb
        )
    }

    /// The database URL (plain HTTP, as the service publishes it).
    pub fn url(&self) -> String {
        format!(
            "http://www.accuraterip.com/accuraterip/{:x}/{:x}/{:x}/{}",
            self.id1 & 0xF,
            (self.id1 >> 4) & 0xF,
            (self.id1 >> 8) & 0xF,
            self.file_name()
        )
    }
}

/// One pressing's entry for a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ArEntry {
    pub confidence: u8,
    pub crc: u32,
    pub crc450: u32,
}

/// One block of a database response: the IDs it was stored under and one
/// entry per track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArBlock {
    pub tracks: u8,
    pub id1: u32,
    pub id2: u32,
    pub cddb: u32,
    pub entries: Vec<ArEntry>,
}

/// Parses a database response. Never panics; a truncated last block is an
/// error, as is more than 4096 blocks.
pub fn parse_response(b: &[u8]) -> Result<Vec<ArBlock>, String> {
    let le = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if out.len() >= 4096 {
            return Err("more than 4096 blocks".into());
        }
        if i + 13 > b.len() {
            return Err(format!("truncated block header at byte {i}"));
        }
        let n = b[i];
        let mut blk = ArBlock {
            tracks: n,
            id1: le(i + 1),
            id2: le(i + 5),
            cddb: le(i + 9),
            entries: Vec::with_capacity(usize::from(n)),
        };
        i += 13;
        for _ in 0..n {
            if i + 9 > b.len() {
                return Err(format!("truncated track entry at byte {i}"));
            }
            blk.entries.push(ArEntry {
                confidence: b[i],
                crc: le(i + 1),
                crc450: le(i + 5),
            });
            i += 9;
        }
        out.push(blk);
    }
    Ok(out)
}

/// Builds a response (for tests and the local test server).
pub fn encode_response(blocks: &[ArBlock]) -> Vec<u8> {
    let mut v = Vec::new();
    for b in blocks {
        v.push(b.tracks);
        for x in [b.id1, b.id2, b.cddb] {
            v.extend_from_slice(&x.to_le_bytes());
        }
        for e in &b.entries {
            v.push(e.confidence);
            v.extend_from_slice(&e.crc.to_le_bytes());
            v.extend_from_slice(&e.crc450.to_le_bytes());
        }
    }
    v
}

/// How one track compares with the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrackMatch {
    /// Track position in the AccurateRip list (1-based).
    pub track: u8,
    /// Highest confidence of a v1 match, if any.
    pub v1: Option<u32>,
    /// Highest confidence of a v2 match, if any.
    pub v2: Option<u32>,
    /// Sum of the confidences of all pressings for this track.
    pub total: u32,
}

impl TrackMatch {
    /// The best confidence of either version.
    pub fn confidence(&self) -> Option<u32> {
        self.v1.max(self.v2)
    }
}

/// Compares the checksums of each AccurateRip track (`(v1, v2)` by position;
/// `None` for data tracks, which have none) with the blocks that carry our
/// disc IDs.
pub fn compare(id: &DiscId, blocks: &[ArBlock], crcs: &[Option<(u32, u32)>]) -> Vec<TrackMatch> {
    let mine: Vec<&ArBlock> = blocks
        .iter()
        .filter(|b| b.id1 == id.id1 && b.id2 == id.id2 && b.cddb == id.cddb)
        .collect();
    crcs.iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let (v1, v2) = (*c)?;
            let mut m = TrackMatch {
                track: (i + 1) as u8,
                v1: None,
                v2: None,
                total: 0,
            };
            for b in &mine {
                let Some(e) = b.entries.get(i) else { continue };
                let conf = u32::from(e.confidence);
                m.total += conf;
                if e.crc == v1 && v1 != 0 {
                    m.v1 = Some(m.v1.unwrap_or(0).max(conf));
                }
                if e.crc == v2 && v2 != 0 {
                    m.v2 = Some(m.v2.unwrap_or(0).max(conf));
                }
            }
            Some(m)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The definition, written out with 64-bit arithmetic.
    fn reference(pcm: &[u8], first: bool, last: bool) -> (u32, u32) {
        let n = (pcm.len() / 4) as u64;
        let (mut v1, mut v2) = (0u64, 0u64);
        for (k, s) in pcm.as_chunks::<4>().0.iter().enumerate() {
            let m = k as u64 + 1;
            if (first && m < 2940) || (last && m > n.saturating_sub(2940)) {
                continue;
            }
            let w = u64::from(u32::from_le_bytes([s[0], s[1], s[2], s[3]]));
            v1 = (v1 + w * m) & 0xFFFF_FFFF;
            let p = w * m;
            v2 = (v2 + (p & 0xFFFF_FFFF) + (p >> 32)) & 0xFFFF_FFFF;
        }
        (v1 as u32, v2 as u32)
    }

    fn noise(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn crcs_follow_the_definition() {
        for (len, first, last) in [
            (588 * 20, false, false),
            (588 * 20, true, false),
            (588 * 20, false, true),
            (588 * 20, true, true),
            (588 * 3, true, true),
            (0, true, true),
        ] {
            let pcm = noise(len * 4, len as u64 + 3);
            assert_eq!(track_crcs(&pcm, first, last), reference(&pcm, first, last));
            // Streaming in odd pieces gives the same.
            let mut c = ArCrc::new(len as u32, first, last);
            for part in pcm.chunks(4 * 97) {
                c.update(part);
            }
            assert_eq!(c.finish(), reference(&pcm, first, last));
        }
        // The first track ignores samples 1..=2939: changing them changes nothing.
        let mut pcm = noise(588 * 10 * 4, 9);
        let a = track_crcs(&pcm, true, false);
        pcm[2938 * 4] ^= 0xFF;
        assert_eq!(track_crcs(&pcm, true, false), a);
        pcm[2939 * 4] ^= 0xFF;
        assert_ne!(track_crcs(&pcm, true, false), a);
    }

    #[test]
    fn disc_ids() {
        // Two tracks at 0 and 1000, lead-out 2000.
        let id = DiscId::new(&[0, 1000], 2000);
        assert_eq!(id.id1, 3000);
        assert_eq!(id.id2, 1 + 2000 + 2000 * 3);
        // freedb: seconds 2 and 15 -> digit sums 2 + 6 = 8; length 28 - 2 = 26 s.
        assert_eq!(id.cddb, (8 << 24) | (26 << 8) | 2);
        assert_eq!(id.file_name(), "dBAR-002-00000bb8-00001f41-08001a02.bin");
        assert!(id
            .url()
            .starts_with("http://www.accuraterip.com/accuraterip/8/b/b/dBAR-002-"));
    }

    #[test]
    fn responses() {
        let id = DiscId::new(&[0, 1000], 2000);
        let blocks = vec![
            ArBlock {
                tracks: 2,
                id1: id.id1,
                id2: id.id2,
                cddb: id.cddb,
                entries: vec![
                    ArEntry {
                        confidence: 12,
                        crc: 0xAAAA,
                        crc450: 1,
                    },
                    ArEntry {
                        confidence: 3,
                        crc: 0xBBBB,
                        crc450: 2,
                    },
                ],
            },
            ArBlock {
                tracks: 2,
                id1: id.id1,
                id2: id.id2,
                cddb: id.cddb,
                entries: vec![
                    ArEntry {
                        confidence: 5,
                        crc: 0xCCCC,
                        crc450: 1,
                    },
                    ArEntry {
                        confidence: 7,
                        crc: 0xBBBB,
                        crc450: 2,
                    },
                ],
            },
        ];
        let b = encode_response(&blocks);
        assert_eq!(parse_response(&b).unwrap(), blocks);
        let m = compare(&id, &blocks, &[Some((0xAAAA, 0xCCCC)), Some((1, 0xBBBB))]);
        assert_eq!((m[0].v1, m[0].v2, m[0].total), (Some(12), Some(5), 17));
        assert_eq!((m[1].v1, m[1].v2, m[1].total), (None, Some(7), 10));
        for cut in 0..b.len() {
            let _ = parse_response(&b[..cut]);
        }
        assert!(parse_response(&b[..b.len() - 1]).is_err());
        assert_eq!(parse_response(&[]).unwrap(), vec![]);
        for s in 0..300u64 {
            let _ = parse_response(&noise((s % 200) as usize, s));
        }
    }
}
