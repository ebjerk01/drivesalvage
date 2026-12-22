// SPDX-License-Identifier: GPL-3.0-or-later
//! The input model: a tree of directories, files, symbolic links and special
//! files, built from a directory on disk or in code.
//!
//! A file's bytes come from a [`Source`]: a path read while the image is written
//! (never held in memory), bytes in memory, or a sparse in-memory description
//! (zeros with a few data runs) for very large test files.
//!
//! Directory walks use `lstat` and never follow symbolic links unless asked;
//! special files (FIFOs, sockets, devices) are recorded only when asked and are
//! never opened. Files that are hard links of each other share one data extent.
//!
//! Provenance: original code. POSIX semantics from `lstat(2)`, `readlink(2)` and
//! `readdir(3)`; Linux `dev_t` major/minor encoding from `makedev(3)`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::MasterError;
use crate::time::Time;

/// Ownership, permissions and time of one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    /// Modification time (also used as access and attribute time).
    pub mtime: Time,
    /// Permission bits (`0o7777` mask: set-user-ID, set-group-ID, sticky, rwx).
    pub mode: u32,
    /// Owner.
    pub uid: u32,
    /// Group.
    pub gid: u32,
}

impl Meta {
    /// A file owned by root, mode 0644.
    pub fn file(mtime: Time) -> Meta {
        Meta {
            mtime,
            mode: 0o644,
            uid: 0,
            gid: 0,
        }
    }

    /// A directory owned by root, mode 0755.
    pub fn dir(mtime: Time) -> Meta {
        Meta {
            mtime,
            mode: 0o755,
            uid: 0,
            gid: 0,
        }
    }
}

/// A large file described in memory: zeros except for the given runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sparse {
    len: u64,
    runs: Vec<(u64, Vec<u8>)>,
}

impl Sparse {
    /// `len` bytes of zeros with `runs` of data at their offsets. Runs must not
    /// overlap or extend past `len`.
    pub fn new(len: u64, mut runs: Vec<(u64, Vec<u8>)>) -> Result<Sparse, MasterError> {
        runs.retain(|r| !r.1.is_empty());
        runs.sort_by_key(|r| r.0);
        let mut end = 0u64;
        for (off, data) in &runs {
            if *off < end {
                return Err(MasterError::Invalid("sparse runs overlap".into()));
            }
            end = off
                .checked_add(data.len() as u64)
                .filter(|&e| e <= len)
                .ok_or_else(|| MasterError::Invalid("sparse run extends past the end".into()))?;
        }
        Ok(Sparse { len, runs })
    }

    /// Length in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the length is zero.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The data runs.
    pub fn runs(&self) -> &[(u64, Vec<u8>)] {
        &self.runs
    }

    /// Fill `buf` with the bytes at `off` (zeros past the end).
    pub fn read_at(&self, off: u64, buf: &mut [u8]) {
        buf.fill(0);
        let end = off.saturating_add(buf.len() as u64);
        let first = self.runs.partition_point(|r| r.0 + r.1.len() as u64 <= off);
        for (ro, data) in &self.runs[first..] {
            if *ro >= end {
                break;
            }
            let s = (*ro).max(off);
            let e = (ro + data.len() as u64).min(end);
            if s < e {
                buf[(s - off) as usize..(e - off) as usize]
                    .copy_from_slice(&data[(s - ro) as usize..(e - ro) as usize]);
            }
        }
    }
}

/// Where a file's bytes come from.
#[derive(Debug, Clone)]
pub enum Source {
    /// A file on disk, opened read-only while the image is written. Its size must
    /// not change between the scan and the write.
    Path(PathBuf),
    /// Bytes in memory.
    Bytes(Arc<[u8]>),
    /// A sparse in-memory description.
    Sparse(Arc<Sparse>),
}

impl Source {
    /// Bytes in memory.
    pub fn bytes(v: impl Into<Vec<u8>>) -> Source {
        Source::Bytes(Arc::from(v.into()))
    }

