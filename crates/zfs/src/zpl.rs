// SPDX-License-Identifier: GPL-3.0-or-later
//! The ZFS POSIX layer: a file system dataset's directories, files,
//! symlinks and attributes, and reading file data with per-block damage.
//!
//! Provenance: the "ZFS On-Disk Specification" (2006) chapter 6 (master
//! node object 1 with `ROOT`, `VERSION` and `DELETE_QUEUE`; directory
//! entries in ZAPs whose values carry the object number in the low 48 bits
//! and the file type in the top 4 bits; `znode_phys_t` for old versions).
//! System attributes (ZPL version 5 and later): the `SA_ATTRS` entry, its
//! `REGISTRY` (attribute name to number, byteswap function and length) and
//! `LAYOUTS` (layout number to the list of attribute numbers) ZAPs, and the
//! bonus header (magic 0x2F505A, layout number and header size, lengths of
//! the variable-size attributes) as described in public write-ups of the
//! SA framework and verified with `zdb -dddd` (which prints each attribute)
//! on files, symlinks and xattrs of our own datasets. Data is read block by
//! block through the dnode's tree; a block that cannot be read with a
//! good checksum marks its byte range damaged and reading continues.

use std::collections::{HashMap, HashSet};

use drivesalvage_discfs::{BadRanges, ByteRange, EntryKind, Issue, Severity};
use serde::Serialize;

use crate::dmu::{self, u64at, Dnode, ObjSet};
use crate::pool::{BlockError, Pool};

const SA_MAGIC: u32 = 0x2f505a;

/// A directory entry: name bytes, object number, type nibble.
pub type DirEntry = (Vec<u8>, u64, u8);

/// Receives `(file offset, bytes)` of each good block.
pub type Sink<'a> = &'a mut dyn FnMut(u64, &[u8]) -> Result<(), String>;

/// System attribute tables of a dataset.
#[derive(Debug, Clone, Default)]
struct Sa {
    /// Attribute number -> (name, fixed length or 0 for variable).
    attrs: HashMap<u16, (String, u16)>,
    /// Layout number -> attribute numbers.
    layouts: HashMap<u64, Vec<u16>>,
}

/// An opened file system dataset.
pub struct Fs {
    /// Dataset name.
    pub name: String,
    /// Its object set.
    pub os: ObjSet,
    /// Root directory object.
    pub root: u64,
    /// ZPL version.
    pub version: u64,
    /// Delete queue object (files unlinked but not yet freed).
    pub delete_queue: Option<u64>,
    sa: Option<Sa>,
}

/// A file's attributes.
#[derive(Debug, Clone, Default)]
pub struct Inode {
    /// POSIX mode.
    pub mode: u64,
    /// Size in bytes.
    pub size: u64,
    /// Modification time (seconds, nanoseconds).
    pub mtime: (u64, u64),
    /// Link count.
    pub links: u64,
    /// Parent directory object.
    pub parent: u64,
    /// Owner.
    pub uid: u64,
    /// Group.
    pub gid: u64,
    /// Symlink target, when stored as an attribute.
    pub symlink: Option<Vec<u8>>,
    /// Hidden xattr directory object (0: none).
    pub xattr_dir: u64,
    /// Packed nvlist of SA xattrs.
    pub sa_xattrs: Option<Vec<u8>>,
}

/// Whether a file's data was read correctly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FileStatus {
    /// The data was not read (quick listing).
    Unchecked,
    /// Every block read with a matching checksum (or holes).
    Intact,
    /// Some blocks could not be read correctly.
    Damaged {
        /// Byte ranges within the file that hold no good data.
        bad_byte_ranges: Vec<ByteRange>,
        /// Total bytes in those ranges.
        bad_bytes: u64,
        /// Why (first few).
        reasons: Vec<String>,
    },
    /// The file's own metadata cannot be read.
    Unknown {
        /// Why.
        reason: String,
    },
}

