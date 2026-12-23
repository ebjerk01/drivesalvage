// SPDX-License-Identifier: GPL-3.0-or-later
//! `backup restore`: write a snapshot, or parts of it, into a new folder.
//!
//! Every chunk is checked against its id while it is read. A chunk that is
//! damaged or missing in the repository does not stop the restore: its
//! bytes are left as zeros and the file is reported with the damaged byte
//! ranges (as `disk extract` reports rescued and damaged bytes). Areas that
//! were already unreadable when the backup was made are reported too.
//!
//! Hard links: the names of one hard link group (same source, same
//! `link`) restored in one run become hard links to the first of them
//! restored; a name restored without the others is a plain file. Names
//! whose recorded content differs are never linked (a damaged or hostile
//! listing), and a link the target file system refuses becomes a copy.
//!
//! Provenance: original code. Metadata restored with chmod(2), lchown(2),
//! utimensat(2) (Rust `File::set_times`) and lsetxattr(2) (the `xattr`
//! crate); files opened with `O_NOFOLLOW` so a symlink in the target is
//! never followed; hard links with link(2) (Rust `fs::hard_link`).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use serde::Serialize;

use crate::index::Index;
use crate::repo::Repo;
use crate::snapshot::Snapshot;
use crate::tree::{safe_name, Node, NodeKind, Tree};
use crate::{io_err, Error, Id, Result};

/// What to restore and how.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Paths inside the snapshot (`Photos/2020`); empty: everything.
    pub paths: Vec<String>,
    /// Restore into an existing folder and replace existing files.
    pub force: bool,
    /// Do not restore permissions, times, owners and extended attributes.
    pub no_metadata: bool,
}

/// Progress of a restore.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Progress {
    pub files: u64,
    pub bytes: u64,
    pub bytes_total: u64,
    pub current: String,
}

/// A file restored with damage.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Damaged {
    pub path: String,
    /// `repository` (chunks damaged or missing in the backup) or `source`
    /// (could not be read when the backup was made).
    pub cause: &'static str,
    /// Byte ranges `[offset, length]` written as zeros.
    pub ranges: Vec<[u64; 2]>,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The result of a restore.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub target: String,
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub bytes: u64,
    /// Files restored as a hard link to another name of the same file
    /// restored before (counted in `files` and `bytes` too).
    pub hard_links: u64,
    /// Files whose bytes all came back intact.
    pub files_intact: u64,
    pub damaged: Vec<Damaged>,
    /// Fifos, sockets and device nodes are listed, not created.
    pub skipped: Vec<String>,
    /// Metadata that could not be set, folders that could not be read.
    pub warnings: Vec<String>,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.damaged.is_empty()
    }
}

struct Ctx<'a> {
    repo: &'a Repo,
    idx: &'a Index,
    o: &'a Options,
    root_user: bool,
    stop: &'a (dyn Fn() -> bool + Sync),
    progress: &'a mut dyn FnMut(&Progress),
    prog: Progress,
    r: Report,
    /// Folders whose metadata is applied after their content.
    late: Vec<(PathBuf, Node)>,
    /// The source (first path component) being restored: hard link groups
    /// do not reach across sources.
    scope: Vec<u8>,
    /// Hard link groups restored so far: (source, group) to the first
    /// name restored.
    links: HashMap<(Vec<u8>, [u64; 2]), Linked>,
}

/// The first restored name of a hard link group.
struct Linked {
    path: PathBuf,
    size: u64,
    /// Digest of the chunk list: other names link only to the same content.
    content: Id,
    /// What was reported damaged about it (repeated for every name).
    damaged: Vec<Damaged>,
}

/// A digest of a file's chunk list (ids and lengths).
fn content_key(n: &Node) -> Id {
    let mut b = Vec::with_capacity(n.content.len() * 36);
    for c in &n.content {
        b.extend_from_slice(&c.id.0);
        b.extend_from_slice(&c.len.to_le_bytes());
    }
    Id::of(&b)
}

fn time_of(ns: i64) -> std::time::SystemTime {
    if ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs())
    }
}

