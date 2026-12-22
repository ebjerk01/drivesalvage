// SPDX-License-Identifier: GPL-3.0-or-later
//! Catalog and extents overflow records, and the file tree built from them.
//!
//! Provenance: original code, written from Apple Technical Note TN1150 "HFS
//! Plus Volume Format" (2004): "Catalog File" (`HFSPlusCatalogKey`,
//! `HFSPlusCatalogFolder`, `HFSPlusCatalogFile`, `HFSPlusCatalogThread`,
//! `HFSPlusBSDInfo`), "Extents Overflow File" (`HFSPlusExtentKey`), "Hard
//! Links", "Symbolic Links", "Metadata Files" (the private data folders and
//! the journal files); and Inside Macintosh: Files, chapter 2: `CatKeyRec`,
//! `CatDataRec` (`cdrDirRec`, `cdrFilRec`, `cdrThdRec`, `cdrFThdRec`) and
//! `ExtKeyRec`. No implementation source code was read.
//!
//! The tree is built from the records by catalog node ID (CNID), not by
//! walking directories, so it works the same for a damaged catalog and for
//! records found by scanning: folder and file records give `(parent, name)`,
//! thread records give the same for a folder whose own record is lost. An item
//! whose chain of parents does not reach the root folder (CNID 2) is put under
//! `/lost+found/#<CNID of the first unknown parent>/`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek};
use unicode_normalization::UnicodeNormalization;

use super::appledouble;
use super::btree::{BadNode, Fork, NodeView, LEAF};
use super::volume::{extents_hfs, fork_plus, Fmt, ForkData, Vol};
use super::{be16, mac_time, macroman, AREA};
use crate::bytes::{be32, slice};
use crate::image::DiscImage;
use crate::report::{Entry, EntryKind, Extent, Issue, Severity, Source};

/// CNID of the root folder's parent.
pub const ROOT_PARENT: u32 = 1;
/// CNID of the root folder.
pub const ROOT: u32 = 2;
/// CNID of the catalog file (its extents may overflow).
pub const CATALOG_FILE: u32 = 4;
/// Name of the folder that collects items whose parent is unknown.
pub const LOST_FOUND: &str = "lost+found";
/// The HFS+ folder that holds hard-linked files (TN1150 "Hard Links").
pub const PRIVATE_FILES: &str = "\0\0\0\0HFS+ Private Data";
/// The folder that holds hard-linked directories (Mac OS X 10.5+).
pub const PRIVATE_DIRS: &str = ".HFS+ Private Directory Data\r";
/// Most records kept.
pub const MAX_RECORDS: usize = 2_000_000;
/// Most extents of one fork.
const MAX_FORK_EXTENTS: usize = 100_000;
/// Deepest folder nesting followed.
const MAX_PATH_DEPTH: usize = 2048;
/// Largest symlink target read.
const MAX_LINK: u64 = 4096;

/// A folder record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// Parent folder.
    pub parent: u32,
    /// Name.
    pub name: String,
    /// Its CNID.
    pub cnid: u32,
    /// Content modification date (Mac epoch).
    pub mtime: u32,
    /// BSD mode (HFS+; 0 when not set).
    pub mode: u16,
}

/// A file record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// Parent folder.
    pub parent: u32,
    /// Name.
    pub name: String,
    /// Its CNID.
    pub cnid: u32,
    /// Content modification date (Mac epoch).
    pub mtime: u32,
    /// BSD mode (HFS+; 0 when not set).
    pub mode: u16,
    /// BSD `special` (HFS+ hard link: the indirect node number).
    pub special: u32,
    /// Finder file type.
    pub ftype: [u8; 4],
    /// Finder creator.
    pub creator: [u8; 4],
    /// Finder information: FInfo then FXInfo (32 bytes).
    pub finfo: [u8; 32],
    /// Data fork.
    pub data: ForkData,
    /// Resource fork.
    pub rsrc: ForkData,
}

/// A thread record: the name and parent of `cnid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    /// The item the thread belongs to.
    pub cnid: u32,
    /// Its parent.
    pub parent: u32,
    /// Its name.
    pub name: String,
    /// A folder thread (else a file thread).
    pub folder: bool,
}

/// A catalog leaf record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rec {
    /// Folder.
    Folder(Folder),
    /// File.
    File(File),
    /// Thread.
    Thread(Thread),
}