    /// A sparse file.
    pub fn sparse(s: Sparse) -> Source {
        Source::Sparse(Arc::new(s))
    }

    /// The current length (a `stat` for paths).
    pub fn size(&self) -> io::Result<u64> {
        match self {
            Source::Path(p) => {
                let m = fs::metadata(p)?;
                if !m.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not a regular file",
                    ));
                }
                Ok(m.len())
            }
            Source::Bytes(b) => Ok(b.len() as u64),
            Source::Sparse(s) => Ok(s.len()),
        }
    }

    /// Read the whole content, refusing more than `max` bytes. For small
    /// structures only (boot images, embedded UDF data).
    pub(crate) fn read_all(&self, size: u64, max: u64) -> Result<Vec<u8>, MasterError> {
        if size > max {
            return Err(MasterError::TooLarge(format!(
                "{size} bytes is more than the {max} read into memory"
            )));
        }
        match self {
            Source::Path(p) => {
                let f = fs::File::open(p).map_err(|e| MasterError::io("cannot open", p, e))?;
                let mut v = Vec::with_capacity(size as usize);
                f.take(size + 1)
                    .read_to_end(&mut v)
                    .map_err(|e| MasterError::io("cannot read", p, e))?;
                if v.len() as u64 != size {
                    return Err(MasterError::Invalid(format!(
                        "{} changed size since it was scanned",
                        p.display()
                    )));
                }
                Ok(v)
            }
            Source::Bytes(b) => Ok(b[..size as usize].to_vec()),
            Source::Sparse(s) => {
                let mut v = vec![0u8; size as usize];
                s.read_at(0, &mut v);
                Ok(v)
            }
        }
    }
}

/// A regular file.
#[derive(Debug, Clone)]
pub struct File {
    /// Ownership, permissions, time.
    pub meta: Meta,
    /// Where the bytes come from.
    pub source: Source,
    /// Size in bytes (recorded when the tree is built).
    pub size: u64,
    /// Hard-link group: files with the same value share one data extent.
    pub link: Option<u64>,
    /// Placement priority: files with a higher value are written first (closer to
    /// the start of the disc). Ties keep tree order.
    pub priority: i32,
}

/// A directory; entries are kept sorted by name (byte order).
#[derive(Debug, Clone)]
pub struct Dir {
    /// Ownership, permissions, time.
    pub meta: Meta,
    /// The entries by name.
    pub entries: BTreeMap<String, Node>,
}

impl Dir {
    /// An empty directory.
    pub fn new(meta: Meta) -> Dir {
        Dir {
            meta,
            entries: BTreeMap::new(),
        }
    }
}

/// A symbolic link (recorded, never followed by the image).
#[derive(Debug, Clone)]
pub struct Symlink {
    /// Ownership, permissions, time.
    pub meta: Meta,
    /// The target, as stored.
    pub target: String,
}

/// The kind of a special file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecialKind {
    /// Named pipe.
    Fifo,
    /// Socket.
    Socket,
    /// Character device.
    Char {
        /// Major number.
        major: u32,
        /// Minor number.
        minor: u32,
    },
    /// Block device.
    Block {
        /// Major number.
        major: u32,
        /// Minor number.
        minor: u32,
    },
}

/// A FIFO, socket or device node (Rock Ridge and UDF only).
#[derive(Debug, Clone)]
pub struct Special {
    /// Ownership, permissions, time.
    pub meta: Meta,
    /// What it is.
    pub kind: SpecialKind,
}

/// One node of the tree.
#[derive(Debug, Clone)]
pub enum Node {
    /// A regular file.
    File(File),
    /// A directory.
    Dir(Dir),
    /// A symbolic link.
    Symlink(Symlink),
    /// A special file.
    Special(Special),
}

impl Node {
    /// The node's metadata.
    pub fn meta(&self) -> &Meta {
        match self {
            Node::File(f) => &f.meta,
            Node::Dir(d) => &d.meta,
            Node::Symlink(s) => &s.meta,
            Node::Special(s) => &s.meta,
        }
    }