/// One file, directory or link.
#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    /// Path from the dataset root.
    pub path: String,
    /// Path components as recorded.
    #[serde(skip)]
    pub components: Vec<Vec<u8>>,
    /// Object number.
    pub object: u64,
    /// What it is.
    pub kind: EntryKind,
    /// Size in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// POSIX mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// Modification time, ISO 8601.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<String>,
    /// Modification time as (seconds, nanoseconds).
    #[serde(skip)]
    pub mtime_raw: Option<(u64, u64)>,
    /// Owner and group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<u64>,
    /// Group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gid: Option<u64>,
    /// Symlink target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Extended attribute names.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub xattrs: Vec<String>,
    /// Data status.
    #[serde(flatten)]
    pub status: FileStatus,
    /// An unlinked file still in the delete queue.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    /// Remarks.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Totals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Totals {
    /// Regular files.
    pub files: u64,
    /// Directories (root not counted).
    pub directories: u64,
    /// Symlinks and special files.
    pub other: u64,
    /// Files read intact.
    pub intact_files: u64,
    /// Files with damaged blocks.
    pub damaged_files: u64,
    /// Files whose metadata is unreadable.
    pub unknown_files: u64,
    /// Directories whose entries could not all be read.
    pub lost_areas: u64,
    /// Sum of file sizes.
    pub total_bytes: u64,
    /// Bad bytes inside damaged files.
    pub bad_bytes: u64,
}

impl Totals {
    /// Count `entries`.
    pub fn of(entries: &[FileEntry]) -> Totals {
        let mut t = Totals::default();
        for e in entries {
            match e.kind {
                EntryKind::Directory => t.directories += 1,
                EntryKind::Lost => t.lost_areas += 1,
                EntryKind::File => {
                    t.files += 1;
                    t.total_bytes += e.size.unwrap_or(0);
                    match &e.status {
                        FileStatus::Intact => t.intact_files += 1,
                        FileStatus::Damaged { bad_bytes, .. } => {
                            t.damaged_files += 1;
                            t.bad_bytes += bad_bytes;
                        }
                        FileStatus::Unknown { .. } => t.unknown_files += 1,
                        FileStatus::Unchecked => {}
                    }
                }
                _ => t.other += 1,
            }
        }
        t
    }
}

fn err(e: BlockError) -> String {
    e.to_string()
}

impl Fs {
    /// Open the file system in object set `os`.
    pub fn open(pool: &mut Pool, os: ObjSet, name: &str) -> Result<Fs, String> {
        if os.os_type != 2 {
            return Err(format!(
                "{name} is not a file system (object set type {})",
                dmu::os_type_name(os.os_type)
            ));
        }
        let master = pool
            .dnode(&os, 1)
            .and_then(|d| pool.zap(&d))
            .map_err(|e| format!("{name}: master node: {e}"))?;
        let root = master
            .get_u64("ROOT")
            .ok_or_else(|| format!("{name}: master node has no ROOT"))?;
        let version = master.get_u64("VERSION").unwrap_or(0);
        let mut fs = Fs {
            name: name.to_string(),
            os,
            root,
            version,
            delete_queue: master.get_u64("DELETE_QUEUE"),
            sa: None,
        };
        if let Some(sa_obj) = master.get_u64("SA_ATTRS") {
            fs.sa = Some(fs.load_sa(pool, sa_obj)?);
        }
        Ok(fs)
    }

    fn load_sa(&self, pool: &mut Pool, obj: u64) -> Result<Sa, String> {
        let z = pool
            .dnode(&self.os, obj)
            .and_then(|d| pool.zap(&d))
            .map_err(|e| format!("system attribute table: {e}"))?;
        let mut sa = Sa::default();
        if let Some(reg) = z.get_u64("REGISTRY") {
            let r = pool
                .dnode(&self.os, reg)
                .and_then(|d| pool.zap(&d))
                .map_err(|e| format!("attribute registry: {e}"))?;
            for e in &r.entries {
                let v = e.ints.first().copied().unwrap_or(0);
                sa.attrs.insert(
                    (v & 0xffff) as u16,
                    (e.name.clone(), (v >> 24 & 0xffff) as u16),
                );
            }
        }
        if let Some(lay) = z.get_u64("LAYOUTS") {
            let l = pool
                .dnode(&self.os, lay)
                .and_then(|d| pool.zap(&d))
                .map_err(|e| format!("attribute layouts: {e}"))?;
            for e in &l.entries {
                if let Ok(n) = e.name.parse::<u64>() {
                    sa.layouts
                        .insert(n, e.ints.iter().map(|&x| x as u16).collect());
                }
            }
        }
        Ok(sa)
    }

