// SPDX-License-Identifier: GPL-3.0-or-later
//! Building the listing of a btrfs volume: file trees walked from their root
//! directories, subvolumes and snapshots in place, file extents (inline,
//! regular, preallocated, compressed) located on the devices with the copy
//! whose bytes were rescued, and data checksums checked when asked.
//!
//! Provenance: original code over the structures documented in the btrfs
//! documentation ("On-disk Format", "dev-btrfs-design": Files, Directories,
//! Snapshots and subvolumes; "Compression"; "Checksumming") and the archived
//! wiki page "Data Structures". Compared with `btrfs inspect-internal
//! dump-tree` and the kernel's view of loop-mounted images (black boxes).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek};

use drivesalvage_discfs::{
    BadRanges, ByteRange, Entry, EntryKind, Extent, ExtentKind, Severity, Source, Status,
};

use super::decomp;
use super::items::*;
use super::tree::Vol;
use super::util::{uuid_text, Key};
use crate::ext::util::{iso_time, name_text};

/// Largest file whose decompressed data is kept in memory.
pub(crate) const MAX_SYNTH_FILE: u64 = 256 << 20;
/// Total decompressed bytes kept per volume.
pub(crate) const MAX_SYNTH_TOTAL: u64 = 1 << 30;
/// Folder (not on the volume) for files no readable directory names.
pub const LOST_DIR: &str = "lost+found-recovered";
/// Folder (not on the volume) for subvolumes no readable directory names.
pub const UNLINKED_SUBVOLS: &str = "subvolumes-unlinked";
/// Deepest directory nesting followed.
const MAX_DEPTH: usize = 4096;
/// Most entries listed (bounds memory on looping or garbage trees).
const MAX_ENTRIES: usize = 50_000_000;

pub(crate) const S_IFMT: u32 = 0o170000;
pub(crate) const S_IFREG: u32 = 0o100000;
pub(crate) const S_IFDIR: u32 = 0o040000;
pub(crate) const S_IFLNK: u32 = 0o120000;
const INODE_NODATASUM: u64 = 0x1;

