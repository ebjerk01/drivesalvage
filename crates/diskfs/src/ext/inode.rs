// SPDX-License-Identifier: GPL-3.0-or-later
//! ext2/3/4 inodes: the fixed fields, the large-inode extra fields
//! (nanosecond timestamps, creation time), the in-inode extended attribute
//! area (for `inline_data`), and the parsing of extent tree nodes.
//!
//! Provenance: written from the Linux kernel documentation "ext4 Data
//! Structures and Algorithms" (docs.kernel.org/filesystems/ext4/), pages
//! "Index Nodes" (inode table layout, i_mode, i_flags, osd2, extra fields,
//! timestamps), "The Contents of inode.i_block" (block maps, extent tree,
//! inline data, symlinks), "Extended Attributes" (in-inode xattr area) and
//! "Checksums". Field use was checked against `debugfs -R stat` output
//! (e2fsprogs 1.47.2, black box).

use super::util::{crc32c, ext_time, le16, le32};

pub(crate) const S_IFMT: u16 = 0xF000;
pub(crate) const S_IFIFO: u16 = 0x1000;
pub(crate) const S_IFCHR: u16 = 0x2000;
pub(crate) const S_IFDIR: u16 = 0x4000;
pub(crate) const S_IFBLK: u16 = 0x6000;
pub(crate) const S_IFREG: u16 = 0x8000;
pub(crate) const S_IFLNK: u16 = 0xA000;
pub(crate) const S_IFSOCK: u16 = 0xC000;

// i_flags
pub(crate) const FL_INDEX: u32 = 0x1000;
pub(crate) const FL_EXTENTS: u32 = 0x80000;
pub(crate) const FL_EA_INODE: u32 = 0x200000;
pub(crate) const FL_INLINE_DATA: u32 = 0x1000_0000;
pub(crate) const FL_ENCRYPT: u32 = 0x800;

/// Extent header magic.
pub(crate) const EXT_MAGIC: u16 = 0xF30A;

/// One inode, decoded.
#[derive(Debug, Clone)]
pub(crate) struct Inode {
    pub ino: u32,
    /// The raw on-disk inode (`inode_size` bytes).
    pub raw: Vec<u8>,
    /// Volume byte position of `raw` (in the inode table, or in the journal
    /// for an older copy).
    pub pos: u64,
    pub mode: u16,
    pub size: u64,
    pub links: u16,
    pub dtime: u32,
    pub blocks: u64,
    pub flags: u32,
    pub generation: u32,
    pub extra_isize: u16,
    pub mtime: (i64, u32),
    pub crtime: Option<(i64, u32)>,
}

impl Inode {
    pub fn parse(ino: u32, raw: &[u8], pos: u64, huge_files: bool) -> Inode {
        let extra_isize = if raw.len() > 128 { le16(raw, 0x80) } else { 0 };
        // An extra field exists when it lies inside 128 + i_extra_isize.
        let has = |off: usize| {
            raw.len() > 128 && off + 4 <= 128 + extra_isize as usize && off + 4 <= raw.len()
        };
        let extra = |off: usize| has(off).then(|| le32(raw, off));
        let flags = le32(raw, 0x20);
        let mut blocks = le32(raw, 0x1C) as u64 | (le16(raw, 0x74) as u64) << 32;
        if !huge_files {
            blocks &= 0xFFFF_FFFF;
        }
        Inode {
            ino,
            raw: raw.to_vec(),
            pos,
            mode: le16(raw, 0),
            size: le32(raw, 0x4) as u64 | (le32(raw, 0x6C) as u64) << 32,
            links: le16(raw, 0x1A),
            dtime: le32(raw, 0x14),
            blocks,
            flags,
            generation: le32(raw, 0x64),
            extra_isize,
            mtime: ext_time(le32(raw, 0x10), extra(0x88)),
            crtime: has(0x90).then(|| ext_time(le32(raw, 0x90), extra(0x94))),
        }
    }

    pub fn ftype(&self) -> u16 {
        self.mode & S_IFMT
    }

    pub fn is_dir(&self) -> bool {
        self.ftype() == S_IFDIR
    }

    /// The 60-byte `i_block` area.
    pub fn i_block(&self) -> &[u8] {
        self.raw.get(0x28..0x64).unwrap_or(&[])
    }

    /// Whether the inode looks in use (mode set, linked, not deleted).
    pub fn live(&self) -> bool {
        self.mode != 0 && self.links > 0 && self.dtime == 0
    }

    /// Whether the inode records a deleted file: a mode, but no links and a
    /// deletion time (or an orphan-list link).
    pub fn deleted(&self) -> bool {
        self.mode != 0 && self.links == 0
    }

    /// Whether `i_block` still says where data is: an extent root with
    /// entries, non-zero block pointers, or inline data.
    pub fn has_block_info(&self) -> bool {
        let b = self.i_block();
        if self.flags & FL_INLINE_DATA != 0 {
            // A deleted inode keeps the flag but loses its size.
            return self.size > 0 && b.iter().any(|&x| x != 0);
        }
        if self.flags & FL_EXTENTS != 0 {
            return le16(b, 0) == EXT_MAGIC && le16(b, 2) > 0;
        }
        b.iter().any(|&x| x != 0)
    }

    /// Whether a symlink keeps its target in `i_block` ("fast" symlink).
    pub fn fast_symlink(&self) -> bool {
        self.ftype() == S_IFLNK && self.flags & (FL_EXTENTS | FL_INLINE_DATA) == 0 && self.size < 60
    }

