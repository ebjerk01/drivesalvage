// SPDX-License-Identifier: GPL-3.0-or-later
//! btrfs item bodies: inode items, directory entries, file extents, root
//! items and references, and the collection of one file tree.
//!
//! Provenance: written from the item layouts in the btrfs documentation
//! ("On-disk Format": INODE_REF, DIR_ITEM, DIR_INDEX, EXTENT_DATA,
//! ROOT_REF) and the archived btrfs wiki page "Data Structures"
//! (`btrfs_inode_item`, `btrfs_dir_item`, `btrfs_file_extent_item`,
//! `btrfs_root_item`, `btrfs_timespec`). Item type numbers are those the
//! documentation and `btrfs inspect-internal dump-tree` show.

use std::collections::{BTreeMap, HashMap};

use super::util::{le16, le32, le64, Key};

pub(crate) const INODE_ITEM: u8 = 1;
pub(crate) const INODE_REF: u8 = 12;
pub(crate) const INODE_EXTREF: u8 = 13;
pub(crate) const ORPHAN_ITEM: u8 = 48;
pub(crate) const DIR_ITEM: u8 = 84;
pub(crate) const DIR_INDEX: u8 = 96;
pub(crate) const EXTENT_DATA: u8 = 108;
pub(crate) const EXTENT_CSUM: u8 = 128;
pub(crate) const ROOT_ITEM: u8 = 132;
pub(crate) const ROOT_BACKREF: u8 = 144;

pub(crate) const FS_TREE: u64 = 5;
pub(crate) const ROOT_TREE_DIR: u64 = 6;
pub(crate) const CSUM_TREE: u64 = 7;
pub(crate) const FIRST_FREE: u64 = 256;
/// `BTRFS_LAST_FREE_OBJECTID` (-256).
pub(crate) const LAST_FREE: u64 = u64::MAX - 255;
pub(crate) const ORPHAN_OBJECTID: u64 = u64::MAX - 4;
pub(crate) const CSUM_OBJECTID: u64 = u64::MAX - 9;

pub(crate) const FT_REG_FILE: u8 = 1;
pub(crate) const FT_DIR: u8 = 2;
pub(crate) const FT_SYMLINK: u8 = 7;

/// Whether a tree id is a file tree (the top level or a subvolume).
pub(crate) fn is_fs_tree(id: u64) -> bool {
    id == FS_TREE || (FIRST_FREE..=LAST_FREE).contains(&id)
}

/// `btrfs_timespec`: seconds and nanoseconds.
pub(crate) fn timespec(b: &[u8], o: usize) -> (i64, u32) {
    (le64(b, o) as i64, le32(b, o + 8))
}

/// The fields of `btrfs_inode_item` we use.
#[derive(Debug, Clone, Default)]
pub(crate) struct InodeItem {
    pub generation: u64,
    pub size: u64,
    pub nbytes: u64,
    pub nlink: u32,
    pub mode: u32,
    pub flags: u64,
    pub mtime: (i64, u32),
}

impl InodeItem {
    pub(crate) fn parse(b: &[u8]) -> Option<InodeItem> {
        if b.len() < 160 {
            return None;
        }
        Some(InodeItem {
            generation: le64(b, 0),
            size: le64(b, 16),
            nbytes: le64(b, 24),
            nlink: le32(b, 40),
            mode: le32(b, 52),
            flags: le64(b, 64),
            mtime: timespec(b, 136),
        })
    }
}

/// One directory entry (`btrfs_dir_item` plus name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dirent {
    pub location: Key,
    pub ty: u8,
    pub name: Vec<u8>,
    pub index: u64,
}

/// The entries packed in a DIR_ITEM / DIR_INDEX / XATTR_ITEM body.
pub(crate) fn dir_items(b: &[u8], index: u64) -> Vec<Dirent> {
    let mut v = Vec::new();
    let mut o = 0usize;
    while o + 30 <= b.len() {
        let data_len = le16(b, o + 25) as usize;
        let name_len = le16(b, o + 27) as usize;
        let end = o + 30 + name_len + data_len;
        if name_len == 0 || end > b.len() {
            break;
        }
        v.push(Dirent {
            location: Key::parse(b, o),
            ty: b[o + 29],
            name: b[o + 30..o + 30 + name_len].to_vec(),
            index,
        });
        o = end;
    }
    v
}