/// Total bytes of the files under a node (for progress).
fn size_of(repo: &Repo, idx: &Index, n: &Node, depth: u32) -> u64 {
    match (n.kind, n.subtree) {
        (NodeKind::File, _) => n.size,
        (NodeKind::Dir, Some(t)) if depth < 512 => repo
            .tree(idx, &t)
            .map(|t| {
                t.nodes
                    .iter()
                    .map(|c| size_of(repo, idx, c, depth + 1))
                    .sum()
            })
            .unwrap_or(0),
        _ => 0,
    }
}

impl Ctx<'_> {
    fn warn(&mut self, s: String) {
        if self.r.warnings.len() < 1000 {
            self.r.warnings.push(s);
        }
    }

    fn meta(&mut self, p: &Path, n: &Node, file: Option<&File>) {
        if self.o.no_metadata {
            return;
        }
        if self.root_user {
            if let Err(e) = std::os::unix::fs::lchown(p, Some(n.uid), Some(n.gid)) {
                self.warn(format!("{}: owner: {e}", p.display()));
            }
        }
        for x in &n.xattrs {
            if let Err(e) = xattr::set(p, x.name_os(), &x.value_bytes()) {
                self.warn(format!("{}: attribute {}: {e}", p.display(), x.name));
            }
        }
        if n.kind == NodeKind::Symlink {
            return;
        }
        if let Err(e) = fs::set_permissions(p, fs::Permissions::from_mode(n.perm())) {
            self.warn(format!("{}: permissions: {e}", p.display()));
        }
        let times = fs::FileTimes::new()
            .set_accessed(time_of(if n.atime != 0 { n.atime } else { n.mtime }))
            .set_modified(time_of(n.mtime));
        let r = match file {
            Some(f) => f.set_times(times),
            None => File::open(p).and_then(|f| f.set_times(times)),
        };
        if let Err(e) = r {
            self.warn(format!("{}: times: {e}", p.display()));
        }
    }

    /// Creates folder `p` (with `--force` an existing real folder is fine).
    fn mkdir(&self, p: &Path) -> Result<()> {
        match fs::create_dir(p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && self.o.force => {
                match fs::symlink_metadata(p) {
                    Ok(m) if m.is_dir() => Ok(()),
                    _ => Err(Error::Exists(format!("{} (not a folder)", p.display()))),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(Error::Exists(p.display().to_string()))
            }
            Err(e) => Err(io_err(p.display(), e)),
        }
    }

    /// Removes what is at `p` before replacing it (`--force` only).
    fn clear(&self, p: &Path) -> Result<()> {
        match fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => Err(Error::Exists(format!("{} (a folder)", p.display()))),
            Ok(_) if self.o.force => fs::remove_file(p).map_err(|e| io_err(p.display(), e)),
            Ok(_) => Err(Error::Exists(p.display().to_string())),
            Err(_) => Ok(()),
        }
    }

    fn node(&mut self, dest: &Path, n: &Node, depth: u32) -> Result<()> {
        if (self.stop)() {
            return Err(Error::Cancelled);
        }
        match n.kind {
            NodeKind::Dir => {
                self.mkdir(dest)?;
                self.r.dirs += 1;
                if let Some(e) = &n.error {
                    self.warn(format!(
                        "{}: incomplete, the folder could not be read when it was backed up: {e}",
                        dest.display()
                    ));
                }
                if depth > 512 {
                    self.warn(format!("{}: folders nested too deep", dest.display()));
                } else if let Some(t) = n.subtree {
                    match self.repo.tree(self.idx, &t) {
                        Ok(tree) => self.children(dest, &tree, depth + 1)?,
                        Err(e) => {
                            self.warn(format!("{}: folder listing lost: {e}", dest.display()));
                            self.r.damaged.push(Damaged {
                                path: dest.display().to_string(),
                                cause: "repository",
                                ranges: Vec::new(),
                                bytes: 0,
                                error: Some(format!("folder content lost: {e}")),
                            });
                        }
                    }
                }
                self.late.push((dest.to_path_buf(), n.clone()));
            }
            NodeKind::File => self.file(dest, n)?,
            NodeKind::Symlink => {
                self.clear(dest)?;
                let t = n.target_os().unwrap_or_default();
                std::os::unix::fs::symlink(&t, dest).map_err(|e| io_err(dest.display(), e))?;
                self.r.symlinks += 1;
                self.meta(dest, n, None);
            }
            _ => self
                .r
                .skipped
                .push(format!("{} ({})", dest.display(), n.kind.name())),
        }
        Ok(())
    }

    fn children(&mut self, dest: &Path, t: &Tree, depth: u32) -> Result<()> {
        for c in &t.nodes {
            let name = c.name_bytes();
            if !safe_name(&name) {
                self.warn(format!("unsafe name '{}' skipped", c.name));
                continue;
            }
            self.node(&dest.join(c.name_os()), c, depth)?;
        }
        Ok(())
    }

    /// Restores `n` as a hard link to an earlier name of its group;
    /// `false` when it has to be written as a file of its own.
    fn hard_link(&mut self, dest: &Path, n: &Node) -> Result<bool> {
        let Some(g) = n.link_group() else {
            return Ok(false);
        };
        let Some(first) = self.links.get(&(self.scope.clone(), g)) else {
            return Ok(false);
        };
        if first.path == dest {
            return Ok(false);
        }
        if first.size != n.size || first.content != content_key(n) {
            let msg = format!(
                "{}: recorded as the same file as {} but with other content; restored \
                 as a file of its own",
                dest.display(),
                first.path.display()
            );
            self.warn(msg);
            return Ok(false);
        }
        let (src, damaged) = (first.path.clone(), first.damaged.clone());
        self.clear(dest)?;
        if let Err(e) = fs::hard_link(&src, dest) {
            self.warn(format!(
                "{}: cannot link to {}: {e}; restored as a copy",
                dest.display(),
                src.display()
            ));
            return Ok(false);
        }
        self.prog.files += 1;
        self.prog.current = dest.display().to_string();
        self.prog.bytes += n.size;
        (self.progress)(&self.prog);
        self.r.files += 1;
        self.r.bytes += n.size;
        self.r.hard_links += 1;
        if damaged.is_empty() {
            self.r.files_intact += 1;
        }
        let path = dest.display().to_string();
        for d in damaged {
            self.r.damaged.push(Damaged {
                path: path.clone(),
                ..d
            });
        }
        Ok(true)
    }

    fn file(&mut self, dest: &Path, n: &Node) -> Result<()> {
        if self.hard_link(dest, n)? {
            return Ok(());
        }
        self.clear(dest)?;
        let mut f = File::options()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dest)
            .map_err(|e| io_err(dest.display(), e))?;
        self.prog.files += 1;
        self.prog.current = dest.display().to_string();
        let mut pos = 0u64;
        let mut lost: Vec<[u64; 2]> = Vec::new();
        let mut first_err = None;
        for c in &n.content {
            if (self.stop)() {
                drop(f);
                let _ = fs::remove_file(dest);
                return Err(Error::Cancelled);
            }
            match self.repo.blob(self.idx, &c.id) {
                Ok(b) if b.len() == c.len as usize => {
                    if b.iter().all(|x| *x == 0) {
                        f.seek(SeekFrom::Current(i64::from(c.len)))
                            .map_err(|e| io_err(dest.display(), e))?;
                    } else {
                        f.write_all(&b).map_err(|e| io_err(dest.display(), e))?;
                    }
                }
                other => {
                    if first_err.is_none() {
                        first_err = Some(match other {
                            Err(e) => e.to_string(),
                            Ok(_) => "chunk of the wrong size".into(),
                        });
                    }
                    match lost.last_mut() {
                        Some(l) if l[0] + l[1] == pos => l[1] += u64::from(c.len),
                        _ => lost.push([pos, u64::from(c.len)]),
                    }
                    f.seek(SeekFrom::Current(i64::from(c.len)))
                        .map_err(|e| io_err(dest.display(), e))?;
                }
            }
            pos += u64::from(c.len);
            self.prog.bytes += u64::from(c.len);
            (self.progress)(&self.prog);
        }
        f.set_len(pos).map_err(|e| io_err(dest.display(), e))?;
        self.r.files += 1;
        self.r.bytes += pos;
        let path = dest.display().to_string();
        let damaged_before = self.r.damaged.len();
        if !lost.is_empty() {
            self.r.damaged.push(Damaged {
                path: path.clone(),
                cause: "repository",
                bytes: lost.iter().map(|r| r[1]).sum(),
                ranges: lost,
                error: first_err,
            });
        }
        if !n.unreadable.is_empty() || n.error.is_some() {
            self.r.damaged.push(Damaged {
                path,
                cause: "source",
                bytes: n.unreadable_bytes(),
                ranges: n.unreadable.clone(),
                error: n.error.clone(),
            });
        }
        if self.r.damaged.len() == damaged_before {
            self.r.files_intact += 1;
        }
        self.meta(dest, n, Some(&f));
        if let Some(g) = n.link_group() {
            let damaged = &self.r.damaged;
            self.links
                .entry((self.scope.clone(), g))
                .or_insert_with(|| Linked {
                    path: dest.to_path_buf(),
                    size: n.size,
                    content: content_key(n),
                    damaged: damaged.get(damaged_before..).unwrap_or_default().to_vec(),
                });
        }
        Ok(())
    }
}

