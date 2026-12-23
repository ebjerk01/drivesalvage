// SPDX-License-Identifier: GPL-3.0-or-later
//! Building the listing of an XFS volume: inodes, block maps (extent lists
//! and B+trees), the directory walk from the root, the inode B+trees of
//! every allocation group for files no readable directory names, and
//! deleted-file hints.
//!
//! Provenance: original code over the structures documented in "XFS
//! Algorithms & Data Structures" (chapters "B+trees", "Allocation Groups":
//! AG Inode Management, Inode B+trees, Sparse Inodes; "On-disk Inode";
//! "Data Extents"; "Directories"; "Symbolic Links"). The listing of
//! unreachable inodes is our own design (in spirit what `xfs_repair` does
//! with `lost+found`, which was used only as a black box).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek};

use drivesalvage_discfs::report::file_damage;
use drivesalvage_discfs::{
    BadRanges, ByteRange, DiscImage, Entry, EntryKind, Extent, ExtentKind, Issue, Recovery,
    Severity, Source, Status,
};

use super::dir::{self, Dirent, LEAF_OFFSET};
use super::inode::*;
use super::sb::{be16, be32, be64, crc_ok, Super};
use crate::ext::util::{iso_time, name_text};

/// Folder (not on the volume) for in-use files no readable directory names.
pub const LOST_DIR: &str = "lost+found-recovered";
/// Folder (not on the volume) for deleted files whose name or folder is unknown.
pub const UNNAMED_DIR: &str = "deleted-unnamed";
const MAX_DEPTH: usize = 4096;
/// Directory entry file type of a directory.
const FT_DIR: u8 = 2;
const FROM_FREE_SPACE: &str = "name found in the directory's free space";
const FROM_FREED_BLOCK: &str = "name found in a freed directory block";
const FROM_JOURNAL: &str = "name found in an older copy of the directory in the journal";
/// Free space read for freed directory blocks when deleted files are asked
/// for (smallest free extents first).
const FREE_SCAN_LIMIT: u64 = 2 << 30;
const ABTB_MAGIC: u32 = 0x4142_5442; // ABTB
const ABB3_MAGIC: u32 = 0x4142_3342; // AB3B
const MAX_ENTRIES: usize = 50_000_000;
/// Largest extent B+tree depth followed.
const MAX_BMBT_LEVEL: u16 = 10;
/// Most extents of one file kept (bounds memory on garbage).
const MAX_EXTENTS: usize = 1 << 22;
/// Most directory blocks of one directory read.
const MAX_DIR_BLOCKS: u64 = 1 << 20;
/// `XFS_DIFLAG2_METADATA`: an inode of the metadata directory tree.
const DIFLAG2_METADATA: u64 = 0x20;
const IABT_MAGIC: u32 = 0x4941_4254;
const IAB3_MAGIC: u32 = 0x4941_4233;
const AGI_MAGIC: u32 = 0x5841_4749;
const XSLM_MAGIC: u32 = 0x5853_4c4d;

