// SPDX-License-Identifier: GPL-3.0-or-later
//! `backup run`: back up folders and files into a repository as a new
//! snapshot.
//!
//! Files are cut into content-defined chunks; a chunk the repository has
//! already is not stored again. A file whose size, times and inode match
//! the previous snapshot of the same sources is not read again. A file
//! that cannot be read completely (a failing disk) is, with
//! `skip_unreadable`, stored with zeros in the unreadable ranges, which
//! are recorded per file; without it the run stops at the first error.
//! A file with more than one name (hard links) gets its link group
//! (`[dev, inode]`) recorded, and is read once per source.
//!
//! Provenance: original code. File metadata from lstat(2); extended
//! attributes with llistxattr(2)/lgetxattr(2) (the `xattr` crate). Reading
//! around bad areas in shrinking steps follows the general approach the
//! GNU ddrescue manual describes (no ddrescue code).

use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;

use crate::chunker::{cut, ChunkerParams};
use crate::glob::Filter;
use crate::index::{Index, Loc};
use crate::pack::{self, Kind, PackWriter};
use crate::repo::Repo;
use crate::snapshot::{Snapshot, SourceError, Stats, MAX_ERRORS};
use crate::source::{Source, SourceFile};
use crate::tree::{ChunkRef, Node, NodeKind, Tree, Xattr};
use crate::{Error, Id, Result};

/// Which earlier snapshot to compare with (unchanged files are not read).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Parent {
    /// The newest snapshot of the same job, else of the same sources.
    #[default]
    Auto,
    /// None: read every file.
    None,
    Id(Id),
}

/// What to back up and how.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Folders and files to back up (absolute or relative to the current
    /// folder; a symlink given here is followed).
    pub paths: Vec<PathBuf>,
    pub filter: Filter,
    /// Do not descend into other file systems (mount points are kept as
    /// empty folders).
    pub one_file_system: bool,
    /// Record unreadable files and areas instead of stopping.
    pub skip_unreadable: bool,
    pub tags: Vec<String>,
    pub job: Option<String>,
    pub parent: Parent,
    /// Count files and bytes first, for progress with a total.
    pub scan: bool,
}

/// Progress of a run.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Progress {
    /// `scan` (counting) or `backup`.
    pub phase: &'static str,
    pub files: u64,
    /// Known after the scan (0 without one).
    pub files_total: u64,
    pub bytes: u64,
    pub bytes_total: u64,
    /// Bytes stored as new data so far.
    pub bytes_new: u64,
    pub current: String,
}

/// Callbacks of a run.
pub struct Hooks<'a> {
    /// Polled often; `true` stops the run (no snapshot is written; data
    /// already stored is kept and reused by the next run).
    pub stop: &'a (dyn Fn() -> bool + Sync),
    pub progress: &'a mut dyn FnMut(&Progress),
    pub source: &'a dyn Source,
}

/// The result of a run.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub snapshot: Id,
    pub short_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<Id>,
    pub complete: bool,
    pub stats: Stats,
    pub errors: Vec<SourceError>,
    pub errors_total: u64,
    /// Read speed over the whole run (MB/s, of bytes read).
    pub mb_per_s: f64,
    /// Files left in `tmp/` by earlier runs that died, removed.
    pub tmp_cleaned: u64,
}

/// Stores blobs into packs; finished packs are indexed in batches.
struct Writer<'r> {
    repo: &'r Repo,
    index: Index,
    pack: Option<PackWriter>,
    in_pack: HashSet<Id>,
    pending: Vec<Loc>,
    pending_packs: usize,
    stats: Stats,
}

/// Index finished packs every this many packs, so an interrupted run's
/// data is reused by the next one.
const INDEX_EVERY: usize = 32;

impl<'r> Writer<'r> {
    fn has(&self, id: &Id) -> bool {
        self.index.contains(id) || self.in_pack.contains(id)
    }

