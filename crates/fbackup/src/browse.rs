// SPDX-License-Identifier: GPL-3.0-or-later
//! Looking into a repository: the snapshots (`list`), the files of a
//! snapshot (`ls`, `cat`) and what changed between two snapshots (`diff`).
//!
//! Provenance: original code.

use std::io::Write;

use serde::Serialize;

use crate::format::{local_time, rfc3339};
use crate::index::Index;
use crate::repo::Repo;
use crate::restore::lookup;
use crate::snapshot::Snapshot;
use crate::tree::{link_name, Node, NodeKind, Tree};
use crate::{io_err, Error, Id, Result};

/// A snapshot as listed.
#[derive(Debug, Clone, Serialize)]
pub struct SnapshotInfo {
    pub id: Id,
    pub short_id: String,
    pub time: String,
    pub time_local: String,
    pub hostname: String,
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    pub tags: Vec<String>,
    pub complete: bool,
    pub errors_total: u64,
    pub files: u64,
    pub bytes: u64,
    /// New data this snapshot added, before and after compression.
    pub bytes_new: u64,
    pub bytes_stored: u64,
}

impl SnapshotInfo {
    pub fn of(id: Id, s: &Snapshot) -> SnapshotInfo {
        SnapshotInfo {
            id,
            short_id: id.short(),
            time: s.time.clone(),
            time_local: local_time(s.time_ns),
            hostname: s.hostname.clone(),
            paths: s.paths.clone(),
            job: s.job.clone(),
            tags: s.tags.clone(),
            complete: s.complete,
            errors_total: s.errors_total,
            files: s.stats.files,
            bytes: s.stats.bytes,
            bytes_new: s.stats.bytes_new,
            bytes_stored: s.stats.bytes_stored,
        }
    }
}

/// Every snapshot, oldest first, and problems with unreadable ones.
pub fn list(repo: &Repo) -> Result<(Vec<SnapshotInfo>, Vec<String>)> {
    let _lock = repo.lock(false, true)?;
    let (s, problems) = repo.snapshots()?;
    Ok((
        s.iter().map(|(id, s)| SnapshotInfo::of(*id, s)).collect(),
        problems,
    ))
}

/// The size of a repository and what deduplication saves.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RepoInfo {
    pub snapshots: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newest: Option<String>,
    pub packs: u64,
    pub pack_bytes: u64,
    pub parity_bytes: u64,
    /// Everything in the repository folder (packs, parity, index,
    /// snapshots).
    pub disk_bytes: u64,
    /// Distinct blobs, their plain size and their stored size.
    pub blobs: u64,
    pub blob_raw_bytes: u64,
    pub blob_stored_bytes: u64,
    /// The file bytes of all snapshots together.
    pub logical_bytes: u64,
    /// `logical_bytes / pack_bytes`.
    pub ratio: f64,
}

fn dir_bytes(p: &std::path::Path) -> u64 {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.filter_map(|e| e.ok()) {
            match e.file_type() {
                Ok(t) if t.is_dir() => n += dir_bytes(&e.path()),
                Ok(_) => n += e.metadata().map(|m| m.len()).unwrap_or(0),
                Err(_) => {}
            }
        }
    }
    n
}

/// Sizes of a repository.
pub fn info(repo: &Repo) -> Result<RepoInfo> {
    let _lock = repo.lock(false, true)?;
    let (snaps, _) = repo.snapshots()?;
    let (idx, _) = repo.load_index()?;
    let packs = repo.pack_files()?;
    let mut i = RepoInfo {
        snapshots: snaps.len() as u64,
        newest: snaps.last().map(|(_, s)| local_time(s.time_ns)),
        packs: packs.len() as u64,
        pack_bytes: packs.iter().map(|p| p.2).sum(),
        disk_bytes: dir_bytes(&repo.root),
        blobs: idx.len() as u64,
        logical_bytes: snaps.iter().map(|(_, s)| s.stats.bytes).sum(),
        ..RepoInfo::default()
    };
    for (id, _, _) in &packs {
        if let Ok(m) = std::fs::metadata(crate::pack::parity_path(&repo.root, id)) {
            i.parity_bytes += m.len();
        }
    }
    let mut seen = std::collections::HashSet::new();
    for l in idx.locs() {
        if seen.insert(l.entry.id) {
            i.blob_raw_bytes += u64::from(l.entry.raw_len);
            i.blob_stored_bytes += u64::from(l.entry.stored_len);
        }
    }
    if i.pack_bytes > 0 {
        i.ratio = i.logical_bytes as f64 / i.pack_bytes as f64;
    }
    Ok(i)
}

