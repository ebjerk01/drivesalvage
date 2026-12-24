// SPDX-License-Identifier: GPL-3.0-or-later
//! Safe extraction of archive members into a folder.
//!
//! - Paths: absolute paths and `..` components are refused, never
//!   rewritten; every parent folder is created by us or must be a real
//!   folder (a symlink as a parent is refused), so nothing is written
//!   outside the output folder.
//! - Symlinks are created only when their target, resolved from where the
//!   link is, stays inside the output folder; absolute targets are refused.
//! - Device nodes, FIFOs and sockets are never created.
//! - Files are written to a new temporary file in the output folder and
//!   renamed into place; an existing file is replaced only with `force`
//!   (and only a regular file or symlink), or when this run wrote it (a
//!   later copy of the same member in the archive).
//! - Damaged files are written only with `include_damaged`: missing bytes
//!   are zeros and `<name>.damage.json` lists them.
//! - Total output is capped (`max_output`) against decompression bombs.
//!
//! Provenance: original code. File creation semantics from POSIX `open(2)`
//! (`O_CREAT | O_EXCL`), `rename(2)`, `symlink(2)` and `link(2)`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::{Kind, Member, Progress, Range, Sink, Status};

/// What to extract and how.
#[derive(Debug, Clone)]
pub struct ExtractOptions {
    /// Also write damaged files (holes as zeros, plus a sidecar).
    pub include_damaged: bool,
    /// Replace existing regular files and symlinks.
    pub force: bool,
    /// Only members whose path starts with this.
    pub prefix: Option<String>,
    /// Bytes written in all, at most.
    pub max_output: u64,
    /// Set modification times.
    pub set_times: bool,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        ExtractOptions {
            include_damaged: false,
            force: false,
            prefix: None,
            max_output: crate::Limits::default().max_output,
            set_times: true,
        }
    }
}

/// One file (or link) written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Written {
    /// Path in the archive.
    pub path: String,
    /// Where it was written.
    pub output: String,
    /// What.
    pub kind: Kind,
    /// Bytes written.
    pub bytes: u64,
    /// Damaged (missing bytes are zeros; see the sidecar).
    pub damaged: bool,
    /// Missing bytes.
    pub damaged_bytes: u64,
}

/// A member not written, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotWritten {
    /// Path in the archive.
    pub path: String,
    /// Why.
    pub reason: String,
}

/// Outcome of an extraction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExtractReport {
    /// The output folder.
    pub output: String,
    /// Files and links written.
    pub written: Vec<Written>,
    /// Folders created or already present.
    pub directories: u64,
    /// Members deliberately not written.
    pub skipped: Vec<NotWritten>,
    /// Members that failed.
    pub errors: Vec<NotWritten>,
    /// Bytes written (sidecars not counted).
    pub bytes_written: u64,
    /// The output limit stopped the extraction.
    pub limited: bool,
}

#[derive(Serialize)]
struct Sidecar<'a> {
    path: &'a str,
    size: u64,
    status: Status,
    damaged: &'a [Range],
    damaged_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    checksum_ok: Option<bool>,
    notes: &'a [String],
    note: &'static str,
}

struct Cur {
    path: String,
    tmp: PathBuf,
    file: File,
    bytes: u64,
}

/// A [`Sink`] that writes members into a folder.
pub struct Extractor {
    root: PathBuf,
    opts: ExtractOptions,
    cur: Option<Cur>,
    rep: ExtractReport,
    /// Archive path -> output path, of files written in this run.
    done: HashMap<String, PathBuf>,
    ours: HashSet<PathBuf>,
    seq: u64,
    stop: bool,
}

/// Why a path cannot be used.
pub fn safe_relative(path: &str) -> Result<PathBuf, String> {
    if path.starts_with('/') || path.starts_with('\\') {
        return Err("absolute path (refused)".into());
    }
    let b = path.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return Err("absolute path with a drive letter (refused)".into());
    }
    let mut out = PathBuf::new();
    for c in path.split(['/', '\\']) {
        if c == ".." {
            return Err("path with '..' (refused: it could leave the output folder)".into());
        }
    }
    for c in path.split('/') {
        if c.is_empty() || c == "." {
            continue;
        }
        if c.len() > 255 {
            return Err("a path component longer than 255 bytes".into());
        }
        if c.contains('\0') {
            return Err("a NUL in the path".into());
        }
        let p = Path::new(c);
        if p.components().count() != 1
            || !matches!(p.components().next(), Some(Component::Normal(_)))
        {
            return Err(format!("unusable path component {c:?}"));
        }
        out.push(c);
    }
    if out.as_os_str().is_empty() {
        return Err("empty path".into());
    }
    Ok(out)
}

