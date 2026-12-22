// SPDX-License-Identifier: GPL-3.0-or-later
//! The ext2/3/4 superblock, its feature flags, the search for backup
//! superblocks, and the block group descriptors.
//!
//! Provenance: written from the Linux kernel documentation "ext4 Data
//! Structures and Algorithms" (docs.kernel.org/filesystems/ext4/), pages
//! "Super Block", "Block Group Descriptors", "Blocks" / "Layout" (sparse_super,
//! sparse_super2, meta_bg, flex_bg placement) and "Checksums"; offsets were
//! checked against `dumpe2fs` output for images made by mke2fs 1.47.2 (used
//! as a black box). No file system implementation was read.

use std::io::{Read, Seek};

use drivesalvage_discfs::DiscImage;

use super::util::{crc16, crc32c, le16, le32};

/// Byte position of the primary superblock.
pub(crate) const SB_POS: u64 = 1024;
/// Superblock magic at offset 0x38.
pub(crate) const MAGIC: u16 = 0xEF53;

// s_feature_compat
pub(crate) const COMPAT_HAS_JOURNAL: u32 = 0x4;
pub(crate) const COMPAT_SPARSE_SUPER2: u32 = 0x200;
// s_feature_incompat
pub(crate) const INCOMPAT_FILETYPE: u32 = 0x2;
pub(crate) const INCOMPAT_RECOVER: u32 = 0x4;
pub(crate) const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
pub(crate) const INCOMPAT_META_BG: u32 = 0x10;
pub(crate) const INCOMPAT_EXTENTS: u32 = 0x40;
pub(crate) const INCOMPAT_64BIT: u32 = 0x80;
pub(crate) const INCOMPAT_FLEX_BG: u32 = 0x200;
pub(crate) const INCOMPAT_CSUM_SEED: u32 = 0x2000;
pub(crate) const INCOMPAT_INLINE_DATA: u32 = 0x8000;
pub(crate) const INCOMPAT_ENCRYPT: u32 = 0x10000;
// s_feature_ro_compat
pub(crate) const RO_SPARSE_SUPER: u32 = 0x1;
pub(crate) const RO_HUGE_FILE: u32 = 0x8;
pub(crate) const RO_GDT_CSUM: u32 = 0x10;
pub(crate) const RO_DIR_NLINK: u32 = 0x20;
pub(crate) const RO_EXTRA_ISIZE: u32 = 0x40;
pub(crate) const RO_BIGALLOC: u32 = 0x200;
pub(crate) const RO_METADATA_CSUM: u32 = 0x400;

/// Incompatible features this reader understands (everything else is refused).
const INCOMPAT_KNOWN: u32 = INCOMPAT_FILETYPE
    | INCOMPAT_RECOVER
    | INCOMPAT_META_BG
    | INCOMPAT_EXTENTS
    | INCOMPAT_64BIT
    | 0x100 // mmp: multi-mount protection, irrelevant for reading an image
    | INCOMPAT_FLEX_BG
    | 0x400 // ea_inode: large xattr values in inodes; not needed for file data
    | INCOMPAT_CSUM_SEED
    | 0x4000 // largedir: 3-level htree; directories are read linearly anyway
    | INCOMPAT_INLINE_DATA
    | INCOMPAT_ENCRYPT // listed, contents reported as encrypted
    | 0x20000; // casefold: names are stored as given