/// One entry of `ls`.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub path: String,
    pub kind: NodeKind,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Hard link group (`dev:inode`) of a file that had more than one name
    /// at backup time; names of one source with the same group are one
    /// file and are restored as hard links.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_group: Option<String>,
    /// Names the file had at backup time (`st_nlink`, inside and outside
    /// the backed-up folders); set with `link_group`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nlink: Option<u64>,
    /// Bytes that could not be read from the source (stored as zeros).
    #[serde(skip_serializing_if = "is_zero")]
    pub unreadable_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn entry(path: String, n: &Node) -> Entry {
    Entry {
        path,
        kind: n.kind,
        size: n.size,
        mode: n.mode,
        uid: n.uid,
        gid: n.gid,
        mtime: rfc3339(n.mtime),
        target: n.target.clone(),
        link_group: n.link_group().map(link_name),
        nlink: n.link_group().map(|_| n.nlink),
        unreadable_bytes: n.unreadable_bytes(),
        error: n.error.clone(),
    }
}

fn join(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_owned()
    } else {
        format!("{base}/{name}")
    }
}

fn walk(
    repo: &Repo,
    idx: &Index,
    t: &Tree,
    base: &str,
    recursive: bool,
    depth: u32,
    visit: &mut dyn FnMut(&Entry),
) -> Result<()> {
    for n in &t.nodes {
        let p = join(base, &n.name);
        visit(&entry(p.clone(), n));
        if recursive && depth < 512 {
            if let (NodeKind::Dir, Some(s)) = (n.kind, n.subtree) {
                let sub = repo.tree(idx, &s)?;
                walk(repo, idx, &sub, &p, true, depth + 1, visit)?;
            }
        }
    }
    Ok(())
}

/// Lists the files of a snapshot: below `path` (or the root), recursively
/// or one level.
pub fn ls(
    repo: &Repo,
    snap: &Snapshot,
    path: Option<&str>,
    recursive: bool,
    visit: &mut dyn FnMut(&Entry),
) -> Result<()> {
    let _lock = repo.lock(false, true)?;
    let (idx, _) = repo.load_index()?;
    match path.filter(|p| !p.trim_matches('/').is_empty()) {
        None => {
            let t = repo.tree(&idx, &snap.tree)?;
            walk(repo, &idx, &t, "", recursive, 0, visit)
        }
        Some(p) => {
            let base = p.trim_matches('/');
            let n = lookup(repo, &idx, &snap.tree, base)?;
            match (n.kind, n.subtree) {
                (NodeKind::Dir, Some(s)) => {
                    let t = repo.tree(&idx, &s)?;
                    walk(repo, &idx, &t, base, recursive, 0, visit)
                }
                _ => {
                    visit(&entry(base.to_owned(), &n));
                    Ok(())
                }
            }
        }
    }
}

/// Writes one file of a snapshot to `out`; damaged chunks are an error.
pub fn cat(repo: &Repo, snap: &Snapshot, path: &str, out: &mut dyn Write) -> Result<u64> {
    let _lock = repo.lock(false, true)?;
    let (idx, _) = repo.load_index()?;
    let n = lookup(repo, &idx, &snap.tree, path)?;
    if n.kind != NodeKind::File {
        return Err(Error::Invalid(format!(
            "'{path}' is a {}, not a file",
            n.kind.name()
        )));
    }
    let mut total = 0;
    for c in &n.content {
        let b = repo.blob(&idx, &c.id)?;
        out.write_all(&b).map_err(|e| io_err("output", e))?;
        total += b.len() as u64;
    }
    Ok(total)
}

/// One difference between two snapshots.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    /// `added`, `removed`, `modified` (content), `metadata` (only
    /// permissions, owner, times or attributes) or `type` (a file became a
    /// folder, ...).
    pub change: &'static str,
    pub kind: NodeKind,
    pub size_before: u64,
    pub size_after: u64,
}

/// `diff` of two snapshots.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DiffReport {
    pub added: u64,
    pub removed: u64,
    pub modified: u64,
    pub metadata: u64,
    pub bytes_added: u64,
    pub bytes_removed: u64,
    pub changes: Vec<Change>,
    /// More changes than kept in `changes` (the counters are complete).
    pub truncated: bool,
}

const MAX_CHANGES: usize = 100_000;

struct Differ<'a> {
    repo: &'a Repo,
    idx: &'a Index,
    r: DiffReport,
}

