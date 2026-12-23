// SPDX-License-Identifier: GPL-3.0-or-later
//! The btrfs chunk map: logical addresses to (device, physical offset)
//! copies, for the single, DUP, RAID0, RAID1, RAID1C3/C4 and RAID10
//! profiles.
//!
//! Provenance: written from the CHUNK_ITEM and `btrfs_stripe` layouts in the
//! btrfs documentation ("On-disk Format", and the archived wiki page "Data
//! Structures") and the profile descriptions in `mkfs.btrfs(8)` and
//! `btrfs-balance(8)`. The striping arithmetic (RAID0/RAID10: stripe number =
//! offset / stripe_len, spread round-robin over the stripes or stripe
//! groups) follows the usual definition of striping and was checked against
//! images made by `mkfs.btrfs` on several loop devices. RAID5/RAID6 parity
//! placement is not publicly documented and is not read.

use std::collections::BTreeMap;

use super::util::{le16, le64, Key};

pub(crate) const BG_DATA: u64 = 0x1;
pub(crate) const BG_SYSTEM: u64 = 0x2;
pub(crate) const BG_METADATA: u64 = 0x4;
pub(crate) const BG_RAID0: u64 = 0x8;
pub(crate) const BG_RAID1: u64 = 0x10;
pub(crate) const BG_DUP: u64 = 0x20;
pub(crate) const BG_RAID10: u64 = 0x40;
pub(crate) const BG_RAID5: u64 = 0x80;
pub(crate) const BG_RAID6: u64 = 0x100;
pub(crate) const BG_RAID1C3: u64 = 0x200;
pub(crate) const BG_RAID1C4: u64 = 0x400;

/// CHUNK_ITEM key type.
pub(crate) const CHUNK_ITEM: u8 = 228;

/// One stripe of a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stripe {
    pub devid: u64,
    pub offset: u64,
}

/// One chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub start: u64,
    pub length: u64,
    pub stripe_len: u64,
    pub ty: u64,
    pub sub_stripes: u16,
    pub stripes: Vec<Stripe>,
}

/// A piece of a logical range that lies in one stripe, with every copy of
/// it: `(devid, physical byte)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Piece {
    pub logical: u64,
    pub len: u64,
    pub copies: Vec<(u64, u64)>,
}

impl Chunk {
    /// Parse a `btrfs_chunk` (48 bytes plus 32 per stripe) at `o`; returns
    /// it and its size.
    pub(crate) fn parse(b: &[u8], o: usize, start: u64) -> Option<(Chunk, usize)> {
        if o + 48 > b.len() {
            return None;
        }
        let n = le16(b, o + 0x2c) as usize;
        let size = 48 + 32 * n;
        if n == 0 || o + size > b.len() {
            return None;
        }
        let stripes = (0..n)
            .map(|k| Stripe {
                devid: le64(b, o + 48 + 32 * k),
                offset: le64(b, o + 48 + 32 * k + 8),
            })
            .collect();
        let c = Chunk {
            start,
            length: le64(b, o),
            stripe_len: le64(b, o + 0x10),
            ty: le64(b, o + 0x18),
            sub_stripes: le16(b, o + 0x2e),
            stripes,
        };
        if c.length == 0 || c.stripe_len == 0 || !c.stripe_len.is_power_of_two() {
            return None;
        }
        Some((c, size))
    }

    /// The profile's name.
    pub(crate) fn profile(&self) -> &'static str {
        profile_name(self.ty)
    }

    /// Whether the profile can be read here.
    fn readable(&self) -> bool {
        self.ty & (BG_RAID5 | BG_RAID6) == 0
    }

    /// Map `[logical, logical + len)` (inside this chunk) to pieces.
    fn map(&self, logical: u64, len: u64, out: &mut Vec<Piece>) {
        let off = logical - self.start;
        let n = self.stripes.len() as u64;
        let sl = self.stripe_len;
        if self.ty & BG_RAID0 != 0 || self.ty & BG_RAID10 != 0 {
            let sub = if self.ty & BG_RAID10 != 0 {
                (self.sub_stripes as u64).max(1)
            } else {
                1
            };
            let groups = (n / sub).max(1);
            let mut pos = off;
            let end = off + len;
            while pos < end {
                let snr = pos / sl;
                let within = pos % sl;
                let take = (sl - within).min(end - pos);
                let first = (snr % groups) * sub;
                let phys_off = (snr / groups) * sl + within;
                let copies = (first..(first + sub).min(n))
                    .map(|k| {
                        let s = self.stripes[k as usize];
                        (s.devid, s.offset + phys_off)
                    })
                    .collect();
                out.push(Piece {
                    logical: self.start + pos,
                    len: take,
                    copies,
                });
                pos += take;
            }
        } else {
            // single, DUP, RAID1, RAID1C3, RAID1C4: every stripe is a copy.
            out.push(Piece {
                logical,
                len,
                copies: self
                    .stripes
                    .iter()
                    .map(|s| (s.devid, s.offset + off))
                    .collect(),
            });
        }
    }
}