/// Whether a symlink at `link` (relative) pointing to `target` stays inside
/// the output folder.
pub fn symlink_inside(link: &Path, target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') || target.starts_with('\\') {
        return false;
    }
    let b = target.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        return false;
    }
    let mut depth: Vec<String> = link
        .parent()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    for c in target.split(['/', '\\']) {
        match c {
            "" | "." => {}
            ".." => {
                if depth.pop().is_none() {
                    return false;
                }
            }
            x => depth.push(x.to_string()),
        }
    }
    true
}

/// The key a member path is remembered under (hard link targets).
fn norm(p: &str) -> String {
    let p = p.trim_end_matches('/');
    let mut s = p;
    while let Some(r) = s.strip_prefix("./") {
        s = r;
    }
    s.trim_start_matches('/').to_string()
}

fn exists(p: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(p).ok()
}

impl Extractor {
    /// Extract into `root` (created if missing; an existing folder is used).
    pub fn new(root: &Path, opts: ExtractOptions) -> Result<Extractor, String> {
        match exists(root) {
            Some(m) if m.file_type().is_symlink() => {
                // The user named it: follow it, but only to a folder.
                if !root.is_dir() {
                    return Err(format!("{} is not a folder", root.display()));
                }
            }
            Some(m) if !m.is_dir() => return Err(format!("{} is not a folder", root.display())),
            Some(_) => {}
            None => fs::create_dir_all(root)
                .map_err(|e| format!("cannot create {}: {e}", root.display()))?,
        }
        Ok(Extractor {
            root: root.to_path_buf(),
            rep: ExtractReport {
                output: root.display().to_string(),
                ..ExtractReport::default()
            },
            opts,
            cur: None,
            done: HashMap::new(),
            ours: HashSet::new(),
            seq: 0,
            stop: false,
        })
    }

    /// The outcome so far; removes a leftover temporary file.
    pub fn finish(mut self) -> ExtractReport {
        if let Some(c) = self.cur.take() {
            drop(c.file);
            let _ = fs::remove_file(&c.tmp);
        }
        self.rep
    }

    fn skip(&mut self, path: &str, reason: impl Into<String>) {
        self.rep.skipped.push(NotWritten {
            path: path.into(),
            reason: reason.into(),
        });
    }

    fn error(&mut self, path: &str, reason: impl Into<String>) {
        self.rep.errors.push(NotWritten {
            path: path.into(),
            reason: reason.into(),
        });
    }

    /// Create the parent folders of `rel` safely.
    fn parents(&mut self, rel: &Path) -> Result<PathBuf, String> {
        let mut p = self.root.clone();
        let comps: Vec<_> = rel.components().collect();
        for c in &comps[..comps.len().saturating_sub(1)] {
            p.push(c);
            match exists(&p) {
                None => {
                    fs::create_dir(&p)
                        .map_err(|e| format!("cannot create {}: {e}", p.display()))?;
                    self.rep.directories += 1;
                }
                Some(m) if m.file_type().is_symlink() => {
                    return Err(format!(
                        "{} is a symlink (refused as a parent folder)",
                        p.display()
                    ))
                }
                Some(m) if !m.is_dir() => return Err(format!("{} is not a folder", p.display())),
                Some(_) => {}
            }
        }
        Ok(self.root.join(rel))
    }

    /// Make room at `target`: Ok(true) free, Ok(false) skip (reason recorded).
    fn room(&mut self, path: &str, target: &Path) -> Result<bool, String> {
        let Some(m) = exists(target) else {
            return Ok(true);
        };
        let ours = self.ours.contains(target);
        if !(self.opts.force || ours) {
            self.skip(
                path,
                format!("{} exists (use --force to replace)", target.display()),
            );
            return Ok(false);
        }
        if m.is_dir() {
            self.skip(path, format!("{} exists and is a folder", target.display()));
            return Ok(false);
        }
        if !(m.is_file() || m.file_type().is_symlink()) {
            self.skip(
                path,
                format!("{} exists and is not a regular file", target.display()),
            );
            return Ok(false);
        }
        fs::remove_file(target).map_err(|e| format!("cannot replace {}: {e}", target.display()))?;
        Ok(true)
    }

    fn wanted(&self, path: &str) -> bool {
        match &self.opts.prefix {
            Some(p) => {
                let p = p.trim_end_matches('/');
                path == p || path.starts_with(&format!("{p}/")) || p.is_empty()
            }
            None => true,
        }
    }

