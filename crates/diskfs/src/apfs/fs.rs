// SPDX-License-Identifier: GPL-3.0-or-later
//! An APFS volume's file-system tree: inodes, directory records, file
//! extents, extended attributes and snapshots, turned into entries.
//!
//! Provenance: "Apple File System Reference" (2020-06-22): File-System
//! Objects (j_key_t, j_inode_val_t, j_drec_hashed_key_t, j_drec_val_t,
//! j_xattr_key_t/val_t, inode numbers and flags), Data Streams
//! (j_file_extent_key_t/val_t, j_dstream_t, j_xattr_dstream_t), Extended
//! Fields (xf_blob_t, x_field_t), Snapshot Metadata, Sealed Volumes
//! (fext_tree_key_t/val_t).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek};

use drivesalvage_discfs::report::file_damage;
use drivesalvage_discfs::{
    BadRanges, ByteRange, Entry, EntryKind, Extent, Severity, Source, Status,
};

use super::obj::{le16, le32, le64, Vsb};
use super::{Ctx, Omap};
use crate::ext::util::{iso_time, name_text};
use crate::FsOptions;

/// Folder (not on the volume) for files no readable directory names.
pub const LOST_DIR: &str = "lost+found-recovered";

const OBJ_ID_MASK: u64 = 0x0fff_ffff_ffff_ffff;
const T_SNAP_METADATA: u64 = 1;
const T_INODE: u64 = 3;
const T_XATTR: u64 = 4;
const T_FILE_EXTENT: u64 = 8;
const T_DIR_REC: u64 = 9;
const ROOT_DIR: u64 = 2;
const PRIV_DIR: u64 = 3;
const XATTR_EMBEDDED: u16 = 0x2;
const XF_DSTREAM: u8 = 8;
const UF_COMPRESSED: u32 = 0x20;
const INODE_IS_APFS_PRIVATE: u64 = 0x1;
const LEN_MASK: u64 = 0x00ff_ffff_ffff_ffff;
const S_IFMT: u16 = 0o170000;
const MAX_DEPTH: usize = 4096;

#[derive(Debug, Clone, Default)]
struct Ino {
    parent: u64,
    private: u64,
    mtime: u64,
    mode: u16,
    nlink: u32,
    bsd_flags: u32,
    iflags: u64,
    size: Option<u64>,
}

#[derive(Debug, Default)]
struct Records {
    inodes: HashMap<u64, Ino>,
    children: HashMap<u64, Vec<(Vec<u8>, u64)>>,
    extents: HashMap<u64, BTreeMap<u64, (u64, u64, u64)>>,
    symlinks: HashMap<u64, Vec<u8>>,
    compressed: HashSet<u64>,
    snapshots: Vec<(u64, Vec<u8>)>,
}

/// The xfields of an inode value starting at `o`: (type, data).
fn xfields(v: &[u8], o: usize) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    if v.len() < o + 4 {
        return out;
    }
    let n = le16(v, o) as usize;
    let mut data = o + 4 + 4 * n;
    for i in 0..n {
        let h = o + 4 + 4 * i;
        if h + 4 > v.len() {
            break;
        }
        let (t, sz) = (v[h], le16(v, h + 2) as usize);
        if data + sz > v.len() {
            break;
        }
        out.push((t, &v[data..data + sz]));
        data += sz.div_ceil(8) * 8;
    }
    out
}

fn strip_nul(s: &[u8]) -> Vec<u8> {
    s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())].to_vec()
}