/// Profile name of block group / chunk flags.
pub(crate) fn profile_name(ty: u64) -> &'static str {
    if ty & BG_RAID0 != 0 {
        "RAID0"
    } else if ty & BG_RAID1 != 0 {
        "RAID1"
    } else if ty & BG_DUP != 0 {
        "DUP"
    } else if ty & BG_RAID10 != 0 {
        "RAID10"
    } else if ty & BG_RAID5 != 0 {
        "RAID5"
    } else if ty & BG_RAID6 != 0 {
        "RAID6"
    } else if ty & BG_RAID1C3 != 0 {
        "RAID1C3"
    } else if ty & BG_RAID1C4 != 0 {
        "RAID1C4"
    } else {
        "single"
    }
}

/// What a chunk holds, as text.
pub(crate) fn usage_name(ty: u64) -> String {
    let mut v = Vec::new();
    if ty & BG_DATA != 0 {
        v.push("data");
    }
    if ty & BG_METADATA != 0 {
        v.push("metadata");
    }
    if ty & BG_SYSTEM != 0 {
        v.push("system");
    }
    v.join("+")
}

/// Every chunk, by logical start.
#[derive(Debug, Clone, Default)]
pub(crate) struct ChunkMap {
    pub chunks: BTreeMap<u64, Chunk>,
}

impl ChunkMap {
    /// The chunks of the superblock's system chunk array.
    pub(crate) fn from_sys_array(a: &[u8]) -> ChunkMap {
        let mut m = ChunkMap::default();
        let mut o = 0usize;
        while o + 17 <= a.len() {
            let k = Key::parse(a, o);
            o += 17;
            if k.ty != CHUNK_ITEM {
                break;
            }
            let Some((c, size)) = Chunk::parse(a, o, k.offset) else {
                break;
            };
            o += size;
            m.insert(c);
        }
        m
    }

    /// Add a chunk (a later one with the same start replaces it).
    pub(crate) fn insert(&mut self, c: Chunk) {
        self.chunks.insert(c.start, c);
    }

    /// The chunk holding `logical`.
    pub(crate) fn find(&self, logical: u64) -> Option<&Chunk> {
        let (_, c) = self.chunks.range(..=logical).next_back()?;
        (logical < c.start.saturating_add(c.length)).then_some(c)
    }

    /// Map `[logical, logical + len)` to pieces with their copies.
    pub(crate) fn map(&self, logical: u64, len: u64) -> Result<Vec<Piece>, String> {
        let mut out = Vec::new();
        let mut pos = logical;
        let end = logical.saturating_add(len);
        while pos < end {
            let c = self
                .find(pos)
                .ok_or_else(|| format!("logical byte {pos} is in no known chunk"))?;
            if !c.readable() {
                return Err(format!(
                    "logical byte {pos} is in a {} chunk (parity profiles are not read)",
                    c.profile()
                ));
            }
            let take = (c.start + c.length - pos).min(end - pos);
            c.map(pos, take, &mut out);
            pos += take;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(ty: u64, n: u64, sub: u16) -> Chunk {
        Chunk {
            start: 1 << 30,
            length: 1 << 30,
            stripe_len: 65536,
            ty,
            sub_stripes: sub,
            stripes: (0..n)
                .map(|k| Stripe {
                    devid: k + 1,
                    offset: (k + 1) << 20,
                })
                .collect(),
        }
    }

    #[test]
    fn dup_and_raid0_and_raid10() {
        let mut m = ChunkMap::default();
        m.insert(chunk(BG_DATA | BG_DUP, 2, 1));
        let p = m.map((1 << 30) + 100, 10).unwrap();
        assert_eq!(
            p[0].copies,
            vec![(1, (1 << 20) + 100), (2, (2 << 20) + 100)]
        );

        let mut m = ChunkMap::default();
        m.insert(chunk(BG_DATA | BG_RAID0, 2, 1));
        let p = m.map((1 << 30) + 65536 * 3 + 5, 65536).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].copies, vec![(2, (2 << 20) + 65536 + 5)]);
        assert_eq!(p[1].copies, vec![(1, (1 << 20) + 2 * 65536)]);

        let mut m = ChunkMap::default();
        m.insert(chunk(BG_DATA | BG_RAID10, 4, 2));
        let p = m.map((1 << 30) + 65536, 1).unwrap();
        assert_eq!(p[0].copies, vec![(3, 3 << 20), (4, 4 << 20)]);
        assert!(m.map(0, 1).is_err());
    }
}
