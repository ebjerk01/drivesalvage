// SPDX-License-Identifier: GPL-3.0-or-later
//! Is the source disk part of an imported ZFS pool?
//!
//! A pool member is not "mounted", so the mount check cannot see it, yet an
//! imported pool keeps writing to it: an image taken meanwhile is inconsistent,
//! like an image of a read-write mounted filesystem. Two read-only queries answer
//! the question:
//!
//! - `lsblk -rno NAME,FSTYPE <source>` lists the source and its partitions with
//!   their filesystem signature; `zfs_member` marks a ZFS vdev label.
//! - `zpool list -vHP` lists the imported pools and their vdevs by full path;
//!   each path is resolved and `stat`ed and compared with the source, its
//!   partitions and (for a partition) its parent disk.
//!
//! Neither command writes anything. `lsblk` reads sysfs and the udev database
//! (libblkid may open a device read-only to probe it); `zpool list` asks the ZFS
//! kernel module.
//!
//! # Provenance
//!
//! Output formats from the util-linux `lsblk(8)` man page (`-r` raw output with
//! `\xNN` escapes, `-n` no headings, `-o` columns) and the OpenZFS `zpool-list(8)`
//! man page (`-H` tab-separated without headers, vdevs indented under their pool,
//! `-P` full vdev paths, `-v` vdev statistics), checked against the output of
//! util-linux and OpenZFS 2.x on our own test PC.

use serde::Serialize;

/// What the ZFS queries found for a source device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ZfsMembership {
    /// Names (as lsblk prints them) of the source or its partitions that carry a
    /// `zfs_member` signature. `None` when lsblk could not be run.
    pub signatures: Option<Vec<String>>,
    /// Imported pools that use the source, a partition of it, or the disk it is a
    /// partition of: `(pool, vdev path)`. `None` when the imported pools could not
    /// be listed (no `zpool` command, or it failed).
    pub imported: Option<Vec<(String, String)>>,
    /// Why a query could not be run, for the report.
    pub notes: Vec<String>,
}

impl ZfsMembership {
    /// Nothing ZFS-related found, with both queries answered.
    pub fn none() -> Self {
        ZfsMembership {
            signatures: Some(Vec::new()),
            imported: Some(Vec::new()),
            notes: Vec::new(),
        }
    }
}

/// Undo lsblk's `\xNN` escapes in raw (`-r`) output.
pub fn unescape_lsblk(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && b.get(i + 1) == Some(&b'x') {
            if let Some(v) = s
                .get(i + 2..i + 4)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `lsblk -rno NAME,FSTYPE` output: the names whose FSTYPE is
/// `zfs_member`.
pub fn parse_lsblk_zfs(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split(' ');
            let name = f.next()?;
            let fstype = f.next().unwrap_or("");
            (unescape_lsblk(fstype) == "zfs_member").then(|| unescape_lsblk(name))
        })
        .collect()
}

/// Parse `zpool list -vHP` output into `(pool, vdev path)` pairs, keeping only
/// vdevs given as absolute paths (leaf devices; `mirror-0`, `raidz1-0`, `logs`
/// and similar grouping rows are skipped).
pub fn parse_zpool_vdevs(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut pool: Option<String> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let indented = line.starts_with(['\t', ' ']);
        let first = line
            .split('\t')
            .map(str::trim)
            .find(|f| !f.is_empty())
            .unwrap_or("");
        // Allocation-class headings (`logs`, `cache`, ...) may start at column 0;
        // their vdevs still belong to the pool above.
        let class = matches!(first, "logs" | "cache" | "spares" | "special" | "dedup");
        if !indented && !(class && pool.is_some()) {
            pool = Some(first.to_string());
        } else if first.starts_with('/') {
            if let Some(p) = &pool {
                out.push((p.clone(), first.to_string()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsblk() {
        let t = "sda \nsda1 zfs_member\nsda9 \nsdb ext4\nmy\\x20disk zfs_member\n";
        assert_eq!(parse_lsblk_zfs(t), ["sda1", "my disk"]);
        assert_eq!(unescape_lsblk("a\\x2fb\\xZZ"), "a/b\\xZZ");
        assert!(parse_lsblk_zfs("").is_empty());
    }

    #[test]
    fn zpool() {
        // Layout of `zpool list -vHP` (OpenZFS 2.x), one single-disk pool and one
        // mirror with a log device.
        let t = "projects\t928G\t763G\t165G\t-\t-\t12%\t82%\t1.00x\tONLINE\t-\n\
                 \t/dev/disk/by-id/ata-X-part1\t932G\t763G\t165G\t-\t-\t12%\t82.2%\t-\tONLINE\t-\n\
                 tank\t1T\t1G\t1T\t-\t-\t0%\t0%\t1.00x\tONLINE\t-\n\
                 \tmirror-0\t1T\t1G\t1T\t-\t-\t0%\t0%\t-\tONLINE\t-\n\
                 \t\t/dev/sdb1\t-\t-\t-\t-\t-\t-\t-\t-\tONLINE\t-\n\
                 \t\t/dev/sdc1\t-\t-\t-\t-\t-\t-\t-\t-\tONLINE\t-\n\
                 logs\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n\
                 \t/dev/nvme0n1p3\t8G\t0\t8G\t-\t-\t0%\t0%\t-\tONLINE\t-\n";
        let v = parse_zpool_vdevs(t);
        assert_eq!(
            v,
            [
                ("projects".into(), "/dev/disk/by-id/ata-X-part1".into()),
                ("tank".into(), "/dev/sdb1".into()),
                ("tank".into(), "/dev/sdc1".into()),
                ("tank".into(), "/dev/nvme0n1p3".into()),
            ]
        );
    }
}