    fn meta_mut(&mut self) -> &mut Meta {
        match self {
            Node::File(f) => &mut f.meta,
            Node::Dir(d) => &mut d.meta,
            Node::Symlink(s) => &mut s.meta,
            Node::Special(s) => &mut s.meta,
        }
    }
}

/// How to walk a directory on disk.
#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    /// Follow symbolic links (to files and directories) instead of recording them.
    /// Directory loops are detected and refused.
    pub follow_symlinks: bool,
    /// Leave out names starting with `.`.
    pub exclude_hidden: bool,
    /// Record FIFOs, sockets and device nodes (never opened). Off: skipped with a
    /// warning.
    pub include_special: bool,
    /// Leave out regular files larger than this, with a warning.
    pub max_file_size: Option<u64>,
}

/// A tree built from a directory, with what was left out.
#[derive(Debug, Clone)]
pub struct Scan {
    /// The tree.
    pub tree: Tree,
    /// What was skipped or changed, and why.
    pub warnings: Vec<String>,
}

/// The input tree.
#[derive(Debug, Clone)]
pub struct Tree {
    /// The root directory.
    pub root: Dir,
    /// Directories read from disk (canonical paths): an output is never written
    /// inside one.
    roots: Vec<PathBuf>,
}

fn split(path: &str) -> Result<Vec<&str>, MasterError> {
    let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    if comps.is_empty() {
        return Err(MasterError::Invalid(format!("'{path}' names no entry")));
    }
    for c in &comps {
        if *c == "." || *c == ".." || c.contains('\0') {
            return Err(MasterError::Invalid(format!(
                "'{path}': '.', '..' and NUL are not allowed in names"
            )));
        }
    }
    Ok(comps)
}

fn adjust(dir: &mut Dir, f: &mut impl FnMut(&mut Meta)) {
    f(&mut dir.meta);
    for n in dir.entries.values_mut() {
        match n {
            Node::Dir(d) => adjust(d, f),
            other => f(other.meta_mut()),
        }
    }
}

impl Tree {
    /// An empty tree whose root has `root` metadata.
    pub fn new(root: Meta) -> Tree {
        Tree {
            root: Dir::new(root),
            roots: Vec::new(),
        }
    }

    /// Directories this tree was read from.
    pub fn scanned_roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Insert `node` at `path` (`/`-separated, relative to the root). Missing
    /// parent directories are created with the root's metadata. Fails if the
    /// path exists or a parent is not a directory.
    pub fn insert(&mut self, path: &str, node: Node) -> Result<(), MasterError> {
        let comps = split(path)?;
        let parent_meta = self.root.meta.clone();
        let mut dir = &mut self.root;
        for c in &comps[..comps.len() - 1] {
            let next = dir
                .entries
                .entry((*c).to_string())
                .or_insert_with(|| Node::Dir(Dir::new(parent_meta.clone())));
            dir = match next {
                Node::Dir(d) => d,
                _ => {
                    return Err(MasterError::Invalid(format!(
                        "'{path}': '{c}' is not a directory"
                    )))
                }
            };
        }
        let name = comps[comps.len() - 1].to_string();
        if dir.entries.contains_key(&name) {
            return Err(MasterError::Invalid(format!("'{path}' already exists")));
        }
        dir.entries.insert(name, node);
        Ok(())
    }

    /// Insert a file; its size is taken from the source now.
    pub fn add_file(&mut self, path: &str, source: Source, meta: Meta) -> Result<(), MasterError> {
        let size = source.size().map_err(|e| MasterError::Io {
            context: format!("cannot stat the source of '{path}'"),
            error: e,
        })?;
        self.insert(
            path,
            Node::File(File {
                meta,
                source,
                size,
                link: None,
                priority: 0,
            }),
        )
    }

    /// Insert an empty directory.
    pub fn add_dir(&mut self, path: &str, meta: Meta) -> Result<(), MasterError> {
        self.insert(path, Node::Dir(Dir::new(meta)))
    }