/// Finds the node at `path` (`a/b/c`) below the root listing.
pub fn lookup(repo: &Repo, idx: &Index, root: &Id, path: &str) -> Result<Node> {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() {
        return Err(Error::Invalid("an empty path".into()));
    }
    let mut tree = repo.tree(idx, root)?;
    for (i, p) in parts.iter().enumerate() {
        let n = tree
            .find(p.as_bytes())
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("'{path}' is not in the snapshot")))?;
        if i + 1 == parts.len() {
            return Ok(n);
        }
        tree = match (n.kind, n.subtree) {
            (NodeKind::Dir, Some(t)) => repo.tree(idx, &t)?,
            _ => return Err(Error::NotFound(format!("'{path}' is not in the snapshot"))),
        };
    }
    Err(Error::NotFound(path.into()))
}

/// Restores `snap` (or `o.paths` of it) into `target`.
pub fn restore(
    repo: &Repo,
    snap: &Snapshot,
    target: &Path,
    o: &Options,
    stop: &(dyn Fn() -> bool + Sync),
    progress: &mut dyn FnMut(&Progress),
) -> Result<Report> {
    let _lock = repo.lock(false, true)?;
    let (idx, _) = repo.load_index()?;
    // What to restore: (destination below target, node).
    let mut todo: Vec<(PathBuf, Node)> = Vec::new();
    if o.paths.is_empty() {
        let t = repo.tree(&idx, &snap.tree)?;
        for n in t.nodes {
            todo.push((PathBuf::from(n.name_os()), n));
        }
    } else {
        for p in &o.paths {
            let n = lookup(repo, &idx, &snap.tree, p)?;
            let rel: PathBuf = p
                .split('/')
                .filter(|x| !x.is_empty() && *x != ".")
                .collect();
            if rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return Err(Error::Invalid(format!(
                    "'{p}': not a path inside the snapshot"
                )));
            }
            todo.push((rel, n));
        }
    }
    match fs::symlink_metadata(target) {
        Ok(m) if !o.force => {
            let what = if m.is_dir() { "the folder" } else { "a file" };
            return Err(Error::Exists(format!(
                "{what} {} (restore goes into a new folder)",
                target.display()
            )));
        }
        Ok(m) if !m.is_dir() => {
            return Err(Error::Invalid(format!(
                "{} is not a folder",
                target.display()
            )))
        }
        Ok(_) => {}
        Err(_) => fs::create_dir_all(target).map_err(|e| io_err(target.display(), e))?,
    }
    let root_user = fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0);
    let mut cx = Ctx {
        repo,
        idx: &idx,
        o,
        root_user,
        stop,
        progress,
        prog: Progress::default(),
        r: Report {
            target: target.display().to_string(),
            ..Report::default()
        },
        late: Vec::new(),
        scope: Vec::new(),
        links: HashMap::new(),
    };
    cx.prog.bytes_total = todo.iter().map(|(_, n)| size_of(repo, &idx, n, 0)).sum();
    for (rel, n) in &todo {
        let dest = target.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err(parent.display(), e))?;
        }
        cx.scope = rel
            .components()
            .next()
            .map(|c| c.as_os_str().as_bytes().to_vec())
            .unwrap_or_default();
        cx.node(&dest, n, 0)?;
    }
    // Folder metadata last, deepest first, so their times stay as saved.
    let late = std::mem::take(&mut cx.late);
    for (p, n) in late.iter().rev() {
        cx.meta(p, n, None);
    }
    Ok(cx.r)
}