    fn sidecar(&mut self, target: &Path, m: &Member) {
        let mut name = target.as_os_str().to_owned();
        name.push(".damage.json");
        let sc = PathBuf::from(name);
        let body = Sidecar {
            path: &m.path,
            size: m.size,
            status: m.status,
            damaged: &m.damaged,
            damaged_bytes: m.damaged_bytes(),
            checksum_ok: m.checksum_ok,
            notes: &m.notes,
            note: "the damaged byte ranges of the file are zeros in the extracted copy",
        };
        let text = serde_json::to_string_pretty(&body).unwrap_or_default();
        if exists(&sc).is_some() && (self.opts.force || self.ours.contains(&sc)) {
            let _ = fs::remove_file(&sc);
        }
        match OpenOptions::new().write(true).create_new(true).open(&sc) {
            Ok(mut f) => {
                let _ = f.write_all(text.as_bytes());
                self.ours.insert(sc);
            }
            Err(e) => {
                let p = m.path.clone();
                self.error(&p, format!("cannot write {}: {e}", sc.display()));
            }
        }
    }

    fn place_file(&mut self, c: Cur, m: &Member) {
        let Cur {
            path,
            tmp,
            file,
            bytes,
        } = c;
        let damaged = m.status != Status::Intact;
        let keep = match m.status {
            Status::Intact => true,
            Status::Damaged => self.opts.include_damaged,
            _ => false,
        };
        let finish = || -> Result<(), String> {
            file.set_len(m.size).map_err(|e| e.to_string())?;
            if self.opts.set_times {
                if let Some(t) = m.mtime.and_then(to_systime) {
                    let _ = file.set_modified(t);
                }
            }
            file.sync_data().ok();
            Ok(())
        };
        if !keep {
            drop(file);
            let _ = fs::remove_file(&tmp);
            let why = match m.status {
                Status::Damaged => format!(
                    "damaged: {} of {} bytes missing (use --include-damaged)",
                    m.damaged_bytes(),
                    m.size
                ),
                Status::Lost => "lost: no byte of its data was recovered".into(),
                Status::Unsupported => unsupported(m),
                Status::Encrypted => "encrypted (never decrypted)".into(),
                s => s.name().to_string(),
            };
            self.skip(&path, why);
            return;
        }
        if let Err(e) = finish() {
            drop(file);
            let _ = fs::remove_file(&tmp);
            self.error(&path, format!("cannot finish the file: {e}"));
            return;
        }
        drop(file);
        let rel = match safe_relative(&path) {
            Ok(r) => r,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                self.skip(&path, e);
                return;
            }
        };
        let target = match self.parents(&rel) {
            Ok(t) => t,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                self.error(&path, e);
                return;
            }
        };
        match self.room(&path, &target) {
            Ok(true) => {}
            Ok(false) => {
                let _ = fs::remove_file(&tmp);
                return;
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                self.error(&path, e);
                return;
            }
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            self.error(&path, format!("cannot move into place: {e}"));
            return;
        }
        set_mode(&target, m.mode);
        self.ours.insert(target.clone());
        self.done.insert(norm(&path), target.clone());
        if damaged {
            self.sidecar(&target, m);
        }
        self.rep.written.push(Written {
            path,
            output: target.display().to_string(),
            kind: Kind::File,
            bytes,
            damaged,
            damaged_bytes: m.damaged_bytes(),
        });
    }

    fn link(&mut self, m: &Member) {
        let rel = match safe_relative(&m.path) {
            Ok(r) => r,
            Err(e) => return self.skip(&m.path, e),
        };
        let Some(target) = m.link.clone() else {
            return self.skip(&m.path, "link without a target");
        };
        if m.status == Status::Lost {
            return self.skip(&m.path, "lost: its target is unreadable");
        }
        let out = match self.parents(&rel) {
            Ok(t) => t,
            Err(e) => return self.error(&m.path, e),
        };
        if m.kind == Kind::Symlink {
            if !symlink_inside(&rel, &target) {
                return self.skip(
                    &m.path,
                    format!(
                        "symlink to {target:?} would point outside the output folder (not created)"
                    ),
                );
            }
            match self.room(&m.path, &out) {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => return self.error(&m.path, e),
            }
            #[cfg(unix)]
            {
                if let Err(e) = std::os::unix::fs::symlink(&target, &out) {
                    return self.error(&m.path, format!("cannot create the symlink: {e}"));
                }
            }
            #[cfg(not(unix))]
            {
                return self.skip(&m.path, "symlinks are created on Unix only");
            }
        } else {
            let Some(src) = self.done.get(&norm(&target)).cloned() else {
                return self.skip(
                    &m.path,
                    format!("hard link to {target:?}, which was not extracted"),
                );
            };
            match self.room(&m.path, &out) {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => return self.error(&m.path, e),
            }
            if fs::hard_link(&src, &out).is_err() {
                if let Err(e) = fs::copy(&src, &out) {
                    return self.error(&m.path, format!("cannot link or copy: {e}"));
                }
            }
            self.done.insert(norm(&m.path), out.clone());
        }
        self.ours.insert(out.clone());
        self.rep.written.push(Written {
            path: m.path.clone(),
            output: out.display().to_string(),
            kind: m.kind,
            bytes: 0,
            damaged: false,
            damaged_bytes: 0,
        });
    }
}

