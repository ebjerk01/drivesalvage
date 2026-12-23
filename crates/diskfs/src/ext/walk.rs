// SPDX-License-Identifier: GPL-3.0-or-later
//! Building the listing of an ext2/3/4 volume: entries from inodes, directory
//! reading (block, hashed and inline directories), the walk from the root,
//! and the scan of the inode tables for files no readable directory names
//! (listed under `/lost+found-recovered/#INODE`).
//!
//! Provenance: original code over the structures documented in "ext4 Data
//! Structures and Algorithms" (docs.kernel.org/filesystems/ext4/: "Directory
//! Entries", "Inline Data", "Index Nodes", "Symbolic Links", "Special
//! inodes"). The recovery of unreachable inodes is our own design (in spirit
//! what `e2fsck` does with `lost+found`, which was used only as a black box).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use drivesalvage_discfs::report::file_damage;
use drivesalvage_discfs::{
    BadRanges, ByteRange, Entry, EntryKind, Extent, ExtentKind, Severity, Source, Status,
};

use super::dir::{self, DirOpts, Dirent};
use super::inode::{
    ext_header, Inode, FL_EA_INODE, FL_ENCRYPT, FL_EXTENTS, FL_INDEX, FL_INLINE_DATA, S_IFBLK,
    S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFREG, S_IFSOCK,
};
use super::util::{iso_time, le32, name_text};
use super::vol::{Mapping, Pick, Vol};

/// Name of the folder that holds files found by scanning the inode tables.
pub(crate) const LOST_DIR: &str = "lost+found-recovered";
/// Deepest directory nesting followed.
const MAX_DEPTH: usize = 4096;

/// What a directory holds.
#[derive(Debug, Default)]
pub(crate) struct DirRead {
    pub entries: Vec<Dirent>,
    pub deleted: Vec<Dirent>,
    /// Areas that could not be read: (what, why).
    pub lost: Vec<(String, String)>,
    /// Volume blocks of the directory.
    pub blocks: Vec<u64>,
    pub dotdot: Option<u32>,
}

/// Result of the walk.
#[derive(Debug, Default)]
pub(crate) struct Walk {
    pub entries: Vec<Entry>,
    pub reached: HashSet<u32>,
    /// Directory inode -> its path components.
    pub dir_paths: HashMap<u32, Vec<String>>,
    /// Volume block -> the directory it belongs to.
    pub dir_blocks: HashMap<u64, u32>,
    /// Deleted entries found in directory slack: (directory, entry).
    pub slack: Vec<(u32, Dirent)>,
}