    /// The attributes of object `obj` (with its dnode).
    pub fn inode(&self, pool: &mut Pool, obj: u64) -> Result<(Dnode, Inode), String> {
        let dn = pool.dnode(&self.os, obj).map_err(err)?;
        let ino = match dn.bonustype {
            dmu::ot::SA => {
                let sa = self
                    .sa
                    .as_ref()
                    .ok_or("system attributes without a table")?;
                let mut ino = Inode::default();
                parse_sa(sa, &dn.bonus, dn.le, &mut ino)?;
                if let Some(sp) = &dn.spill {
                    if !sp.is_hole() {
                        match pool.read_bp(sp) {
                            Ok(b) => {
                                let _ = parse_sa(sa, &b, sp.le, &mut ino);
                            }
                            Err(e) => return Err(format!("spill block: {e}")),
                        }
                    }
                }
                ino
            }
            dmu::ot::ZNODE => {
                let b = &dn.bonus;
                let le = dn.le;
                let mut ino = Inode {
                    mtime: (u64at(b, 16, le), u64at(b, 24, le)),
                    mode: u64at(b, 72, le),
                    size: u64at(b, 80, le),
                    parent: u64at(b, 88, le),
                    links: u64at(b, 96, le),
                    xattr_dir: u64at(b, 104, le),
                    uid: u64at(b, 128, le),
                    gid: u64at(b, 136, le),
                    ..Inode::default()
                };
                if ino.mode & 0o170000 == 0o120000 && b.len() >= 264 + ino.size as usize {
                    ino.symlink = Some(b[264..264 + ino.size as usize].to_vec());
                }
                ino
            }
            t => return Err(format!("object {obj}: not a file (bonus type {t})")),
        };
        Ok((dn, ino))
    }

    /// Entries of directory `dn`: (name bytes, object, type nibble). Lost
    /// leaf blocks come back as the second element.
    pub fn dir_entries(
        &self,
        pool: &mut Pool,
        dn: &Dnode,
    ) -> Result<(Vec<DirEntry>, Vec<String>), String> {
        let z = pool.zap(dn).map_err(err)?;
        let v = z
            .entries
            .iter()
            .filter_map(|e| {
                let x = *e.ints.first()?;
                Some((e.name_bytes.clone(), x & 0xffff_ffff_ffff, (x >> 60) as u8))
            })
            .collect();
        Ok((v, z.lost))
    }
}

fn parse_sa(sa: &Sa, b: &[u8], le: bool, ino: &mut Inode) -> Result<(), String> {
    let rd32 = |at: usize| -> Option<u32> {
        let s: [u8; 4] = b.get(at..at + 4)?.try_into().ok()?;
        Some(if le {
            u32::from_le_bytes(s)
        } else {
            u32::from_be_bytes(s)
        })
    };
    let rd16 = |at: usize| -> Option<u16> {
        let s: [u8; 2] = b.get(at..at + 2)?.try_into().ok()?;
        Some(if le {
            u16::from_le_bytes(s)
        } else {
            u16::from_be_bytes(s)
        })
    };
    if rd32(0) != Some(SA_MAGIC) {
        return Err("bad system attribute header".into());
    }
    let info = rd16(4).unwrap_or(0);
    let layout = u64::from(info & 0x3ff);
    let hdr = ((info >> 10) & 0x3f) as usize * 8;
    let attrs = sa
        .layouts
        .get(&layout)
        .ok_or_else(|| format!("unknown attribute layout {layout}"))?;
    let mut var = 0usize;
    let mut off = hdr;
    for a in attrs {
        let Some((name, flen)) = sa.attrs.get(a) else {
            return Err(format!("unregistered attribute {a}"));
        };
        let len = if *flen == 0 {
            let l = rd16(6 + var * 2).ok_or("attribute lengths truncated")? as usize;
            var += 1;
            l
        } else {
            *flen as usize
        };
        let Some(v) = b.get(off..off + len) else {
            return Err(format!("attribute {name} beyond the bonus buffer"));
        };
        let w = |i: usize| u64at(v, i * 8, le);
        match name.as_str() {
            "ZPL_MODE" => ino.mode = w(0),
            "ZPL_SIZE" => ino.size = w(0),
            "ZPL_MTIME" => ino.mtime = (w(0), w(1)),
            "ZPL_LINKS" => ino.links = w(0),
            "ZPL_PARENT" => ino.parent = w(0),
            "ZPL_UID" => ino.uid = w(0),
            "ZPL_GID" => ino.gid = w(0),
            "ZPL_XATTR" => ino.xattr_dir = w(0),
            "ZPL_SYMLINK" => ino.symlink = Some(v.to_vec()),
            "ZPL_DXATTR" => ino.sa_xattrs = Some(v.to_vec()),
            _ => {}
        }
        off += len.div_ceil(8) * 8;
    }
    Ok(())
}