/// `(index, name)` pairs of an INODE_REF body.
pub(crate) fn inode_refs(b: &[u8]) -> Vec<(u64, Vec<u8>)> {
    let mut v = Vec::new();
    let mut o = 0usize;
    while o + 10 <= b.len() {
        let n = le16(b, o + 8) as usize;
        if n == 0 || o + 10 + n > b.len() {
            break;
        }
        v.push((le64(b, o), b[o + 10..o + 10 + n].to_vec()));
        o += 10 + n;
    }
    v
}

/// `(parent, index, name)` triples of an INODE_EXTREF body.
pub(crate) fn inode_extrefs(b: &[u8]) -> Vec<(u64, u64, Vec<u8>)> {
    let mut v = Vec::new();
    let mut o = 0usize;
    while o + 18 <= b.len() {
        let n = le16(b, o + 16) as usize;
        if n == 0 || o + 18 + n > b.len() {
            break;
        }
        v.push((le64(b, o), le64(b, o + 8), b[o + 18..o + 18 + n].to_vec()));
        o += 18 + n;
    }
    v
}

/// A file extent item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileExtent {
    Inline {
        compression: u8,
        encoded: bool,
        ram_bytes: u64,
        data: Vec<u8>,
    },
    Regular {
        compression: u8,
        encoded: bool,
        prealloc: bool,
        ram_bytes: u64,
        disk_bytenr: u64,
        disk_num_bytes: u64,
        offset: u64,
        num_bytes: u64,
    },
}

impl FileExtent {
    pub(crate) fn parse(b: &[u8]) -> Option<FileExtent> {
        if b.len() < 21 {
            return None;
        }
        let compression = b[16];
        let encoded = b[17] != 0 || le16(b, 18) != 0;
        let ram_bytes = le64(b, 8);
        match b[20] {
            0 => Some(FileExtent::Inline {
                compression,
                encoded,
                ram_bytes,
                data: b[21..].to_vec(),
            }),
            t @ (1 | 2) if b.len() >= 53 => Some(FileExtent::Regular {
                compression,
                encoded,
                prealloc: t == 2,
                ram_bytes,
                disk_bytenr: le64(b, 21),
                disk_num_bytes: le64(b, 29),
                offset: le64(b, 37),
                num_bytes: le64(b, 45),
            }),
            _ => None,
        }
    }
}

/// The fields of `btrfs_root_item` we use.
#[derive(Debug, Clone, Default)]
pub(crate) struct RootItem {
    pub generation: u64,
    pub root_dirid: u64,
    pub bytenr: u64,
    pub flags: u64,
    pub refs: u32,
    pub level: u8,
    pub uuid: [u8; 16],
    pub parent_uuid: [u8; 16],
    pub otime: Option<(i64, u32)>,
}

impl RootItem {
    pub(crate) fn parse(b: &[u8]) -> Option<RootItem> {
        if b.len() < 239 {
            return None;
        }
        let mut r = RootItem {
            generation: le64(b, 160),
            root_dirid: le64(b, 168),
            bytenr: le64(b, 176),
            flags: le64(b, 208),
            refs: le32(b, 216),
            level: b[238],
            ..RootItem::default()
        };
        if b.len() >= 351 && le64(b, 239) == r.generation {
            r.uuid.copy_from_slice(&b[247..263]);
            r.parent_uuid.copy_from_slice(&b[263..279]);
            r.otime = Some(timespec(b, 339));
        }
        Some(r)
    }

    pub(crate) fn readonly(&self) -> bool {
        self.flags & 1 != 0
    }
}