const COMPAT_NAMES: &[(u32, &str)] = &[
    (0x1, "dir_prealloc"),
    (0x2, "imagic_inodes"),
    (0x4, "has_journal"),
    (0x8, "ext_attr"),
    (0x10, "resize_inode"),
    (0x20, "dir_index"),
    (0x40, "lazy_bg"),
    (0x200, "sparse_super2"),
    (0x400, "fast_commit"),
    (0x800, "stable_inodes"),
    (0x1000, "orphan_file"),
];
const INCOMPAT_NAMES: &[(u32, &str)] = &[
    (0x1, "compression"),
    (0x2, "filetype"),
    (0x4, "needs_recovery"),
    (0x8, "journal_dev"),
    (0x10, "meta_bg"),
    (0x40, "extent"),
    (0x80, "64bit"),
    (0x100, "mmp"),
    (0x200, "flex_bg"),
    (0x400, "ea_inode"),
    (0x1000, "dirdata"),
    (0x2000, "metadata_csum_seed"),
    (0x4000, "large_dir"),
    (0x8000, "inline_data"),
    (0x10000, "encrypt"),
    (0x20000, "casefold"),
];
const RO_NAMES: &[(u32, &str)] = &[
    (0x1, "sparse_super"),
    (0x2, "large_file"),
    (0x4, "btree_dir"),
    (0x8, "huge_file"),
    (0x10, "uninit_bg"),
    (0x20, "dir_nlink"),
    (0x40, "extra_isize"),
    (0x80, "snapshot"),
    (0x100, "quota"),
    (0x200, "bigalloc"),
    (0x400, "metadata_csum"),
    (0x800, "replica"),
    (0x1000, "read-only"),
    (0x2000, "project"),
    (0x4000, "shared_blocks"),
    (0x8000, "verity"),
    (0x10000, "orphan_present"),
];

/// The fields of the superblock this reader uses.
#[derive(Debug, Clone)]
pub(crate) struct Super {
    pub raw: Vec<u8>,
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub free_blocks: u64,
    pub free_inodes: u32,
    pub first_data_block: u32,
    pub log_block_size: u32,
    pub log_cluster_size: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub wtime: u32,
    pub state: u16,
    pub first_ino: u32,
    pub inode_size: u32,
    pub block_group_nr: u16,
    pub compat: u32,
    pub incompat: u32,
    pub ro_compat: u32,
    pub uuid: [u8; 16],
    pub volume_name: Vec<u8>,
    pub last_mounted: Vec<u8>,
    pub journal_inum: u32,
    pub desc_size: u32,
    pub first_meta_bg: u32,
    pub mkfs_time: u32,
    pub jnl_blocks: [u32; 17],
    pub jnl_backup_type: u8,
    pub backup_bgs: [u32; 2],
    pub special_inodes: Vec<u32>,
    pub checksum_seed: u32,
    pub checksum: u32,
}