fn utf16_name(b: &[u8], off: usize, max: usize) -> Option<String> {
    let n = usize::from(be16(b, off)?);
    if n > max {
        return None;
    }
    let raw = slice(b, off + 2, 2 * n)?;
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    // TN1150 stores names decomposed; list them composed (NFC), as the ISO
    // side of a hybrid disc and Linux show them.
    Some(String::from_utf16_lossy(&units).nfc().collect())
}

fn str31(b: &[u8], off: usize) -> Option<String> {
    let n = usize::from(*b.get(off)?);
    if n > 31 {
        return None;
    }
    Some(macroman::decode(slice(b, off + 1, n)?))
}

/// A catalog key: `(parent, name, offset of the record data)`.
pub fn parse_key(fmt: Fmt, r: &[u8]) -> Option<(u32, String, usize)> {
    match fmt {
        Fmt::Plus => {
            let kl = usize::from(be16(r, 0)?);
            if kl < 6 || kl + 2 > r.len() {
                return None;
            }
            let parent = be32(r, 2)?;
            let name = utf16_name(&r[..kl + 2], 6, 255)?;
            Some((parent, name, kl + 2))
        }
        Fmt::Hfs => {
            let kl = usize::from(*r.first()?);
            if kl < 6 || kl + 1 > r.len() {
                return None;
            }
            let parent = be32(r, 2)?;
            let name = str31(&r[..kl + 1], 6)?;
            Some((parent, name, (kl + 1).next_multiple_of(2)))
        }
    }
}

fn four(b: &[u8], off: usize) -> Option<[u8; 4]> {
    slice(b, off, 4)?.try_into().ok()
}

/// A catalog leaf record (key and data).
pub fn parse_record(fmt: Fmt, r: &[u8]) -> Option<Rec> {
    let (parent, name, d) = parse_key(fmt, r)?;
    let b = r.get(d..)?;
    match fmt {
        Fmt::Plus => match be16(b, 0)? {
            1 if b.len() >= 88 => Some(Rec::Folder(Folder {
                parent,
                name,
                cnid: be32(b, 8)?,
                mtime: be32(b, 16)?,
                mode: be16(b, 42)?,
            })),
            2 if b.len() >= 248 => {
                let mut finfo = [0u8; 32];
                finfo.copy_from_slice(slice(b, 48, 32)?);
                Some(Rec::File(File {
                    parent,
                    name,
                    cnid: be32(b, 8)?,
                    mtime: be32(b, 16)?,
                    mode: be16(b, 42)?,
                    special: be32(b, 44)?,
                    ftype: four(b, 48)?,
                    creator: four(b, 52)?,
                    finfo,
                    data: fork_plus(b, 88)?,
                    rsrc: fork_plus(b, 168)?,
                }))
            }
            t @ (3 | 4) if name.is_empty() => Some(Rec::Thread(Thread {
                cnid: parent,
                parent: be32(b, 4)?,
                name: utf16_name(b, 8, 255)?,
                folder: t == 3,
            })),
            _ => None,
        },
        Fmt::Hfs => match *b.first()? {
            1 if b.len() >= 70 => Some(Rec::Folder(Folder {
                parent,
                name,
                cnid: be32(b, 6)?,
                mtime: be32(b, 14)?,
                mode: 0,
            })),
            2 if b.len() >= 102 => {
                let mut finfo = [0u8; 32];
                finfo[..16].copy_from_slice(slice(b, 4, 16)?);
                finfo[16..].copy_from_slice(slice(b, 56, 16)?);
                Some(Rec::File(File {
                    parent,
                    name,
                    cnid: be32(b, 20)?,
                    mtime: be32(b, 48)?,
                    mode: 0,
                    special: 0,
                    ftype: four(b, 4)?,
                    creator: four(b, 8)?,
                    finfo,
                    data: ForkData {
                        logical: u64::from(be32(b, 26)?),
                        extents: extents_hfs(b, 74)?,
                    },
                    rsrc: ForkData {
                        logical: u64::from(be32(b, 36)?),
                        extents: extents_hfs(b, 86)?,
                    },
                }))
            }
            t @ (3 | 4) if name.is_empty() && b.len() >= 15 => Some(Rec::Thread(Thread {
                cnid: parent,
                parent: be32(b, 10)?,
                name: str31(b, 14)?,
                folder: t == 3,
            })),
            _ => None,
        },
    }
}