pub(crate) fn kind_of(mode: u16) -> EntryKind {
    match mode & 0xF000 {
        S_IFREG => EntryKind::File,
        S_IFDIR => EntryKind::Directory,
        S_IFLNK => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

/// Whether an inode's fields look like a real inode (a known type, and a
/// valid extent root when it claims one).
pub(crate) fn plausible(i: &Inode) -> bool {
    let t = i.ftype();
    let known = matches!(
        t,
        S_IFREG | S_IFDIR | S_IFLNK | S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK
    );
    let ext_ok = i.flags & FL_EXTENTS == 0
        || i.flags & FL_INLINE_DATA != 0
        || ext_header(i.i_block()).is_some();
    known && ext_ok && i.size < (1 << 48)
}

/// Turn a mapping into extents (file coordinates), plus the byte ranges whose
/// location is unknown (unreadable tree blocks).
pub(crate) fn extents_of(m: &Mapping, size: u64, bs: u64) -> (Vec<Extent>, Vec<ByteRange>) {
    let mut out = Vec::new();
    let mut unknown = Vec::new();
    if !m.inline.is_empty() {
        for &(off, disc, len) in &m.inline {
            out.push(Extent::embedded(off, disc, len));
        }
        let end: u64 = m.inline.iter().map(|x| x.0 + x.2).max().unwrap_or(0);
        if end < size {
            let mut x = Extent::sparse(end, size - end);
            x.kind = ExtentKind::Data;
            out.push(x);
            unknown.push(ByteRange::new(end, size));
        }
        return (out, unknown);
    }
    enum Seg {
        Data(u64),
        Zero,
        Unknown,
    }
    let mut segs: Vec<(u64, u64, Seg)> = m
        .runs
        .iter()
        .map(|r| (r.lblk, r.len, r.phys.map_or(Seg::Zero, Seg::Data)))
        .collect();
    segs.extend(
        m.gaps
            .iter()
            .map(|g| (g.0, g.1.saturating_sub(g.0), Seg::Unknown)),
    );
    segs.sort_by_key(|s| s.0);
    let mut pos = 0u64;
    for (lblk, len, seg) in segs {
        let start = lblk.saturating_mul(bs);
        let end = lblk.saturating_add(len).saturating_mul(bs).min(size);
        let s = start.max(pos);
        if s >= size {
            break;
        }
        if end <= s {
            continue;
        }
        if s > pos {
            out.push(Extent::sparse(pos, s - pos));
        }
        match seg {
            Seg::Data(p) => out.push(Extent::data(s, p * bs + (s - start), end - s)),
            Seg::Zero => out.push(Extent::sparse(s, end - s)),
            Seg::Unknown => {
                let mut x = Extent::sparse(s, end - s);
                x.kind = ExtentKind::Data;
                out.push(x);
                unknown.push(ByteRange::new(s, end));
            }
        }
        pos = end;
    }
    if pos < size {
        out.push(Extent::sparse(pos, size - pos));
    }
    (out, unknown)
}

/// Set an entry's status from its extents plus the ranges known to be
/// unlocatable.
pub(crate) fn set_status<R: Read + Seek>(e: &mut Entry, vol: &Vol<'_, R>, unknown: &[ByteRange]) {
    if e.is_unknown() || e.kind != EntryKind::File {
        return;
    }
    let mut bad = file_damage(&e.extents, vol.img);
    bad.extend_from_slice(unknown);
    let bad = BadRanges::from_ranges(bad).ranges().to_vec();
    e.status = if bad.is_empty() {
        Status::Intact
    } else {
        Status::Damaged {
            bad_bytes: bad.iter().map(ByteRange::len).sum(),
            bad_byte_ranges: bad,
        }
    };
}

fn type_hint(ft: u8) -> EntryKind {
    match ft {
        1 => EntryKind::File,
        2 => EntryKind::Directory,
        7 => EntryKind::Symlink,
        3..=6 => EntryKind::Other,
        _ => EntryKind::File,
    }
}

/// Build the entry for inode `i` at `comps`.
pub(crate) fn entry_for<R: Read + Seek>(
    vol: &mut Vol<'_, R>,
    comps: Vec<String>,
    i: &Inode,
    pick: Pick,
) -> Entry {
    let mut e = Entry::new(comps, kind_of(i.mode), Source::Ext);
    e.mode = Some(i.mode as u32);
    e.mtime = Some(iso_time(i.mtime.0, i.mtime.1));
    if let Some(c) = i.crtime_note() {
        e.notes.push(c);
    }
    e.notes.push(format!("inode {}", i.ino));
    if i.links > 1 && !i.is_dir() {
        e.notes.push(format!("{} hard links", i.links));
    }
    match e.kind {
        EntryKind::File => {
            e.size = Some(i.size);
            if i.flags & FL_ENCRYPT != 0 {
                e.set_unknown("encrypted (fscrypt); drivesalvage does not decrypt");
                return e;
            }
            if i.flags & FL_INLINE_DATA != 0 {
                e.notes.push("inline data (stored in the inode)".into());
            }
            let m = vol.map(i, pick);
            for n in &m.notes {
                e.notes.push(n.clone());
            }
            for g in m.gaps.iter().take(3) {
                e.notes
                    .push(format!("blocks {}..{} not located: {}", g.0, g.1, g.2));
            }
            let (x, unknown) = extents_of(&m, i.size, vol.bs);
            e.extents = x;
            set_status(&mut e, vol, &unknown);
        }
        EntryKind::Directory => {
            e.size = Some(i.size);
            if i.flags & FL_ENCRYPT != 0 {
                e.notes
                    .push("encrypted directory (fscrypt): its names are not readable; entries are shown as #inode".into());
            }
        }
        EntryKind::Symlink => {
            e.size = Some(i.size);
            match symlink_target(vol, i, pick) {
                Some(t) => e.notes.push(format!("symlink -> {t}")),
                None => e.notes.push("symlink target unreadable".into()),
            }
        }
        _ => {
            e.notes.push(
                match i.ftype() {
                    S_IFCHR => "character device",
                    S_IFBLK => "block device",
                    S_IFIFO => "FIFO",
                    S_IFSOCK => "socket",
                    _ => "special file",
                }
                .into(),
            );
        }
    }
    e
}

fn symlink_target<R: Read + Seek>(vol: &mut Vol<'_, R>, i: &Inode, pick: Pick) -> Option<String> {
    if i.size > 4096 {
        return None;
    }
    let bytes = if i.fast_symlink() {
        i.i_block().get(..i.size as usize)?.to_vec()
    } else {
        let m = vol.map(i, pick);
        let mut v = Vec::new();
        if !m.inline.is_empty() {
            for &(_, pos, len) in &m.inline {
                v.extend(vol.img.read_meta(pos, len).ok()?);
            }
        } else if let Some(p) = m.runs.first().and_then(|r| r.phys) {
            v = vol.read_block(p).ok()?;
        }
        v.truncate(i.size as usize);
        v
    };
    Some(name_text(&bytes).0)
}

impl<R: Read + Seek> Vol<'_, R> {
    fn dir_opts(&self, slack: bool, dx_root: bool) -> DirOpts {
        DirOpts {
            filetype: self.sb.filetype(),
            inodes_count: self.sb.inodes_count,
            block_size: self.bs,
            slack,
            dx_root,
        }
    }

    /// Read directory `i`. `slack`: also collect deleted entries.
    pub(crate) fn read_dir(&mut self, i: &Inode, pick: Pick, slack: bool) -> DirRead {
        let mut out = DirRead::default();
        if i.flags & FL_INLINE_DATA != 0 {
            let ib = i.i_block().to_vec();
            out.dotdot = Some(le32(&ib, 0));
            let mut parts = vec![ib.get(4..).unwrap_or(&[]).to_vec()];
            if let Some((o, len)) = i.inline_xattr() {
                parts.push(i.raw[o..o + len].to_vec());
            }
            for p in parts {
                let d = dir::parse(&p, self.dir_opts(slack, false));
                out.entries.extend(d.live);
                out.deleted.extend(d.deleted);
                if let Some(c) = d.corrupt {
                    out.lost.push(("inline directory data".into(), c));
                }
            }
            return out;
        }
        let m = self.map(i, pick);
        let nblocks = i.size.div_ceil(self.bs);
        for g in &m.gaps {
            out.lost
                .push((format!("directory blocks {}..{}", g.0, g.1), g.2.clone()));
        }
        let seed = i.csum_seed(self.sb.checksum_seed);
        for r in &m.runs {
            let Some(p0) = r.phys else { continue };
            for k in 0..r.len {
                let lb = r.lblk + k;
                if lb >= nblocks {
                    break;
                }
                let blk = p0 + k;
                out.blocks.push(blk);
                let b = match self.read_block(blk) {
                    Ok(b) => b,
                    Err(e) => {
                        out.lost
                            .push((format!("directory block {lb} (volume block {blk})"), e));
                        continue;
                    }
                };
                let dx_root = lb == 0 && i.flags & FL_INDEX != 0;
                let d = dir::parse(&b, self.dir_opts(slack, dx_root));
                if let Some((stored, at)) = d.tail {
                    if pick == Pick::Live
                        && self.sb.csum()
                        && super::util::crc32c(seed, &b[..at]) != stored
                    {
                        self.csum_mismatch(
                            "directory block",
                            format!("block {blk} (inode {})", i.ino),
                        );
                    }
                }
                if lb == 0 {
                    out.dotdot = d.live.iter().find(|e| e.name == b"..").map(|e| e.ino);
                }
                if let Some(c) = d.corrupt {
                    out.lost.push((
                        format!("rest of directory block {lb} (volume block {blk})"),
                        c,
                    ));
                }
                out.entries.extend(d.live);
                out.deleted.extend(d.deleted);
            }
        }
        out
    }

    /// Walk the tree from `root` (an inode) listed at `base`.
    pub(crate) fn walk_from(
        &mut self,
        w: &mut Walk,
        root: u32,
        base: Vec<String>,
        reconstructed: bool,
        slack: bool,
    ) {
        let cap = 4 * self.sb.inodes_count as usize + 4096;
        // (components, inode, type hint, emit an entry)
        let mut stack: Vec<(Vec<String>, u32, u8, bool)> = vec![(base, root, 2, reconstructed)];
        while let Some((comps, ino, hint, emit)) = stack.pop() {
            if w.entries.len() >= cap {
                self.issue(
                    Severity::Error,
                    "directory tree too large or looping; listing truncated",
                );
                break;
            }
            w.reached.insert(ino);
            let inode = self.read_inode(ino).and_then(|i| {
                if i.mode == 0 || !plausible(&i) {
                    Err(format!(
                        "inode {ino} is not in use or corrupt (mode {:o})",
                        i.mode
                    ))
                } else {
                    Ok(i)
                }
            });
            let is_root_of_walk = comps.is_empty();
            let i = match inode {
                Ok(i) => i,
                Err(e) => {
                    if is_root_of_walk {
                        self.issue(Severity::Error, format!("root directory unreadable: {e}; listing what the inode tables still reach"));
                    } else {
                        let mut en = Entry::new(comps, type_hint(hint), Source::Ext);
                        en.set_unknown(e);
                        en.reconstructed = reconstructed;
                        w.entries.push(en);
                    }
                    continue;
                }
            };
            if !is_root_of_walk {
                let mut en = entry_for(self, comps.clone(), &i, Pick::Live);
                en.reconstructed = reconstructed;
                if emit && reconstructed {
                    en.notes.push("found by scanning the inode tables: its name was in a directory that could not be read".into());
                }
                w.entries.push(en);
            }
            if !i.is_dir() || w.dir_paths.contains_key(&ino) || comps.len() >= MAX_DEPTH {
                continue;
            }
            w.dir_paths.insert(ino, comps.clone());
            // Encrypted folders (fscrypt): the entry records are plain, only
            // the names are ciphertext, so the children are listed as #inode.
            let enc = i.flags & FL_ENCRYPT != 0;
            let d = self.read_dir(&i, Pick::Live, slack && !enc);
            for b in &d.blocks {
                w.dir_blocks.insert(*b, ino);
            }
            for (what, why) in d.lost {
                let mut en = Entry::lost(&comps, what, why, Source::Ext);
                en.reconstructed = reconstructed;
                w.entries.push(en);
            }
            for x in d.deleted {
                if !enc {
                    w.slack.push((ino, x));
                }
            }
            let mut kids: Vec<Dirent> = d
                .entries
                .into_iter()
                .filter(|e| e.name != b"." && e.name != b"..")
                .collect();
            kids.sort_by(|a, b| b.name.cmp(&a.name));
            for k in kids {
                let name = if enc {
                    format!("#{}", k.ino)
                } else {
                    name_text(&k.name).0
                };
                let mut c = comps.clone();
                c.push(name);
                stack.push((c, k.ino, k.ftype, false));
            }
        }
    }
}

/// Inodes found by scanning the tables.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    /// In use, not reached from the root.
    pub unreached: Vec<Inode>,
    /// Deleted (a mode, no links), not marked in use.
    pub deleted: Vec<Inode>,
}