    fn put(&mut self, kind: Kind, data: &[u8]) -> Result<Id> {
        let id = Id::of(data);
        if self.has(&id) {
            self.stats.blobs_known += 1;
            return Ok(id);
        }
        let (comp, stored) = pack::compress(data, self.repo.config.compression);
        if self.pack.is_none() {
            self.pack = Some(PackWriter::create(self.repo.tmp_path("pack"))?);
        }
        let p = self.pack.as_mut().ok_or(Error::Cancelled)?;
        p.add(id, kind, comp, data.len() as u32, &stored)?;
        self.in_pack.insert(id);
        self.stats.blobs_new += 1;
        self.stats.bytes_new += data.len() as u64;
        self.stats.bytes_stored += stored.len() as u64;
        if p.len() >= self.repo.config.pack_size {
            self.finish_pack()?;
        }
        Ok(id)
    }

    fn finish_pack(&mut self) -> Result<()> {
        let Some(w) = self.pack.take() else {
            return Ok(());
        };
        let tmp = w.tmp.clone();
        let (id, entries, _) = w.finish()?;
        let dest = pack::pack_path(&self.repo.root, &id);
        self.repo.move_into_place(&tmp, &dest)?;
        if let Some(par) = self.repo.config.parity {
            make_parity(self.repo, &dest, &id, par)?;
        }
        for e in entries {
            let l = Loc { pack: id, entry: e };
            self.index.insert(l);
            self.pending.push(l);
        }
        self.in_pack.clear();
        self.stats.packs_written += 1;
        self.pending_packs += 1;
        if self.pending_packs >= INDEX_EVERY {
            self.flush_index()?;
        }
        Ok(())
    }

    fn flush_index(&mut self) -> Result<()> {
        if !self.pending.is_empty() {
            self.repo.write_index(&self.pending)?;
            self.pending.clear();
        }
        self.pending_packs = 0;
        Ok(())
    }

    /// Everything stored so far made durable and indexed.
    fn flush(&mut self) -> Result<()> {
        self.finish_pack()?;
        self.flush_index()
    }
}

/// Writes the parity sidecar of a pack (tmp, then renamed into place).
pub fn make_parity(repo: &Repo, pack_file: &Path, id: &Id, par: crate::repo::Parity) -> Result<()> {
    let tmp = repo.tmp_path("ecc");
    let o = drivesalvage_ecc::CreateOptions {
        roots: par.roots,
        block_size: par.block_size,
        creator: format!("drivesalvage {} fbackup", env!("CARGO_PKG_VERSION")),
        overwrite: false,
    };
    let ctl = drivesalvage_ecc::Control {
        threads: 2,
        ..Default::default()
    };
    drivesalvage_ecc::create_sidecar(pack_file, &tmp, &o, &ctl).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    repo.move_into_place(&tmp, &pack::parity_path(&repo.root, id))
}

fn ns(secs: i64, nsec: i64) -> i64 {
    secs.saturating_mul(1_000_000_000).saturating_add(nsec)
}

/// A node with the metadata of `m` (no content).
fn node_of(name: &std::ffi::OsStr, m: &Metadata) -> Node {
    let kind = NodeKind::of(&m.file_type());
    let mut n = Node {
        kind,
        mode: m.mode(),
        uid: m.uid(),
        gid: m.gid(),
        mtime: ns(m.mtime(), m.mtime_nsec()),
        ctime: ns(m.ctime(), m.ctime_nsec()),
        inode: m.ino(),
        dev: m.dev(),
        nlink: m.nlink(),
        rdev: matches!(kind, NodeKind::Chardev | NodeKind::Blockdev).then(|| m.rdev()),
        link: (kind == NodeKind::File && m.nlink() > 1).then(|| [m.dev(), m.ino()]),
        ..Node::default()
    };
    n.set_name(name);
    n
}

/// Extended attributes of `p` (not following a symlink), at most 64 KiB.
fn xattrs_of(p: &Path) -> Vec<Xattr> {
    let mut out = Vec::new();
    let mut total = 0usize;
    if let Ok(names) = xattr::list(p) {
        for name in names {
            if let Ok(Some(v)) = xattr::get(p, &name) {
                total += name.len() + v.len();
                if total > 65536 {
                    break;
                }
                out.push(Xattr::new(&name, &v));
            }
        }
    }
    out.sort_by_key(|a| a.name_os());
    out
}

