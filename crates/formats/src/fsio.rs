// SPDX-License-Identifier: GPL-3.0-or-later
//! File safety for image conversion.
//!
//! - Inputs are `stat`ed first and must be regular files, so a device node given by
//!   mistake is never opened.
//! - An output may never be one of the inputs: not by path, not through `..` or a
//!   symlink, not as a hard link (same device and inode).
//! - An existing output is replaced only with `force`.
//! - Outputs are written to a temporary file next to the target and renamed into
//!   place only when every output is complete; on failure the temporary files are
//!   removed, so an interrupted conversion leaves no half-written image under the
//!   final name.
//!
//! Provenance: original code. Linux semantics from `stat(2)`, `realpath(3)`,
//! `open(2)` (`O_CREAT | O_EXCL`) and `rename(2)`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::error::FormatError;

/// `stat` an input and require a regular file.
pub fn regular_input(path: &Path) -> Result<fs::Metadata, FormatError> {
    let m = fs::metadata(path).map_err(|e| FormatError::io("cannot stat", path, e))?;
    if !m.is_file() {
        return Err(FormatError::Refused(format!(
            "{} is not a regular file (device paths are not accepted)",
            path.display()
        )));
    }
    Ok(m)
}

/// Reads a regular text file of at most `max` bytes.
pub fn read_text(path: &Path, max: u64) -> Result<String, FormatError> {
    let m = regular_input(path)?;
    if m.len() > max {
        return Err(FormatError::Refused(format!(
            "{} is {} bytes, more than the {max} accepted for a control file",
            path.display(),
            m.len()
        )));
    }
    let bytes = fs::read(path).map_err(|e| FormatError::io("cannot read", path, e))?;
    // Control files are ASCII in practice; Latin-1 names are kept byte for byte.
    Ok(match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => e.into_bytes().iter().map(|&b| b as char).collect(),
    })
}

#[cfg(unix)]
fn node(m: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn node(_: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Where `path` would be: its directory resolved, plus its file name.
fn resolve(path: &Path) -> Result<PathBuf, FormatError> {
    let name = path
        .file_name()
        .ok_or_else(|| FormatError::Refused(format!("{} does not name a file", path.display())))?;
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let dir =
        fs::canonicalize(dir).map_err(|e| FormatError::io("directory not usable:", dir, e))?;
    Ok(dir.join(name))
}

/// Checks, without changing anything, that every output may be written: none is
/// an input (or the same file as one), none is listed twice, none exists unless
/// `force` (and then it must be a regular file), and each directory exists.
pub fn check_outputs(
    outputs: &[PathBuf],
    inputs: &[PathBuf],
    force: bool,
) -> Result<(), FormatError> {
    let mut seen: Vec<PathBuf> = Vec::new();
    for out in outputs {
        let target = resolve(out)?;
        if seen.contains(&target) {
            return Err(FormatError::Refused(format!(
                "output {} is named twice",
                out.display()
            )));
        }
        seen.push(target.clone());
        let out_node = fs::metadata(out).ok().as_ref().and_then(node);
        for input in inputs {
            let same_path = fs::canonicalize(input).is_ok_and(|i| i == target);
            let in_node = fs::metadata(input).ok().as_ref().and_then(node);
            if same_path || (out_node.is_some() && out_node == in_node) {
                return Err(FormatError::Refused(format!(
                    "output {} is the input {}; inputs are never written",
                    out.display(),
                    input.display()
                )));
            }
        }
        match fs::symlink_metadata(out) {
            Ok(m) => {
                if !force {
                    return Err(FormatError::Refused(format!(
                        "{} already exists (use --force to replace it)",
                        out.display()
                    )));
                }
                if !m.is_file() {
                    return Err(FormatError::Refused(format!(
                        "{} exists and is not a regular file; not replaced",
                        out.display()
                    )));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(FormatError::io("cannot check", out, e)),
        }
    }
    Ok(())
}

/// A set of outputs written to temporary files and renamed into place together.
pub struct Outputs {
    items: Vec<(PathBuf, PathBuf)>,
    force: bool,
    committed: bool,
}

impl Outputs {
    /// An empty set. `force` allows replacing existing files at commit.
    pub fn new(force: bool) -> Outputs {
        Outputs {
            items: Vec::new(),
            force,
            committed: false,
        }
    }

    /// Creates the temporary file for `target`.
    pub fn create(&mut self, target: &Path) -> Result<BufWriter<File>, FormatError> {
        let name = target
            .file_name()
            .ok_or_else(|| FormatError::Refused(format!("{} names no file", target.display())))?;
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(name);
        tmp_name.push(format!(".dspart-{}", std::process::id()));
        let tmp = target.with_file_name(tmp_name);
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| FormatError::io("cannot create", &tmp, e))?;
        self.items.push((target.to_path_buf(), tmp));
        Ok(BufWriter::with_capacity(1 << 20, f))
    }

    /// Flushes and syncs a writer from [`Outputs::create`].
    pub fn finish(w: BufWriter<File>, target: &Path) -> Result<(), FormatError> {
        let f = w
            .into_inner()
            .map_err(|e| FormatError::io("cannot write", target, e.into_error()))?;
        f.sync_all()
            .map_err(|e| FormatError::io("cannot sync", target, e))
    }

    /// Renames every temporary file into place. Without `force`, a target that
    /// appeared meanwhile is not replaced.
    pub fn commit(mut self) -> Result<(), FormatError> {
        for (target, tmp) in &self.items {
            if !self.force && fs::symlink_metadata(target).is_ok() {
                return Err(FormatError::Refused(format!(
                    "{} appeared during the conversion; not replaced",
                    target.display()
                )));
            }
            fs::rename(tmp, target)
                .map_err(|e| FormatError::io("cannot rename into", target, e))?;
        }
        self.committed = true;
        Ok(())
    }
}

impl Drop for Outputs {
    fn drop(&mut self) {
        if !self.committed {
            for (_, tmp) in &self.items {
                let _ = fs::remove_file(tmp);
            }
        }
    }
}

/// Writes `data` to `w`.
pub(crate) fn write_all(w: &mut impl Write, data: &[u8], target: &Path) -> Result<(), FormatError> {
    w.write_all(data)
        .map_err(|e| FormatError::io("cannot write", target, e))
}