pub(crate) fn kind_of(mode: u16) -> EntryKind {
    match mode & S_IFMT {
        S_IFREG => EntryKind::File,
        S_IFDIR => EntryKind::Directory,
        S_IFLNK => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

fn kind_of_ft(ft: Option<u8>) -> EntryKind {
    match ft {
        Some(1) => EntryKind::File,
        Some(2) => EntryKind::Directory,
        Some(7) => EntryKind::Symlink,
        Some(_) => EntryKind::Other,
        None => EntryKind::File,
    }
}

/// A block map: extents, plus file block ranges whose mapping is unknown.
#[derive(Debug, Default)]
pub(crate) struct Map {
    pub exts: Vec<Ext>,
    pub gaps: Vec<(u64, u64)>,
}

/// The volume being read.
pub(crate) struct Vol<'a, R> {
    pub img: &'a mut DiscImage<R>,
    pub sb: Super,
    pub issues: Vec<Issue>,
    pub details: BTreeMap<String, String>,
    /// Checksum mismatches by structure.
    pub crc_bad: BTreeMap<&'static str, u64>,
    pub entries: Vec<Entry>,
    pub deleted: Vec<Entry>,
    pub reached: HashSet<u64>,
    pub dir_paths: HashMap<u64, Vec<String>>,
    /// Names in directory free space: (directory, inode low bits, name).
    pub removed: Vec<(u64, u64, Vec<u8>, &'static str)>,
    /// Disk byte ranges of listed files (start -> length).
    pub live: BTreeMap<u64, u64>,
    pub want_deleted: bool,
    /// Deleted files' block maps and sizes from the journal.
    pub log_ext: HashMap<u64, (Vec<Ext>, Option<u64>)>,
    /// Inodes known to have been directories (journal copies, entry types).
    pub was_dir: HashSet<u64>,
}

impl<'a, R: Read + Seek> Vol<'a, R> {
    pub(crate) fn new(img: &'a mut DiscImage<R>, sb: Super) -> Self {
        Vol {
            img,
            sb,
            issues: Vec::new(),
            details: BTreeMap::new(),
            crc_bad: BTreeMap::new(),
            entries: Vec::new(),
            deleted: Vec::new(),
            reached: HashSet::new(),
            dir_paths: HashMap::new(),
            removed: Vec::new(),
            live: BTreeMap::new(),
            want_deleted: false,
            log_ext: HashMap::new(),
            was_dir: HashSet::new(),
        }
    }

    pub(crate) fn issue(&mut self, sev: Severity, msg: impl Into<String>) {
        self.issues.push(Issue::new(sev, "xfs", None, msg));
    }

    fn crc(&mut self, what: &'static str, ok: bool) {
        if !ok {
            *self.crc_bad.entry(what).or_insert(0) += 1;
        }
    }

    /// Byte position of inode `ino`.
    pub(crate) fn inode_pos(&self, ino: u64) -> Option<u64> {
        let sb = &self.sb;
        let shift = sb.agblklog as u32 + sb.inopblog as u32;
        let agno = ino.checked_shr(shift).unwrap_or(0);
        let agino = ino & ((1u64 << shift) - 1);
        let agbno = agino >> sb.inopblog;
        let idx = agino & ((1u64 << sb.inopblog) - 1);
        (agno < sb.agcount as u64 && agbno < sb.agblocks as u64 && ino > 0)
            .then(|| sb.ag_pos(agno, agbno) + idx * sb.inodesize as u64)
    }

    pub(crate) fn read_inode(&mut self, ino: u64) -> Result<Inode, String> {
        let pos = self
            .inode_pos(ino)
            .ok_or_else(|| format!("inode number {ino} is outside the volume"))?;
        let b = self
            .img
            .read_meta(pos, self.sb.inodesize as u64)
            .map_err(|e| format!("inode {ino}: {e}"))?;
        let i = Inode::parse(&self.sb, ino, &b)?;
        if let Some(ok) = i.crc_ok {
            self.crc("inode", ok);
        }
        Ok(i)
    }

    /// The data fork's block map.
    pub(crate) fn bmap(&mut self, i: &Inode) -> Map {
        let mut m = Map::default();
        match i.format {
            FMT_EXTENTS => m.exts = i.fork_extents(),
            FMT_BTREE => {
                let f = &i.fork;
                let level = be16(f, 0);
                let n = be16(f, 2) as usize;
                let maxrecs = (f.len().saturating_sub(4)) / 16;
                if level == 0 || level > MAX_BMBT_LEVEL || n > maxrecs {
                    m.gaps.push((0, u64::MAX));
                    return m;
                }
                for k in 0..n {
                    let lo = be64(f, 4 + 8 * k);
                    let hi = if k + 1 < n {
                        be64(f, 4 + 8 * (k + 1))
                    } else {
                        u64::MAX
                    };
                    let ptr = be64(f, 4 + 8 * maxrecs + 8 * k);
                    self.bmbt(ptr, level - 1, i.ino, (lo, hi), &mut m, 0);
                }
            }
            _ => {}
        }
        m.exts.sort_by_key(|e| e.startoff);
        m
    }

    fn bmbt(
        &mut self,
        fsb: u64,
        level: u16,
        owner: u64,
        range: (u64, u64),
        m: &mut Map,
        depth: usize,
    ) {
        if depth > MAX_BMBT_LEVEL as usize || m.exts.len() >= MAX_EXTENTS {
            return;
        }
        let bs = self.sb.bs();
        let Some(pos) = self.sb.fsb_pos(fsb) else {
            m.gaps.push(range);
            return;
        };
        let b = match self.img.read_meta(pos, bs) {
            Ok(b) => b,
            Err(_) => {
                m.gaps.push(range);
                return;
            }
        };
        let magic = be32(&b, 0);
        let v5 = self.sb.v5();
        let ok_magic = if v5 {
            magic == BMAP_CRC_MAGIC
        } else {
            magic == BMAP_MAGIC
        };
        if !ok_magic || be16(&b, 4) != level || (v5 && be64(&b, 56) != owner) {
            m.gaps.push(range);
            return;
        }
        if v5 {
            self.crc("extent B+tree block", crc_ok(&b, 64));
        }
        let hdr = lblock_hdr(&self.sb);
        let n = be16(&b, 6) as usize;
        if level == 0 {
            let n = n.min((b.len() - hdr) / 16);
            for k in 0..n {
                m.exts.push(unpack(&b, hdr + 16 * k));
            }
            return;
        }
        let maxrecs = (b.len() - hdr) / 16;
        let n = n.min(maxrecs);
        for k in 0..n {
            let lo = be64(&b, hdr + 8 * k);
            let hi = if k + 1 < n {
                be64(&b, hdr + 8 * (k + 1))
            } else {
                range.1
            };
            let ptr = be64(&b, hdr + 8 * maxrecs + 8 * k);
            self.bmbt(ptr, level - 1, owner, (lo, hi), m, depth + 1);
        }
    }

    /// Extents in file coordinates for a file of `size` bytes, the byte
    /// ranges whose location is unknown, and disk ranges used.
    fn extents(
        &self,
        m: &Map,
        size: u64,
        notes: &mut Vec<String>,
    ) -> (Vec<Extent>, Vec<ByteRange>, Vec<(u64, u64)>) {
        let bs = self.sb.bs();
        let mut out = Vec::new();
        let mut bad = Vec::new();
        let mut disk = Vec::new();
        let mut pos = 0u64;
        let mut unwritten = false;
        for e in &m.exts {
            let s = e.startoff.saturating_mul(bs);
            let end = e
                .startoff
                .saturating_add(e.count)
                .saturating_mul(bs)
                .min(size);
            let s2 = s.max(pos);
            if s2 >= size || end <= s2 {
                continue;
            }
            if s2 > pos {
                out.push(Extent::sparse(pos, s2 - pos));
            }
            match self.sb.fsb_pos(e.startblock) {
                Some(_) if e.unwritten => {
                    unwritten = true;
                    out.push(Extent::sparse(s2, end - s2));
                }
                Some(p) => {
                    let d = p + (s2 - s);
                    out.push(Extent::data(s2, d, end - s2));
                    disk.push((d, end - s2));
                }
                None => {
                    let mut x = Extent::sparse(s2, end - s2);
                    x.kind = ExtentKind::Data;
                    out.push(x);
                    bad.push(ByteRange::new(s2, end));
                    notes.push(format!(
                        "extent at file block {} points outside the volume",
                        e.startoff
                    ));
                }
            }
            pos = end;
        }
        if pos < size {
            out.push(Extent::sparse(pos, size - pos));
        }
        if unwritten {
            notes.push("unwritten (preallocated) extents read as zeros".into());
        }
        for &(lo, hi) in &m.gaps {
            let a = lo.saturating_mul(bs).min(size);
            let b = hi.saturating_mul(bs).min(size);
            if b > a {
                // Only where no extent was found.
                for x in &out {
                    if x.kind == ExtentKind::Sparse {
                        let s = x.file_offset.max(a);
                        let t = x.file_end().min(b);
                        if t > s {
                            bad.push(ByteRange::new(s, t));
                        }
                    }
                }
            }
        }
        if !m.gaps.is_empty() {
            notes.push(
                "part of the extent B+tree is unreadable; the bytes it mapped are marked damaged"
                    .into(),
            );
        }
        (out, bad, disk)
    }

    /// An entry for inode `i` at `comps`.
    pub(crate) fn entry_for(
        &mut self,
        i: &Inode,
        comps: Vec<String>,
        live: bool,
    ) -> (Entry, Vec<(u64, u64)>) {
        let kind = kind_of(i.mode);
        let mut e = Entry::new(comps, kind, Source::Xfs);
        e.mode = Some(i.mode as u32);
        e.mtime = Some(iso_time(i.mtime.0, i.mtime.1));
        e.notes.push(format!("inode {}", i.ino));
        if i.nlink > 1 && kind != EntryKind::Directory {
            e.notes.push(format!("{} hard links", i.nlink));
        }
        if let Some(r) = i.ino_mismatch {
            e.notes
                .push(format!("the inode slot records inode number {r}"));
        }
        let mut disk = Vec::new();
        match kind {
            EntryKind::File => {
                e.size = Some(i.size);
                if i.flags & DIFLAG_REALTIME != 0 {
                    e.set_unknown("the file's data is on the realtime device, which is not read");
                    return (e, disk);
                }
                match i.format {
                    FMT_EXTENTS | FMT_BTREE => {
                        let m = self.bmap(i);
                        let mut notes = Vec::new();
                        let (x, mut bad, d) = self.extents(&m, i.size, &mut notes);
                        e.extents = x;
                        bad.extend(file_damage(&e.extents, self.img));
                        e.notes.extend(notes);
                        set_status(&mut e, bad);
                        disk = d;
                    }
                    FMT_LOCAL => {
                        // Not made by Linux for regular files, but valid.
                        let n = (i.size as usize).min(i.fork.len());
                        e.synthetic = i.fork[..n].to_vec();
                        e.extents.push(Extent::synthetic(0, n as u64));
                        e.notes.push("data stored in the inode".into());
                    }
                    f => e.set_unknown(format!("unexpected data fork format {f}")),
                }
            }
            EntryKind::Symlink => {
                e.size = Some(i.size);
                match self.symlink(i) {
                    Ok(t) => e.notes.push(format!("symlink -> {}", name_text(&t).0)),
                    Err(err) => e.notes.push(format!("symlink target unreadable: {err}")),
                }
            }
            _ => {}
        }
        if live {
            for &(s, l) in &disk {
                let c = self.live.entry(s).or_insert(0);
                *c = (*c).max(l);
            }
        }
        (e, disk)
    }

    fn symlink(&mut self, i: &Inode) -> Result<Vec<u8>, String> {
        let size = (i.size as usize).min(1024);
        if i.format == FMT_LOCAL {
            return Ok(i.fork[..size.min(i.fork.len())].to_vec());
        }
        let m = self.bmap(i);
        if !m.gaps.is_empty() {
            return Err("block map unreadable".into());
        }
        let bs = self.sb.bs();
        let mut out = vec![0u8; size];
        let mut got = 0usize;
        for e in &m.exts {
            for k in 0..e.count.min(64) {
                let pos = self
                    .sb
                    .fsb_pos(e.startblock + k)
                    .ok_or("extent outside the volume")?;
                let b = self.img.read_meta(pos, bs).map_err(|e| e.to_string())?;
                if self.sb.v5() {
                    if be32(&b, 0) != XSLM_MAGIC {
                        return Err("bad remote symlink header".into());
                    }
                    self.crc("symlink block", crc_ok(&b, 12));
                    let off = be32(&b, 4) as usize;
                    let n = be32(&b, 8) as usize;
                    let n = n.min(b.len() - 56).min(size.saturating_sub(off));
                    if off < size {
                        out[off..off + n].copy_from_slice(&b[56..56 + n]);
                        got += n;
                    }
                } else {
                    let off = ((e.startoff + k) * bs) as usize;
                    if off < size {
                        let n = (size - off).min(b.len());
                        out[off..off + n].copy_from_slice(&b[..n]);
                        got += n;
                    }
                }
            }
        }
        if got < size {
            return Err("target incomplete".into());
        }
        Ok(out)
    }

    /// The entries of directory `i`, plus areas that could not be read.
    fn read_dir(&mut self, i: &Inode) -> (Vec<Dirent>, Vec<(String, String)>) {
        let ftype = self.sb.has_ftype();
        let mut lost = Vec::new();
        if i.format == FMT_LOCAL {
            let n = (i.size as usize).min(i.fork.len());
            return match dir::shortform(&i.fork[..n], ftype) {
                Ok((v, _)) => (v, lost),
                Err(e) => {
                    lost.push(("short-form directory".into(), e));
                    (Vec::new(), lost)
                }
            };
        }
        let m = self.bmap(i);
        if !m.gaps.is_empty() {
            lost.push((
                "directory block map".into(),
                "part of the directory's extent B+tree is unreadable".into(),
            ));
        }
        let bs = self.sb.bs();
        let per = (self.sb.dirblk() / bs).max(1);
        let leaf_blk = LEAF_OFFSET / bs;
        // Logical directory block -> fs blocks.
        let mut blocks: BTreeMap<u64, u64> = BTreeMap::new();
        for e in &m.exts {
            for k in 0..e.count {
                let l = e.startoff + k;
                if l >= leaf_blk || blocks.len() as u64 >= MAX_DIR_BLOCKS * per {
                    break;
                }
                blocks.insert(l, e.startblock + k);
            }
        }
        let firsts: Vec<u64> = blocks.keys().copied().filter(|l| l % per == 0).collect();
        let mut out = Vec::new();
        let v5 = self.sb.v5();
        for l in firsts {
            let mut buf = Vec::with_capacity(self.sb.dirblk() as usize);
            let mut err = None;
            for k in 0..per {
                let Some(fsb) = blocks.get(&(l + k)) else {
                    err = Some("directory block not fully mapped".to_string());
                    break;
                };
                let Some(pos) = self.sb.fsb_pos(*fsb) else {
                    err = Some("directory block outside the volume".to_string());
                    break;
                };
                match self.img.read_meta(pos, bs) {
                    Ok(b) => buf.extend_from_slice(&b),
                    Err(e) => {
                        err = Some(e.to_string());
                        break;
                    }
                }
            }
            let what = format!("directory block {}", l / per);
            if let Some(e) = err {
                lost.push((what, e));
                continue;
            }
            match dir::data_block(&buf, v5, ftype, self.want_deleted) {
                Ok(b) => {
                    self.crc("directory block", !b.crc_bad);
                    out.extend(b.entries);
                    for (ino, name) in b.removed {
                        self.removed.push((i.ino, ino, name, FROM_FREE_SPACE));
                    }
                }
                Err(e) => lost.push((what, e)),
            }
        }
        (out, lost)
    }

    /// Walk from directory `root` at `base`.
    pub(crate) fn walk(&mut self, root: u64, base: Vec<String>, reconstructed: bool) {
        let mut stack = vec![(root, base, 0usize)];
        while let Some((ino, comps, depth)) = stack.pop() {
            if self.entries.len() >= MAX_ENTRIES {
                self.issue(Severity::Error, "too many entries; listing truncated");
                return;
            }
            if depth > MAX_DEPTH {
                self.issue(
                    Severity::Error,
                    "directory nesting too deep; not followed further",
                );
                continue;
            }
            let d = match self.read_inode(ino) {
                Ok(i) if i.ftype() == S_IFDIR => i,
                Ok(i) => {
                    if comps.is_empty() {
                        self.issue(
                            Severity::Error,
                            format!(
                                "the root directory inode {ino} is not a directory (mode {:o})",
                                i.mode
                            ),
                        );
                    }
                    continue;
                }
                Err(e) => {
                    if comps.is_empty() {
                        self.issue(Severity::Error, format!("root directory unreadable: {e}; listing what the inode B+trees still reach"));
                    }
                    continue;
                }
            };
            self.reached.insert(ino);
            self.dir_paths.insert(ino, comps.clone());
            let (list, lost) = self.read_dir(&d);
            for (what, why) in lost {
                self.entries
                    .push(Entry::lost(&comps, what, why, Source::Xfs));
            }
            let mut push = Vec::new();
            for de in list {
                let (name, utf8) = name_text(&de.name);
                let mut c = comps.clone();
                c.push(name);
                let was = self.reached.contains(&de.ino);
                let mut e = match self.read_inode(de.ino) {
                    Ok(i) if i.in_use() => {
                        let (e, _) = self.entry_for(&i, c.clone(), true);
                        e
                    }
                    Ok(_) => {
                        let mut e = Entry::new(c.clone(), kind_of_ft(de.ftype), Source::Xfs);
                        e.set_unknown(format!(
                            "inode {} is free, but a directory names it",
                            de.ino
                        ));
                        e
                    }
                    Err(err) => {
                        let mut e = Entry::new(c.clone(), kind_of_ft(de.ftype), Source::Xfs);
                        e.set_unknown(err);
                        e
                    }
                };
                if !utf8 {
                    e.notes
                        .push("name is not valid UTF-8 (shown lossily)".into());
                }
                e.reconstructed = reconstructed;
                let is_dir = e.kind == EntryKind::Directory && !e.is_unknown();
                if is_dir && was {
                    continue; // a loop, or a directory listed twice
                }
                self.reached.insert(de.ino);
                self.entries.push(e);
                if is_dir {
                    push.push((de.ino, c, depth + 1));
                }
            }
            push.reverse();
            stack.extend(push);
        }
    }

    /// Walk the metadata directory tree (marking its inodes reached, not
    /// listing them).
    pub(crate) fn mark_metadir(&mut self, root: u64) {
        let mut stack = vec![root];
        let mut n = 0usize;
        while let Some(ino) = stack.pop() {
            n += 1;
            if n > 100_000 || !self.reached.insert(ino) {
                continue;
            }
            if let Ok(i) = self.read_inode(ino) {
                if i.ftype() == S_IFDIR {
                    let (l, _) = self.read_dir(&i);
                    stack.extend(l.into_iter().map(|d| d.ino));
                }
            }
        }
        self.removed.clear();
    }

    /// Every inode chunk of every AG: `(first inode, in-use mask, hole mask)`.
    pub(crate) fn inode_chunks(&mut self) -> Vec<(u64, u64, u64)> {
        let mut out = Vec::new();
        let sb = self.sb.clone();
        for agno in 0..sb.agcount as u64 {
            let pos = sb.ag_pos(agno, 0) + 2 * sb.sectsize as u64;
            let b = match self.img.read_meta(pos, sb.sectsize as u64) {
                Ok(b) if be32(&b, 0) == AGI_MAGIC => b,
                Ok(_) => {
                    self.issue(Severity::Warning, format!("AG {agno}: inode header (AGI) is corrupt; its unreachable files are not listed"));
                    continue;
                }
                Err(e) => {
                    self.issue(Severity::Warning, format!("AG {agno}: inode header (AGI) unreadable ({e}); its unreachable files are not listed"));
                    continue;
                }
            };
            if sb.v5() {
                self.crc("AG inode header", crc_ok(&b, 312));
            }
            let root = be32(&b, 20) as u64;
            // The AGI holds the tree height; the root block's level is one less.
            let height = be32(&b, 24);
            let mut errs = 0;
            if height == 0 || height > 9 {
                errs += 1;
            } else {
                self.inobt(agno, root, height - 1, &mut out, &mut errs, 0);
            }
            if errs > 0 {
                self.issue(Severity::Warning, format!("AG {agno}: {errs} inode B+tree block(s) unreadable; some unreachable files may not be listed"));
            }
        }
        out
    }

    fn inobt(
        &mut self,
        agno: u64,
        agbno: u64,
        level: u32,
        out: &mut Vec<(u64, u64, u64)>,
        errs: &mut u64,
        depth: usize,
    ) {
        if depth > 8 || agbno >= self.sb.agblocks as u64 || out.len() > 1 << 26 {
            *errs += 1;
            return;
        }
        let bs = self.sb.bs();
        let pos = self.sb.ag_pos(agno, agbno);
        let b = match self.img.read_meta(pos, bs) {
            Ok(b) => b,
            Err(_) => {
                *errs += 1;
                return;
            }
        };
        let v5 = self.sb.v5();
        let magic = be32(&b, 0);
        if magic != if v5 { IAB3_MAGIC } else { IABT_MAGIC } || be16(&b, 4) as u32 != level {
            *errs += 1;
            return;
        }
        if v5 {
            self.crc("inode B+tree block", crc_ok(&b, 52));
        }
        let hdr = if v5 { 56 } else { 16 };
        let n = be16(&b, 6) as usize;
        let shift = self.sb.agblklog as u32 + self.sb.inopblog as u32;
        if level == 0 {
            let sparse = self.sb.incompat & super::sb::INCOMPAT_SPINODES != 0;
            for k in 0..n.min((b.len() - hdr) / 16) {
                let o = hdr + 16 * k;
                let start = be32(&b, o) as u64;
                let free = be64(&b, o + 8);
                let mut holes = 0u64;
                if sparse {
                    let hm = be16(&b, o + 4);
                    for bit in 0..16 {
                        if hm & (1 << bit) != 0 {
                            holes |= 0xF << (4 * bit);
                        }
                    }
                }
                out.push(((agno << shift) | start, !free & !holes, holes));
            }
            return;
        }
        let maxrecs = (b.len() - hdr) / 8;
        for k in 0..n.min(maxrecs) {
            let ptr = be32(&b, hdr + 4 * maxrecs + 4 * k) as u64;
            self.inobt(agno, ptr, level - 1, out, errs, depth + 1);
        }
    }

    /// List in-use inodes no directory reached, under `/lost+found-recovered`.
    pub(crate) fn list_unreached(&mut self, chunks: &[(u64, u64, u64)]) {
        let sb = self.sb.clone();
        let mut special: HashSet<u64> = [
            sb.rootino,
            sb.rbmino,
            sb.rsumino,
            sb.uquotino,
            sb.gquotino,
            sb.pquotino,
            sb.metadirino,
        ]
        .into_iter()
        .filter(|x| *x != 0 && *x != u64::MAX)
        .collect();
        if sb.rbmino == u64::MAX && sb.incompat & super::sb::INCOMPAT_METADIR == 0 {
            // Secondary superblocks leave the realtime inode numbers unset;
            // mkfs puts them right after the root directory.
            special.insert(sb.rootino + 1);
            special.insert(sb.rootino + 2);
        }
        let mut lost = 0u64;
        let mut todo: Vec<Inode> = Vec::new();
        for &(first, used, _) in chunks {
            for k in 0..64u64 {
                if used & (1 << k) == 0 {
                    continue;
                }
                let ino = first + k;
                if self.reached.contains(&ino) || special.contains(&ino) {
                    continue;
                }
                let Ok(i) = self.read_inode(ino) else {
                    continue;
                };
                if !i.in_use() || i.flags2 & DIFLAG2_METADATA != 0 || todo.len() >= 1_000_000 {
                    continue;
                }
                todo.push(i);
            }
        }
        // Directories first, so their files are listed inside them.
        todo.sort_by_key(|i| (i.ftype() != S_IFDIR, i.ino));
        for i in todo {
            let ino = i.ino;
            if self.reached.contains(&ino) {
                continue;
            }
            {
                lost += 1;
                let comps = vec![LOST_DIR.to_string(), format!("#{ino}")];
                if i.ftype() == S_IFDIR {
                    let mut e = Entry::new(comps.clone(), EntryKind::Directory, Source::Xfs);
                    e.reconstructed = true;
                    e.notes.push(format!(
                        "inode {ino}: a directory no readable directory names"
                    ));
                    self.entries.push(e);
                    self.walk(ino, comps, true);
                } else {
                    self.reached.insert(ino);
                    let (mut e, _) = self.entry_for(&i, comps, true);
                    e.reconstructed = true;
                    e.notes
                        .push("found in the inode B+tree: no readable directory names it".into());
                    self.entries.push(e);
                }
            }
        }
        if lost > 0 {
            self.details
                .insert("unreachable_inodes_listed".into(), lost.to_string());
        }
    }

    /// Deleted-file hints: names in directory free space whose inode is now
    /// free, and free inodes that still hold extent records.
    /// Free extents of every AG from its free space B+tree (by block
    /// number): (byte position, length). Unreadable parts are skipped.
    fn free_extents(&mut self) -> Vec<(u64, u64)> {
        let sb = self.sb.clone();
        let mut out = Vec::new();
        for agno in 0..sb.agcount as u64 {
            let pos = sb.ag_pos(agno, 0) + sb.sectsize as u64;
            let Ok(b) = self.img.read_meta(pos, sb.sectsize as u64) else {
                continue;
            };
            if be32(&b, 0) != super::sb::AGF_MAGIC {
                continue;
            }
            let (root, height) = (be32(&b, 16) as u64, be32(&b, 28));
            if (1..=9).contains(&height) {
                self.bnobt(agno, root, height - 1, &mut out, 0);
            }
        }
        out
    }

    fn bnobt(
        &mut self,
        agno: u64,
        agbno: u64,
        level: u32,
        out: &mut Vec<(u64, u64)>,
        depth: usize,
    ) {
        if depth > 8 || agbno >= self.sb.agblocks as u64 || out.len() > 1 << 24 {
            return;
        }
        let bs = self.sb.bs();
        let Ok(b) = self.img.read_meta(self.sb.ag_pos(agno, agbno), bs) else {
            return;
        };
        let v5 = self.sb.v5();
        if be32(&b, 0) != if v5 { ABB3_MAGIC } else { ABTB_MAGIC } || be16(&b, 4) as u32 != level {
            return;
        }
        let hdr = if v5 { 56 } else { 16 };
        let n = be16(&b, 6) as usize;
        if level == 0 {
            for k in 0..n.min((b.len() - hdr) / 8) {
                let o = hdr + 8 * k;
                let (start, len) = (be32(&b, o) as u64, be32(&b, o + 4) as u64);
                if start + len <= self.sb.agblocks as u64 {
                    out.push((self.sb.ag_pos(agno, start), len * bs));
                }
            }
            return;
        }
        let maxrecs = (b.len() - hdr) / 12;
        for k in 0..n.min(maxrecs) {
            let ptr = be32(&b, hdr + 8 * maxrecs + 4 * k) as u64;
            self.bnobt(agno, ptr, level - 1, out, depth + 1);
        }
    }

    /// Directory data blocks left in free space (a directory that shrank or
    /// was removed): their names, as removed entries of their owner (v5) or
    /// of an unknown directory. Reads at most `limit` bytes of free space.
    fn freed_dir_blocks(&mut self, limit: u64) {
        let v5 = self.sb.v5();
        let ftype = self.sb.has_ftype();
        let bs = self.sb.bs();
        let dirblk = self.sb.dirblk();
        let uuid = self.sb.uuid;
        let mut scanned = 0u64;
        let mut found = 0u64;
        let mut truncated = false;
        const CHUNK: u64 = 1 << 20;
        // Small free extents first: a freed directory block usually leaves
        // a hole among used blocks, while the big extents are mostly space
        // never written.
        let mut free = self.free_extents();
        free.sort_by_key(|&(start, len)| (len, start));
        'outer: for (start, len) in free {
            let mut at = start;
            while at < start + len {
                if scanned >= limit {
                    truncated = true;
                    break 'outer;
                }
                let n = CHUNK.min(start + len - at);
                scanned += n;
                let chunk = match self.img.read_meta(at, n) {
                    Ok(c) => c,
                    Err(_) => {
                        // Rescued blocks of a partly bad chunk, one by one.
                        let mut c = vec![0u8; n as usize];
                        for k in 0..n / bs {
                            if let Ok(b) = self.img.read_meta(at + k * bs, bs) {
                                c[(k * bs) as usize..((k + 1) * bs) as usize].copy_from_slice(&b);
                            }
                        }
                        c
                    }
                };
                for k in 0..n / bs {
                    let o = (k * bs) as usize;
                    let m = be32(&chunk, o);
                    let want = if v5 {
                        [dir::DIR3_BLOCK_MAGIC, dir::DIR3_DATA_MAGIC]
                    } else {
                        [dir::DIR2_BLOCK_MAGIC, dir::DIR2_DATA_MAGIC]
                    };
                    if !want.contains(&m) {
                        continue;
                    }
                    let pos = at + k * bs;
                    if v5 && (be64(&chunk, o + 8) != pos / 512 || chunk[o + 24..o + 40] != uuid) {
                        continue;
                    }
                    let Ok(b) = self.img.read_meta(pos, dirblk) else {
                        continue;
                    };
                    let Ok(blk) = dir::data_block(&b, v5, ftype, true) else {
                        continue;
                    };
                    let owner = if v5 { be64(&b, 40) } else { 0 };
                    found += 1;
                    for d in blk.entries {
                        if d.ftype == Some(FT_DIR) {
                            self.was_dir.insert(d.ino);
                        }
                        self.removed.push((owner, d.ino, d.name, FROM_FREED_BLOCK));
                    }
                    for (ino, name) in blk.removed {
                        self.removed.push((owner, ino, name, FROM_FREED_BLOCK));
                    }
                }
                at += n;
            }
        }
        self.details.insert(
            "deleted_free_space_scan".into(),
            format!(
                "{} MiB of free space read{}; {found} freed directory block(s)",
                scanned >> 20,
                if truncated {
                    " (stopped at the limit)"
                } else {
                    ""
                }
            ),
        );
    }

    /// Names and block maps of deleted files from older inode copies in the
    /// journal.
    fn journal(&mut self) {
        let ls = super::log::scan(self.img, &self.sb);
        let ftype = self.sb.has_ftype();
        let mut sizes: HashMap<u64, u64> = HashMap::new();
        let (mut names, mut maps) = (0u64, 0u64);
        for li in &ls.inodes {
            let is_dir = li.mode.map(|m| m & S_IFMT == S_IFDIR);
            if is_dir == Some(true) {
                self.was_dir.insert(li.ino);
            }
            let is_reg = li.mode.map(|m| m & S_IFMT == S_IFREG);
            if let Some(local) = &li.local {
                if is_dir == Some(true) || is_dir.is_none() && self.dir_paths.contains_key(&li.ino)
                {
                    if let Ok((ents, _)) = dir::shortform(local, ftype) {
                        for d in ents {
                            names += 1;
                            if d.ftype == Some(FT_DIR) {
                                self.was_dir.insert(d.ino);
                            }
                            self.removed.push((li.ino, d.ino, d.name, FROM_JOURNAL));
                        }
                    }
                }
            }
            if let (Some(true), Some(s)) = (is_reg, li.size) {
                sizes.insert(li.ino, s);
            }
            if let Some(x) = &li.extents {
                if is_reg == Some(true) && !x.is_empty() {
                    maps += 1;
                    self.log_ext.insert(
                        li.ino,
                        (x.clone(), li.size.or_else(|| sizes.get(&li.ino).copied())),
                    );
                }
            }
        }
        let v5 = self.sb.v5();
        for b in &ls.dir_blocks {
            if let Ok(blk) = dir::data_block(b, v5, ftype, true) {
                let owner = if v5 { be64(b, 40) } else { 0 };
                for d in blk.entries {
                    names += 1;
                    if d.ftype == Some(FT_DIR) {
                        self.was_dir.insert(d.ino);
                    }
                    self.removed.push((owner, d.ino, d.name, FROM_JOURNAL));
                }
                for (ino, name) in blk.removed {
                    names += 1;
                    self.removed.push((owner, ino, name, FROM_JOURNAL));
                }
            }
        }
        let mut d = format!(
            "{} log records, {} inode copies, {} directory blocks ({names} names, {maps} block maps)",
            ls.records,
            ls.inodes.len(),
            ls.dir_blocks.len()
        );
        if let Some(n) = ls.note {
            d.push_str(&format!("; {n}"));
        }
        self.details.insert("deleted_journal".into(), d);
    }

    pub(crate) fn deleted(&mut self, chunks: &[(u64, u64, u64)]) {
        self.freed_dir_blocks(FREE_SCAN_LIMIT);
        self.journal();
        let removed = std::mem::take(&mut self.removed);
        let mut named: HashSet<u64> = HashSet::new();
        let wide = (self.sb.agcount as u64) << (self.sb.agblklog as u32 + self.sb.inopblog as u32)
            > 1 << 32;
        // Paths of deleted folders whose own name was found, nested ones too.
        let mut del_paths: HashMap<u64, Vec<String>> = HashMap::new();
        for _ in 0..64 {
            let mut changed = false;
            for (dir, ino, name, _) in &removed {
                if !self.was_dir.contains(ino)
                    || self.reached.contains(ino)
                    || del_paths.contains_key(ino)
                    || ino == dir
                {
                    continue;
                }
                if let Some(p) = self.dir_paths.get(dir).or_else(|| del_paths.get(dir)) {
                    let mut p = p.clone();
                    p.push(name_text(name).0);
                    del_paths.insert(*ino, p);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for (dir, ino, name, from) in removed {
            if self.reached.contains(&ino) || !named.insert(ino) {
                continue;
            }
            let mut comps = match self.dir_paths.get(&dir).or_else(|| del_paths.get(&dir)) {
                Some(p) => p.clone(),
                None if dir != 0 => vec![UNNAMED_DIR.to_string(), format!("dir #{dir}")],
                None => vec![UNNAMED_DIR.to_string()],
            };
            comps.push(name_text(&name).0);
            let i = match self.read_inode(ino) {
                Ok(i) => i,
                Err(_) => continue,
            };
            if i.in_use() {
                continue; // reused, or listed elsewhere
            }
            let mut e = if self.was_dir.contains(&ino) {
                let mut e = Entry::new(comps, EntryKind::Directory, Source::Xfs);
                e.deleted = true;
                e.recovery = Some(Recovery::Good);
                e.notes.push(format!("inode {ino}"));
                e
            } else {
                self.free_inode_entry(&i, comps)
            };
            e.notes.push(from.into());
            if wide && from == FROM_FREE_SPACE {
                e.notes.push("inode number from its low 32 bits only (this volume's inode numbers are wider): it may be another file's".into());
            }
            self.deleted.push(e);
        }
        // Free inodes with extent records left, nameless.
        for &(first, used, holes) in chunks {
            for k in 0..64u64 {
                if (used | holes) & (1 << k) != 0 || named.contains(&(first + k)) {
                    continue;
                }
                let Ok(i) = self.read_inode(first + k) else {
                    continue;
                };
                if i.in_use()
                    || i.residual_extents(&self.sb).is_empty() && !self.log_ext.contains_key(&i.ino)
                {
                    continue;
                }
                let comps = vec![UNNAMED_DIR.to_string(), format!("#{}", first + k)];
                let e = self.free_inode_entry(&i, comps);
                self.deleted.push(e);
            }
        }
    }

    fn free_inode_entry(&mut self, i: &Inode, comps: Vec<String>) -> Entry {
        let mut e = Entry::new(comps, EntryKind::File, Source::Xfs);
        e.deleted = true;
        e.notes.push(format!("inode {}", i.ino));
        let mut res = i.residual_extents(&self.sb);
        let mut exact = None;
        if res.is_empty() {
            if let Some((x, size)) = self.log_ext.get(&i.ino) {
                res = x.clone();
                exact = *size;
                e.notes
                    .push("block map from an older copy of the inode in the journal".into());
            }
        }
        if res.is_empty() {
            e.set_unknown("XFS cleared the inode's block map when the file was deleted; only the name is left (the data may still be found by carving)");
            e.recovery = Some(Recovery::Poor);
            return e;
        }
        let bs = self.sb.bs();
        let size = match exact {
            Some(s) => s,
            None => {
                e.notes
                    .push("size unknown (cleared on delete); rounded up to whole blocks".into());
                res.iter()
                    .map(|x| (x.startoff + x.count) * bs)
                    .max()
                    .unwrap_or(0)
            }
        };
        e.size = Some(size);
        let m = Map {
            exts: res,
            gaps: Vec::new(),
        };
        let mut notes = Vec::new();
        let (x, mut bad, disk) = self.extents(&m, size, &mut notes);
        e.extents = x;
        bad.extend(file_damage(&e.extents, self.img));
        set_status(&mut e, bad);
        let used = disk.iter().filter(|(s, l)| {
            self.live
                .range(..=*s)
                .next_back()
                .is_some_and(|(ls, ll)| ls + ll > *s)
                || self.live.range(*s..s + l).next().is_some()
        });
        let n = used.count();
        e.recovery = Some(if n == 0 && !matches!(e.status, Status::Damaged { .. }) {
            Recovery::Partial
        } else {
            Recovery::Poor
        });
        e
    }
}

/// Set an entry's status from bad byte ranges (unless already unknown).
pub(crate) fn set_status(e: &mut Entry, bad: Vec<ByteRange>) {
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