/// Kind of a file from its mode.
pub fn kind_of(mode: u64) -> EntryKind {
    match mode & 0o170000 {
        0o100000 => EntryKind::File,
        0o040000 => EntryKind::Directory,
        0o120000 => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

/// Options for listing.
#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    /// Read every file's data to verify it.
    pub verify: bool,
    /// Only this path and below (`/a/b`).
    pub prefix: Option<String>,
    /// Also list unlinked files still in the delete queue.
    pub deleted: bool,
}

/// A listing.
#[derive(Debug, Clone, Serialize)]
pub struct Listing {
    /// Dataset.
    pub dataset: String,
    /// ZPL version.
    pub zpl_version: u64,
    /// Totals.
    pub totals: Totals,
    /// Entries in tree order.
    pub entries: Vec<FileEntry>,
    /// Problems.
    pub issues: Vec<Issue>,
}

fn join(c: &[Vec<u8>]) -> String {
    if c.is_empty() {
        return "/".into();
    }
    c.iter()
        .map(|x| format!("/{}", String::from_utf8_lossy(x)))
        .collect()
}

/// A progress event: `done` of `total` entries (total 0 while walking).
pub type Progress<'a> = &'a mut dyn FnMut(u64, u64, &str) -> bool;

fn in_prefix(path: &str, prefix: &Option<String>) -> (bool, bool) {
    // (show this entry, descend into it)
    match prefix {
        None => (true, true),
        Some(p) if p == "/" => (true, true),
        Some(p) => {
            let inside = path == p || path.starts_with(&format!("{p}/"));
            let above = p.starts_with(&format!("{}/", path.trim_end_matches('/'))) || path == "/";
            (inside, inside || above)
        }
    }
}

/// Walk the tree from the root.
pub fn list(
    pool: &mut Pool,
    fs: &Fs,
    opts: &ListOptions,
    progress: Progress,
) -> Result<Listing, String> {
    let mut entries = Vec::new();
    let mut issues = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<(u64, Vec<Vec<u8>>, u32)> = vec![(fs.root, Vec::new(), 0)];
    let mut cancelled = false;
    while let Some((dobj, comps, depth)) = stack.pop() {
        if depth > 512 || !seen.insert(dobj) {
            continue;
        }
        let dn = match pool.dnode(&fs.os, dobj) {
            Ok(d) => d,
            Err(e) => {
                if comps.is_empty() {
                    return Err(format!("root directory: {e}"));
                }
                continue;
            }
        };
        let (mut kids, lost) = match fs.dir_entries(pool, &dn) {
            Ok(x) => x,
            Err(e) => {
                let mut le = lost_entry(&comps, "directory unreadable", e.clone());
                le.object = dobj;
                entries.push(le);
                issues.push(Issue::new(
                    Severity::Error,
                    "zfs",
                    None,
                    format!("{}: {e}", join(&comps)),
                ));
                continue;
            }
        };
        for l in lost {
            entries.push(lost_entry(&comps, "lost directory block", l.clone()));
            issues.push(Issue::new(
                Severity::Error,
                "zfs",
                None,
                format!("{}: {l}", join(&comps)),
            ));
        }
        kids.sort_by(|a, b| b.0.cmp(&a.0));
        let mut subdirs = Vec::new();
        for (name, obj, _ty) in kids {
            let mut c = comps.clone();
            c.push(name);
            let path = join(&c);
            let (show, descend) = in_prefix(&path, &opts.prefix);
            if !show && !descend {
                continue;
            }
            let e = entry(pool, fs, obj, c.clone(), false);
            if e.kind == EntryKind::Directory && descend {
                subdirs.push((obj, c, depth + 1));
            }
            if show {
                if !progress(entries.len() as u64, 0, &e.path) {
                    cancelled = true;
                    break;
                }
                entries.push(e);
            }
        }
        if cancelled {
            break;
        }
        // Depth-first in name order.
        subdirs.reverse();
        stack.extend(subdirs.into_iter().rev());
    }
    if cancelled {
        return Err("cancelled".into());
    }
    // Tree order: sort by components.
    entries.sort_by(|a, b| a.components.cmp(&b.components));
    if opts.deleted {
        if let Some(q) = fs.delete_queue {
            match pool.dnode(&fs.os, q).and_then(|d| pool.zap(&d)) {
                Ok(z) => {
                    for e in &z.entries {
                        let obj = e.ints.first().copied().unwrap_or(0);
                        let c = vec![b"<unlinked>".to_vec(), format!("object-{obj}").into_bytes()];
                        let mut fe = entry(pool, fs, obj, c, true);
                        fe.notes.push("unlinked; still in the delete queue".into());
                        entries.push(fe);
                    }
                }
                Err(e) => issues.push(Issue::new(
                    Severity::Warning,
                    "zfs",
                    None,
                    format!("delete queue: {e}"),
                )),
            }
        }
    }
    if opts.verify {
        let total = entries.iter().filter(|e| e.kind == EntryKind::File).count() as u64;
        let mut done = 0;
        for e in entries.iter_mut().filter(|e| e.kind == EntryKind::File) {
            if matches!(e.status, FileStatus::Unknown { .. }) {
                continue;
            }
            done += 1;
            if !progress(done, total, &e.path) {
                return Err("cancelled".into());
            }
            e.status = verify_file(pool, fs, e.object, e.size.unwrap_or(0), &mut |_, _| Ok(()))
                .unwrap_or_else(|r| FileStatus::Unknown { reason: r });
        }
    }
    Ok(Listing {
        dataset: fs.name.clone(),
        zpl_version: fs.version,
        totals: Totals::of(&entries),
        entries,
        issues,
    })
}

fn lost_entry(dir: &[Vec<u8>], what: &str, reason: String) -> FileEntry {
    let mut c = dir.to_vec();
    c.push(format!("<{what}>").into_bytes());
    FileEntry {
        path: join(&c),
        components: c,
        object: 0,
        kind: EntryKind::Lost,
        size: None,
        mode: None,
        mtime: None,
        mtime_raw: None,
        uid: None,
        gid: None,
        target: None,
        xattrs: Vec::new(),
        status: FileStatus::Unknown { reason },
        deleted: false,
        notes: Vec::new(),
    }
}

/// The entry for object `obj` at path `c`.
pub fn entry(pool: &mut Pool, fs: &Fs, obj: u64, c: Vec<Vec<u8>>, deleted: bool) -> FileEntry {
    let mut e = lost_entry(&[], "", String::new());
    e.path = join(&c);
    e.components = c;
    e.object = obj;
    e.deleted = deleted;
    match fs.inode(pool, obj) {
        Err(r) => {
            e.kind = EntryKind::File;
            e.status = FileStatus::Unknown { reason: r };
        }
        Ok((dn, ino)) => {
            e.kind = kind_of(ino.mode);
            e.status = FileStatus::Unchecked;
            e.mode = Some((ino.mode & 0o7777) as u32 | (ino.mode & 0o170000) as u32);
            e.uid = Some(ino.uid);
            e.gid = Some(ino.gid);
            e.mtime_raw = Some(ino.mtime);
            e.mtime = Some(crate::time::iso8601(ino.mtime.0 as i64));
            if e.kind == EntryKind::File || e.kind == EntryKind::Symlink {
                e.size = Some(ino.size);
            }
            if ino.links > 1 && e.kind == EntryKind::File {
                e.notes.push(format!("{} hard links", ino.links));
            }
            if e.kind == EntryKind::Symlink {
                let t = match ino.symlink {
                    Some(t) => Ok(t),
                    None => pool
                        .read_block(&dn, 0, false)
                        .map(|b| b[..(ino.size as usize).min(b.len())].to_vec())
                        .map_err(err),
                };
                match t {
                    Ok(t) => e.target = Some(String::from_utf8_lossy(&t).into_owned()),
                    Err(r) => e.notes.push(format!("symlink target unreadable: {r}")),
                }
            }
            if e.kind == EntryKind::Directory || e.kind == EntryKind::Symlink {
                e.status = FileStatus::Intact;
            }
            if e.kind == EntryKind::Other {
                e.status = FileStatus::Intact;
                e.notes.push("special file (not extracted)".into());
            }
            if ino.sa_xattrs.is_some() {
                match crate::nvlist::unpack(ino.sa_xattrs.as_deref().unwrap_or(&[])) {
                    Ok(l) => e.xattrs.extend(l.names()),
                    Err(_) => e.notes.push("SA xattrs present (not decoded)".into()),
                }
            }
            if ino.xattr_dir != 0 {
                if let Ok(xd) = pool.dnode(&fs.os, ino.xattr_dir) {
                    if let Ok((x, _)) = fs.dir_entries(pool, &xd) {
                        e.xattrs.extend(
                            x.into_iter()
                                .map(|(n, _, _)| String::from_utf8_lossy(&n).into_owned()),
                        );
                    }
                }
            }
        }
    }
    e
}

/// Read object `obj`'s data (`size` bytes) block by block, passing every
/// good block to `sink(file_offset, bytes)`. Returns the status.
pub fn verify_file(
    pool: &mut Pool,
    fs: &Fs,
    obj: u64,
    size: u64,
    sink: Sink,
) -> Result<FileStatus, String> {
    read_object(pool, &fs.os, obj, size, sink)
}

/// [`verify_file`] for object `obj` of any object set (a volume's data).
/// Holes are not passed to `sink`: they read as zeros.
pub fn read_object(
    pool: &mut Pool,
    os: &ObjSet,
    obj: u64,
    size: u64,
    sink: Sink,
) -> Result<FileStatus, String> {
    let dn = pool.dnode(os, obj).map_err(err)?;
    let bs = dn.datablksz.max(512);
    let mut bad = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut sink_err = None;
    pool.walk(&dn, &mut |pool, first, count, r| {
        let start = first.saturating_mul(bs);
        if start >= size {
            return false;
        }
        let end = first.saturating_add(count).saturating_mul(bs).min(size);
        let res = r.and_then(|bp| pool.read_bp(&bp));
        match res {
            Ok(data) => {
                let n = ((end - start) as usize).min(data.len());
                if let Err(e) = sink(start, &data[..n]) {
                    sink_err = Some(e);
                    return false;
                }
            }
            Err(e) => {
                bad.push(ByteRange::new(start, end));
                if reasons.len() < 5 {
                    reasons.push(format!("bytes {start}..{end}: {e}"));
                }
            }
        }
        true
    });
    if let Some(e) = sink_err {
        return Err(e);
    }
    if bad.is_empty() {
        return Ok(FileStatus::Intact);
    }
    let r = BadRanges::from_ranges(bad).ranges().to_vec();
    Ok(FileStatus::Damaged {
        bad_bytes: r.iter().map(ByteRange::len).sum(),
        bad_byte_ranges: r,
        reasons,
    })
}