impl Super {
    /// Parse 1024 superblock bytes; `None` unless the magic matches and the
    /// geometry is self-consistent (see [`Super::sane`]).
    pub fn parse(b: &[u8]) -> Option<Super> {
        if b.len() < 1024 || le16(b, 0x38) != MAGIC {
            return None;
        }
        let rev_level = le32(b, 0x4C);
        let (first_ino, inode_size) = if rev_level == 0 {
            (11, 128)
        } else {
            (le32(b, 0x54), le16(b, 0x58) as u32)
        };
        let incompat = le32(b, 0x60);
        let is64 = incompat & INCOMPAT_64BIT != 0;
        let hi = |o: usize| if is64 { (le32(b, o) as u64) << 32 } else { 0 };
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[0x68..0x78]);
        let mut jnl_blocks = [0u32; 17];
        for (i, v) in jnl_blocks.iter_mut().enumerate() {
            *v = le32(b, 0x10C + 4 * i);
        }
        let desc_size = if is64 { le16(b, 0xFE) as u32 } else { 32 };
        let usr_q = le32(b, 0x240);
        let grp_q = le32(b, 0x244);
        let prj_q = le32(b, 0x26C);
        let orphan = le32(b, 0x280);
        let snap = le32(b, 0x180);
        let journal_inum = le32(b, 0xE0);
        let special_inodes = [usr_q, grp_q, prj_q, orphan, snap, journal_inum]
            .into_iter()
            .filter(|&i| i != 0)
            .collect();
        let checksum_seed = if incompat & INCOMPAT_CSUM_SEED != 0 {
            le32(b, 0x270)
        } else {
            crc32c(!0, &uuid)
        };
        let s = Super {
            raw: b[..1024].to_vec(),
            inodes_count: le32(b, 0x0),
            blocks_count: le32(b, 0x4) as u64 | hi(0x150),
            free_blocks: le32(b, 0xC) as u64 | hi(0x158),
            free_inodes: le32(b, 0x10),
            first_data_block: le32(b, 0x14),
            log_block_size: le32(b, 0x18),
            log_cluster_size: le32(b, 0x1C),
            blocks_per_group: le32(b, 0x20),
            inodes_per_group: le32(b, 0x28),
            wtime: le32(b, 0x30),
            state: le16(b, 0x3A),
            first_ino,
            inode_size,
            block_group_nr: le16(b, 0x5A),
            compat: le32(b, 0x5C),
            incompat,
            ro_compat: le32(b, 0x64),
            uuid,
            volume_name: trim0(&b[0x78..0x88]),
            last_mounted: trim0(&b[0x88..0xC8]),
            journal_inum,
            desc_size,
            first_meta_bg: le32(b, 0x104),
            mkfs_time: le32(b, 0x108),
            jnl_blocks,
            jnl_backup_type: b[0xFD],
            backup_bgs: [le32(b, 0x24C), le32(b, 0x250)],
            special_inodes,
            checksum_seed,
            checksum: le32(b, 0x3FC),
        };
        s.sane().then_some(s)
    }

    /// Geometry checks that reject garbage (and so send the reader to a
    /// backup superblock): block size 1 KiB to 64 KiB, per-group counts that
    /// fit one bitmap block, the inode count equal to groups x inodes per group
    /// (the Super Block page defines it that way), a valid inode size.
    fn sane(&self) -> bool {
        if self.log_block_size > 6 || self.log_cluster_size > 16 {
            return false;
        }
        let bs = self.block_size();
        let bits = bs * 8;
        let groups = self.groups_total();
        self.blocks_per_group > 0
            && (self.bigalloc() || self.blocks_per_group as u64 <= bits)
            && self.inodes_per_group > 0
            && self.inodes_per_group as u64 <= bits
            && self.inode_size >= 128
            && self.inode_size.is_power_of_two()
            && self.inode_size as u64 <= bs
            && self.first_data_block <= 1
            && self.blocks_count > self.first_data_block as u64
            // Byte positions must fit comfortably in 64 bits (1 EiB).
            && self.blocks_count.checked_mul(bs).is_some_and(|n| n <= 1 << 60)
            && groups > 0
            && groups.checked_mul(self.inodes_per_group as u64) == Some(self.inodes_count as u64)
            && (!self.is64()
                || (self.desc_size >= 32
                    && self.desc_size.is_power_of_two()
                    && (self.desc_size as u64) <= bs))
    }

    pub fn block_size(&self) -> u64 {
        1024u64 << self.log_block_size
    }

    pub fn is64(&self) -> bool {
        self.incompat & INCOMPAT_64BIT != 0
    }

    pub fn bigalloc(&self) -> bool {
        self.ro_compat & RO_BIGALLOC != 0
    }

    /// log2(blocks per cluster) (0 without bigalloc).
    pub fn cluster_shift(&self) -> u32 {
        if self.bigalloc() {
            self.log_cluster_size.saturating_sub(self.log_block_size)
        } else {
            0
        }
    }

    pub fn csum(&self) -> bool {
        self.ro_compat & RO_METADATA_CSUM != 0
    }

    pub fn filetype(&self) -> bool {
        self.incompat & INCOMPAT_FILETYPE != 0
    }

    pub fn has_journal(&self) -> bool {
        self.compat & COMPAT_HAS_JOURNAL != 0
    }

    /// Descriptor bytes per group.
    pub fn desc_bytes(&self) -> u64 {
        if self.is64() {
            self.desc_size as u64
        } else {
            32
        }
    }

    /// Block groups the superblock describes.
    pub fn groups_total(&self) -> u64 {
        let bpg = self.blocks_per_group as u64;
        if bpg == 0 {
            return 0;
        }
        (self
            .blocks_count
            .saturating_sub(self.first_data_block as u64))
        .div_ceil(bpg)
    }

    /// First block of group `g`.
    pub fn group_first_block(&self, g: u64) -> u64 {
        self.first_data_block as u64 + g.saturating_mul(self.blocks_per_group as u64)
    }

    /// Whether group `g` holds a superblock backup (and so a GDT copy).
    pub fn has_super(&self, g: u64) -> bool {
        if g == 0 {
            return true;
        }
        if self.compat & COMPAT_SPARSE_SUPER2 != 0 {
            return self.backup_bgs.iter().any(|&b| b as u64 == g);
        }
        if self.ro_compat & RO_SPARSE_SUPER == 0 {
            return true;
        }
        g == 1 || is_power(g, 3) || is_power(g, 5) || is_power(g, 7)
    }

    /// Which kind of ext the features describe.
    pub fn kind(&self) -> crate::FsKind {
        let ext4_in = INCOMPAT_EXTENTS
            | INCOMPAT_64BIT
            | INCOMPAT_FLEX_BG
            | INCOMPAT_INLINE_DATA
            | INCOMPAT_CSUM_SEED;
        let ext4_ro = RO_HUGE_FILE
            | RO_GDT_CSUM
            | RO_DIR_NLINK
            | RO_EXTRA_ISIZE
            | RO_METADATA_CSUM
            | RO_BIGALLOC;
        if self.incompat & ext4_in != 0 || self.ro_compat & ext4_ro != 0 {
            crate::FsKind::Ext4
        } else if self.has_journal() {
            crate::FsKind::Ext3
        } else {
            crate::FsKind::Ext2
        }
    }

    /// Incompatible features set that this reader does not understand.
    pub fn unsupported(&self) -> Vec<String> {
        let bad = self.incompat & !INCOMPAT_KNOWN;
        let mut v = Vec::new();
        for bit in 0..32 {
            let m = 1u32 << bit;
            if bad & m != 0 {
                v.push(INCOMPAT_NAMES.iter().find(|(b, _)| *b == m).map_or_else(
                    || format!("unknown incompat 0x{m:x}"),
                    |(_, n)| n.to_string(),
                ));
            }
        }
        v
    }

    /// Feature names, as `dumpe2fs` would list them.
    pub fn feature_names(&self) -> Vec<String> {
        let mut v = Vec::new();
        for (set, names) in [
            (self.compat, COMPAT_NAMES),
            (self.incompat, INCOMPAT_NAMES),
            (self.ro_compat, RO_NAMES),
        ] {
            for bit in 0..32 {
                let m = 1u32 << bit;
                if set & m != 0 {
                    v.push(
                        names
                            .iter()
                            .find(|(b, _)| *b == m)
                            .map_or_else(|| format!("0x{m:x}"), |(_, n)| n.to_string()),
                    );
                }
            }
        }
        v
    }

    /// Whether the stored superblock checksum matches (`None` without
    /// metadata_csum).
    pub fn checksum_ok(&self) -> Option<bool> {
        self.csum()
            .then(|| crc32c(!0, &self.raw[..0x3FC]) == self.checksum)
    }
}