/// Where a record came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Origin {
    /// Found by scanning, not through the B-tree.
    pub scanned: bool,
}

/// The catalog records collected so far, one per CNID.
#[derive(Debug, Clone, Default)]
pub struct Records {
    /// Folders by CNID.
    pub folders: HashMap<u32, (Folder, Origin)>,
    /// Files by CNID.
    pub files: HashMap<u32, (File, Origin)>,
    /// Threads by CNID.
    pub threads: HashMap<u32, (Thread, Origin)>,
    /// Records added (duplicates included).
    pub count: usize,
    /// Records that did not parse.
    pub unparsed: usize,
    /// [`MAX_RECORDS`] was hit.
    pub truncated: bool,
}

impl Records {
    /// Whether nothing was found.
    pub fn is_empty(&self) -> bool {
        self.folders.is_empty() && self.files.is_empty() && self.threads.is_empty()
    }

    /// Add one record; of two with the same CNID the one modified last is kept
    /// (the first on a tie).
    pub fn add(&mut self, r: Rec, o: Origin) {
        if self.count >= MAX_RECORDS {
            self.truncated = true;
            return;
        }
        self.count += 1;
        match r {
            Rec::Folder(f) => match self.folders.get(&f.cnid) {
                Some((old, _)) if old.mtime >= f.mtime => {}
                _ => {
                    self.folders.insert(f.cnid, (f, o));
                }
            },
            Rec::File(f) => match self.files.get(&f.cnid) {
                Some((old, _)) if old.mtime >= f.mtime => {}
                _ => {
                    self.files.insert(f.cnid, (f, o));
                }
            },
            Rec::Thread(t) => {
                self.threads.entry(t.cnid).or_insert((t, o));
            }
        }
    }

    /// Add the records of a leaf node. With `strict`, nothing is added unless
    /// every record parses (a node found by scanning must look entirely
    /// right). Returns the records added.
    pub fn add_leaf(&mut self, fmt: Fmt, b: &[u8], v: &NodeView, o: Origin, strict: bool) -> usize {
        if v.kind != LEAF {
            return 0;
        }
        let mut recs = Vec::with_capacity(v.records.len());
        for &(s, e) in &v.records {
            match parse_record(fmt, &b[s..e]) {
                Some(r) => recs.push(r),
                None if strict => return 0,
                None => self.unparsed += 1,
            }
        }
        let n = recs.len();
        for r in recs {
            self.add(r, o);
        }
        n
    }
}

/// Extents of a fork from its block `.0` on.
type OverflowRun = (u32, Vec<(u32, u32)>);
/// An extents overflow record: CNID, fork type, first fork block, extents.
type OverflowRec = (u32, u8, u32, Vec<(u32, u32)>);

/// Extents overflow records: `(CNID, fork type)` -> `(first fork block,
/// extents)`, sorted.
#[derive(Debug, Clone, Default)]
pub struct Overflow {
    map: HashMap<(u32, u8), Vec<OverflowRun>>,
    /// Every node of the extents overflow file was read.
    pub complete: bool,
}

impl Overflow {
    /// An empty, complete map (a volume without overflow extents).
    pub fn none() -> Self {
        Overflow {
            map: HashMap::new(),
            complete: true,
        }
    }

    /// Add the records of an extents overflow leaf node.
    pub fn add_leaf(&mut self, fmt: Fmt, b: &[u8], v: &NodeView) {
        for &(s, e) in &v.records {
            let r = &b[s..e];
            let parsed = match fmt {
                Fmt::Plus => overflow_plus(r),
                Fmt::Hfs => overflow_hfs(r),
            };
            if let Some((cnid, fork, start, ext)) = parsed {
                let v = self.map.entry((cnid, fork)).or_default();
                if v.len() < MAX_FORK_EXTENTS {
                    v.push((start, ext));
                }
            }
        }
    }

    /// Sort the records of each fork.
    pub fn finish(&mut self) {
        for v in self.map.values_mut() {
            v.sort_by_key(|r| r.0);
        }
    }
}

/// An HFS+ extents overflow record: `(CNID, fork type, first fork block,
/// extents)`.
fn overflow_plus(r: &[u8]) -> Option<OverflowRec> {
    if be16(r, 0)? < 10 {
        return None;
    }
    let mut ext = Vec::with_capacity(8);
    for i in 0..8 {
        ext.push((be32(r, 12 + 8 * i)?, be32(r, 16 + 8 * i)?));
    }
    Some((be32(r, 4)?, *r.get(2)?, be32(r, 8)?, ext))
}

