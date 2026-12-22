// SPDX-License-Identifier: GPL-3.0-or-later
//! File handling for the offline commands (`map`, `nand`): inputs must be regular
//! files, and outputs are created new, never overwritten.
//!
//! Provenance: original code. Linux semantics from `stat(2)`, `realpath(3)` and
//! `open(2)` (`O_CREAT | O_EXCL` fails on any existing path, symlinks included).
//!
//! An input path is `stat`ed before it is opened, and anything but a regular file
//! is refused, so a device node given by mistake is never opened.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// `stat` an input and require a regular file.
pub fn regular_input(what: &str, path: &Path) -> Result<fs::Metadata, String> {
    let m =
        fs::metadata(path).map_err(|e| format!("cannot stat {what} {}: {e}", path.display()))?;
    if !m.is_file() {
        return Err(format!(
            "{what} {} is not a regular file (device paths are not accepted)",
            path.display()
        ));
    }
    Ok(m)
}

/// Read a whole regular file of at most `max` bytes.
pub fn read_regular(what: &str, path: &Path, max: u64) -> Result<Vec<u8>, String> {
    let m = regular_input(what, path)?;
    if m.len() > max {
        return Err(format!(
            "{what} {} is {} bytes, more than the {max} accepted",
            path.display(),
            m.len()
        ));
    }
    fs::read(path).map_err(|e| format!("cannot read {what} {}: {e}", path.display()))
}

/// Read a whole regular text file of at most `max` bytes.
pub fn read_regular_text(what: &str, path: &Path, max: u64) -> Result<String, String> {
    String::from_utf8(read_regular(what, path, max)?)
        .map_err(|_| format!("{what} {} is not UTF-8 text", path.display()))
}

/// Where a path that does not exist yet would be: its directory resolved, plus its
/// file name. Fails when the directory does not exist.
fn resolve_new(what: &str, path: &Path) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .ok_or_else(|| format!("{what} {} does not name a file", path.display()))?;
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let dir = fs::canonicalize(dir)
        .map_err(|e| format!("directory {} is not usable: {e}", dir.display()))?;
    Ok(dir.join(name))
}

/// Check, without changing anything, that `out` can be created: it must not resolve
/// to one of `inputs`, must not exist (not even as a dangling symlink), and its
/// directory must exist.
pub fn check_new_output(what: &str, out: &Path, inputs: &[&Path]) -> Result<(), String> {
    let same = |input: &Path| {
        format!(
            "refusing to write {what} {}: it is the same file as the input {}",
            out.display(),
            input.display()
        )
    };
    let target = resolve_new(what, out)?;
    let out_node = fs::metadata(out).ok().map(|m| (m.dev(), m.ino()));
    for &input in inputs {
        if fs::canonicalize(input).is_ok_and(|i| i == target) {
            return Err(same(input));
        }
        let in_node = fs::metadata(input).ok().map(|m| (m.dev(), m.ino()));
        if out_node.is_some() && out_node == in_node {
            return Err(same(input));
        }
    }
    match fs::symlink_metadata(out) {
        Ok(_) => Err(format!(
            "refusing to overwrite {what} {}: it already exists",
            out.display()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot check {what} {}: {e}", out.display())),
    }
}

/// Create `path`, which must not exist (`O_CREAT | O_EXCL`), write `data` and sync
/// it. If writing fails, the file this call created is removed again.
pub fn write_new(what: &str, path: &Path, data: &[u8]) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                format!(
                    "refusing to overwrite {what} {}: it already exists",
                    path.display()
                )
            } else {
                format!("cannot create {what} {}: {e}", path.display())
            }
        })?;
    if let Err(e) = f.write_all(data).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(path);
        return Err(format!("cannot write {what} {}: {e}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn inputs_must_be_regular_files() {
        let tmp = TempDir::new("files-in");
        let err = read_regular("dump", tmp.path(), 10).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
        std::fs::write(tmp.join("big"), [0u8; 11]).unwrap();
        let err = read_regular("dump", &tmp.join("big"), 10).unwrap_err();
        assert!(err.contains("more than"), "{err}");
        assert!(read_regular("dump", &tmp.join("missing"), 10).is_err());
    }

    #[test]
    fn outputs_are_never_overwritten() {
        let tmp = TempDir::new("files-out");
        let input = tmp.join("in");
        std::fs::write(&input, b"keep").unwrap();
        let out = tmp.join("out");
        check_new_output("image", &out, &[&input]).unwrap();
        // The input itself, also through `..` and through a symlink.
        let err = check_new_output("image", &input, &[&input]).unwrap_err();
        assert!(err.contains("same file"), "{err}");
        let dotted = tmp.join("sub/../in");
        std::fs::create_dir(tmp.join("sub")).unwrap();
        assert!(check_new_output("image", &dotted, &[&input])
            .unwrap_err()
            .contains("same file"));
        std::os::unix::fs::symlink(&input, tmp.join("link")).unwrap();
        assert!(check_new_output("image", &tmp.join("link"), &[&input])
            .unwrap_err()
            .contains("same file"));
        // A dangling symlink counts as existing.
        std::os::unix::fs::symlink(tmp.join("nowhere"), tmp.join("dangling")).unwrap();
        assert!(check_new_output("image", &tmp.join("dangling"), &[])
            .unwrap_err()
            .contains("already exists"));
        assert!(check_new_output("image", &tmp.join("no/dir/out"), &[])
            .unwrap_err()
            .contains("not usable"));

        write_new("image", &out, b"new").unwrap();
        let err = write_new("image", &out, b"again").unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
        assert!(write_new("image", &tmp.join("link"), b"x").is_err());
        assert_eq!(std::fs::read(&input).unwrap(), b"keep");
    }
}