fn trim0(b: &[u8]) -> Vec<u8> {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    b[..end].to_vec()
}

fn is_power(mut g: u64, base: u64) -> bool {
    while g > 1 && g.is_multiple_of(base) {
        g /= base;
    }
    g == 1
}

/// Where a usable superblock was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SbFrom {
    Primary,
    /// A backup at this byte position (group `group`).
    Backup {
        pos: u64,
        group: u64,
    },
}

/// Read the primary superblock.
pub(crate) fn primary<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<Super> {
    img.read_meta(SB_POS, 1024)
        .ok()
        .and_then(|b| Super::parse(&b))
}

/// Look for a backup superblock where mke2fs puts them with default
/// geometry (blocks per group = 8 x block size; groups 1, 3, 5, 7, 9, 25,
/// 27, 49, ...), for every block size. A candidate counts when it parses,
/// is sane and says it is the copy in the group it was found in.
pub(crate) fn find_backup<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<(Super, SbFrom)> {
    let mut groups: Vec<u64> = (1..2000u64)
        .filter(|&g| g == 1 || is_power(g, 3) || is_power(g, 5) || is_power(g, 7))
        .collect();
    groups.sort_unstable();
    for log in 0..=6u32 {
        let bs = 1024u64 << log;
        let bpg = bs * 8;
        let first = u64::from(bs == 1024);
        for &g in &groups {
            let pos = (first + g * bpg) * bs;
            if pos + 1024 > img.size() {
                break;
            }
            if let Some(s) = img.read_meta(pos, 1024).ok().and_then(|b| Super::parse(&b)) {
                if s.block_size() == bs && s.group_first_block(g) * bs == pos {
                    return Some((s, SbFrom::Backup { pos, group: g }));
                }
            }
        }
    }
    None
}

