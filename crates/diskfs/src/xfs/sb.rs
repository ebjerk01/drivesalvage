// SPDX-License-Identifier: GPL-3.0-or-later
//! The XFS superblock (`xfs_dsb`): primary in AG 0, and the secondary copies
//! at the start of every other allocation group.
//!
//! Provenance: written from "XFS Algorithms & Data Structures" (3rd
//! edition, kernel.org xfs-documentation, read 2026-12-23), chapter
//! "Allocation Groups" (Superblocks, AG Free Space Block, AG Inode
//! Management). The checksum (CRC32C over the first sector with the field
//! zeroed, stored inverted and little-endian) was confirmed against images
//! made by `mkfs.xfs` 6.18 and `xfs_db` as a black box.

use std::io::{Read, Seek};

use drivesalvage_discfs::DiscImage;

use crate::ext::util::crc32c;

pub(crate) const MAGIC: u32 = 0x5846_5342; // XFSB
pub(crate) const AGF_MAGIC: u32 = 0x5841_4746; // XAGF

pub(crate) const INCOMPAT_FTYPE: u32 = 0x1;
pub(crate) const INCOMPAT_SPINODES: u32 = 0x2;
pub(crate) const INCOMPAT_META_UUID: u32 = 0x4;
pub(crate) const INCOMPAT_BIGTIME: u32 = 0x8;
pub(crate) const INCOMPAT_NEEDSREPAIR: u32 = 0x10;
pub(crate) const INCOMPAT_NREXT64: u32 = 0x20;
pub(crate) const INCOMPAT_EXCHRANGE: u32 = 0x40;
pub(crate) const INCOMPAT_PARENT: u32 = 0x80;
pub(crate) const INCOMPAT_METADIR: u32 = 0x100;
pub(crate) const INCOMPAT_ZONED: u32 = 0x200;
/// `XFS_SB_VERSION2_FTYPE` in `sb_features2` (v4 file systems).
const V2_FTYPE: u32 = 0x200;

const INCOMPAT_NAMES: [(u32, &str); 10] = [
    (INCOMPAT_FTYPE, "ftype"),
    (INCOMPAT_SPINODES, "sparse_inodes"),
    (INCOMPAT_META_UUID, "meta_uuid"),
    (INCOMPAT_BIGTIME, "bigtime"),
    (INCOMPAT_NEEDSREPAIR, "needsrepair"),
    (INCOMPAT_NREXT64, "nrext64"),
    (INCOMPAT_EXCHRANGE, "exchrange"),
    (INCOMPAT_PARENT, "parent"),
    (INCOMPAT_METADIR, "metadir"),
    (INCOMPAT_ZONED, "zoned"),
];

pub(crate) fn be16(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2)
        .map_or(0, |s| u16::from_be_bytes([s[0], s[1]]))
}

pub(crate) fn be32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4)
        .map_or(0, |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

pub(crate) fn be64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_be_bytes(a)
    })
}

/// Whether the CRC32C at `at` (little-endian, inverted) matches `b` with the
/// field taken as zero.
pub(crate) fn crc_ok(b: &[u8], at: usize) -> bool {
    if b.len() < at + 4 {
        return false;
    }
    let stored = u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    let c = crc32c(!0, &b[..at]);
    let c = crc32c(c, &[0; 4]);
    let c = crc32c(c, &b[at + 4..]);
    !c == stored
}

/// A parsed superblock.
#[derive(Debug, Clone)]
pub(crate) struct Super {
    pub blocksize: u32,
    pub dblocks: u64,
    pub rblocks: u64,
    pub uuid: [u8; 16],
    pub logstart: u64,
    pub rootino: u64,
    pub rbmino: u64,
    pub rsumino: u64,
    pub uquotino: u64,
    pub gquotino: u64,
    pub pquotino: u64,
    pub metadirino: u64,
    pub agblocks: u32,
    pub agcount: u32,
    pub logblocks: u32,
    pub versionnum: u16,
    pub sectsize: u16,
    pub inodesize: u16,
    pub inopblock: u16,
    pub fname: Vec<u8>,
    pub blocklog: u8,
    pub inodelog: u8,
    pub inopblog: u8,
    pub agblklog: u8,
    pub inprogress: u8,
    pub icount: u64,
    pub ifree: u64,
    pub fdblocks: u64,
    pub dirblklog: u8,
    pub features2: u32,
    pub incompat: u32,
    pub ro_compat: u32,
    pub crc_ok: Option<bool>,
}