/// Reading a file in steps: whole requests, then 64 KiB, then 4 KiB.
const READ_STEP: usize = 1 << 20;
const MID_STEP: usize = 64 << 10;
const SECTOR: usize = 4096;
/// Give up on a file's remaining bytes after this many unreadable bytes.
const GIVE_UP_BYTES: u64 = 16 << 20;

struct FileReader<'a> {
    f: Box<dyn SourceFile + 'a>,
    path: &'a Path,
    /// Size from lstat: errors beyond it end the file.
    size: u64,
    off: u64,
    eof: bool,
    skip: bool,
    bad: Vec<[u64; 2]>,
    bad_bytes: u64,
    /// 64 KiB pieces that failed: past 8, bad areas are not split to 4 KiB.
    bad_pieces: u64,
    first_error: Option<String>,
}

impl FileReader<'_> {
    fn note_bad(&mut self, off: u64, len: u64, e: &std::io::Error) {
        if self.first_error.is_none() {
            self.first_error = Some(format!("read error at byte {off}: {e}"));
        }
        match self.bad.last_mut() {
            Some(l) if l[0] + l[1] == off => l[1] += len,
            _ => self.bad.push([off, len]),
        }
        self.bad_bytes += len;
    }

    /// Reads exactly `buf.len()` bytes at `off` (fewer at the end).
    fn read_full(&mut self, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
        let mut got = 0;
        while got < buf.len() {
            match self.f.read_at(&mut buf[got..], off + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(got)
    }

    /// Appends up to `want` bytes to `out`. Unreadable areas become zeros.
    fn fill(&mut self, out: &mut Vec<u8>, want: usize) -> Result<()> {
        if self.eof {
            return Ok(());
        }
        if self.bad_bytes >= GIVE_UP_BYTES && self.off < self.size {
            // Too much is unreadable: the rest is recorded, not read.
            let n = (self.size - self.off).min(want as u64) as usize;
            let e = std::io::Error::other("not read: too many errors in this file");
            self.note_bad(self.off, n as u64, &e);
            out.resize(out.len() + n, 0);
            self.off += n as u64;
            self.eof = self.off >= self.size;
            return Ok(());
        }
        let start = out.len();
        out.resize(start + want, 0);
        match self.read_full(&mut out[start..], self.off) {
            Ok(n) => {
                out.truncate(start + n);
                self.off += n as u64;
                if n < want {
                    self.eof = true;
                }
                Ok(())
            }
            Err(e) if !self.skip => Err(Error::Io(format!(
                "{}: read error at byte {}: {e} (use --skip-unreadable to back up the rest \
                 and record the unreadable parts)",
                self.path.display(),
                self.off
            ))),
            Err(_) if self.off >= self.size => {
                out.truncate(start);
                self.eof = true;
                Ok(())
            }
            Err(_) => {
                // A bad area: retry in smaller pieces up to the expected end.
                let n = want.min((self.size - self.off) as usize);
                out.truncate(start + n);
                let base = self.off;
                let mut pos = 0;
                while pos < n {
                    let len = MID_STEP.min(n - pos);
                    let at = base + pos as u64;
                    let r = self.read_full(&mut out[start + pos..start + pos + len], at);
                    match r {
                        Ok(k) if k == len => {}
                        Ok(k) => {
                            // The file ended early (shrank): stop here.
                            out.truncate(start + pos + k);
                            self.off = at + k as u64;
                            self.eof = true;
                            return Ok(());
                        }
                        Err(e) if self.bad_pieces >= 8 => {
                            self.bad_pieces += 1;
                            out[start + pos..start + pos + len].fill(0);
                            self.note_bad(at, len as u64, &e);
                        }
                        Err(_) => {
                            self.bad_pieces += 1;
                            let mut s = 0;
                            while s < len {
                                let l = SECTOR.min(len - s);
                                let a = at + s as u64;
                                let range = start + pos + s..start + pos + s + l;
                                match self.read_full(&mut out[range.clone()], a) {
                                    Ok(k) if k == l => {}
                                    Ok(k) => out[range][k..].fill(0),
                                    Err(e) => {
                                        out[range].fill(0);
                                        self.note_bad(a, l as u64, &e);
                                    }
                                }
                                s += l;
                            }
                        }
                    }
                    pos += len;
                }
                self.off = base + n as u64;
                if self.off >= self.size {
                    // Anything after the expected end is read normally next.
                    self.eof = false;
                }
                Ok(())
            }
        }
    }
}

struct Run<'a, 'h> {
    w: Writer<'a>,
    o: &'a Options,
    chunker: ChunkerParams,
    hooks: &'a mut Hooks<'h>,
    prog: Progress,
    errors: Vec<SourceError>,
    errors_total: u64,
    last_progress: Instant,
    /// Hard link groups of the current source already backed up: the
    /// first name's metadata and content.
    links: HashMap<[u64; 2], Node>,
    /// Some node of the snapshot has a hard link group.
    any_links: bool,
}

impl Run<'_, '_> {
    fn stopped(&self) -> Result<()> {
        if (self.hooks.stop)() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    fn progress(&mut self, force: bool) {
        if force || self.last_progress.elapsed().as_millis() >= 200 {
            self.last_progress = Instant::now();
            self.prog.bytes_new = self.w.stats.bytes_new;
            (self.hooks.progress)(&self.prog);
        }
    }

    fn error(&mut self, path: &Path, error: String, unreadable_bytes: u64) {
        self.errors_total += 1;
        if self.errors.len() < MAX_ERRORS {
            self.errors.push(SourceError {
                path: path.display().to_string(),
                error,
                unreadable_bytes,
            });
        }
    }

    /// Whether a source error is fatal (without skip_unreadable).
    fn tolerate(&mut self, path: &Path, what: &str, e: &std::io::Error) -> Result<()> {
        if self.o.skip_unreadable {
            self.error(path, format!("{what}: {e}"), 0);
            Ok(())
        } else {
            Err(Error::Io(format!(
                "{}: {what}: {e} (use --skip-unreadable to record such files and go on)",
                path.display()
            )))
        }
    }

    /// Reads a file into chunks.
    fn content(&mut self, path: &Path, n: &mut Node, size: u64) -> Result<()> {
        let f = match self.hooks.source.open(path) {
            Ok(f) => f,
            Err(e) => {
                n.error = Some(format!("cannot open: {e}"));
                return self.tolerate(path, "cannot open", &e);
            }
        };
        let mut r = FileReader {
            f,
            path,
            size,
            off: 0,
            eof: false,
            skip: self.o.skip_unreadable,
            bad: Vec::new(),
            bad_bytes: 0,
            bad_pieces: 0,
            first_error: None,
        };
        let max = self.chunker.max as usize;
        let mut buf: Vec<u8> = Vec::with_capacity(max + READ_STEP);
        let mut content = Vec::new();
        let mut total = 0u64;
        loop {
            while !r.eof && buf.len() < max {
                let before = r.off;
                r.fill(&mut buf, READ_STEP)?;
                let got = r.off - before;
                self.w.stats.bytes_read += got;
                self.prog.bytes += got;
                self.progress(false);
                self.stopped()?;
            }
            if buf.is_empty() {
                break;
            }
            let k = if r.eof {
                cut(&buf, &self.chunker)
            } else {
                cut(&buf[..max.min(buf.len())], &self.chunker)
            };
            let id = self.w.put(Kind::Data, &buf[..k])?;
            content.push(ChunkRef { id, len: k as u32 });
            total += k as u64;
            buf.drain(..k);
        }
        n.size = total;
        n.content = content;
        if !r.bad.is_empty() {
            let lost = r.bad_bytes;
            self.w.stats.bytes_unreadable += lost;
            n.unreadable = r.bad;
            let msg = r.first_error.unwrap_or_default();
            n.error = Some(msg.clone());
            self.error(path, msg, lost);
        }
        Ok(())
    }

    /// One file, folder or other entry; `None` when filtered out.
    fn entry(
        &mut self,
        path: &Path,
        name: &std::ffi::OsStr,
        m: &Metadata,
        parent: Option<&Node>,
        root_dev: u64,
    ) -> Result<Option<Node>> {
        self.stopped()?;
        let mut n = node_of(name, m);
        if n.kind != NodeKind::Symlink {
            n.xattrs = xattrs_of(path);
        }
        let ps = path.to_string_lossy();
        match n.kind {
            NodeKind::Dir => {
                self.w.stats.dirs += 1;
                if self.o.one_file_system && m.dev() != root_dev {
                    self.w.stats.mounts_skipped += 1;
                    n.subtree = Some(self.w.put(Kind::Tree, &Tree::default().encode())?);
                    return Ok(Some(n));
                }
                let ptree = parent
                    .filter(|p| p.kind == NodeKind::Dir)
                    .and_then(|p| p.subtree)
                    .and_then(|t| self.w.repo.tree(&self.w.index, &t).ok());
                let (tree, any) = self.dir(path, ptree.as_ref(), root_dev, &mut n)?;
                if !any && !self.o.filter.include.is_empty() && !self.o.filter.included(&ps) {
                    return Ok(None);
                }
                n.subtree = Some(self.w.put(Kind::Tree, &tree.encode())?);
            }
            NodeKind::File => {
                if !self.o.filter.included(&ps) {
                    self.w.stats.excluded += 1;
                    return Ok(None);
                }
                self.w.stats.files += 1;
                self.prog.files += 1;
                self.prog.current = ps.into_owned();
                let size = m.len();
                if let Some(g) = n.link {
                    self.any_links = true;
                    // Another name of a file already read in this source:
                    // the same content, unless it changed in between.
                    let first = self.links.get(&g).filter(|f| {
                        f.size == size
                            && f.mtime == n.mtime
                            && f.ctime == n.ctime
                            && f.unreadable.is_empty()
                            && f.error.is_none()
                    });
                    if let Some(f) = first {
                        n.size = f.size;
                        n.content = f.content.clone();
                        self.w.stats.files_linked += 1;
                        self.w.stats.bytes += n.size;
                        self.prog.bytes += size;
                        self.progress(false);
                        return Ok(Some(n));
                    }
                }
                let same = parent.filter(|p| {
                    p.kind == NodeKind::File
                        && p.size == size
                        && p.mtime == n.mtime
                        && p.ctime == n.ctime
                        && p.inode == n.inode
                        && p.unreadable.is_empty()
                        && p.error.is_none()
                        && p.content.iter().all(|c| self.w.index.contains(&c.id))
                });
                if let Some(p) = same {
                    n.size = p.size;
                    n.content = p.content.clone();
                    self.w.stats.files_unchanged += 1;
                    self.prog.bytes += size;
                } else {
                    if parent.is_some() {
                        self.w.stats.files_changed += 1;
                    } else {
                        self.w.stats.files_new += 1;
                    }
                    self.content(path, &mut n, size)?;
                }
                if let Some(g) = n.link {
                    self.links.entry(g).or_insert_with(|| Node {
                        size: n.size,
                        mtime: n.mtime,
                        ctime: n.ctime,
                        content: n.content.clone(),
                        unreadable: n.unreadable.clone(),
                        error: n.error.clone(),
                        ..Node::default()
                    });
                }
                self.w.stats.bytes += n.size;
                self.progress(false);
            }
            NodeKind::Symlink => {
                if !self.o.filter.included(&ps) {
                    return Ok(None);
                }
                self.w.stats.symlinks += 1;
                match fs::read_link(path) {
                    Ok(t) => n.set_target(t.as_os_str()),
                    Err(e) => {
                        n.error = Some(format!("cannot read the link: {e}"));
                        self.tolerate(path, "cannot read the link", &e)?;
                    }
                }
            }
            _ => {
                if !self.o.filter.included(&ps) {
                    return Ok(None);
                }
                self.w.stats.others += 1;
            }
        }
        Ok(Some(n))
    }

    /// A folder's listing; `true` when anything in it was kept.
    fn dir(
        &mut self,
        path: &Path,
        parent: Option<&Tree>,
        root_dev: u64,
        me: &mut Node,
    ) -> Result<(Tree, bool)> {
        let mut names = Vec::new();
        match fs::read_dir(path) {
            Ok(rd) => {
                for e in rd {
                    match e {
                        Ok(e) => names.push(e.file_name()),
                        Err(e) => {
                            me.error = Some(format!("cannot list: {e}"));
                            self.tolerate(path, "cannot list the folder", &e)?;
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                me.error = Some(format!("cannot list: {e}"));
                self.tolerate(path, "cannot list the folder", &e)?;
            }
        }
        names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        let mut tree = Tree::default();
        for name in names {
            let p = path.join(&name);
            if self.o.filter.excluded(&p.to_string_lossy()) {
                self.w.stats.excluded += 1;
                continue;
            }
            let m = match fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.w.stats.vanished += 1;
                    continue;
                }
                Err(e) => {
                    self.tolerate(&p, "cannot read its metadata", &e)?;
                    continue;
                }
            };
            let pn = parent.and_then(|t| t.find(name.as_bytes()));
            if let Some(n) = self.entry(&p, &name, &m, pn, root_dev)? {
                tree.nodes.push(n);
            }
        }
        let any = !tree.nodes.is_empty();
        Ok((tree, any))
    }
}

/// The name a source gets in the snapshot's root listing.
fn root_name(p: &Path) -> std::ffi::OsString {
    p.file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "root".into())
}

/// Picks the parent snapshot.
fn pick_parent(repo: &Repo, o: &Options, paths: &[String]) -> Result<Option<(Id, Snapshot)>> {
    match o.parent {
        Parent::None => Ok(None),
        Parent::Id(id) => {
            let (list, _) = repo.snapshots()?;
            Ok(list.into_iter().find(|(i, _)| *i == id))
        }
        Parent::Auto => {
            let (list, _) = repo.snapshots()?;
            let mut want = paths.to_vec();
            want.sort();
            Ok(list.into_iter().rev().find(|(_, s)| match &o.job {
                Some(j) => s.job.as_deref() == Some(j),
                None => {
                    let mut p = s.paths.clone();
                    p.sort();
                    p == want
                }
            }))
        }
    }
}

/// Counts files and bytes like the run will see them.
fn scan(o: &Options, roots: &[(PathBuf, Metadata)], stop: &dyn Fn() -> bool) -> (u64, u64) {
    let (mut files, mut bytes) = (0u64, 0u64);
    for (root, m) in roots {
        let dev = m.dev();
        let mut stack = vec![(root.clone(), m.clone())];
        while let Some((p, m)) = stack.pop() {
            if stop() {
                return (files, bytes);
            }
            if m.is_dir() {
                if o.one_file_system && m.dev() != dev {
                    continue;
                }
                if let Ok(rd) = fs::read_dir(&p) {
                    for e in rd.filter_map(|e| e.ok()) {
                        let c = e.path();
                        if o.filter.excluded(&c.to_string_lossy()) {
                            continue;
                        }
                        if let Ok(cm) = fs::symlink_metadata(&c) {
                            stack.push((c, cm));
                        }
                    }
                }
            } else if m.is_file() && o.filter.included(&p.to_string_lossy()) {
                files += 1;
                bytes += m.len();
            }
        }
    }
    (files, bytes)
}

/// Backs up `o.paths` into `repo` as a new snapshot. Takes the
/// repository's exclusive lock (`wait`: wait for it).
pub fn run(repo: &Repo, o: &Options, hooks: &mut Hooks, wait: bool) -> Result<Report> {
    let start = Instant::now();
    let time_ns = crate::format::now_ns();
    if o.paths.is_empty() {
        return Err(Error::Invalid(
            "nothing to back up: give folders or files".into(),
        ));
    }
    let _lock = repo.lock(true, wait)?;
    let tmp_cleaned = repo.clean_tmp();
    // Sources: absolute, followed when they are symlinks, unique names.
    let mut roots = Vec::new();
    let mut seen = HashMap::new();
    for p in &o.paths {
        let abs =
            std::path::absolute(p).map_err(|e| Error::Invalid(format!("{}: {e}", p.display())))?;
        let m = fs::metadata(&abs)
            .map_err(|e| Error::NotFound(format!("cannot back up {}: {e}", abs.display())))?;
        let name = root_name(&abs);
        if let Some(other) = seen.insert(name.clone(), abs.clone()) {
            return Err(Error::Invalid(format!(
                "{} and {} have the same name; back them up in separate runs or jobs",
                other.display(),
                abs.display()
            )));
        }
        roots.push((abs, m));
    }
    let paths: Vec<String> = roots.iter().map(|(p, _)| p.display().to_string()).collect();
    let (index, _problems) = repo.load_index()?;
    let parent = pick_parent(repo, o, &paths)?;
    let ptree = match &parent {
        Some((_, s)) => repo.tree(&index, &s.tree).ok(),
        None => None,
    };
    let mut prog = Progress {
        phase: "scan",
        ..Progress::default()
    };
    if o.scan {
        (hooks.progress)(&prog);
        let (f, b) = scan(o, &roots, hooks.stop);
        prog.files_total = f;
        prog.bytes_total = b;
    }
    prog.phase = "backup";
    let mut run = Run {
        w: Writer {
            repo,
            index,
            pack: None,
            in_pack: HashSet::new(),
            pending: Vec::new(),
            pending_packs: 0,
            stats: Stats::default(),
        },
        o,
        chunker: repo.config.chunker,
        hooks,
        prog,
        errors: Vec::new(),
        errors_total: 0,
        last_progress: Instant::now(),
        links: HashMap::new(),
        any_links: false,
    };
    run.progress(true);
    let mut root = Tree::default();
    let mut result = Ok(());
    for (abs, m) in &roots {
        let name = root_name(abs);
        let pn = ptree
            .as_ref()
            .and_then(|t| t.find(name.as_bytes()))
            .cloned();
        // Hard link groups are kept within one source.
        run.links.clear();
        match run.entry(abs, &name, m, pn.as_ref(), m.dev()) {
            Ok(Some(n)) => root.nodes.push(n),
            Ok(None) => {}
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    // Keep what was stored, even when stopped or failed: the next run
    // reuses it.
    let flushed = run.w.flush();
    result?;
    flushed?;
    root.sort();
    let tree = run.w.put(Kind::Tree, &root.encode())?;
    run.w.flush()?;
    let mut stats = run.w.stats.clone();
    stats.seconds = start.elapsed().as_secs_f64();
    let mut s = Snapshot::new(time_ns, paths, tree);
    s.parent = parent.as_ref().map(|(id, _)| *id);
    s.job = o.job.clone();
    s.tags = o.tags.clone();
    s.complete = run.errors_total == 0;
    if run.any_links {
        s.flags |= crate::format::SNAPSHOT_HARDLINKS;
    }
    s.errors = run.errors.clone();
    s.errors_total = run.errors_total;
    s.stats = stats.clone();
    run.prog.current.clear();
    run.progress(true);
    let id = repo.write_snapshot(&s)?;
    Ok(Report {
        snapshot: id,
        short_id: id.short(),
        parent: s.parent,
        complete: s.complete,
        mb_per_s: if stats.seconds > 0.0 {
            stats.bytes_read as f64 / 1e6 / stats.seconds
        } else {
            0.0
        },
        stats,
        errors: s.errors,
        errors_total: s.errors_total,
        tmp_cleaned,
    })
}
