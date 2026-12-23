// SPDX-License-Identifier: GPL-3.0-or-later
//! Copying files out of a dataset into a new folder.
//!
//! Provenance: original code. Outputs are created new (`O_CREAT|O_EXCL`)
//! unless `force`; parent folders are checked not to be symlinks; names are
//! made safe (no `/`, NUL, `.` or `..` components). Damaged files are kept
//! only when asked, with a `<name>.damage.json` sidecar listing the byte
//! ranges that hold zeros instead of data.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use drivesalvage_discfs::EntryKind;
use serde::Serialize;

use crate::dmu::ObjSet;
use crate::pool::Pool;
use crate::zpl::{read_object, FileEntry, FileStatus, Fs};
use crate::zvol::Volume;

/// How to extract.
#[derive(Debug, Clone, Default)]
pub struct ExtractOptions {
    /// Keep damaged files (bad blocks as zeros) with a sidecar.
    pub include_damaged: bool,
    /// Replace existing files.
    pub force: bool,
}

/// A file written.
#[derive(Debug, Clone, Serialize)]
pub struct Written {
    /// Path in the dataset.
    pub path: String,
    /// Bytes.
    pub bytes: u64,
    /// Data status.
    #[serde(flatten)]
    pub status: FileStatus,
}

/// Something not written.
#[derive(Debug, Clone, Serialize)]
pub struct Skipped {
    /// Path in the dataset.
    pub path: String,
    /// Why.
    pub reason: String,
}

/// The outcome.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ExtractReport {
    /// Output folder.
    pub output: String,
    /// Files written.
    pub written: Vec<Written>,
    /// Directories created.
    pub directories: u64,
    /// Symlinks created.
    pub symlinks: u64,
    /// Not written.
    pub skipped: Vec<Skipped>,
    /// Bytes written.
    pub bytes: u64,
    /// Damaged files written (with sidecars).
    pub damaged_written: u64,
}

/// A safe file name from a recorded one.
pub fn safe_name(b: &[u8]) -> std::ffi::OsString {
    let mut v: Vec<u8> = b
        .iter()
        .map(|&c| if c == b'/' || c == 0 { b'_' } else { c })
        .collect();
    if v.is_empty() || v == b"." || v == b".." {
        v.insert(0, b'_');
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(v)
    }
    #[cfg(not(unix))]
    {
        std::ffi::OsString::from(String::from_utf8_lossy(&v).into_owned())
    }
}

fn target(out: &Path, e: &FileEntry) -> PathBuf {
    let mut p = out.to_path_buf();
    for c in &e.components {
        p.push(safe_name(c));
    }
    p
}

/// Create `dir` and its parents below `out`, refusing symlinks.
fn make_dirs(out: &Path, dir: &Path) -> Result<(), String> {
    let rel = dir
        .strip_prefix(out)
        .map_err(|_| "path outside the output".to_string())?;
    let mut cur = out.to_path_buf();
    for c in rel.components() {
        cur.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("{} exists and is not a folder", cur.display())),
            Err(_) => {
                fs::create_dir(&cur).map_err(|e| format!("cannot create {}: {e}", cur.display()))?
            }
        }
    }
    Ok(())
}

fn create(path: &Path, force: bool) -> Result<File, String> {
    if force {
        if let Ok(m) = fs::symlink_metadata(path) {
            if m.is_dir() {
                return Err(format!("{} is a folder", path.display()));
            }
            fs::remove_file(path).map_err(|e| format!("cannot replace {}: {e}", path.display()))?;
        }
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!("{} already exists (use --force to replace)", path.display())
            } else {
                format!("cannot create {}: {e}", path.display())
            }
        })
}