impl Records {
    fn add(&mut self, k: &[u8], v: &[u8]) {
        if k.len() < 8 {
            return;
        }
        let id = le64(k, 0) & OBJ_ID_MASK;
        match le64(k, 0) >> 60 {
            T_INODE if v.len() >= 92 => {
                let mut i = Ino {
                    parent: le64(v, 0),
                    private: le64(v, 8),
                    mtime: le64(v, 24),
                    iflags: le64(v, 48),
                    nlink: le32(v, 56),
                    bsd_flags: le32(v, 68),
                    mode: le16(v, 80),
                    size: None,
                };
                for (t, d) in xfields(v, 92) {
                    if t == XF_DSTREAM && d.len() >= 8 {
                        i.size = Some(le64(d, 0));
                    }
                }
                self.inodes.insert(id, i);
            }
            T_DIR_REC if v.len() >= 18 => {
                let name = if k.len() >= 12 && 12 + (le32(k, 8) & 0x3ff) as usize == k.len() {
                    strip_nul(&k[12..])
                } else if k.len() >= 10 && 10 + le16(k, 8) as usize == k.len() {
                    strip_nul(&k[10..])
                } else {
                    return;
                };
                if !name.is_empty() {
                    self.children
                        .entry(id)
                        .or_default()
                        .push((name, le64(v, 0)));
                }
            }
            T_FILE_EXTENT if k.len() >= 16 && v.len() >= 24 => {
                let m = self.extents.entry(id).or_default();
                if m.len() < 10_000_000 {
                    m.insert(le64(k, 8), (le64(v, 0) & LEN_MASK, le64(v, 8), le64(v, 16)));
                }
            }
            T_XATTR if k.len() >= 10 && v.len() >= 4 => {
                let nl = le16(k, 8) as usize;
                let name = strip_nul(&k[10..(10 + nl).min(k.len())]);
                let (flags, len) = (le16(v, 0), le16(v, 2) as usize);
                if name == b"com.apple.fs.symlink"
                    && flags & XATTR_EMBEDDED != 0
                    && v.len() >= 4 + len
                {
                    self.symlinks.insert(id, strip_nul(&v[4..4 + len]));
                } else if name == b"com.apple.decmpfs" {
                    self.compressed.insert(id);
                }
            }
            T_SNAP_METADATA if v.len() >= 50 => {
                let nl = le16(v, 48) as usize;
                self.snapshots
                    .push((id, strip_nul(&v[50..(50 + nl).min(v.len())])));
            }
            _ => {}
        }
    }
}

/// What one volume gives.
#[derive(Debug, Default)]
pub(crate) struct VolOut {
    pub entries: Vec<Entry>,
    pub deleted: Vec<Entry>,
    pub details: BTreeMap<String, String>,
}