    /// Insert a symbolic link.
    pub fn add_symlink(&mut self, path: &str, target: &str, meta: Meta) -> Result<(), MasterError> {
        self.insert(
            path,
            Node::Symlink(Symlink {
                meta,
                target: target.to_string(),
            }),
        )
    }

    /// The node at `path`, if any.
    pub fn get(&self, path: &str) -> Option<&Node> {
        let comps = split(path).ok()?;
        let mut dir = &self.root;
        for (i, c) in comps.iter().enumerate() {
            let n = dir.entries.get(*c)?;
            if i + 1 == comps.len() {
                return Some(n);
            }
            match n {
                Node::Dir(d) => dir = d,
                _ => return None,
            }
        }
        None
    }

    /// The node at `path`, mutable.
    pub fn get_mut(&mut self, path: &str) -> Option<&mut Node> {
        let comps = split(path).ok()?;
        let mut dir = &mut self.root;
        let last = comps.len() - 1;
        for c in &comps[..last] {
            match dir.entries.get_mut(*c)? {
                Node::Dir(d) => dir = d,
                _ => return None,
            }
        }
        dir.entries.get_mut(comps[last])
    }

    /// Set every node's time to `t` (`--date`: fully reproducible output).
    pub fn set_times(&mut self, t: Time) {
        adjust(&mut self.root, &mut |m| m.mtime = t);
    }

    /// Clamp every node's time to at most `t` (`SOURCE_DATE_EPOCH` semantics).
    pub fn clamp_times(&mut self, t: Time) {
        adjust(&mut self.root, &mut |m| {
            if m.mtime > t {
                m.mtime = t;
            }
        });
    }

    /// Set owner and group of every node to 0 and permissions to 0444 / 0555
    /// (plus 0200 for the owner of directories and of files that had it, and the
    /// execute bits of files that had any), so the image does not depend on who
    /// ran the scan.
    pub fn normalize_ownership(&mut self) {
        fn walk(dir: &mut Dir) {
            dir.meta.uid = 0;
            dir.meta.gid = 0;
            dir.meta.mode = 0o755;
            for n in dir.entries.values_mut() {
                match n {
                    Node::Dir(d) => walk(d),
                    other => {
                        let m = other.meta_mut();
                        m.uid = 0;
                        m.gid = 0;
                        let x = if m.mode & 0o111 != 0 { 0o111 } else { 0 };
                        m.mode = 0o644 | x;
                    }
                }
            }
        }
        walk(&mut self.root);
    }

    /// Read the directory `path` (without following symbolic links unless asked).
    pub fn from_dir(path: &Path, opts: &ScanOptions) -> Result<Scan, MasterError> {
        let root_md = fs::metadata(path).map_err(|e| MasterError::io("cannot read", path, e))?;
        if !root_md.is_dir() {
            return Err(MasterError::Invalid(format!(
                "{} is not a directory",
                path.display()
            )));
        }
        let canon =
            fs::canonicalize(path).map_err(|e| MasterError::io("cannot resolve", path, e))?;
        let mut w = Walker {
            opts,
            warnings: Vec::new(),
            links: HashMap::new(),
            roots: vec![canon],
        };
        let mut ancestors = vec![node_id(&root_md)];
        let root = w.dir(path, &root_md, &mut ancestors, 0)?;
        let Walker {
            warnings, roots, ..
        } = w;
        Ok(Scan {
            tree: Tree { root, roots },
            warnings,
        })
    }
}

#[cfg(unix)]
fn meta_of(m: &fs::Metadata) -> Meta {
    use std::os::unix::fs::MetadataExt;
    let nanos = u32::try_from(m.mtime_nsec()).unwrap_or(0).min(999_999_999);
    Meta {
        mtime: Time {
            secs: m.mtime(),
            nanos,
        },
        mode: m.mode() & 0o7777,
        uid: m.uid(),
        gid: m.gid(),
    }
}