impl Differ<'_> {
    fn push(&mut self, c: Change) {
        match c.change {
            "added" => {
                self.r.added += 1;
                self.r.bytes_added += c.size_after;
            }
            "removed" => {
                self.r.removed += 1;
                self.r.bytes_removed += c.size_before;
            }
            "metadata" => self.r.metadata += 1,
            _ => {
                self.r.modified += 1;
                self.r.bytes_added += c.size_after;
                self.r.bytes_removed += c.size_before;
            }
        }
        if self.r.changes.len() < MAX_CHANGES {
            self.r.changes.push(c);
        } else {
            self.r.truncated = true;
        }
    }

    /// Every entry below `n` as added (or removed).
    fn all(&mut self, path: &str, n: &Node, added: bool, depth: u32) -> Result<()> {
        self.push(Change {
            path: path.to_owned(),
            change: if added { "added" } else { "removed" },
            kind: n.kind,
            size_before: if added { 0 } else { n.size },
            size_after: if added { n.size } else { 0 },
        });
        if let (NodeKind::Dir, Some(s)) = (n.kind, n.subtree) {
            if depth < 512 {
                let t = self.repo.tree(self.idx, &s)?;
                for c in &t.nodes {
                    self.all(&join(path, &c.name), c, added, depth + 1)?;
                }
            }
        }
        Ok(())
    }

    fn trees(&mut self, base: &str, a: &Tree, b: &Tree, depth: u32) -> Result<()> {
        let (mut i, mut j) = (0, 0);
        while i < a.nodes.len() || j < b.nodes.len() {
            let na = a.nodes.get(i);
            let nb = b.nodes.get(j);
            let ord = match (na, nb) {
                (Some(x), Some(y)) => x.name_bytes().cmp(&y.name_bytes()),
                (Some(_), None) => std::cmp::Ordering::Less,
                _ => std::cmp::Ordering::Greater,
            };
            match ord {
                std::cmp::Ordering::Less => {
                    let x = na.ok_or(Error::Cancelled)?;
                    self.all(&join(base, &x.name), x, false, depth)?;
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    let y = nb.ok_or(Error::Cancelled)?;
                    self.all(&join(base, &y.name), y, true, depth)?;
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    let (x, y) = (na.ok_or(Error::Cancelled)?, nb.ok_or(Error::Cancelled)?);
                    self.pair(&join(base, &y.name), x, y, depth)?;
                    i += 1;
                    j += 1;
                }
            }
        }
        Ok(())
    }

    fn pair(&mut self, path: &str, x: &Node, y: &Node, depth: u32) -> Result<()> {
        if x.kind != y.kind {
            self.push(Change {
                path: path.to_owned(),
                change: "type",
                kind: y.kind,
                size_before: x.size,
                size_after: y.size,
            });
            return Ok(());
        }
        let meta = x.mode != y.mode
            || x.uid != y.uid
            || x.gid != y.gid
            || x.mtime != y.mtime
            || x.xattrs != y.xattrs;
        let content = match x.kind {
            NodeKind::File => x.content != y.content,
            NodeKind::Symlink => x.target != y.target || x.target_hex != y.target_hex,
            _ => false,
        };
        if content {
            self.push(Change {
                path: path.to_owned(),
                change: "modified",
                kind: y.kind,
                size_before: x.size,
                size_after: y.size,
            });
        } else if meta && x.kind != NodeKind::Dir {
            self.push(Change {
                path: path.to_owned(),
                change: "metadata",
                kind: y.kind,
                size_before: x.size,
                size_after: y.size,
            });
        }
        if let (NodeKind::Dir, Some(s), Some(t)) = (x.kind, x.subtree, y.subtree) {
            if s != t && depth < 512 {
                let a = self.repo.tree(self.idx, &s)?;
                let b = self.repo.tree(self.idx, &t)?;
                self.trees(path, &a, &b, depth + 1)?;
            }
        }
        Ok(())
    }
}

/// What changed from snapshot `a` to snapshot `b`.
pub fn diff(repo: &Repo, a: &Snapshot, b: &Snapshot) -> Result<DiffReport> {
    let _lock = repo.lock(false, true)?;
    let (idx, _) = repo.load_index()?;
    let mut d = Differ {
        repo,
        idx: &idx,
        r: DiffReport::default(),
    };
    if a.tree != b.tree {
        let ta = repo.tree(&idx, &a.tree)?;
        let tb = repo.tree(&idx, &b.tree)?;
        d.trees("", &ta, &tb, 0)?;
    }
    Ok(d.r)
}