/// An HFS extents overflow record.
fn overflow_hfs(r: &[u8]) -> Option<OverflowRec> {
    if *r.first()? < 7 {
        return None;
    }
    Some((
        be32(r, 2)?,
        *r.get(1)?,
        u32::from(be16(r, 6)?),
        extents_hfs(r, 8)?,
    ))
}

/// A fork's extents mapped to the disc, with the overflow extents added; the
/// message says why part of it could not be located.
pub fn fork_of(
    vol: &Vol,
    ov: &Overflow,
    cnid: u32,
    fork_type: u8,
    f: &ForkData,
) -> (Fork, Option<String>) {
    let bs = vol.block_size.max(1);
    let need = f.logical.div_ceil(bs);
    let mut ext: Vec<(u32, u32)> = Vec::new();
    let mut have = 0u64;
    for &(s, c) in &f.extents {
        if c == 0 {
            break;
        }
        ext.push((s, c));
        have += u64::from(c);
    }
    if have < need {
        if let Some(recs) = ov.map.get(&(cnid, fork_type)) {
            for (start, more) in recs {
                if have >= need || ext.len() >= MAX_FORK_EXTENTS {
                    break;
                }
                if u64::from(*start) != have {
                    continue;
                }
                for &(s, c) in more {
                    if c == 0 {
                        break;
                    }
                    ext.push((s, c));
                    have += u64::from(c);
                }
            }
        }
    }
    let problem = (have < need).then(|| {
        let from = have * bs;
        if ov.complete {
            format!(
                "the extents of bytes {from}..{} are not recorded (extents overflow file has no \
                 record for them)",
                f.logical
            )
        } else {
            format!(
                "the extents of bytes {from}..{} are in an unreadable part of the extents \
                 overflow file",
                f.logical
            )
        }
    });
    (Fork::new(vol, &ext, f.logical), problem)
}

/// Where a folder ended up.
#[derive(Debug, Clone, Default)]
struct Loc {
    comps: Vec<String>,
    /// Under /lost+found.
    orphan: bool,
    /// Inside a hidden private folder.
    hidden: bool,
}

/// A path component for a catalog name: `/` (legal in HFS names, where `:` is
/// the separator) becomes `:`, as macOS shows it; an empty name becomes
/// `#<CNID>`.
fn comp(name: &str, cnid: u32) -> String {
    if name.is_empty() {
        format!("#{cnid}")
    } else {
        name.replace('/', ":")
    }
}

/// What [`build`] produced.
#[derive(Debug, Clone, Default)]
pub struct Tree {
    /// The listing, in path order.
    pub entries: Vec<Entry>,
    /// The root folder's name (the volume name).
    pub root_name: Option<String>,
    /// Items hidden from the listing (private folders, journal files).
    pub hidden: Vec<String>,
    /// Entries placed under /lost+found.
    pub orphans: u64,
}

/// Builds the listing from the records.
pub struct Builder<'a> {
    /// The volume (block size and allocation start).
    pub vol: &'a Vol,
    /// Records.
    pub recs: &'a Records,
    /// Extents overflow records.
    pub ov: &'a Overflow,
    /// Block positions are known (else every file is unknown).
    pub blocks_known: bool,
    /// The allocation block size is a guess: extents are listed, but every
    /// file is unknown with this reason.
    pub guessed: Option<String>,
    /// Every record comes from a scan: mark everything reconstructed.
    pub rebuilt: bool,
    /// Note for entries made from scanned records.
    pub scan_note: String,
    memo: HashMap<u32, Loc>,
    private: HashSet<u32>,
}

impl<'a> Builder<'a> {
    /// A builder.
    pub fn new(vol: &'a Vol, recs: &'a Records, ov: &'a Overflow) -> Self {
        let private = recs
            .folders
            .values()
            .map(|(f, _)| (f.cnid, f.parent, f.name.as_str()))
            .chain(
                recs.threads
                    .values()
                    .map(|(t, _)| (t.cnid, t.parent, t.name.as_str())),
            )
            .filter(|&(_, p, n)| {
                vol.fmt == Fmt::Plus && p == ROOT && (n == PRIVATE_FILES || n == PRIVATE_DIRS)
            })
            .map(|x| x.0)
            .collect();
        Builder {
            vol,
            recs,
            ov,
            blocks_known: true,
            guessed: None,
            rebuilt: false,
            scan_note: "found by scanning for catalog leaf nodes, not through the catalog \
                        B-tree"
                .into(),
            memo: HashMap::new(),
            private,
        }
    }