impl<R: Read + Seek> Vol<'_, R> {
    /// Read every inode table (the used part) and sort the inodes into
    /// unreached and deleted ones.
    pub(crate) fn scan_tables(&mut self, reached: &HashSet<u32>, want_deleted: bool) -> Scan {
        let mut s = Scan::default();
        let isz = self.sb.inode_size as u64;
        let ipg = self.sb.inodes_per_group as u64;
        let mut bad_ranges: Vec<(u32, u32, String)> = Vec::new();
        let special: HashSet<u32> = self.sb.special_inodes.iter().copied().collect();
        for gi in 0..self.groups.len() as u64 {
            let Some(g) = self.groups[gi as usize].clone() else {
                continue;
            };
            let used = self.used_inodes(gi) as u64;
            let per_block = self.bs / isz;
            for tb in 0..used.div_ceil(per_block) {
                let blk = g.inode_table + tb;
                let first = gi * ipg + tb * per_block + 1;
                // Without deleted files, a table block whose inodes the bitmap
                // marks all free need not be read.
                if !want_deleted
                    && (0..per_block).all(|k| {
                        first + k > u32::MAX as u64
                            || self.inode_in_use((first + k) as u32) == Some(false)
                    })
                {
                    continue;
                }
                let b = match self.table_block(blk) {
                    Ok(b) => b,
                    Err(e) => {
                        let last = (first + per_block - 1).min(gi * ipg + used) as u32;
                        match bad_ranges.last_mut() {
                            Some(r) if r.1 + 1 == first as u32 => r.1 = last,
                            _ => bad_ranges.push((first as u32, last, e)),
                        }
                        continue;
                    }
                };
                for k in 0..per_block {
                    let ino = first + k;
                    if ino > gi * ipg + used || ino > self.sb.inodes_count as u64 {
                        break;
                    }
                    let ino = ino as u32;
                    if (ino < self.sb.first_ino && ino != 2) || special.contains(&ino) {
                        continue;
                    }
                    let o = (k * isz) as usize;
                    let raw = &b[o..o + isz as usize];
                    let i = Inode::parse(
                        ino,
                        raw,
                        blk * self.bs + o as u64,
                        self.sb.ro_compat & super::sb::RO_HUGE_FILE != 0,
                    );
                    if i.mode == 0 || !plausible(&i) || i.flags & FL_EA_INODE != 0 {
                        continue;
                    }
                    if i.live() {
                        if !reached.contains(&ino) && self.inode_in_use(ino) != Some(false) {
                            s.unreached.push(i);
                        }
                    } else if want_deleted && i.deleted() && self.inode_in_use(ino) != Some(true) {
                        s.deleted.push(i);
                    }
                }
            }
        }
        for (a, b, e) in bad_ranges {
            self.issue(
                Severity::Error,
                format!("inode table unreadable for inodes {a}..={b} ({e}); files whose inodes lie there are listed with unknown status or not at all"),
            );
        }
        s
    }

    /// List the in-use inodes no directory reached under
    /// `/lost+found-recovered/#INODE` (directories with what they contain).
    pub(crate) fn list_unreached(&mut self, w: &mut Walk, scan: &Scan, slack: bool) {
        let pending: Vec<&Inode> = scan
            .unreached
            .iter()
            .filter(|i| !w.reached.contains(&i.ino))
            .collect();
        if pending.is_empty() {
            return;
        }
        let dirs: HashSet<u32> = pending
            .iter()
            .filter(|i| i.is_dir())
            .map(|i| i.ino)
            .collect();
        // A lost directory whose parent is itself a lost directory is listed
        // inside that parent, so start from the others.
        let mut roots = Vec::new();
        let mut inner = Vec::new();
        for i in pending.iter().filter(|i| i.is_dir()) {
            let dd = self.read_dir(i, Pick::Live, false).dotdot;
            match dd {
                Some(p) if p != i.ino && dirs.contains(&p) => inner.push(i.ino),
                _ => roots.push(i.ino),
            }
        }
        let mut top = Entry::new(
            vec![LOST_DIR.to_string()],
            EntryKind::Directory,
            Source::Ext,
        );
        top.reconstructed = true;
        top.notes.push(
            "not on the volume: holds files and folders found by scanning the inode tables".into(),
        );
        w.entries.push(top);
        for ino in roots.into_iter().chain(inner) {
            if !w.reached.contains(&ino) {
                self.walk_from(
                    w,
                    ino,
                    vec![LOST_DIR.into(), format!("#{ino}")],
                    true,
                    slack,
                );
            }
        }
        for i in pending.iter().filter(|i| !i.is_dir()) {
            if w.reached.contains(&i.ino) {
                continue;
            }
            w.reached.insert(i.ino);
            let mut e = entry_for(
                self,
                vec![LOST_DIR.into(), format!("#{}", i.ino)],
                i,
                Pick::Live,
            );
            e.reconstructed = true;
            e.notes
                .push("found by scanning the inode tables: its name was in a directory that could not be read".into());
            w.entries.push(e);
        }
    }
}
