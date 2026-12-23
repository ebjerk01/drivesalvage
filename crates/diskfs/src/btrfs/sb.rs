// SPDX-License-Identifier: GPL-3.0-or-later
//! The btrfs superblock: its copies, the system chunk array and the four
//! backup roots.
//!
//! Provenance: written from the btrfs documentation "On-disk Format"
//! (btrfs-progs `Documentation/dev/On-disk-format.rst`, read 2026-12-23) and
//! the archived btrfs wiki page "Data Structures" (btrfs.wiki.kernel.org,
//! archive.org copy). The layout of `btrfs_root_backup` (15 little-endian
//! u64 fields, 4 unused u64, then 6 one-byte levels, 168 bytes) and the start
//! of the system chunk array at 0x32b were confirmed by observation: images
//! made by `mkfs.btrfs` 6.17 compared with `btrfs inspect-internal
//! dump-super -f` as a black box.

use std::io::{Read, Seek};

use drivesalvage_discfs::DiscImage;

use super::csum::CsumType;
use super::util::{le16, le32, le64};

/// `_BHRfS_M`.
pub(crate) const MAGIC: &[u8; 8] = b"_BHRfS_M";
/// Bytes of a superblock.
pub(crate) const SB_SIZE: usize = 4096;
/// Where the copies live (the primary first).
pub(crate) const SB_OFFSETS: [u64; 4] = [0x1_0000, 0x400_0000, 0x40_0000_0000, 0x4_0000_0000_0000];

pub(crate) const INCOMPAT_MIXED_BACKREF: u64 = 0x1;
pub(crate) const INCOMPAT_DEFAULT_SUBVOL: u64 = 0x2;
pub(crate) const INCOMPAT_MIXED_GROUPS: u64 = 0x4;
pub(crate) const INCOMPAT_COMPRESS_LZO: u64 = 0x8;
pub(crate) const INCOMPAT_COMPRESS_ZSTD: u64 = 0x10;
pub(crate) const INCOMPAT_BIG_METADATA: u64 = 0x20;
pub(crate) const INCOMPAT_EXTENDED_IREF: u64 = 0x40;
pub(crate) const INCOMPAT_RAID56: u64 = 0x80;
pub(crate) const INCOMPAT_SKINNY_METADATA: u64 = 0x100;
pub(crate) const INCOMPAT_NO_HOLES: u64 = 0x200;
pub(crate) const INCOMPAT_METADATA_UUID: u64 = 0x400;
pub(crate) const INCOMPAT_RAID1C34: u64 = 0x800;
pub(crate) const INCOMPAT_ZONED: u64 = 0x1000;
pub(crate) const INCOMPAT_EXTENT_TREE_V2: u64 = 0x2000;
pub(crate) const INCOMPAT_RAID_STRIPE_TREE: u64 = 0x4000;
pub(crate) const INCOMPAT_SIMPLE_QUOTA: u64 = 0x10000;

/// Incompatible features and their names, as `btrfs inspect-internal
/// dump-super` prints them.
const INCOMPAT_NAMES: [(u64, &str); 16] = [
    (INCOMPAT_MIXED_BACKREF, "MIXED_BACKREF"),
    (INCOMPAT_DEFAULT_SUBVOL, "DEFAULT_SUBVOL"),
    (INCOMPAT_MIXED_GROUPS, "MIXED_GROUPS"),
    (INCOMPAT_COMPRESS_LZO, "COMPRESS_LZO"),
    (INCOMPAT_COMPRESS_ZSTD, "COMPRESS_ZSTD"),
    (INCOMPAT_BIG_METADATA, "BIG_METADATA"),
    (INCOMPAT_EXTENDED_IREF, "EXTENDED_IREF"),
    (INCOMPAT_RAID56, "RAID56"),
    (INCOMPAT_SKINNY_METADATA, "SKINNY_METADATA"),
    (INCOMPAT_NO_HOLES, "NO_HOLES"),
    (INCOMPAT_METADATA_UUID, "METADATA_UUID"),
    (INCOMPAT_RAID1C34, "RAID1C34"),
    (INCOMPAT_ZONED, "ZONED"),
    (INCOMPAT_EXTENT_TREE_V2, "EXTENT_TREE_V2"),
    (INCOMPAT_RAID_STRIPE_TREE, "RAID_STRIPE_TREE"),
    (INCOMPAT_SIMPLE_QUOTA, "SIMPLE_QUOTA"),
];

/// Incompatible features this reader cannot follow (the trees are laid out
/// differently, or data does not live where the chunk tree says).
pub(crate) const INCOMPAT_UNREADABLE: u64 = INCOMPAT_EXTENT_TREE_V2 | INCOMPAT_RAID_STRIPE_TREE;

/// One backup root slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Backup {
    pub tree_root: u64,
    pub tree_root_gen: u64,
    pub chunk_root: u64,
    pub chunk_root_gen: u64,
    pub fs_root: u64,
    pub fs_root_gen: u64,
    pub csum_root: u64,
    pub tree_root_level: u8,
    pub chunk_root_level: u8,
    pub fs_root_level: u8,
    pub csum_root_level: u8,
}

