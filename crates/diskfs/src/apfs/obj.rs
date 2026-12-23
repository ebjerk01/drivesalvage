// SPDX-License-Identifier: GPL-3.0-or-later
//! APFS objects: the common header, its Fletcher-64 checksum, and the
//! container and volume superblocks.
//!
//! Provenance: "Apple File System Reference" (Apple, 2020-06-22): Objects
//! (obj_phys_t, object types and flags), Container (nx_superblock_t),
//! Volumes (apfs_superblock_t). The checksum is the Fletcher-64 the
//! reference names, over 32-bit little-endian words of the object after
//! the checksum field, checked against `mkapfs` output (apfsprogs, as a
//! black box).

pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

pub(crate) const TYPE_NX_SUPERBLOCK: u32 = 0x1;
pub(crate) const TYPE_BTREE: u32 = 0x2;
pub(crate) const TYPE_BTREE_NODE: u32 = 0x3;
pub(crate) const TYPE_OMAP: u32 = 0xb;
pub(crate) const TYPE_FS: u32 = 0xd;

const NX_MAGIC: &[u8; 4] = b"NXSB";
const APFS_MAGIC: &[u8; 4] = b"APSB";

/// Fletcher-64 over `b[8..]`.
pub(crate) fn fletcher64(b: &[u8]) -> u64 {
    const M: u64 = 0xffff_ffff;
    let (mut s1, mut s2) = (0u64, 0u64);
    for w in b[8..].as_chunks::<4>().0 {
        s1 = (s1 + u32::from_le_bytes(*w) as u64) % M;
        s2 = (s2 + s1) % M;
    }
    let c1 = M - (s1 + s2) % M;
    let c2 = M - (s1 + c1) % M;
    (c2 << 32) | c1
}

/// Whether the object's stored checksum matches.
pub(crate) fn cksum_ok(b: &[u8]) -> bool {
    b.len() >= 64 && b.len().is_multiple_of(4) && le64(b, 0) == fletcher64(b)
}

/// The object type (low 16 bits of `o_type`).
pub(crate) fn obj_type(b: &[u8]) -> u32 {
    le32(b, 24) & 0xffff
}

/// A container superblock.
#[derive(Debug, Clone)]
pub(crate) struct Nx {
    pub xid: u64,
    pub block_size: u64,
    pub block_count: u64,
    pub incompat: u64,
    pub uuid: [u8; 16],
    pub desc_blocks: u32,
    pub desc_base: u64,
    pub omap_oid: u64,
    pub fs_oids: Vec<u64>,
}

impl Nx {
    pub(crate) fn parse(b: &[u8]) -> Option<Nx> {
        if b.len() < 4096
            || &b[32..36] != NX_MAGIC
            || obj_type(b) != TYPE_NX_SUPERBLOCK
            || !cksum_ok(b)
        {
            return None;
        }
        let block_size = le32(b, 36) as u64;
        if !block_size.is_power_of_two() || !(4096..=65536).contains(&block_size) {
            return None;
        }
        let max = (le32(b, 180) as usize).clamp(1, 100);
        let fs_oids = (0..max)
            .map(|i| le64(b, 184 + 8 * i))
            .filter(|&o| o != 0)
            .collect();
        Some(Nx {
            xid: le64(b, 16),
            block_size,
            block_count: le64(b, 40),
            incompat: le64(b, 64),
            uuid: b[72..88].try_into().unwrap(),
            desc_blocks: le32(b, 104),
            desc_base: le64(b, 112),
            omap_oid: le64(b, 160),
            fs_oids,
        })
    }
}

/// A volume superblock.
#[derive(Debug, Clone)]
pub(crate) struct Vsb {
    pub xid: u64,
    pub fs_index: u32,
    pub incompat: u64,
    pub omap_oid: u64,
    pub root_tree_oid: u64,
    pub snap_meta_tree_oid: u64,
    pub num_files: u64,
    pub num_dirs: u64,
    pub num_symlinks: u64,
    pub uuid: [u8; 16],
    pub fs_flags: u64,
    pub name: Vec<u8>,
    pub role: u16,
    pub fext_tree_oid: u64,
    pub formatted_by: Vec<u8>,
}

pub(crate) const FS_UNENCRYPTED: u64 = 0x1;
pub(crate) const INCOMPAT_CASE_INSENSITIVE: u64 = 0x1;
pub(crate) const INCOMPAT_SEALED: u64 = 0x20;

impl Vsb {
    pub(crate) fn parse(b: &[u8]) -> Option<Vsb> {
        if b.len() < 4096 || &b[32..36] != APFS_MAGIC || obj_type(b) != TYPE_FS || !cksum_ok(b) {
            return None;
        }
        let cut = |s: &[u8]| s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())].to_vec();
        Some(Vsb {
            xid: le64(b, 16),
            fs_index: le32(b, 36),
            incompat: le64(b, 56),
            omap_oid: le64(b, 128),
            root_tree_oid: le64(b, 136),
            snap_meta_tree_oid: le64(b, 152),
            num_files: le64(b, 184),
            num_dirs: le64(b, 192),
            num_symlinks: le64(b, 200),
            uuid: b[240..256].try_into().unwrap(),
            fs_flags: le64(b, 264),
            formatted_by: cut(&b[272..304]),
            name: cut(&b[704..960]),
            role: le16(b, 964),
            fext_tree_oid: le64(b, 1032),
        })
    }

    pub(crate) fn encrypted(&self) -> bool {
        self.fs_flags & FS_UNENCRYPTED == 0
    }

    pub(crate) fn role_name(&self) -> &'static str {
        match self.role {
            0 => "none",
            0x1 => "system",
            0x2 => "user",
            0x4 => "recovery",
            0x8 => "vm",
            0x10 => "preboot",
            0x20 => "installer",
            0x40 => "data",
            0x80 => "baseband",
            0xc0 => "update",
            0x100 => "xart",
            0x140 => "hardware",
            0x180 => "backup",
            0x1c0 => "sidecar",
            0x240 => "enterprise",
            0x2c0 => "prelogin",
            _ => "other",
        }
    }
}