/// Slow search: every 1 KiB boundary in the first `limit` bytes, for volumes
/// made with non-default group sizes.
pub(crate) fn scan_backup<R: Read + Seek>(
    img: &mut DiscImage<R>,
    limit: u64,
) -> Option<(Super, SbFrom)> {
    const CHUNK: u64 = 1 << 20;
    let end = img.size().min(limit);
    let mut at = 2048u64;
    while at < end {
        let n = CHUNK.min(end - at);
        if let Ok(buf) = img.read_meta(at, n) {
            let mut o = 0usize;
            while o + 1024 <= buf.len() {
                if le16(&buf, o + 0x38) == MAGIC {
                    if let Some(s) = Super::parse(&buf[o..o + 1024]) {
                        let pos = at + o as u64;
                        let g = s.block_group_nr as u64;
                        if g > 0 && s.group_first_block(g) * s.block_size() == pos {
                            return Some((s, SbFrom::Backup { pos, group: g }));
                        }
                    }
                }
                o += 1024;
            }
        }
        at += n;
    }
    None
}

/// Group descriptor flags.
pub(crate) const BG_INODE_UNINIT: u16 = 0x1;
pub(crate) const BG_BLOCK_UNINIT: u16 = 0x2;

/// One block group descriptor.
#[derive(Debug, Clone, Default)]
pub(crate) struct Group {
    pub block_bitmap: u64,
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub flags: u16,
    pub itable_unused: u32,
    pub block_bitmap_csum: u32,
    pub inode_bitmap_csum: u32,
    /// Read from a backup copy of the descriptor table.
    pub from_backup: bool,
}

impl Group {
    pub fn parse(sb: &Super, d: &[u8]) -> Group {
        let big = sb.desc_bytes() >= 64;
        let hi32 = |o: usize| if big { (le32(d, o) as u64) << 32 } else { 0 };
        let hi16 = |o: usize| if big { (le16(d, o) as u32) << 16 } else { 0 };
        Group {
            block_bitmap: le32(d, 0) as u64 | hi32(0x20),
            inode_bitmap: le32(d, 4) as u64 | hi32(0x24),
            inode_table: le32(d, 8) as u64 | hi32(0x28),
            flags: le16(d, 0x12),
            itable_unused: le16(d, 0x1C) as u32 | hi16(0x32),
            block_bitmap_csum: le16(d, 0x18) as u32 | hi16(0x38),
            inode_bitmap_csum: le16(d, 0x1A) as u32 | hi16(0x3A),
            from_backup: false,
        }
    }

    /// Whether the descriptor points inside the volume.
    pub fn plausible(&self, sb: &Super) -> bool {
        let n = sb.blocks_count;
        let itb = (sb.inodes_per_group as u64 * sb.inode_size as u64).div_ceil(sb.block_size());
        self.block_bitmap < n
            && self.inode_bitmap < n
            && self.inode_table > 0
            && self.inode_table.saturating_add(itb) <= n
    }
}