/// A parsed superblock.
#[derive(Debug, Clone)]
pub(crate) struct Super {
    /// Disc byte position it was read from.
    pub pos: u64,
    /// Whether its checksum matched.
    pub csum_ok: bool,
    pub fsid: [u8; 16],
    pub metadata_uuid: [u8; 16],
    pub generation: u64,
    pub root: u64,
    pub chunk_root: u64,
    pub log_root: u64,
    pub total_bytes: u64,
    pub bytes_used: u64,
    pub num_devices: u64,
    pub sectorsize: u32,
    pub nodesize: u32,
    pub sys_chunk_array: Vec<u8>,
    pub chunk_root_generation: u64,
    pub incompat: u64,
    pub csum_type: u16,
    pub root_level: u8,
    pub chunk_root_level: u8,
    pub devid: u64,
    pub label: Vec<u8>,
    pub backups: [Backup; 4],
}

impl Super {
    /// Parse a 4 KiB superblock found at disc byte `pos`; `None` unless the
    /// magic is there and the geometry is sane.
    pub(crate) fn parse(b: &[u8], pos: u64) -> Option<Super> {
        if b.len() < SB_SIZE || &b[0x40..0x48] != MAGIC {
            return None;
        }
        let csum_type = le16(b, 0xc4);
        let csum_ok = CsumType::from_raw(csum_type)
            .map(|c| c.verify(&b[0x20..SB_SIZE], &b[0..0x20]))
            .unwrap_or(false);
        let sectorsize = le32(b, 0x90);
        let nodesize = le32(b, 0x94);
        let pow2 = |x: u32| x.is_power_of_two();
        if !pow2(sectorsize)
            || !(512..=65536).contains(&sectorsize)
            || !pow2(nodesize)
            || !(4096..=65536).contains(&nodesize)
            || nodesize < sectorsize
        {
            return None;
        }
        let n = (le32(b, 0xa0) as usize).min(0x800);
        let mut backups = [Backup::default(); 4];
        for (i, s) in backups.iter_mut().enumerate() {
            let o = 0xb2b + i * 168;
            let q = |k: usize| le64(b, o + 8 * k);
            *s = Backup {
                tree_root: q(0),
                tree_root_gen: q(1),
                chunk_root: q(2),
                chunk_root_gen: q(3),
                fs_root: q(6),
                fs_root_gen: q(7),
                csum_root: q(10),
                tree_root_level: b[o + 152],
                chunk_root_level: b[o + 153],
                fs_root_level: b[o + 155],
                csum_root_level: b[o + 157],
            };
        }
        let label_end = b[0x12b..0x22b]
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(0x100);
        let mut fsid = [0u8; 16];
        fsid.copy_from_slice(&b[0x20..0x30]);
        let mut metadata_uuid = [0u8; 16];
        metadata_uuid.copy_from_slice(&b[0x23b..0x24b]);
        let incompat = le64(b, 0xbc);
        if incompat & INCOMPAT_METADATA_UUID == 0 {
            metadata_uuid = fsid;
        }
        Some(Super {
            pos,
            csum_ok,
            fsid,
            metadata_uuid,
            generation: le64(b, 0x48),
            root: le64(b, 0x50),
            chunk_root: le64(b, 0x58),
            log_root: le64(b, 0x60),
            total_bytes: le64(b, 0x70),
            bytes_used: le64(b, 0x78),
            num_devices: le64(b, 0x88),
            sectorsize,
            nodesize,
            sys_chunk_array: b[0x32b..0x32b + n].to_vec(),
            chunk_root_generation: le64(b, 0xa4),
            incompat,
            csum_type,
            root_level: b[0xc6],
            chunk_root_level: b[0xc7],
            devid: le64(b, 0xc9),
            label: b[0x12b..0x12b + label_end].to_vec(),
            backups,
        })
    }

    /// Names of the incompatible feature bits set.
    pub(crate) fn feature_names(&self) -> Vec<String> {
        let mut v: Vec<String> = INCOMPAT_NAMES
            .iter()
            .filter(|(b, _)| self.incompat & b != 0)
            .map(|(_, n)| (*n).to_string())
            .collect();
        let known: u64 = INCOMPAT_NAMES.iter().map(|x| x.0).sum();
        let rest = self.incompat & !known;
        if rest != 0 {
            v.push(format!("unknown 0x{rest:x}"));
        }
        v
    }
}

/// Every superblock copy whose magic is there, primary first.
pub(crate) fn read_all<R: Read + Seek>(img: &mut DiscImage<R>) -> Vec<Super> {
    let mut v = Vec::new();
    for &pos in &SB_OFFSETS {
        if pos + SB_SIZE as u64 > img.size() {
            break;
        }
        if let Ok(b) = img.read_meta(pos, SB_SIZE as u64) {
            if let Some(s) = Super::parse(&b, pos) {
                // A copy records its own position.
                if le64(&b, 0x30) == pos {
                    v.push(s);
                }
            }
        }
    }
    v
}

/// Which copy was picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SbFrom {
    Primary,
    Copy { pos: u64, primary_bad: bool },
}

/// The superblock to use: the valid copy with the highest generation (the
/// primary when it is valid and newest).
pub(crate) fn pick(all: &[Super]) -> Option<(Super, SbFrom)> {
    let best = all
        .iter()
        .filter(|s| s.csum_ok)
        .max_by_key(|s| (s.generation, std::cmp::Reverse(s.pos)))?;
    let primary_ok = all.iter().any(|s| s.pos == SB_OFFSETS[0] && s.csum_ok);
    let from = if best.pos == SB_OFFSETS[0] {
        SbFrom::Primary
    } else {
        SbFrom::Copy {
            pos: best.pos,
            primary_bad: !primary_ok,
        }
    };
    Some((best.clone(), from))
}