pub(crate) fn kind_of(mode: u32) -> EntryKind {
    match mode & S_IFMT {
        S_IFREG => EntryKind::File,
        S_IFDIR => EntryKind::Directory,
        S_IFLNK => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

fn kind_of_ft(ft: u8) -> EntryKind {
    match ft {
        FT_REG_FILE => EntryKind::File,
        FT_DIR => EntryKind::Directory,
        FT_SYMLINK => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

/// Where a root item is and what it is.
#[derive(Debug, Clone)]
pub(crate) struct Root {
    pub item: RootItem,
    pub name: Option<String>,
    pub parent: Option<u64>,
}

/// The listing being built.
pub(crate) struct Walker<'v, 'a, R> {
    pub vol: &'v mut Vol<'a, R>,
    pub roots: BTreeMap<u64, Root>,
    pub csum_root: Option<(u64, u8)>,
    pub verify: bool,
    pub synth_total: u64,
    pub entries: Vec<Entry>,
    pub walked: HashSet<u64>,
    /// (tree, directory inode) -> path components.
    pub dir_paths: HashMap<(u64, u64), Vec<String>>,
    /// (tree, inode) reached by the walk.
    pub reached: HashSet<(u64, u64)>,
    /// Disk extents (logical start -> length) of listed files.
    pub live_extents: BTreeMap<u64, u64>,
    /// Live inode generations, per (tree, inode).
    pub live_gen: HashMap<(u64, u64), u64>,
    pub csum_bad_sectors: u64,
    pub csum_checked_sectors: u64,
    pub from_other_copy: u64,
    pub details: BTreeMap<String, String>,
    /// Whether deleted files are wanted.
    pub want_deleted: bool,
    /// Deleted files found while walking (unlinked inodes still in a tree).
    pub deleted: Vec<Entry>,
    /// Record the disk extents of entries as live (off for deleted ones).
    pub collect_live: bool,
    /// Disk extents of the last entry built.
    pub last_disk: Vec<(u64, u64)>,
}

/// What happened to a file's data.
#[derive(Default)]
pub(crate) struct Data {
    pub extents: Vec<Extent>,
    pub synth: Vec<u8>,
    pub bad: Vec<ByteRange>,
    pub notes: Vec<String>,
    /// Disk extents used: (logical start, length).
    pub disk: Vec<(u64, u64)>,
    pub unknown: Option<String>,
}

impl Data {
    fn put_synth(&mut self, foff: u64, bytes: &[u8], len: u64) {
        let end = (foff + len) as usize;
        if self.synth.len() < end {
            self.synth.resize(end, 0);
        }
        let n = bytes.len().min(len as usize);
        self.synth[foff as usize..foff as usize + n].copy_from_slice(&bytes[..n]);
        self.extents.push(Extent::synthetic(foff, len));
        if (n as u64) < len {
            self.bad.push(ByteRange::new(foff + n as u64, foff + len));
        }
    }

    fn unknown_run(&mut self, foff: u64, len: u64) {
        let mut x = Extent::sparse(foff, len);
        x.kind = ExtentKind::Data;
        self.extents.push(x);
        self.bad.push(ByteRange::new(foff, foff + len));
    }

    fn note(&mut self, n: String) {
        if self.notes.len() < 4 && !self.notes.contains(&n) {
            self.notes.push(n);
        }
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

impl<'v, 'a, R: Read + Seek> Walker<'v, 'a, R> {
    pub(crate) fn new(vol: &'v mut Vol<'a, R>, roots: BTreeMap<u64, Root>, verify: bool) -> Self {
        let csum_root = roots.get(&CSUM_TREE).map(|r| (r.item.bytenr, r.item.level));
        Walker {
            vol,
            roots,
            csum_root,
            verify,
            synth_total: 0,
            entries: Vec::new(),
            walked: HashSet::new(),
            dir_paths: HashMap::new(),
            reached: HashSet::new(),
            live_extents: BTreeMap::new(),
            live_gen: HashMap::new(),
            csum_bad_sectors: 0,
            csum_checked_sectors: 0,
            from_other_copy: 0,
            details: BTreeMap::new(),
            want_deleted: false,
            deleted: Vec::new(),
            collect_live: true,
            last_disk: Vec::new(),
        }
    }

    /// Read a whole file tree.
    pub(crate) fn load_tree(&mut self, id: u64, bytenr: u64, level: u8) -> (FsTree, Vec<String>) {
        let mut t = FsTree {
            id,
            ..FsTree::default()
        };
        let errs = self
            .vol
            .visit(bytenr, level, None, Key::MIN, Key::MAX, &mut |_, k, d| {
                t.add(k, d)
            });
        (t, errs)
    }

    /// List everything: the top-level tree, the subvolumes it names, then
    /// subvolumes no directory names.
    pub(crate) fn run(&mut self) {
        let mut queue: Vec<(u64, Vec<String>, bool)> = vec![(FS_TREE, Vec::new(), false)];
        while let Some((id, base, unlinked)) = queue.pop() {
            if !self.walked.insert(id) {
                continue;
            }
            let mut more = self.walk_tree(id, base, unlinked);
            more.reverse();
            queue.extend(more.into_iter().map(|(i, b)| (i, b, unlinked)));
            if queue.is_empty() {
                // Subvolumes nothing names (their parent directory is
                // unreadable, or they are being deleted).
                let rest: Vec<(u64, Vec<String>, bool)> = self
                    .roots
                    .iter()
                    .filter(|(id, r)| {
                        **id != FS_TREE
                            && is_fs_tree(**id)
                            && !self.walked.contains(id)
                            && r.item.refs > 0
                    })
                    .map(|(id, r)| {
                        let name = match &r.name {
                            Some(n) => format!("{id}-{n}"),
                            None => id.to_string(),
                        };
                        (*id, vec![UNLINKED_SUBVOLS.to_string(), name], true)
                    })
                    .collect();
                queue.extend(rest.into_iter().rev());
            }
        }
    }

    /// Walk one file tree from its root directory; returns the subvolumes
    /// it names, with their paths.
    fn walk_tree(&mut self, id: u64, base: Vec<String>, unlinked: bool) -> Vec<(u64, Vec<String>)> {
        let mut subs = Vec::new();
        let Some(root) = self.roots.get(&id).cloned() else {
            if id == FS_TREE {
                self.vol.issue(
                    Severity::Error,
                    "the root tree has no entry for the top-level file tree (5); nothing to list",
                );
            } else {
                let mut e = Entry::new(base, EntryKind::Directory, Source::Btrfs);
                e.set_unknown(format!("subvolume {id}: its root item is missing"));
                self.entries.push(e);
            }
            return subs;
        };
        let (tree, errs) = self.load_tree(id, root.item.bytenr, root.item.level);
        let rootdir = if root.item.root_dirid == 0 {
            FIRST_FREE
        } else {
            root.item.root_dirid
        };
        if !base.is_empty() {
            let mut e = Entry::new(base.clone(), EntryKind::Directory, Source::Btrfs);
            e.reconstructed = unlinked;
            let what = if root.item.parent_uuid != [0; 16] {
                format!(
                    "snapshot (subvolume {id}) of {}",
                    uuid_text(&root.item.parent_uuid)
                )
            } else {
                format!("subvolume {id}")
            };
            e.notes.push(what);
            if root.item.readonly() {
                e.notes.push("read-only".into());
            }
            if let Some(i) = tree.inodes.get(&rootdir) {
                e.mode = Some(i.mode);
                e.mtime = Some(iso_time(i.mtime.0, i.mtime.1));
            } else {
                e.set_unknown("the subvolume's root directory inode is unreadable");
            }
            self.entries.push(e);
        }
        for err in &errs {
            self.entries.push(Entry::lost(
                &base,
                "tree block".into(),
                format!("part of file tree {id} is unreadable ({err}); files recorded there are not listed"),
                Source::Btrfs,
            ));
        }
        if tree.bad_items > 0 {
            self.vol.issue(
                Severity::Warning,
                format!(
                    "file tree {id}: {} item(s) with a malformed body were skipped",
                    tree.bad_items
                ),
            );
        }
        for (ino, i) in &tree.inodes {
            self.live_gen.insert((id, *ino), i.generation);
        }
        self.dfs(&tree, rootdir, base.clone(), &mut subs, false);
        // Inodes no readable directory names.
        let mut rest: Vec<u64> = tree
            .inodes
            .keys()
            .copied()
            .filter(|ino| *ino >= FIRST_FREE && *ino != rootdir)
            .collect();
        rest.sort_unstable();
        let orphans: HashSet<u64> = tree.orphans.iter().copied().collect();
        for ino in rest {
            if self.reached.contains(&(id, ino)) {
                continue;
            }
            let i = &tree.inodes[&ino];
            if i.nlink == 0 || orphans.contains(&ino) {
                if self.want_deleted {
                    let name = tree
                        .refs
                        .get(&ino)
                        .and_then(|r| r.first())
                        .map(|(_, n)| format!("#{ino} {}", name_text(n).0))
                        .unwrap_or_else(|| format!("#{ino}"));
                    let comps = vec![
                        super::deleted::UNNAMED_DIR.to_string(),
                        id.to_string(),
                        name,
                    ];
                    self.collect_live = false;
                    let mut e = self.entry_for(&tree, ino, i, comps);
                    self.collect_live = true;
                    e.deleted = true;
                    e.notes.push("unlinked but not yet freed (deleted while open, or the deletion was interrupted)".into());
                    let disk = std::mem::take(&mut self.last_disk);
                    super::deleted::assess(self, &mut e, &disk);
                    self.deleted.push(e);
                }
                continue;
            }
            let name = tree
                .refs
                .get(&ino)
                .and_then(|r| r.first())
                .map(|(_, n)| format!("#{ino} {}", name_text(n).0))
                .unwrap_or_else(|| format!("#{ino}"));
            let comps = vec![LOST_DIR.to_string(), id.to_string(), name];
            let mut e = self.entry_for(&tree, ino, i, comps.clone());
            e.reconstructed = true;
            e.notes
                .push("no readable directory names this file (its directory is damaged)".into());
            let dir = e.kind == EntryKind::Directory;
            self.entries.push(e);
            if dir {
                self.dfs(&tree, ino, comps, &mut subs, true);
            }
        }
        subs
    }

    fn dfs(
        &mut self,
        tree: &FsTree,
        start: u64,
        base: Vec<String>,
        subs: &mut Vec<(u64, Vec<String>)>,
        reconstructed: bool,
    ) {
        let id = tree.id;
        let mut stack = vec![(start, base, 0usize)];
        let mut seen = HashSet::new();
        while let Some((dir, comps, depth)) = stack.pop() {
            if !seen.insert(dir) {
                continue;
            }
            self.reached.insert((id, dir));
            self.dir_paths.insert((id, dir), comps.clone());
            if depth > MAX_DEPTH {
                self.vol.issue(
                    Severity::Error,
                    "directory nesting too deep; not followed further",
                );
                continue;
            }
            if dir == start && !tree.inodes.contains_key(&dir) && comps.is_empty() {
                self.vol.issue(
                    Severity::Error,
                    format!("the root directory of file tree {id} is unreadable; listing what is still reachable"),
                );
            }
            let mut push = Vec::new();
            for d in tree.children(dir) {
                if self.entries.len() >= MAX_ENTRIES {
                    self.vol
                        .issue(Severity::Error, "too many entries; listing truncated");
                    return;
                }
                let (name, utf8) = name_text(&d.name);
                let mut c = comps.clone();
                c.push(name);
                if d.location.ty == ROOT_ITEM {
                    subs.push((d.location.objectid, c));
                    continue;
                }
                let ino = d.location.objectid;
                let mut e = match tree.inodes.get(&ino) {
                    Some(i) => self.entry_for(tree, ino, i, c.clone()),
                    None => {
                        let mut e = Entry::new(c.clone(), kind_of_ft(d.ty), Source::Btrfs);
                        e.set_unknown(format!(
                            "inode {ino}: its inode item is unreadable (damaged tree block)"
                        ));
                        e
                    }
                };
                if !utf8 {
                    e.notes
                        .push("name is not valid UTF-8 (shown lossily)".into());
                }
                e.reconstructed |= reconstructed;
                let is_dir = e.kind == EntryKind::Directory && tree.inodes.contains_key(&ino);
                self.reached.insert((id, ino));
                self.entries.push(e);
                if is_dir {
                    push.push((ino, c, depth + 1));
                }
            }
            push.reverse();
            stack.extend(push);
        }
    }

    /// An entry for inode `ino` at path `comps`.
    pub(crate) fn entry_for(
        &mut self,
        tree: &FsTree,
        ino: u64,
        i: &InodeItem,
        comps: Vec<String>,
    ) -> Entry {
        let kind = kind_of(i.mode);
        self.last_disk.clear();
        let mut e = Entry::new(comps, kind, Source::Btrfs);
        e.mode = Some(i.mode);
        e.mtime = Some(iso_time(i.mtime.0, i.mtime.1));
        e.notes.push(format!("inode {ino}"));
        if i.nlink > 1 && kind != EntryKind::Directory {
            e.notes.push(format!("{} hard links", i.nlink));
        }
        match kind {
            EntryKind::File => {
                e.size = Some(i.size);
                let d = self.file_data(tree, ino, i);
                self.finish(&mut e, d);
            }
            EntryKind::Symlink => {
                let d = self.file_data(tree, ino, i);
                let n = (i.size as usize).min(d.synth.len());
                if d.bad.is_empty() && !d.synth.is_empty() {
                    e.notes
                        .push(format!("symlink -> {}", name_text(&d.synth[..n]).0));
                } else {
                    e.notes.push("symlink target unreadable".into());
                }
                e.size = Some(i.size);
            }
            _ => {}
        }
        e
    }

    pub(crate) fn finish(&mut self, e: &mut Entry, d: Data) {
        if self.collect_live {
            for &(s, l) in &d.disk {
                let cur = self.live_extents.entry(s).or_insert(0);
                *cur = (*cur).max(l);
            }
        }
        self.last_disk = d.disk.clone();
        e.notes.extend(d.notes);
        e.extents = d.extents;
        e.extents.sort_by_key(|x| x.file_offset);
        self.synth_total += d.synth.len() as u64;
        e.synthetic = d.synth;
        match d.unknown {
            Some(u) => e.set_unknown(u),
            None => set_status(e, d.bad),
        }
    }

    /// Locate a file's data.
    pub(crate) fn file_data(&mut self, tree: &FsTree, ino: u64, i: &InodeItem) -> Data {
        let mut d = Data::default();
        let size = i.size;
        let nodatasum = i.flags & INODE_NODATASUM != 0;
        let mut list: Vec<&(u64, FileExtent)> = tree
            .extents
            .get(&ino)
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        list.sort_by_key(|x| x.0);
        if list.is_empty() && i.nbytes > 0 && size > 0 {
            d.unknown = Some("its file extent items are unreadable (damaged tree block)".into());
            return d;
        }
        let mut pos = 0u64;
        let mut covered = 0u64;
        let mut holes = Vec::new();
        for (foff, fx) in list {
            let foff = *foff;
            if foff >= size || foff < pos {
                continue;
            }
            if foff > pos {
                d.extents.push(Extent::sparse(pos, foff - pos));
                holes.push(ByteRange::new(pos, foff));
            }
            let len;
            match fx {
                FileExtent::Inline {
                    compression,
                    encoded,
                    ram_bytes,
                    data,
                } => {
                    len = (*ram_bytes).min(size - foff);
                    covered += len;
                    if *encoded {
                        d.note("encrypted or encoded inline data (not read)".into());
                        d.unknown_run(foff, len);
                    } else if *compression == 0 {
                        d.put_synth(foff, data, len);
                    } else {
                        match decomp::decompress(
                            *compression,
                            data,
                            *ram_bytes as usize,
                            self.vol.sectorsize as usize,
                        ) {
                            Ok(b) => d.put_synth(foff, &b, len),
                            Err(err) => {
                                d.note(format!("inline data: {err}"));
                                d.unknown_run(foff, len);
                            }
                        }
                        d.note(format!("compressed ({})", decomp::name(*compression)));
                    }
                }
                FileExtent::Regular {
                    compression,
                    encoded,
                    prealloc,
                    ram_bytes,
                    disk_bytenr,
                    disk_num_bytes,
                    offset,
                    num_bytes,
                } => {
                    len = (*num_bytes).min(size - foff);
                    if *disk_bytenr == 0 {
                        d.extents.push(Extent::sparse(foff, len));
                    } else if *prealloc {
                        covered += len;
                        d.extents.push(Extent::sparse(foff, len));
                        d.note("preallocated extent (reads as zeros)".into());
                    } else if *encoded {
                        covered += len;
                        d.note("encrypted or encoded extent (not read)".into());
                        d.unknown_run(foff, len);
                    } else if *compression == 0 {
                        covered += len;
                        d.disk.push((*disk_bytenr, *disk_num_bytes));
                        self.plain(&mut d, foff, disk_bytenr + offset, len, !nodatasum);
                    } else {
                        covered += len;
                        d.disk.push((*disk_bytenr, *disk_num_bytes));
                        d.note(format!("compressed ({})", decomp::name(*compression)));
                        self.compressed(
                            &mut d,
                            foff,
                            (
                                *compression,
                                *disk_bytenr,
                                *disk_num_bytes,
                                *ram_bytes,
                                *offset,
                            ),
                            len,
                        );
                    }
                }
            }
            pos = foff + len;
        }
        if pos < size {
            d.extents.push(Extent::sparse(pos, size - pos));
            holes.push(ByteRange::new(pos, size));
        }
        // nbytes counts the bytes of non-hole extents (sector-rounded);
        // fewer located means extent items were lost.
        let ss = self.vol.sectorsize;
        if covered.div_ceil(ss) * ss < i.nbytes && !holes.is_empty() {
            d.note(format!(
                "{} of {} data bytes not located (extent items in a damaged tree block); the gaps are marked damaged",
                i.nbytes - covered.min(i.nbytes),
                i.nbytes
            ));
            d.bad.extend(holes);
        }
        d
    }

    /// Per-sector checksums of the data at `[logical, logical + len)`.
    fn csums(&mut self, logical: u64, len: u64) -> Option<HashMap<u64, Vec<u8>>> {
        let (root, level) = self.csum_root?;
        let cs = self.vol.csum.size();
        let ss = self.vol.sectorsize;
        let span = (self.vol.nodesize / cs as u64 + 1) * ss;
        let mut m = HashMap::new();
        let lo = Key::new(CSUM_OBJECTID, EXTENT_CSUM, logical.saturating_sub(span));
        let hi = Key::new(CSUM_OBJECTID, EXTENT_CSUM, logical + len.max(1) - 1);
        let errs = self.vol.visit(root, level, None, lo, hi, &mut |_, k, d| {
            let n = d.len() / cs;
            for j in 0..n as u64 {
                let s = k.offset + j * ss;
                if s + ss > logical && s < logical + len {
                    m.insert(s, d[j as usize * cs..(j as usize + 1) * cs].to_vec());
                }
            }
        });
        if !errs.is_empty() && m.is_empty() {
            return None;
        }
        Some(m)
    }

    /// Sectors of `[logical, logical + len)` stored at `phys` on device
    /// index `dev` whose checksum does not match (in piece coordinates).
    fn csum_bad(
        &mut self,
        dev: usize,
        phys: u64,
        logical: u64,
        len: u64,
        sums: &HashMap<u64, Vec<u8>>,
    ) -> Vec<ByteRange> {
        let ss = self.vol.sectorsize;
        let mut bad = Vec::new();
        let first = logical / ss * ss;
        let mut s = first;
        let csum = self.vol.csum;
        let mut buf = vec![0u8; ss as usize];
        while s < logical + len {
            if let Some(want) = sums.get(&s) {
                // Only sectors wholly inside the piece can be checked.
                if s >= logical && s + ss <= logical + len {
                    let p = phys + (s - logical);
                    let img = &mut *self.vol.devs[dev].1;
                    if img.bad_in(p, p + ss).is_empty() && img.read_raw(p, &mut buf).is_ok() {
                        self.csum_checked_sectors += 1;
                        if !csum.verify(&buf, want) {
                            self.csum_bad_sectors += 1;
                            bad.push(ByteRange::new(s - logical, s - logical + ss));
                        }
                    }
                }
            }
            s += ss;
        }
        bad
    }

    /// An uncompressed run of `len` bytes at logical `logical`, file offset `foff`.
    fn plain(&mut self, d: &mut Data, foff: u64, logical: u64, len: u64, sums_ok: bool) {
        let pieces = match self.vol.chunks.map(logical, len) {
            Ok(p) => p,
            Err(e) => {
                d.note(e);
                d.unknown_run(foff, len);
                return;
            }
        };
        let primary = self.vol.devs[0].0;
        let mut fo = foff;
        for p in pieces {
            let sums = if self.verify && sums_ok {
                self.csums(p.logical, p.len)
            } else {
                None
            };
            let mut chosen = None;
            let mut fallback: Option<(u64, Vec<ByteRange>)> = None;
            for (k, &(devid, phys)) in p.copies.iter().enumerate() {
                if devid != primary {
                    continue;
                }
                let mut bad: Vec<ByteRange> = self.vol.devs[0]
                    .1
                    .bad_in(phys, phys + p.len)
                    .into_iter()
                    .map(|b| ByteRange::new(b.start - phys, b.end - phys))
                    .collect();
                if let Some(s) = &sums {
                    bad.extend(self.csum_bad(0, phys, p.logical, p.len, s));
                }
                if bad.is_empty() {
                    if k > 0 {
                        self.from_other_copy += 1;
                    }
                    chosen = Some(phys);
                    break;
                }
                if fallback.is_none() {
                    fallback = Some((phys, bad));
                }
            }
            if let Some(phys) = chosen {
                d.extents.push(Extent::data(fo, phys, p.len));
            } else if let Some(bytes) = self.read_mirror(&p.copies, p.logical, p.len, fo, &sums) {
                self.from_other_copy += 1;
                d.put_synth(fo, &bytes, p.len);
            } else if let Some((phys, bad)) = fallback {
                d.extents.push(Extent::data(fo, phys, p.len));
                if sums.is_some()
                    && bad.iter().any(|b| {
                        self.vol.devs[0]
                            .1
                            .bad_in(phys + b.start, phys + b.end)
                            .is_empty()
                    })
                {
                    d.note("data checksum mismatch".into());
                }
                d.bad.extend(
                    bad.into_iter()
                        .map(|b| ByteRange::new(fo + b.start, fo + b.end)),
                );
            } else {
                let devs: Vec<String> = p.copies.iter().map(|c| c.0.to_string()).collect();
                d.note(format!(
                    "data on device(s) {} which were not given",
                    devs.join(", ")
                ));
                d.unknown_run(fo, p.len);
            }
            fo += p.len;
        }
    }

    /// The bytes of a piece from a copy on another device, when all were
    /// rescued (and match their checksums), within the memory budget.
    fn read_mirror(
        &mut self,
        copies: &[(u64, u64)],
        logical: u64,
        len: u64,
        foff: u64,
        sums: &Option<HashMap<u64, Vec<u8>>>,
    ) -> Option<Vec<u8>> {
        if foff + len > MAX_SYNTH_FILE || self.synth_total + len > MAX_SYNTH_TOTAL {
            return None;
        }
        let primary = self.vol.devs[0].0;
        let ss = self.vol.sectorsize;
        let csum = self.vol.csum;
        for &(devid, phys) in copies {
            if devid == primary {
                continue;
            }
            let Ok(b) = self.vol.read_phys(devid, phys, len) else {
                continue;
            };
            if let Some(s) = sums {
                let ok = s.iter().all(|(sec, want)| {
                    if *sec < logical || sec + ss > logical + len {
                        return true;
                    }
                    let o = (sec - logical) as usize;
                    csum.verify(&b[o..o + ss as usize], want)
                });
                if !ok {
                    continue;
                }
            }
            return Some(b);
        }
        None
    }

    /// A compressed extent: read the whole on-disk extent from a good copy,
    /// check its checksums, decompress, keep `len` bytes from `offset`.
    fn compressed(&mut self, d: &mut Data, foff: u64, x: (u8, u64, u64, u64, u64), len: u64) {
        let (c, bytenr, disk_len, ram, offset) = x;
        if foff + len > MAX_SYNTH_FILE
            || self.synth_total + d.synth.len() as u64 + len > MAX_SYNTH_TOTAL
        {
            d.note(format!(
                "compressed data beyond the in-memory decompression limit ({} MiB per file, {} MiB per volume)",
                MAX_SYNTH_FILE >> 20,
                MAX_SYNTH_TOTAL >> 20
            ));
            d.unknown_run(foff, len);
            return;
        }
        if disk_len > 16 << 20 || ram > 16 << 20 {
            d.note(format!(
                "implausible compressed extent ({disk_len} bytes on disk, {ram} in memory)"
            ));
            d.unknown_run(foff, len);
            return;
        }
        let sums = self.csums(bytenr, disk_len);
        let ss = self.vol.sectorsize;
        let csum = self.vol.csum;
        let check = |b: &[u8]| -> bool {
            let Some(s) = &sums else { return true };
            s.iter().all(|(sec, want)| {
                let o = (sec - bytenr) as usize;
                b.get(o..o + ss as usize)
                    .is_none_or(|x| csum.verify(x, want))
            })
        };
        let raw = match self.vol.read_logical(bytenr, disk_len, &check) {
            Ok(r) => r,
            Err(e) => {
                d.note(format!(
                    "compressed extent at logical {bytenr} unreadable: {e}"
                ));
                d.unknown_run(foff, len);
                return;
            }
        };
        match decomp::decompress(c, &raw, ram as usize, ss as usize) {
            Ok(b) => {
                let s = (offset as usize).min(b.len());
                d.put_synth(foff, &b[s..], len);
            }
            Err(e) => {
                d.note(format!("compressed extent at logical {bytenr}: {e}"));
                d.unknown_run(foff, len);
            }
        }
    }
}
