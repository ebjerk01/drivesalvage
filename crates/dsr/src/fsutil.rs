// SPDX-License-Identifier: GPL-3.0-or-later
//! File-system helpers: atomic replacement, directory sync, safe relative paths,
//! the project lock.
//!
//! Provenance: original code; POSIX `rename(2)` atomicity and `fsync(2)` on a
//! directory to make a new entry durable; Linux `/proc/<pid>` to detect a stale
//! lock.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use crate::error::{io_err, Error, Result};

/// Makes the directory entries of `dir` durable (best effort where directories
/// cannot be opened).
pub fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// The temporary name used while replacing `path`.
pub fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// Where a simulated crash stops [`write_atomic_stage`] (tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashPoint {
    /// Do not crash.
    None,
    /// After half of the temporary file was written.
    MidTemp,
    /// After the temporary file was written and synced, before the rename.
    BeforeRename,
}

/// Replaces `path` with `bytes` atomically: write `path.tmp`, sync it, rename it
/// over `path`, sync the directory. A crash leaves either the old or the new
/// content at `path` (and possibly a stale `path.tmp`).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_stage(path, bytes, CrashPoint::None)
}

/// [`write_atomic`] with a simulated crash point.
pub fn write_atomic_stage(path: &Path, bytes: &[u8], crash: CrashPoint) -> Result<()> {
    let tmp = tmp_path(path);
    let ctx = || format!("cannot write {}", tmp.display());
    // Never follow a symlink or write through something that is not a file.
    if let Ok(m) = fs::symlink_metadata(&tmp) {
        if !m.file_type().is_file() {
            return Err(Error::Invalid(format!(
                "{} exists and is not a regular file",
                tmp.display()
            )));
        }
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)
        .map_err(io_err(ctx()))?;
    if crash == CrashPoint::MidTemp {
        f.write_all(&bytes[..bytes.len() / 2])
            .map_err(io_err(ctx()))?;
        return Ok(());
    }
    f.write_all(bytes).map_err(io_err(ctx()))?;
    f.sync_all().map_err(io_err(ctx()))?;
    drop(f);
    if crash == CrashPoint::BeforeRename {
        return Ok(());
    }
    fs::rename(&tmp, path).map_err(io_err(format!("cannot replace {}", path.display())))?;
    if let Some(dir) = path.parent() {
        sync_dir(dir);
    }
    Ok(())
}

/// Creates `path` (which must not exist), writes `bytes` and syncs it.
pub fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = create_new(path)?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(io_err(format!("cannot write {}", path.display())))
}

/// Creates `path`, which must not exist (not even as a dangling symlink).
pub fn create_new(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                Error::Invalid(format!(
                    "refusing to overwrite {}: it already exists",
                    path.display()
                ))
            } else {
                Error::Io {
                    context: format!("cannot create {}", path.display()),
                    source: e,
                }
            }
        })
}

/// Checks that a path from the manifest is relative, has no `..`, `.` or root
/// components, and resolves it under `root`. A manifest can therefore never point
/// the tool at a device node or a file outside the project.
pub fn project_path(root: &Path, rel: &str) -> Result<PathBuf> {
    let p = Path::new(rel);
    let ok = !rel.is_empty()
        && p.components().all(|c| matches!(c, Component::Normal(_)))
        && !rel.contains('\\');
    if !ok {
        return Err(Error::Manifest(format!(
            "path {rel:?} is not a plain relative path inside the project"
        )));
    }
    Ok(root.join(p))
}

/// Requires `path` to be a regular file (not a symlink, device or directory).
pub fn require_regular(path: &Path) -> Result<fs::Metadata> {
    let m =
        fs::symlink_metadata(path).map_err(io_err(format!("cannot stat {}", path.display())))?;
    if !m.file_type().is_file() {
        return Err(Error::Damaged(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(m)
}

/// The project's write lock: the file `LOCK` holding the owner's process id.
/// Removed on drop. A lock whose process no longer runs is stale and taken over.
#[derive(Debug)]
pub struct Lock {
    path: PathBuf,
}

impl Lock {
    /// Takes the lock of the project at `root`.
    pub fn acquire(root: &Path) -> Result<Lock> {
        let path = root.join("LOCK");
        let me = std::process::id();
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    f.write_all(format!("{me}\n").as_bytes())
                        .and_then(|()| f.sync_all())
                        .map_err(io_err(format!("cannot write {}", path.display())))?;
                    return Ok(Lock { path });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let text = fs::read_to_string(&path).unwrap_or_default();
                    let pid: Option<u32> = text.trim().parse().ok();
                    let alive = match pid {
                        Some(p) if p == me => true,
                        Some(p) => Path::new(&format!("/proc/{p}")).exists(),
                        None => false,
                    };
                    if alive {
                        return Err(Error::Locked(format!(
                            "{} is held by process {}",
                            path.display(),
                            text.trim()
                        )));
                    }
                    // Stale: its process is gone.
                    fs::remove_file(&path)
                        .map_err(io_err(format!("cannot remove stale {}", path.display())))?;
                }
                Err(e) => {
                    return Err(Error::Io {
                        context: format!("cannot create {}", path.display()),
                        source: e,
                    })
                }
            }
        }
        Err(Error::Locked(format!(
            "{} keeps reappearing",
            path.display()
        )))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_only() {
        let root = Path::new("/p");
        assert_eq!(
            project_path(root, "observations/log-0001.dsm").unwrap(),
            Path::new("/p/observations/log-0001.dsm")
        );
        for bad in ["", "/dev/sda", "../x", "a/../../b", "./a", "a\\b"] {
            assert!(project_path(root, bad).is_err(), "{bad}");
        }
    }
}