#[cfg(not(unix))]
fn meta_of(m: &fs::Metadata) -> Meta {
    let mtime = m.modified().map(Time::from_system).unwrap_or_default();
    if m.is_dir() {
        Meta::dir(mtime)
    } else {
        Meta::file(mtime)
    }
}

#[cfg(unix)]
fn node_id(m: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}

#[cfg(not(unix))]
fn node_id(_: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

#[cfg(unix)]
fn nlink(m: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    m.nlink()
}

#[cfg(not(unix))]
fn nlink(_: &fs::Metadata) -> u64 {
    1
}

#[cfg(unix)]
fn special_kind(m: &fs::Metadata) -> Option<SpecialKind> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let t = m.file_type();
    // Linux makedev(3) encoding of dev_t.
    let rdev = m.rdev();
    let major = (((rdev >> 8) & 0xFFF) | ((rdev >> 32) & !0xFFF)) as u32;
    let minor = ((rdev & 0xFF) | ((rdev >> 12) & !0xFF)) as u32;
    if t.is_fifo() {
        Some(SpecialKind::Fifo)
    } else if t.is_socket() {
        Some(SpecialKind::Socket)
    } else if t.is_char_device() {
        Some(SpecialKind::Char { major, minor })
    } else if t.is_block_device() {
        Some(SpecialKind::Block { major, minor })
    } else {
        None
    }
}

#[cfg(not(unix))]
fn special_kind(_: &fs::Metadata) -> Option<SpecialKind> {
    None
}

/// Deepest directory nesting read from disk.
const MAX_SCAN_DEPTH: usize = 1000;

struct Walker<'a> {
    opts: &'a ScanOptions,
    warnings: Vec<String>,
    links: HashMap<(u64, u64), u64>,
    roots: Vec<PathBuf>,
}

