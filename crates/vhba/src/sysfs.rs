// SPDX-License-Identifier: GPL-3.0-or-later
//! Finding the device nodes the kernel made for a vhba target, and whether a
//! node is mounted.
//!
//! Provenance: the Linux sysfs layout (Documentation/ABI: `/sys/bus/scsi/devices/
//! H:C:I:L/{block,scsi_generic,vendor,model}`), proc(5) for `/proc/self/mounts`.
//! Original code.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The nodes of one SCSI device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nodes {
    /// `/dev/srN`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block: Option<PathBuf>,
    /// `/dev/sgN`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generic: Option<PathBuf>,
}

fn only_entry(dir: &Path) -> Option<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.into_iter().next()
}

/// The sysfs directory of `H:C:I:L`.
pub fn device_dir(addr: &str) -> PathBuf {
    Path::new("/sys/bus/scsi/devices").join(addr)
}

/// The nodes of `H:C:I:L` as they are now.
pub fn nodes(addr: &str) -> Nodes {
    let d = device_dir(addr);
    let dev = |sub: &str| only_entry(&d.join(sub)).map(|n| Path::new("/dev").join(n));
    Nodes {
        block: dev("block"),
        generic: dev("scsi_generic"),
    }
}

/// Whether this process can open `p` (read-only, non-blocking: no medium
/// needed). udev sets the node's group and ACL a moment after the kernel
/// creates it.
fn openable(p: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(p)
        .is_ok()
}

/// Waits until the kernel has bound the block (`sr`) and generic (`sg`)
/// drivers and udev has made both nodes usable, or `timeout` passes.
pub fn wait_nodes(addr: &str, timeout: Duration) -> Nodes {
    let end = Instant::now() + timeout;
    loop {
        let n = nodes(addr);
        let ready = |p: &Option<PathBuf>| p.as_ref().is_some_and(|p| openable(p));
        if (ready(&n.block) && ready(&n.generic)) || Instant::now() >= end {
            return n;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until the device is gone from sysfs, or `timeout` passes.
pub fn wait_gone(addr: &str, timeout: Duration) -> bool {
    let end = Instant::now() + timeout;
    while device_dir(addr).exists() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Where `dev` is mounted, from `/proc/self/mounts` (octal escapes decoded).
pub fn mount_points(dev: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string("/proc/self/mounts") else {
        return Vec::new();
    };
    mounts_of(&text, dev)
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mounts_of(text: &str, dev: &Path) -> Vec<PathBuf> {
    let want = dev.to_string_lossy();
    text.lines()
        .filter_map(|l| {
            let mut f = l.split(' ');
            let src = unescape(f.next()?);
            let dir = unescape(f.next()?);
            (src == want).then(|| PathBuf::from(dir))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_are_found_and_unescaped() {
        let t = "/dev/sr1 /media/a\\040b iso9660 ro 0 0\n/dev/sr10 /x iso9660 ro 0 0\nbad\n";
        assert_eq!(
            mounts_of(t, Path::new("/dev/sr1")),
            vec![PathBuf::from("/media/a b")]
        );
        assert!(mounts_of(t, Path::new("/dev/sr2")).is_empty());
        assert_eq!(unescape("a\\0"), "a\\0");
    }
}