fn kind_of(mode: u16) -> EntryKind {
    match mode & S_IFMT {
        0o040000 => EntryKind::Directory,
        0o100000 => EntryKind::File,
        0o120000 => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

fn set_status(e: &mut Entry, bad: Vec<ByteRange>) {
    if e.is_unknown() {
        return;
    }
    let r = BadRanges::from_ranges(bad).ranges().to_vec();
    e.status = if r.is_empty() {
        Status::Intact
    } else {
        Status::Damaged {
            bad_bytes: r.iter().map(ByteRange::len).sum(),
            bad_byte_ranges: r,
        }
    };
}

struct Builder<'r, 'c, 'a, R> {
    ctx: &'c mut Ctx<'a, R>,
    rec: &'r Records,
    encrypted: bool,
    damaged_tree: bool,
    reached: HashSet<u64>,
    entries: Vec<Entry>,
}

impl<R: Read + Seek> Builder<'_, '_, '_, R> {
    fn entry_for(&mut self, id: u64, comps: Vec<String>) -> Entry {
        let Some(i) = self.rec.inodes.get(&id) else {
            let mut e = Entry::new(comps, EntryKind::File, Source::Apfs);
            e.set_unknown("its inode record is in an unreadable part of the file-system tree");
            return e;
        };
        let kind = kind_of(i.mode);
        let mut e = Entry::new(comps, kind, Source::Apfs);
        let ns = i.mtime;
        e.mtime = Some(iso_time(
            (ns / 1_000_000_000) as i64,
            (ns % 1_000_000_000) as u32,
        ));
        e.notes.push(format!("inode {id}"));
        if kind == EntryKind::File && i.nlink > 1 {
            e.notes.push(format!("{} hard links", i.nlink));
        }
        match kind {
            EntryKind::File => self.file(&mut e, id, i),
            EntryKind::Symlink => match self.rec.symlinks.get(&id) {
                Some(t) => e.notes.push(format!("symlink -> {}", name_text(t).0)),
                None => e.notes.push("symlink target not found".into()),
            },
            _ => {}
        }
        e
    }

    fn file(&mut self, e: &mut Entry, id: u64, i: &Ino) {
        let size = i.size.unwrap_or(0);
        e.size = Some(size);
        if i.bsd_flags & UF_COMPRESSED != 0 || self.rec.compressed.contains(&id) {
            e.set_unknown(
                "compressed by macOS (decmpfs); compressed files are not decompressed yet",
            );
            return;
        }
        let empty = BTreeMap::new();
        let ext = self.rec.extents.get(&i.private).unwrap_or(&empty);
        if size > 0 && ext.is_empty() && self.damaged_tree {
            e.set_unknown("its extent records are in an unreadable part of the file-system tree");
            return;
        }
        let bs = self.ctx.bs;
        let mut out = Vec::new();
        let mut pos = 0u64;
        let mut crypt = false;
        for (&off, &(len, phys, crypto)) in ext {
            if off >= size || len == 0 {
                continue;
            }
            if off < pos {
                continue; // overlapping record: keep the first
            }
            if off > pos {
                out.push(Extent::sparse(pos, off - pos));
            }
            let l = len.min(size - off);
            match phys.checked_mul(bs) {
                Some(0) => out.push(Extent::sparse(off, l)),
                Some(p) if p.checked_add(l).is_some() => {
                    crypt |= crypto != 0;
                    out.push(Extent::data(off, p, l));
                }
                _ => {
                    e.set_unknown(format!("an extent points outside any disk (block {phys})"));
                    return;
                }
            }
            pos = off + l;
        }
        if pos < size {
            out.push(Extent::sparse(pos, size - pos));
            if self.damaged_tree && !ext.is_empty() {
                e.notes.push("part of its extent list may be in an unreadable tree node (the rest reads as zeros)".into());
            }
        }
        if crypt && self.encrypted {
            e.set_unknown("encrypted (FileVault); not decrypted");
            return;
        }
        e.extents = out;
        let bad = file_damage(&e.extents, self.ctx.img);
        set_status(e, bad);
    }

    fn walk(&mut self, dir: u64, base: Vec<String>) {
        let mut stack = vec![(dir, base, 0usize)];
        while let Some((d, path, depth)) = stack.pop() {
            if depth > MAX_DEPTH || !self.reached.insert(d) && d != ROOT_DIR {
                continue;
            }
            let Some(kids) = self.rec.children.get(&d) else {
                continue;
            };
            let mut kids = kids.clone();
            kids.sort();
            for (name, id) in kids {
                let mut c = path.clone();
                c.push(name_text(&name).0);
                let e = self.entry_for(id, c.clone());
                let is_dir = e.kind == EntryKind::Directory;
                if !is_dir {
                    self.reached.insert(id);
                }
                self.entries.push(e);
                if is_dir && !self.reached.contains(&id) {
                    stack.push((id, c, depth + 1));
                }
            }
        }
    }
}