/// Whether descriptor `d` of group `g` carries a valid checksum (`None` when
/// the volume has none).
pub(crate) fn desc_checksum_ok(sb: &Super, g: u64, d: &[u8]) -> Option<bool> {
    let stored = le16(d, 0x1E);
    let gle = (g as u32).to_le_bytes();
    if sb.csum() {
        let mut z = d.to_vec();
        z[0x1E] = 0;
        z[0x1F] = 0;
        let c = crc32c(crc32c(sb.checksum_seed, &gle), &z);
        Some(c as u16 == stored)
    } else if sb.ro_compat & RO_GDT_CSUM != 0 {
        let mut c = crc16(0xFFFF, &sb.uuid);
        c = crc16(c, &gle);
        c = crc16(c, &d[..0x1E]);
        if d.len() > 0x20 {
            c = crc16(c, &d[0x20..]);
        }
        Some(c == stored)
    } else {
        None
    }
}

/// Group 0 and the first groups holding superblock backups (at most 12).
pub(crate) fn backup_groups(sb: &Super) -> Vec<u64> {
    let n = sb.groups_total();
    let cand: Vec<u64> = if sb.compat & COMPAT_SPARSE_SUPER2 != 0 {
        vec![0, sb.backup_bgs[0] as u64, sb.backup_bgs[1] as u64]
    } else if sb.ro_compat & RO_SPARSE_SUPER == 0 {
        (0..12).collect()
    } else {
        let mut c = vec![0, 1];
        for base in [3u64, 5, 7] {
            let mut p = base;
            while p < n && c.len() < 64 {
                c.push(p);
                p = p.saturating_mul(base);
            }
        }
        c.sort_unstable();
        c
    };
    let mut v: Vec<u64> = cand
        .into_iter()
        .filter(|&h| h < n && (h == 0 || sb.has_super(h)))
        .collect();
    v.dedup();
    v.truncate(12);
    v
}

/// Where the descriptor of group `g` lives: block of the primary copy and of
/// the backups (byte offset within that block is the same for all).
pub(crate) fn desc_locations(sb: &Super, g: u64) -> (Vec<u64>, u64) {
    let bs = sb.block_size();
    let per_block = (bs / sb.desc_bytes()).max(1);
    let in_block = (g % per_block) * sb.desc_bytes();
    let mut v = Vec::new();
    let meta = sb.incompat & INCOMPAT_META_BG != 0;
    if meta && g / per_block >= sb.first_meta_bg as u64 {
        // meta_bg: each run of `per_block` groups keeps its descriptor block
        // in its first, second and last group.
        let first = g / per_block * per_block;
        for h in [first, first + 1, first + per_block - 1] {
            if h < sb.groups_total() {
                v.push(sb.group_first_block(h) + u64::from(sb.has_super(h)));
            }
        }
    } else {
        let idx = g / per_block;
        // A 1 KiB-block volume has the superblock in block 1 and the table
        // from block 2; larger blocks put both in block 0 / block 1. The
        // backups follow the superblock copies.
        for h in backup_groups(sb) {
            v.push(sb.group_first_block(h) + 1 + idx);
        }
    }
    v.dedup();
    (v, in_block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_groups() {
        let p: Vec<u64> = (0..100)
            .filter(|&g| g == 0 || g == 1 || is_power(g, 3) || is_power(g, 5) || is_power(g, 7))
            .collect();
        assert_eq!(p, vec![0, 1, 3, 5, 7, 9, 25, 27, 49, 81]);
    }

    #[test]
    fn garbage_is_not_a_superblock() {
        assert!(Super::parse(&[0u8; 1024]).is_none());
        let mut b = vec![0xFFu8; 1024];
        b[0x38] = 0x53;
        b[0x39] = 0xEF;
        assert!(Super::parse(&b).is_none());
        assert!(Super::parse(&b[..100]).is_none());
    }
}
