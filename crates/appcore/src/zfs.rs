// SPDX-License-Identifier: GPL-3.0-or-later
//! Is a disk (or a partition of it, or an image) a ZFS pool member? A short
//! summary for the disk pages, pointing to the ZFS recovery commands.
//!
//! Provenance: original code over `drivesalvage-zfs` (vdev labels per the
//! public ZFS On-Disk Specification) and the Linux sysfs block ABI
//! (Documentation/ABI/stable/sysfs-block: a partition is a child directory
//! of its disk with a `partition` file). Only the labels are read (at most
//! 1 MiB per device, opened read-only); nothing is sent to a device.

use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage::zfs::reader::vdev::FileSource;
pub use drivesalvage::zfs::reader::MemberSummary;

/// The pool `path` (an image file or a device node) belongs to.
pub fn member(path: &Path) -> Option<MemberSummary> {
    let mut s = FileSource::open_plain(path).ok()?;
    drivesalvage::zfs::reader::member_summary(&mut s)
}

/// The ZFS members among disk `node` (e.g. `/dev/sdb`) and its partitions,
/// found through `sys` (normally `/sys`).
pub fn disk_members(node: &Path, sys: &Path) -> Vec<(PathBuf, MemberSummary)> {
    let mut out = Vec::new();
    if let Some(m) = member(node) {
        out.push((node.to_path_buf(), m));
    }
    let Some(name) = node.file_name().and_then(|n| n.to_str()) else {
        return out;
    };
    let dir = sys.join("class/block").join(name);
    let Ok(rd) = fs::read_dir(&dir) else {
        return out;
    };
    let mut parts: Vec<String> = rd
        .flatten()
        .filter(|e| e.path().join("partition").is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(name))
        .collect();
    parts.sort();
    let devdir = node.parent().unwrap_or(Path::new("/dev"));
    for p in parts {
        let path = devdir.join(&p);
        if let Some(m) = member(&path) {
            out.push((path, m));
        }
    }
    out
}

/// One line for the disk page, with what to do next.
pub fn note(path: &Path, m: &MemberSummary) -> String {
    format!(
        "{}: {}. Recover its files with `drivesalvage zfs info {}` (add the other members of the pool).",
        path.display(),
        m.line(),
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_a_member() {
        let d = std::env::temp_dir().join(format!("ds-appcore-zfs-{}", std::process::id()));
        fs::write(&d, vec![0u8; 2 << 20]).unwrap();
        assert!(member(&d).is_none());
        assert!(disk_members(&d, Path::new("/nonexistent")).is_empty());
        let _ = fs::remove_file(&d);
    }
}