    fn source(&self) -> Source {
        match self.vol.fmt {
            Fmt::Plus => Source::HfsPlus,
            Fmt::Hfs => Source::Hfs,
        }
    }

    fn link(&self, cnid: u32) -> Option<(u32, &str)> {
        if let Some((f, _)) = self.recs.folders.get(&cnid) {
            return Some((f.parent, &f.name));
        }
        self.recs
            .threads
            .get(&cnid)
            .map(|(t, _)| (t.parent, t.name.as_str()))
    }

    /// The path of folder `cnid`.
    fn resolve(&mut self, cnid: u32) -> Loc {
        let mut chain: Vec<(u32, String)> = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = cnid;
        let base = loop {
            if let Some(l) = self.memo.get(&cur) {
                break l.clone();
            }
            if cur == ROOT {
                break Loc::default();
            }
            let orphan = Loc {
                comps: vec![LOST_FOUND.into(), format!("#{cur}")],
                orphan: true,
                hidden: false,
            };
            if chain.len() >= MAX_PATH_DEPTH || !seen.insert(cur) || cur == ROOT_PARENT {
                break orphan;
            }
            match self.link(cur) {
                Some((p, name)) => {
                    chain.push((cur, comp(name, cur)));
                    cur = p;
                }
                None => break orphan,
            }
        };
        let mut loc = base;
        for (c, name) in chain.into_iter().rev() {
            loc.comps.push(name);
            loc.hidden |= self.private.contains(&c);
            self.memo.insert(c, loc.clone());
        }
        loc
    }

    fn mark(&self, e: &mut Entry, o: Origin, orphan: bool) {
        if o.scanned || self.rebuilt {
            e.reconstructed = true;
            e.notes.push(self.scan_note.clone());
        }
        if orphan {
            e.reconstructed = true;
            e.notes.push(
                "its parent folder was not found in the catalog; placed under /lost+found".into(),
            );
        }
    }

    fn mode(&self, m: u16) -> Option<u32> {
        (self.vol.fmt == Fmt::Plus && m & 0o170000 != 0).then_some(u32::from(m))
    }

    fn mtime(&self, t: u32) -> Option<String> {
        mac_time(t, self.vol.fmt == Fmt::Plus)
    }