impl Super {
    /// Parse and check the geometry; `None` when it is not a plausible
    /// superblock.
    pub(crate) fn parse(b: &[u8]) -> Option<Super> {
        if b.len() < 512 || be32(b, 0) != MAGIC {
            return None;
        }
        let mut fname = b[108..120].to_vec();
        while fname.last() == Some(&0) {
            fname.pop();
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[32..48]);
        let s = Super {
            blocksize: be32(b, 4),
            dblocks: be64(b, 8),
            rblocks: be64(b, 16),
            uuid,
            logstart: be64(b, 48),
            rootino: be64(b, 56),
            rbmino: be64(b, 64),
            rsumino: be64(b, 72),
            uquotino: be64(b, 160),
            gquotino: be64(b, 168),
            pquotino: be64(b, 232),
            metadirino: be64(b, 264),
            agblocks: be32(b, 84),
            agcount: be32(b, 88),
            logblocks: be32(b, 96),
            versionnum: be16(b, 100),
            sectsize: be16(b, 102),
            inodesize: be16(b, 104),
            inopblock: be16(b, 106),
            fname,
            blocklog: b[120],
            inodelog: b[122],
            inopblog: b[123],
            agblklog: b[124],
            inprogress: b[126],
            icount: be64(b, 128),
            ifree: be64(b, 136),
            fdblocks: be64(b, 144),
            dirblklog: b[192],
            features2: be32(b, 200),
            ro_compat: be32(b, 212),
            incompat: be32(b, 216),
            crc_ok: None,
        };
        let s = Super {
            crc_ok: s.v5().then(|| crc_ok(&b[..512], 224)),
            incompat: if s.v5() { s.incompat } else { 0 },
            pquotino: if s.v5() { s.pquotino } else { 0 },
            metadirino: if s.v5() && s.incompat & INCOMPAT_METADIR != 0 {
                s.metadirino
            } else {
                0
            },
            ro_compat: if s.v5() { s.ro_compat } else { 0 },
            ..s
        };
        s.sane().then_some(s)
    }

    fn sane(&self) -> bool {
        let p2 = |x: u64| x.is_power_of_two();
        let bs = self.blocksize as u64;
        p2(bs)
            && (512..=65536).contains(&bs)
            && 1u64 << self.blocklog == bs
            && p2(self.sectsize as u64)
            && (512..=32768).contains(&self.sectsize)
            && p2(self.inodesize as u64)
            && (256..=2048).contains(&self.inodesize)
            && 1u64 << self.inodelog == self.inodesize as u64
            && self.inopblock as u64 * self.inodesize as u64 == bs
            && 1u64 << self.inopblog == self.inopblock as u64
            && self.agblocks >= 1
            && self.agcount >= 1
            && self.agblklog <= 31
            && (self.agblocks as u64) <= 1u64 << self.agblklog
            && self.dirblklog <= 8
            && self.dblocks > 0
            && self.dblocks <= self.agcount as u64 * self.agblocks as u64
            && matches!(self.versionnum & 0xf, 4 | 5)
    }

    /// A v5 (CRC) file system.
    pub(crate) fn v5(&self) -> bool {
        self.versionnum & 0xf == 5
    }

    /// Directory entries carry the file type.
    pub(crate) fn has_ftype(&self) -> bool {
        if self.v5() {
            self.incompat & INCOMPAT_FTYPE != 0
        } else {
            self.features2 & V2_FTYPE != 0
        }
    }

    pub(crate) fn bs(&self) -> u64 {
        self.blocksize as u64
    }

    /// Directory block size.
    pub(crate) fn dirblk(&self) -> u64 {
        self.bs() << self.dirblklog
    }

    /// Byte position of AG `agno` block `agbno`.
    pub(crate) fn ag_pos(&self, agno: u64, agbno: u64) -> u64 {
        (agno * self.agblocks as u64 + agbno) * self.bs()
    }

    /// Byte position of a file system block number (AG number in the high
    /// bits), when valid.
    pub(crate) fn fsb_pos(&self, fsb: u64) -> Option<u64> {
        let agno = fsb >> self.agblklog;
        let agbno = fsb & ((1u64 << self.agblklog) - 1);
        (agno < self.agcount as u64 && agbno < self.agblocks as u64)
            .then(|| self.ag_pos(agno, agbno))
    }

