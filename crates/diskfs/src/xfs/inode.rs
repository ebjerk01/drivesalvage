// SPDX-License-Identifier: GPL-3.0-or-later
//! XFS inodes: the inode core (v1/v2/v3), the data fork formats (local,
//! extent list, extent B+tree) and the packed extent records.
//!
//! Provenance: written from "XFS Algorithms & Data Structures", chapters
//! "On-disk Inode" (Inode Core, Data Fork), "Data Extents" (Extent List,
//! B+tree Extent List), "B+trees" (Long Format B+trees) and "Timestamps".
//! The field offsets follow from the structure listings there; they were
//! checked against `xfs_db` output for images made by `mkfs.xfs` 6.18 and
//! files written by Linux 7.0.

use super::sb::{be16, be32, be64, crc_ok, Super};

pub(crate) const IN_MAGIC: u16 = 0x494e;
pub(crate) const FMT_LOCAL: u8 = 1;
pub(crate) const FMT_EXTENTS: u8 = 2;
pub(crate) const FMT_BTREE: u8 = 3;

pub(crate) const S_IFMT: u16 = 0o170000;
pub(crate) const S_IFREG: u16 = 0o100000;
pub(crate) const S_IFDIR: u16 = 0o040000;
pub(crate) const S_IFLNK: u16 = 0o120000;

/// `XFS_DIFLAG_REALTIME`.
pub(crate) const DIFLAG_REALTIME: u16 = 0x1;
/// `XFS_DIFLAG2_BIGTIME`.
const DIFLAG2_BIGTIME: u64 = 0x8;
/// `XFS_DIFLAG2_NREXT64`.
const DIFLAG2_NREXT64: u64 = 0x10;

pub(crate) const BMAP_MAGIC: u32 = 0x424d_4150;
pub(crate) const BMAP_CRC_MAGIC: u32 = 0x424d_4133;

/// A parsed inode.
#[derive(Debug, Clone)]
pub(crate) struct Inode {
    pub ino: u64,
    pub mode: u16,
    pub format: u8,
    pub nlink: u32,
    pub mtime: (i64, u32),
    pub size: u64,
    pub nextents: u64,
    pub flags: u16,
    pub flags2: u64,
    /// Recorded inode number (v3), when it differs from where it was read.
    pub ino_mismatch: Option<u64>,
    pub crc_ok: Option<bool>,
    /// The data fork bytes.
    pub fork: Vec<u8>,
}

/// One mapping of the data fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ext {
    pub startoff: u64,
    pub startblock: u64,
    pub count: u64,
    pub unwritten: bool,
}

/// Unpack one 16-byte extent record.
pub(crate) fn unpack(b: &[u8], o: usize) -> Ext {
    let hi = be64(b, o);
    let lo = be64(b, o + 8);
    Ext {
        unwritten: hi >> 63 != 0,
        startoff: (hi >> 9) & ((1u64 << 54) - 1),
        startblock: ((hi & 0x1ff) << 43) | (lo >> 21),
        count: lo & ((1u64 << 21) - 1),
    }
}

/// A timestamp: seconds and nanoseconds (big-time: nanoseconds since
/// 1901-12-13T20:45:52Z in one 64-bit counter).
fn time(b: &[u8], o: usize, big: bool) -> (i64, u32) {
    if big {
        let t = be64(b, o);
        let s = (t / 1_000_000_000) as i64 - (1i64 << 31);
        (s, (t % 1_000_000_000) as u32)
    } else {
        (be32(b, o) as i32 as i64, be32(b, o + 4))
    }
}

impl Inode {
    /// Parse the inode `ino` from its `inodesize` bytes.
    pub(crate) fn parse(sb: &Super, ino: u64, b: &[u8]) -> Result<Inode, String> {
        if b.len() < 100 || be16(b, 0) != IN_MAGIC {
            return Err(format!("inode {ino}: no inode magic"));
        }
        let version = b[4];
        if !(1..=3).contains(&version) {
            return Err(format!("inode {ino}: unknown version {version}"));
        }
        let v3 = version == 3;
        let lit = if v3 { 176 } else { 100 };
        if b.len() < lit {
            return Err(format!("inode {ino}: too short"));
        }
        let flags2 = if v3 { be64(b, 120) } else { 0 };
        let big = v3 && flags2 & DIFLAG2_BIGTIME != 0;
        let nrext64 = v3 && flags2 & DIFLAG2_NREXT64 != 0;
        let forkoff = b[82];
        let fork_end = if forkoff != 0 {
            (lit + forkoff as usize * 8).min(b.len())
        } else {
            b.len()
        };
        let recorded = if v3 { be64(b, 152) } else { ino };
        Ok(Inode {
            ino,
            mode: be16(b, 2),
            format: b[5],
            nlink: if version == 1 {
                be16(b, 6) as u32
            } else {
                be32(b, 16)
            },
            mtime: time(b, 40, big),
            size: be64(b, 56),
            nextents: if nrext64 {
                be64(b, 24)
            } else {
                be32(b, 76) as u64
            },
            flags: be16(b, 90),
            flags2,
            ino_mismatch: (recorded != ino).then_some(recorded),
            crc_ok: (v3 && sb.v5()).then(|| crc_ok(b, 100)),
            fork: b[lit..fork_end.max(lit)].to_vec(),
        })
    }

    pub(crate) fn ftype(&self) -> u16 {
        self.mode & S_IFMT
    }

    /// Whether the inode is in use.
    pub(crate) fn in_use(&self) -> bool {
        self.mode != 0
    }

    /// The in-inode extent list (format extents), bounded by the fork size.
    pub(crate) fn fork_extents(&self) -> Vec<Ext> {
        let n = (self.nextents as usize).min(self.fork.len() / 16);
        (0..n).map(|k| unpack(&self.fork, 16 * k)).collect()
    }

    /// Extent records still in the fork of a freed inode (the kernel may or
    /// may not clear them): plausible, increasing, inside the volume.
    pub(crate) fn residual_extents(&self, sb: &Super) -> Vec<Ext> {
        let mut v = Vec::new();
        let mut next = 0u64;
        for k in 0..self.fork.len() / 16 {
            let e = unpack(&self.fork, 16 * k);
            if e.count == 0 || e.startoff < next || sb.fsb_pos(e.startblock).is_none() {
                break;
            }
            next = e.startoff + e.count;
            v.push(e);
        }
        v
    }
}

/// Header size of a long-format B+tree block.
pub(crate) fn lblock_hdr(sb: &Super) -> usize {
    if sb.v5() {
        72
    } else {
        24
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extent_record_unpacks() {
        // startoff 5, startblock 0x1_2345_6789, count 17, unwritten.
        let (off, blk, cnt) = (5u64, 0x1_2345_6789u64, 17u64);
        let hi = (1u64 << 63) | (off << 9) | (blk >> 43);
        let lo = (blk << 21) | cnt;
        let mut b = hi.to_be_bytes().to_vec();
        b.extend_from_slice(&lo.to_be_bytes());
        let e = unpack(&b, 0);
        assert_eq!(
            (e.startoff, e.startblock, e.count, e.unwritten),
            (off, blk, cnt, true)
        );
    }

    #[test]
    fn bigtime() {
        let t = (1u64 << 31) * 1_000_000_000 + 7;
        assert_eq!(time(&t.to_be_bytes(), 0, true), (0, 7));
    }
}