impl Walker<'_> {
    fn dir(
        &mut self,
        path: &Path,
        md: &fs::Metadata,
        ancestors: &mut Vec<(u64, u64)>,
        depth: usize,
    ) -> Result<Dir, MasterError> {
        if depth > MAX_SCAN_DEPTH {
            return Err(MasterError::TooLarge(format!(
                "{}: nested more than {MAX_SCAN_DEPTH} directories deep",
                path.display()
            )));
        }
        let mut dir = Dir::new(meta_of(md));
        let rd = fs::read_dir(path).map_err(|e| MasterError::io("cannot list", path, e))?;
        let mut items = Vec::new();
        for ent in rd {
            let ent = ent.map_err(|e| MasterError::io("cannot list", path, e))?;
            items.push(ent.file_name());
        }
        items.sort();
        for os_name in items {
            let p = path.join(&os_name);
            let name = match os_name.to_str() {
                Some(s) => s.to_string(),
                None => {
                    let s = os_name.to_string_lossy().into_owned();
                    self.warnings.push(format!(
                        "{}: name is not valid UTF-8; recorded as '{s}'",
                        p.display()
                    ));
                    s
                }
            };
            if self.opts.exclude_hidden && name.starts_with('.') {
                continue;
            }
            if dir.entries.contains_key(&name) {
                self.warnings.push(format!(
                    "{}: name collides with another after UTF-8 conversion; skipped",
                    p.display()
                ));
                continue;
            }
            let lmd =
                fs::symlink_metadata(&p).map_err(|e| MasterError::io("cannot stat", &p, e))?;
            let mut md = lmd.clone();
            if lmd.file_type().is_symlink() {
                let target =
                    fs::read_link(&p).map_err(|e| MasterError::io("cannot read link", &p, e))?;
                let follow = if self.opts.follow_symlinks {
                    match fs::metadata(&p) {
                        Ok(m) => Some(m),
                        Err(e) => {
                            self.warnings.push(format!(
                                "{}: dangling symbolic link ({e}); recorded as a link",
                                p.display()
                            ));
                            None
                        }
                    }
                } else {
                    None
                };
                match follow {
                    Some(m) => md = m,
                    None => {
                        let t = target.to_string_lossy().into_owned();
                        dir.entries.insert(
                            name,
                            Node::Symlink(Symlink {
                                meta: meta_of(&lmd),
                                target: t,
                            }),
                        );
                        continue;
                    }
                }
            }
            let node = if md.is_dir() {
                let id = node_id(&md);
                if ancestors.contains(&id) {
                    return Err(MasterError::Invalid(format!(
                        "{}: directory loop through a symbolic link",
                        p.display()
                    )));
                }
                if lmd.file_type().is_symlink() {
                    if let Ok(c) = fs::canonicalize(&p) {
                        if !self.roots.iter().any(|r| c.starts_with(r)) {
                            self.roots.push(c);
                        }
                    }
                }
                ancestors.push(id);
                let d = self.dir(&p, &md, ancestors, depth + 1)?;
                ancestors.pop();
                Node::Dir(d)
            } else if md.is_file() {
                let size = md.len();
                if let Some(max) = self.opts.max_file_size {
                    if size > max {
                        self.warnings.push(format!(
                            "{}: {size} bytes is larger than the limit of {max}; skipped",
                            p.display()
                        ));
                        continue;
                    }
                }
                let link = if nlink(&md) > 1 {
                    let n = self.links.len() as u64;
                    Some(*self.links.entry(node_id(&md)).or_insert(n))
                } else {
                    None
                };
                Node::File(File {
                    meta: meta_of(&md),
                    source: Source::Path(p.clone()),
                    size,
                    link,
                    priority: 0,
                })
            } else if let Some(kind) = special_kind(&md) {
                if !self.opts.include_special {
                    self.warnings.push(format!(
                        "{}: special file skipped (see --include-special)",
                        p.display()
                    ));
                    continue;
                }
                Node::Special(Special {
                    meta: meta_of(&md),
                    kind,
                })
            } else {
                self.warnings
                    .push(format!("{}: unknown file type; skipped", p.display()));
                continue;
            };
            dir.entries.insert(name, node);
        }
        Ok(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_get() {
        let t0 = Time::from_unix(1000);
        let mut t = Tree::new(Meta::dir(t0));
        t.add_file("a/b/c.txt", Source::bytes(b"hi".to_vec()), Meta::file(t0))
            .unwrap();
        t.add_symlink("a/l", "b/c.txt", Meta::file(t0)).unwrap();
        assert!(t.add_dir("a/b/c.txt", Meta::dir(t0)).is_err());
        assert!(t.add_dir("a/b/c.txt/x", Meta::dir(t0)).is_err());
        assert!(t.add_dir("../x", Meta::dir(t0)).is_err());
        assert!(t.add_dir("/", Meta::dir(t0)).is_err());
        assert!(matches!(t.get("a/b/c.txt"), Some(Node::File(f)) if f.size == 2));
        assert!(matches!(t.get("/a/l"), Some(Node::Symlink(_))));
        assert!(t.get("a/x").is_none());
        t.set_times(Time::from_unix(5));
        assert_eq!(t.get("a").unwrap().meta().mtime, Time::from_unix(5));
        t.clamp_times(Time::from_unix(3));
        assert_eq!(t.root.meta.mtime, Time::from_unix(3));
    }

    #[test]
    fn sparse_reads() {
        let s = Sparse::new(100, vec![(10, vec![1, 2, 3]), (50, vec![9; 10])]).unwrap();
        let mut b = [7u8; 8];
        s.read_at(8, &mut b);
        assert_eq!(b, [0, 0, 1, 2, 3, 0, 0, 0]);
        s.read_at(55, &mut b);
        assert_eq!(b, [9, 9, 9, 9, 9, 0, 0, 0]);
        s.read_at(98, &mut b);
        assert_eq!(b, [0; 8]);
        assert!(Sparse::new(10, vec![(5, vec![1; 6])]).is_err());
        assert!(Sparse::new(10, vec![(0, vec![1; 3]), (2, vec![1])]).is_err());
    }
}