/// Extract `entries` (from [`crate::zpl::list`]) of `fs` into `out`.
/// `progress(done, total, path)` returning false cancels.
pub fn extract(
    pool: &mut Pool,
    fs_: &Fs,
    entries: &[FileEntry],
    out: &Path,
    opts: &ExtractOptions,
    progress: &mut dyn FnMut(u64, u64, &str) -> bool,
) -> Result<ExtractReport, String> {
    match fs::symlink_metadata(out) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("{} exists and is not a folder", out.display())),
        Err(_) => {
            fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?
        }
    }
    let mut rep = ExtractReport {
        output: out.display().to_string(),
        ..Default::default()
    };
    let total = entries.iter().filter(|e| e.kind == EntryKind::File).count() as u64;
    let mut done = 0u64;
    let mut links = Vec::new();
    for e in entries {
        let path = target(out, e);
        match e.kind {
            EntryKind::Directory => match make_dirs(out, &path) {
                Ok(()) => rep.directories += 1,
                Err(r) => rep.skipped.push(Skipped {
                    path: e.path.clone(),
                    reason: r,
                }),
            },
            EntryKind::Symlink => links.push((e, path)),
            EntryKind::Other | EntryKind::Lost => rep.skipped.push(Skipped {
                path: e.path.clone(),
                reason: if e.kind == EntryKind::Lost {
                    "lost directory area".into()
                } else {
                    "special file".into()
                },
            }),
            EntryKind::File => {
                done += 1;
                if !progress(done, total, &e.path) {
                    return Err("cancelled".into());
                }
                if let FileStatus::Unknown { reason } = &e.status {
                    rep.skipped.push(Skipped {
                        path: e.path.clone(),
                        reason: format!("metadata unreadable: {reason}"),
                    });
                    continue;
                }
                if let Some(parent) = path.parent() {
                    if let Err(r) = make_dirs(out, parent) {
                        rep.skipped.push(Skipped {
                            path: e.path.clone(),
                            reason: r,
                        });
                        continue;
                    }
                }
                match write_file(pool, &fs_.os, e, &path, opts) {
                    Ok(Some(w)) => {
                        if matches!(w.status, FileStatus::Damaged { .. }) {
                            rep.damaged_written += 1;
                        }
                        rep.bytes += w.bytes;
                        rep.written.push(w);
                    }
                    Ok(None) => rep.skipped.push(Skipped {
                        path: e.path.clone(),
                        reason: "damaged (use --include-damaged to keep it with zeros in the bad ranges)".into(),
                    }),
                    Err(r) => rep.skipped.push(Skipped { path: e.path.clone(), reason: r }),
                }
            }
        }
    }
    for (e, path) in links {
        let Some(t) = &e.target else {
            rep.skipped.push(Skipped {
                path: e.path.clone(),
                reason: "symlink target unreadable".into(),
            });
            continue;
        };
        if let Some(parent) = path.parent() {
            if let Err(r) = make_dirs(out, parent) {
                rep.skipped.push(Skipped {
                    path: e.path.clone(),
                    reason: r,
                });
                continue;
            }
        }
        if opts.force && fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir()) {
            let _ = fs::remove_file(&path);
        }
        #[cfg(unix)]
        let r = std::os::unix::fs::symlink(t, &path);
        #[cfg(not(unix))]
        let r: std::io::Result<()> = Err(std::io::Error::other("symlinks need Unix"));
        match r {
            Ok(()) => rep.symlinks += 1,
            Err(x) => rep.skipped.push(Skipped {
                path: e.path.clone(),
                reason: format!("cannot create symlink: {x}"),
            }),
        }
    }
    Ok(rep)
}

/// Copy volume `vol` into `out` (a folder, created if missing) as
/// `<name>.img`, `/` and `@` in the name replaced by `_`. Holes stay holes
/// (a sparse file). A damaged volume is kept only with `include_damaged`,
/// with a `.damage.json` sidecar.
pub fn extract_volume(
    pool: &mut Pool,
    vol: &Volume,
    out: &Path,
    opts: &ExtractOptions,
) -> Result<ExtractReport, String> {
    match fs::symlink_metadata(out) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("{} exists and is not a folder", out.display())),
        Err(_) => {
            fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?
        }
    }
    let file = format!("{}.img", vol.name.replace(['/', '@'], "_"));
    let path = out.join(safe_name(file.as_bytes()));
    let e = FileEntry {
        path: file.clone(),
        components: vec![file.clone().into_bytes()],
        object: 1,
        kind: EntryKind::File,
        size: Some(vol.size),
        mode: None,
        mtime: None,
        mtime_raw: None,
        uid: None,
        gid: None,
        target: None,
        xattrs: Vec::new(),
        status: FileStatus::Unchecked,
        deleted: false,
        notes: Vec::new(),
    };
    let mut rep = ExtractReport {
        output: out.display().to_string(),
        ..Default::default()
    };
    match write_file(pool, &vol.os, &e, &path, opts)? {
        Some(w) => {
            if matches!(w.status, FileStatus::Damaged { .. }) {
                rep.damaged_written += 1;
            }
            rep.bytes += w.bytes;
            rep.written.push(w);
        }
        None => rep.skipped.push(Skipped {
            path: file,
            reason: "damaged (use --include-damaged to keep it with zeros in the bad ranges)"
                .into(),
        }),
    }
    Ok(rep)
}

fn write_file(
    pool: &mut Pool,
    os: &ObjSet,
    e: &FileEntry,
    path: &Path,
    opts: &ExtractOptions,
) -> Result<Option<Written>, String> {
    let size = e.size.unwrap_or(0);
    let mut f = create(path, opts.force)?;
    let res = read_object(pool, os, e.object, size, &mut |off, data| {
        f.seek(SeekFrom::Start(off))
            .and_then(|_| f.write_all(data))
            .map_err(|x| format!("cannot write {}: {x}", path.display()))
    });
    let status = match res {
        Ok(s) => s,
        Err(r) => {
            drop(f);
            let _ = fs::remove_file(path);
            return Err(r);
        }
    };
    if let Err(x) = f.set_len(size).and_then(|_| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(path);
        return Err(format!("cannot write {}: {x}", path.display()));
    }
    if let Some((s, ns)) = e.mtime_raw {
        let _ = f.set_modified(UNIX_EPOCH + Duration::new(s, ns.min(999_999_999) as u32));
    }
    drop(f);
    if let FileStatus::Damaged { .. } = &status {
        if !opts.include_damaged {
            let _ = fs::remove_file(path);
            return Ok(None);
        }
        let mut side = path.as_os_str().to_owned();
        side.push(".damage.json");
        let side = PathBuf::from(side);
        let body = serde_json::to_string_pretty(&serde_json::json!({
            "path": e.path,
            "size": size,
            "damage": status,
            "note": "the byte ranges listed hold zeros: their blocks could not be read with a good checksum",
        }))
        .unwrap_or_default();
        let mut sf = create(&side, opts.force)?;
        sf.write_all(body.as_bytes())
            .map_err(|x| format!("cannot write {}: {x}", side.display()))?;
    }
    Ok(Some(Written {
        path: e.path.clone(),
        bytes: size,
        status,
    }))
}