    /// Feature names.
    pub(crate) fn feature_names(&self) -> Vec<String> {
        let mut v = vec![format!("v{}", self.versionnum & 0xf)];
        if self.has_ftype() && !self.v5() {
            v.push("ftype".into());
        }
        for (b, n) in INCOMPAT_NAMES {
            if self.incompat & b != 0 {
                v.push(n.into());
            }
        }
        let known: u32 = INCOMPAT_NAMES.iter().map(|x| x.0).sum();
        if self.incompat & !known != 0 {
            v.push(format!("unknown 0x{:x}", self.incompat & !known));
        }
        if self.ro_compat & 0x1 != 0 {
            v.push("finobt".into());
        }
        if self.ro_compat & 0x2 != 0 {
            v.push("rmapbt".into());
        }
        if self.ro_compat & 0x4 != 0 {
            v.push("reflink".into());
        }
        v
    }
}

/// Where the superblock came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SbFrom {
    Primary,
    Secondary { agno: u64, pos: u64 },
}

/// The primary superblock, when readable and plausible.
pub(crate) fn primary<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<Super> {
    let b = img.read_meta(0, 512).ok()?;
    let s = Super::parse(&b)?;
    (s.crc_ok != Some(false)).then_some(s)
}

/// A secondary superblock: first at AG 1 found from the AG 0 free space
/// header's length (which survives a lost superblock sector), then by a
/// scan at every 512 bytes up to `scan_limit`.
pub(crate) fn find_secondary<R: Read + Seek>(
    img: &mut DiscImage<R>,
    scan_limit: u64,
) -> Option<(Super, SbFrom)> {
    let size = img.size();
    let check = |img: &mut DiscImage<R>, pos: u64| -> Option<Super> {
        let b = img.read_meta(pos, 512).ok()?;
        let s = Super::parse(&b)?;
        if s.crc_ok == Some(false) {
            return None;
        }
        // It must sit at the start of an AG of its own geometry.
        let ag = s.agblocks as u64 * s.bs();
        (pos.is_multiple_of(ag) && pos / ag < s.agcount as u64 && pos > 0).then_some(s)
    };
    // The AGF of AG 0 follows the superblock sector.
    for sect in [512u64, 1024, 2048, 4096, 8192, 16384, 32768] {
        let Ok(b) = img.read_meta(sect, 512) else {
            continue;
        };
        if be32(&b, 0) != AGF_MAGIC {
            continue;
        }
        let agblocks = be32(&b, 12) as u64;
        for bs in [512u64, 1024, 2048, 4096, 8192, 16384, 32768, 65536] {
            let pos = agblocks * bs;
            if pos == 0 || pos + 512 > size {
                continue;
            }
            if let Some(s) = check(img, pos) {
                return Some((s, SbFrom::Secondary { agno: 1, pos }));
            }
        }
    }
    let mut pos = 512u64;
    let end = scan_limit.min(size);
    let mut buf = vec![0u8; 1 << 20];
    while pos < end {
        let n = (buf.len() as u64).min(end - pos) as usize;
        if img.read_raw(pos, &mut buf[..n]).is_ok() {
            let mut o = 0usize;
            while o + 4 <= n {
                if be32(&buf, o) == MAGIC {
                    if let Some(s) = check(img, pos + o as u64) {
                        let agno = (pos + o as u64) / (s.agblocks as u64 * s.bs());
                        return Some((
                            s,
                            SbFrom::Secondary {
                                agno,
                                pos: pos + o as u64,
                            },
                        ));
                    }
                }
                o += 512;
            }
        }
        pos += n as u64;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn garbage_is_not_a_superblock() {
        let mut b = vec![0u8; 512];
        b[0..4].copy_from_slice(&MAGIC.to_be_bytes());
        assert!(Super::parse(&b).is_none());
        for k in 0..300u32 {
            let mut b: Vec<u8> = (0..512u32)
                .map(|i| (i.wrapping_mul(k + 7) >> 3) as u8)
                .collect();
            b[0..4].copy_from_slice(&MAGIC.to_be_bytes());
            let _ = Super::parse(&b);
        }
    }
}