    /// Build the listing; `bad` are the catalog nodes that could not be read.
    pub fn build<R: Read + Seek>(
        mut self,
        img: &mut DiscImage<R>,
        bad: &[BadNode],
        chain_ok: bool,
        issues: &mut Vec<Issue>,
    ) -> Tree {
        let src = self.source();
        let plus = self.vol.fmt == Fmt::Plus;
        let mut t = Tree {
            root_name: self
                .recs
                .folders
                .get(&ROOT)
                .map(|(f, _)| f.name.clone())
                .or_else(|| self.recs.threads.get(&ROOT).map(|(t, _)| t.name.clone())),
            ..Tree::default()
        };
        let mut entries: Vec<Entry> = Vec::new();

        // Folders.
        let mut folders: Vec<&(Folder, Origin)> = self.recs.folders.values().collect();
        folders.sort_by_key(|(f, _)| f.cnid);
        for (f, o) in folders {
            if f.cnid == ROOT {
                continue;
            }
            let loc = self.resolve(f.cnid);
            if loc.hidden {
                if self.private.contains(&f.cnid) {
                    t.hidden
                        .push(f.name.replace('\0', "\\0").replace('\r', "\\r"));
                }
                continue;
            }
            let mut e = Entry::new(loc.comps.clone(), EntryKind::Directory, src);
            e.mtime = self.mtime(f.mtime);
            e.mode = self.mode(f.mode);
            self.mark(&mut e, *o, loc.orphan);
            t.orphans += u64::from(loc.orphan);
            entries.push(e);
        }

        // Hard link targets: files in the private data folder by name.
        let inodes: HashMap<&str, &File> = self
            .recs
            .files
            .values()
            .filter(|(f, _)| {
                self.recs
                    .folders
                    .get(&f.parent)
                    .is_some_and(|(p, _)| p.name == PRIVATE_FILES && p.parent == ROOT)
            })
            .map(|(f, _)| (f.name.as_str(), f))
            .collect();

        // Files.
        let mut files: Vec<&(File, Origin)> = self.recs.files.values().collect();
        files.sort_by_key(|(f, _)| f.cnid);
        for (f, o) in files {
            let loc = self.resolve(f.parent);
            if loc.hidden {
                continue;
            }
            if f.parent == ROOT
                && self.vol.journaled()
                && (f.name == ".journal" || f.name == ".journal_info_block")
            {
                t.hidden.push(f.name.clone());
                continue;
            }
            let mut comps = loc.comps.clone();
            comps.push(comp(&f.name, f.cnid));
            let mut e = Entry::new(comps.clone(), EntryKind::File, src);
            e.mtime = self.mtime(f.mtime);
            e.mode = self.mode(f.mode);
            self.mark(&mut e, *o, loc.orphan);
            t.orphans += u64::from(loc.orphan);

            // The record whose forks hold the data.
            let mut target = f;
            let mut problem: Option<String> = None;
            if plus && &f.ftype == b"hlnk" && &f.creator == b"hfs+" {
                let iname = format!("iNode{}", f.special);
                match inodes.get(iname.as_str()) {
                    Some(ino) => {
                        target = ino;
                        e.notes.push(format!("hard link ({iname})"));
                        if e.mode.is_none() {
                            e.mode = self.mode(ino.mode);
                        }
                    }
                    None => {
                        problem = Some(format!(
                            "hard link whose target {iname} is not in the HFS+ private data \
                             folder"
                        ))
                    }
                }
            }
            let kind = match e.mode.unwrap_or(0) & 0o170000 {
                0o120000 => EntryKind::Symlink,
                0o020000 | 0o060000 | 0o010000 | 0o140000 => EntryKind::Other,
                _ if plus && &f.ftype == b"slnk" && &f.creator == b"rhap" => EntryKind::Symlink,
                _ if plus && &f.ftype == b"fdrp" && &f.creator == b"MACS" => {
                    e.notes.push(format!(
                        "directory hard link (dir_{}); its contents are not listed",
                        f.special
                    ));
                    EntryKind::Other
                }
                _ => EntryKind::File,
            };
            e.kind = kind;
            let unset = |c: &[u8; 4]| c == &[0; 4] || c == b"????";
            if kind == EntryKind::File && !(unset(&target.ftype) && unset(&target.creator)) {
                e.notes.push(format!(
                    "Mac type '{}', creator '{}'",
                    macroman::decode(&target.ftype),
                    macroman::decode(&target.creator)
                ));
            }
            let (fork, why) = fork_of(self.vol, self.ov, target.cnid, 0x00, &target.data);
            e.size = Some(target.data.logical);
            if self.blocks_known {
                e.extents = fork.extents();
            }
            if kind == EntryKind::Symlink {
                let link = (why.is_none() && self.blocks_known && fork.size <= MAX_LINK)
                    .then(|| fork.read(img, 0, fork.size).ok())
                    .flatten();
                match link {
                    Some(l) => e
                        .notes
                        .push(format!("symlink -> {}", String::from_utf8_lossy(&l))),
                    None => e.notes.push("symlink (target unreadable)".into()),
                }
            }
            let unknown = problem
                .clone()
                .or(why)
                .or(self.guessed.clone())
                .or_else(|| {
                    (!self.blocks_known).then(|| {
                        "the volume header is unreadable, so the allocation block size and start \
                     are unknown"
                            .to_string()
                    })
                });
            if let Some(u) = &unknown {
                e.set_unknown(u.clone());
            }

            // The resource fork as an AppleDouble file next to it.
            if kind == EntryKind::File && target.rsrc.logical > 0 {
                let name = comps.last().cloned().unwrap_or_default();
                let mut c2 = loc.comps.clone();
                c2.push(format!("._{name}"));
                let mut a = Entry::new(c2, EntryKind::File, src);
                let hl = appledouble::HEADER_LEN;
                a.synthetic = appledouble::header(&target.finfo, target.rsrc.logical);
                a.size = Some(hl + target.rsrc.logical);
                a.mtime = e.mtime.clone();
                a.mode = e.mode.map(|m| m & !0o170000 | 0o100000);
                let (rf, rwhy) = fork_of(self.vol, self.ov, target.cnid, 0xFF, &target.rsrc);
                a.extents.push(Extent::synthetic(0, hl));
                if self.blocks_known {
                    for x in rf.extents() {
                        if let Some(d) = x.disc_offset {
                            a.extents
                                .push(Extent::data(x.file_offset + hl, d, x.length));
                        }
                    }
                }
                a.notes.push(format!(
                    "AppleDouble file: Finder info and the {}-byte resource fork of {name}",
                    target.rsrc.logical
                ));
                a.reconstructed = e.reconstructed;
                if e.reconstructed {
                    a.notes.extend(
                        e.notes
                            .iter()
                            .filter(|n| !n.starts_with("Mac type"))
                            .cloned(),
                    );
                }
                let not_located = if self.blocks_known && self.guessed.is_none() {
                    None
                } else {
                    unknown.clone()
                };
                if let Some(u) = problem.clone().or(rwhy).or(not_located) {
                    a.set_unknown(u);
                }
                entries.push(a);
            }
            entries.push(e);
        }

        // Lost areas: what unreadable catalog leaves may have held.
        let mut dirs: BTreeMap<u32, ()> = BTreeMap::new();
        dirs.insert(ROOT, ());
        for &c in self.recs.folders.keys() {
            dirs.insert(c, ());
        }
        for (c, (th, _)) in &self.recs.threads {
            if th.folder {
                dirs.insert(*c, ());
            }
        }
        for b in bad {
            if !b.leaf && chain_ok {
                issues.push(Issue::new(
                    Severity::Warning,
                    AREA,
                    b.err.sector,
                    format!(
                        "catalog index node {}: {}; its leaves were reached through the leaf \
                         chain",
                        b.node, b.err.msg
                    ),
                ));
                continue;
            }
            issues.push(Issue::new(
                Severity::Error,
                AREA,
                b.err.sector,
                format!(
                    "catalog node {}: {}; the names recorded there are lost",
                    b.node, b.err.msg
                ),
            ));
            let lo = b.lo.unwrap_or(ROOT_PARENT);
            let hi = b.hi.unwrap_or(u32::MAX).max(lo);
            let hit: Vec<u32> = dirs.range(lo..=hi).map(|(&c, _)| c).take(17).collect();
            let what = format!("catalog node {}", b.node);
            if hit.is_empty() || hit.len() > 16 {
                let range = match (b.lo, b.hi) {
                    (Some(l), Some(h)) => format!(" (entries of folders with CNID {l}..{h})"),
                    _ => String::new(),
                };
                entries.push(Entry::lost(&[], what, format!("{}{range}", b.err.msg), src));
            } else {
                for c in hit {
                    let loc = self.resolve(c);
                    if !loc.hidden {
                        entries.push(Entry::lost(
                            &loc.comps,
                            what.clone(),
                            b.err.msg.clone(),
                            src,
                        ));
                    }
                }
            }
        }

        // Every parent folder listed, even when only a thread (or nothing)
        // names it.
        let have: HashSet<Vec<String>> = entries
            .iter()
            .filter(|e| e.kind == EntryKind::Directory)
            .map(|e| e.components.clone())
            .collect();
        let mut added: HashSet<Vec<String>> = HashSet::new();
        let mut extra = Vec::new();
        for e in &entries {
            for k in 1..e.components.len() {
                let p = &e.components[..k];
                if have.contains(p) || added.contains(p) {
                    continue;
                }
                added.insert(p.to_vec());
                let mut d = Entry::new(p.to_vec(), EntryKind::Directory, src);
                d.reconstructed = true;
                let last = p.last().map(String::as_str).unwrap_or("");
                d.notes.push(if k == 1 && last == LOST_FOUND {
                    "made by the reader: holds catalog items whose parent folder was not found"
                        .into()
                } else if k == 2 && p[0] == LOST_FOUND && last.starts_with('#') {
                    format!(
                        "folder with CNID {}: neither its folder record nor its thread record \
                         was found",
                        &last[1..]
                    )
                } else {
                    "folder record not found; name and place from its thread record".into()
                });
                extra.push(d);
            }
        }
        entries.extend(extra);
        entries.sort_by(|a, b| a.components.cmp(&b.components));
        t.entries = entries;
        t
    }
}