/// List volume `v`.
pub(crate) fn read_volume<R: Read + Seek>(
    ctx: &mut Ctx<'_, R>,
    v: &Vsb,
    base: Vec<String>,
    name: &str,
    opts: FsOptions,
) -> VolOut {
    let mut out = VolOut::default();
    let om: Omap = match ctx.omap(v.omap_oid) {
        Ok(o) => o,
        Err(e) => {
            ctx.issue(
                Severity::Error,
                format!(
                    "volume {name}: its object map is unreadable ({e}); its files are not listed"
                ),
            );
            return out;
        }
    };
    let mut rec = Records::default();
    let st = ctx.walk(v.root_tree_oid, Some((&om, v.xid)), &mut |k, val| {
        rec.add(k, val)
    });
    if st.encrypted {
        ctx.issue(
            Severity::Warning,
            format!("volume {name} is encrypted (FileVault): its file-system tree is not readable without the key, and drivesalvage does not decrypt"),
        );
        out.details
            .insert("encrypted".into(), "yes; not decrypted".into());
        return out;
    }
    if v.fext_tree_oid != 0 && v.incompat & super::obj::INCOMPAT_SEALED != 0 {
        let fst = ctx.walk(v.fext_tree_oid, None, &mut |k, val| {
            if k.len() >= 16 && val.len() >= 16 {
                rec.extents
                    .entry(le64(k, 0))
                    .or_default()
                    .insert(le64(k, 8), (le64(val, 0) & LEN_MASK, le64(val, 8), 0));
            }
        });
        if !fst.bad.is_empty() {
            ctx.issue(
                Severity::Warning,
                format!(
                    "volume {name}: {} file extent tree node(s) unreadable",
                    fst.bad.len()
                ),
            );
        }
    }
    if v.snap_meta_tree_oid != 0 {
        ctx.walk(v.snap_meta_tree_oid, None, &mut |k, val| rec.add(k, val));
    }
    if !st.bad.is_empty() {
        ctx.issue(
            Severity::Warning,
            format!(
                "volume {name}: {} of {} file-system tree node(s) unreadable; files described there are missing, unknown or under /{LOST_DIR}",
                st.bad.len(),
                st.nodes
            ),
        );
    }
    out.details
        .insert("tree_nodes".into(), st.nodes.to_string());
    if !rec.snapshots.is_empty() {
        let names: Vec<String> = rec
            .snapshots
            .iter()
            .map(|(x, n)| format!("{} (transaction {x})", name_text(n).0))
            .collect();
        out.details.insert("snapshots".into(), names.join(", "));
    }
    if opts.deleted {
        ctx.issue(
            Severity::Info,
            format!("volume {name}: deleted files are not searched for on APFS yet"),
        );
    }
    let mut b = Builder {
        ctx,
        rec: &rec,
        encrypted: v.encrypted(),
        damaged_tree: !st.bad.is_empty(),
        reached: HashSet::new(),
        entries: Vec::new(),
    };
    b.reached.insert(PRIV_DIR);
    b.walk(ROOT_DIR, base.clone());
    // Inodes no directory reached.
    let mut lost: Vec<u64> = rec
        .inodes
        .iter()
        .filter(|(id, i)| {
            **id > PRIV_DIR && i.iflags & INODE_IS_APFS_PRIVATE == 0 && i.parent != PRIV_DIR
        })
        .map(|(id, _)| *id)
        .filter(|id| !b.reached.contains(id))
        .collect();
    lost.sort();
    let mut n_lost = 0;
    for id in lost {
        if b.reached.contains(&id) {
            continue;
        }
        // Only the top of an unreached subtree.
        let parent = rec.inodes[&id].parent;
        if rec.inodes.contains_key(&parent) && !b.reached.contains(&parent) && parent > PRIV_DIR {
            continue;
        }
        n_lost += 1;
        let mut c = base.clone();
        c.push(LOST_DIR.into());
        c.push(format!("#{id}"));
        let mut e = b.entry_for(id, c.clone());
        e.reconstructed = true;
        let dir = e.kind == EntryKind::Directory;
        b.entries.push(e);
        b.reached.insert(id);
        if dir {
            b.reached.remove(&id);
            b.walk(id, c);
        }
    }
    if n_lost > 0 {
        out.details
            .insert("unreachable_found".into(), n_lost.to_string());
    }
    out.entries = b.entries;
    out
}