/// Everything of one file tree we use, by inode number.
#[derive(Debug, Default)]
pub(crate) struct FsTree {
    pub id: u64,
    pub inodes: HashMap<u64, InodeItem>,
    /// Directory -> entries by index (DIR_INDEX).
    pub index: HashMap<u64, BTreeMap<u64, Dirent>>,
    /// Directory -> entries by name hash (DIR_ITEM).
    pub items: HashMap<u64, Vec<Dirent>>,
    /// Inode -> (file offset, extent).
    pub extents: HashMap<u64, Vec<(u64, FileExtent)>>,
    /// Inode -> (parent directory, name).
    pub refs: HashMap<u64, Vec<(u64, Vec<u8>)>>,
    /// Inodes with an orphan item (deleted while open, or mid-delete).
    pub orphans: Vec<u64>,
    /// Bytes of items whose body could not be parsed.
    pub bad_items: u64,
}

impl FsTree {
    /// Take one leaf item of the tree.
    pub(crate) fn add(&mut self, k: Key, d: &[u8]) {
        match k.ty {
            INODE_ITEM => match InodeItem::parse(d) {
                Some(i) => {
                    self.inodes.insert(k.objectid, i);
                }
                None => self.bad_items += 1,
            },
            INODE_REF => {
                let r = self.refs.entry(k.objectid).or_default();
                for (_, name) in inode_refs(d) {
                    r.push((k.offset, name));
                }
            }
            INODE_EXTREF => {
                let r = self.refs.entry(k.objectid).or_default();
                for (parent, _, name) in inode_extrefs(d) {
                    r.push((parent, name));
                }
            }
            DIR_INDEX => {
                if let Some(e) = dir_items(d, k.offset).into_iter().next() {
                    self.index
                        .entry(k.objectid)
                        .or_default()
                        .insert(k.offset, e);
                } else {
                    self.bad_items += 1;
                }
            }
            DIR_ITEM => {
                let v = dir_items(d, u64::MAX);
                if v.is_empty() {
                    self.bad_items += 1;
                }
                self.items.entry(k.objectid).or_default().extend(v);
            }
            EXTENT_DATA => match FileExtent::parse(d) {
                Some(x) => self
                    .extents
                    .entry(k.objectid)
                    .or_default()
                    .push((k.offset, x)),
                None => self.bad_items += 1,
            },
            ORPHAN_ITEM if k.objectid == ORPHAN_OBJECTID => self.orphans.push(k.offset),
            _ => {}
        }
    }

    /// The entries of directory `dir`: by index, plus names only the
    /// name-hash items have (their index item was lost).
    pub(crate) fn children(&self, dir: u64) -> Vec<Dirent> {
        let mut v: Vec<Dirent> = self
            .index
            .get(&dir)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        if let Some(items) = self.items.get(&dir) {
            for it in items {
                if !v.iter().any(|e| e.name == it.name) {
                    v.push(it.clone());
                }
            }
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_survive_garbage() {
        for n in 0..200usize {
            let b: Vec<u8> = (0..n).map(|i| (i * 37 + n) as u8).collect();
            let _ = dir_items(&b, 0);
            let _ = inode_refs(&b);
            let _ = inode_extrefs(&b);
            let _ = FileExtent::parse(&b);
            let _ = RootItem::parse(&b);
            let _ = InodeItem::parse(&b);
            let mut t = FsTree::default();
            for ty in 0..=255u8 {
                t.add(Key::new(1, ty, 0), &b);
            }
        }
    }

    #[test]
    fn dir_item_with_two_names() {
        let mut b = Vec::new();
        for (name, ino) in [(&b"a"[..], 257u64), (&b"bc"[..], 258)] {
            b.extend_from_slice(&ino.to_le_bytes());
            b.push(INODE_ITEM);
            b.extend_from_slice(&0u64.to_le_bytes());
            b.extend_from_slice(&7u64.to_le_bytes());
            b.extend_from_slice(&0u16.to_le_bytes());
            b.extend_from_slice(&(name.len() as u16).to_le_bytes());
            b.push(FT_REG_FILE);
            b.extend_from_slice(name);
        }
        let v = dir_items(&b, 3);
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].name, b"bc");
        assert_eq!(v[1].location.objectid, 258);
    }
}