/// Why an unsupported member is not written.
fn unsupported(m: &Member) -> String {
    match &m.method {
        Some(x) => format!("not supported: {x}"),
        None => "compression method not supported".into(),
    }
}

fn to_systime(t: i64) -> Option<std::time::SystemTime> {
    use std::time::{Duration, UNIX_EPOCH};
    if t >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(t as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(t.unsigned_abs()))
    }
}

#[cfg(unix)]
fn set_mode(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    // Permission bits only (no setuid, setgid or sticky); keep it
    // readable and writable by its owner.
    let m = (mode & 0o777) | 0o600;
    let _ = fs::set_permissions(p, fs::Permissions::from_mode(m));
}

#[cfg(not(unix))]
fn set_mode(_p: &Path, _mode: u32) {}

impl Sink for Extractor {
    fn begin(&mut self, m: &Member) -> bool {
        if self.stop || !self.wanted(&m.path) {
            return false;
        }
        if let Some(c) = self.cur.take() {
            // A member that never ended: drop it.
            drop(c.file);
            let _ = fs::remove_file(&c.tmp);
        }
        match m.kind {
            Kind::Dir => {
                match safe_relative(&m.path) {
                    Ok(rel) => {
                        let rel = rel.join("x");
                        if let Err(e) = self.parents(&rel) {
                            self.error(&m.path, e);
                        }
                    }
                    Err(e) => self.skip(&m.path, e),
                }
                false
            }
            Kind::File => {
                if matches!(m.status, Status::Encrypted | Status::Unsupported) {
                    return false;
                }
                if let Err(e) = safe_relative(&m.path) {
                    self.skip(&m.path, e);
                    return false;
                }
                self.seq += 1;
                let tmp = self.root.join(format!(
                    ".dsunpack-{}-{}.part",
                    std::process::id(),
                    self.seq
                ));
                match OpenOptions::new().write(true).create_new(true).open(&tmp) {
                    Ok(file) => {
                        self.cur = Some(Cur {
                            path: m.path.clone(),
                            tmp,
                            file,
                            bytes: 0,
                        });
                        true
                    }
                    Err(e) => {
                        self.error(&m.path, format!("cannot create {}: {e}", tmp.display()));
                        false
                    }
                }
            }
            _ => false,
        }
    }

    fn data(&mut self, off: u64, bytes: &[u8]) -> Result<(), String> {
        let Some(c) = self.cur.as_mut() else {
            return Ok(());
        };
        if self.rep.bytes_written + bytes.len() as u64 > self.opts.max_output {
            self.rep.limited = true;
            self.stop = true;
            return Err(format!(
                "the output limit of {} bytes was reached (raise --max-output)",
                self.opts.max_output
            ));
        }
        c.file
            .seek(SeekFrom::Start(off))
            .and_then(|_| c.file.write_all(bytes))
            .map_err(|e| format!("cannot write {}: {e}", c.tmp.display()))?;
        c.bytes += bytes.len() as u64;
        self.rep.bytes_written += bytes.len() as u64;
        Ok(())
    }

    fn end(&mut self, m: &Member) {
        if !self.wanted(&m.path) {
            return;
        }
        match m.kind {
            Kind::File => {
                if let Some(c) = self.cur.take() {
                    if c.path == m.path {
                        self.place_file(c, m);
                        return;
                    }
                    drop(c.file);
                    let _ = fs::remove_file(&c.tmp);
                }
                match m.status {
                    Status::Encrypted => self.skip(&m.path, "encrypted (never decrypted)"),
                    Status::Unsupported => self.skip(&m.path, unsupported(m)),
                    Status::Lost => self.skip(&m.path, "lost: no byte of its data was recovered"),
                    _ => {}
                }
            }
            Kind::Symlink | Kind::Hardlink => {
                if !self.stop {
                    self.link(m)
                }
            }
            Kind::Dir => {}
            Kind::CharDevice | Kind::BlockDevice => {
                self.skip(&m.path, "device node (never created)")
            }
            Kind::Fifo => self.skip(&m.path, "FIFO (not created)"),
            Kind::Socket => self.skip(&m.path, "socket (not created)"),
            Kind::VolumeLabel => self.skip(&m.path, "tape volume label (not a file)"),
            Kind::Other => self.skip(&m.path, "unknown member type (not created)"),
        }
    }

    fn amend(&mut self, m: &Member) {
        if let Some(target) = self.done.get(&norm(&m.path)).cloned() {
            if let Some(w) = self.rep.written.iter_mut().rev().find(|w| w.path == m.path) {
                w.damaged = true;
            }
            self.sidecar(&target, m);
        }
    }

    fn cancelled(&self) -> bool {
        self.stop
    }

    fn progress(&mut self, _p: Progress) {}
}