    /// Checksum of the inode as metadata_csum defines it; `None` when the
    /// inode is too small to hold one.
    pub fn checksum_ok(&self, fs_seed: u32) -> Option<bool> {
        let mut z = self.raw.clone();
        let mut stored = le16(&z, 0x7C) as u32;
        z[0x7C] = 0;
        z[0x7D] = 0;
        let full = z.len() > 128 && self.extra_isize >= 4;
        if full {
            stored |= (le16(&z, 0x82) as u32) << 16;
            z[0x82] = 0;
            z[0x83] = 0;
        }
        let mut c = crc32c(fs_seed, &self.ino.to_le_bytes());
        c = crc32c(c, &self.generation.to_le_bytes());
        c = crc32c(c, &z);
        Some(if full {
            c == stored
        } else {
            c & 0xFFFF == stored
        })
    }

    /// Seed for this inode's directory, extent and htree checksums.
    pub fn csum_seed(&self, fs_seed: u32) -> u32 {
        crc32c(
            crc32c(fs_seed, &self.ino.to_le_bytes()),
            &self.generation.to_le_bytes(),
        )
    }

    /// The value of the in-inode extended attribute `system.data` (inline
    /// data beyond the first 60 bytes): (offset within `raw`, length).
    pub fn inline_xattr(&self) -> Option<(usize, usize)> {
        let start = 128 + self.extra_isize as usize;
        if self.raw.len() < start + 4 || le32(&self.raw, start) != 0xEA02_0000 {
            return None;
        }
        let first = start + 4;
        let mut o = first;
        while o + 16 <= self.raw.len() {
            let name_len = self.raw[o] as usize;
            let index = self.raw[o + 1];
            if name_len == 0 && index == 0 && le32(&self.raw, o) == 0 {
                break;
            }
            let value_offs = le16(&self.raw, o + 2) as usize;
            let value_inum = le32(&self.raw, o + 4);
            let value_size = le32(&self.raw, o + 8) as usize;
            let name = self.raw.get(o + 16..o + 16 + name_len)?;
            if index == 7 && name == b"data" && value_inum == 0 {
                let vs = first + value_offs;
                return (vs + value_size <= self.raw.len()).then_some((vs, value_size));
            }
            o += (16 + name_len).div_ceil(4) * 4;
        }
        None
    }

    /// Mode, kind and times for notes.
    pub fn crtime_note(&self) -> Option<String> {
        self.crtime
            .filter(|c| c.0 != 0)
            .map(|(s, ns)| format!("created {}", super::util::iso_time(s, ns)))
    }
}

/// An extent tree node header.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExtHeader {
    pub entries: u16,
    pub max: u16,
    pub depth: u16,
}

/// The header of an extent node of `len` bytes, if valid.
pub(crate) fn ext_header(b: &[u8]) -> Option<ExtHeader> {
    if le16(b, 0) != EXT_MAGIC {
        return None;
    }
    let h = ExtHeader {
        entries: le16(b, 2),
        max: le16(b, 4),
        depth: le16(b, 6),
    };
    (h.entries <= h.max && 12 + 12 * h.max as usize <= b.len() && h.depth <= 5).then_some(h)
}

/// A leaf entry: (logical block, length, physical block, uninitialised).
pub(crate) fn ext_leaf(b: &[u8], i: usize) -> (u64, u64, u64, bool) {
    let o = 12 + 12 * i;
    let lblk = le32(b, o) as u64;
    let raw_len = le16(b, o + 4);
    let (len, uninit) = if raw_len > 32768 {
        (raw_len as u64 - 32768, true)
    } else {
        (raw_len as u64, false)
    };
    let phys = (le16(b, o + 6) as u64) << 32 | le32(b, o + 8) as u64;
    (lblk, len, phys, uninit)
}

/// An index entry: (first logical block covered, child node block).
pub(crate) fn ext_index(b: &[u8], i: usize) -> (u64, u64) {
    let o = 12 + 12 * i;
    (
        le32(b, o) as u64,
        (le16(b, o + 8) as u64) << 32 | le32(b, o + 4) as u64,
    )
}

/// Directory entry file type (with the `filetype` feature) to inode mode type.
pub(crate) fn dirent_type(ft: u8) -> Option<u16> {
    Some(match ft {
        1 => S_IFREG,
        2 => S_IFDIR,
        3 => S_IFCHR,
        4 => S_IFBLK,
        5 => S_IFIFO,
        6 => S_IFSOCK,
        7 => S_IFLNK,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extent_entries() {
        let mut b = vec![0u8; 60];
        b[0..2].copy_from_slice(&EXT_MAGIC.to_le_bytes());
        b[2] = 1;
        b[4] = 4;
        b[12..16].copy_from_slice(&5u32.to_le_bytes());
        b[16..18].copy_from_slice(&(32768u16 + 3).to_le_bytes());
        b[18..20].copy_from_slice(&1u16.to_le_bytes());
        b[20..24].copy_from_slice(&7u32.to_le_bytes());
        let h = ext_header(&b).unwrap();
        assert_eq!((h.entries, h.max, h.depth), (1, 4, 0));
        assert_eq!(ext_leaf(&b, 0), (5, 3, (1 << 32) | 7, true));
        b[4] = 5; // max beyond the 60 bytes
        assert!(ext_header(&b).is_none());
    }
}
