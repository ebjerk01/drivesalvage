// SPDX-License-Identifier: GPL-3.0-or-later
//! The system facts `write-image` checks before it writes: what the target
//! disk is (sysfs), who uses it (mounts, swap, holders, signatures, ZFS) and
//! which disks hold the running system and the image. Nothing here opens a
//! device.
//!
//! Provenance: Linux sysfs ABI (`Documentation/ABI/stable/sysfs-block`:
//! `dev`, `size`, `ro`, `removable`, `partition`, `holders/`,
//! `queue/logical_block_size`; `device/vendor`, `device/model`,
//! `device/vpd_pg80` from the SCSI disk class), `proc(5)` (`/proc/swaps`,
//! `/proc/self/mountinfo`), the udev database format (`E:KEY=value` lines in
//! `/run/udev/data/bMAJ:MIN`, `ID_SERIAL_SHORT`), SPC-4 7.8.15 (Unit Serial
//! Number VPD page: 4-byte header, then the serial in ASCII), `lsblk(8)`.
//! Original code; the ZFS, mount and backing-disk queries are
//! `drivesalvage-image`'s.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use drivesalvage_image::safety::{parse_dev, MountEntry, NodeInfo};
use drivesalvage_image::zfs::{unescape_lsblk, ZfsMembership};
use drivesalvage_image::{LinuxProbe, Probe};

/// A partition of the target disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    /// Kernel name (`sdb1`).
    pub name: String,
    pub rdev: u64,
}

/// What sysfs says about a block device.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiskFacts {
    /// Kernel name (`sdb`, `sdb1`, `mmcblk0`).
    pub name: String,
    pub rdev: u64,
    /// The disk this node is a partition of, if it is one.
    pub partition_of: Option<String>,
    /// Backed by hardware (`device` link present): not loop, dm, md, zram.
    pub has_device: bool,
    pub removable: bool,
    /// Attached through USB (the sysfs path runs through a USB device).
    pub usb: bool,
    pub read_only: bool,
    pub vendor: String,
    pub model: String,
    pub serial: Option<String>,
    pub size_bytes: u64,
    pub logical_block_size: u32,
    pub partitions: Vec<Partition>,
    /// `holder <- user` pairs from `holders/` of the disk and its partitions.
    pub holders: Vec<String>,
}

/// The facts the checks need. [`LinuxSystem`] reads them from the running
/// system; tests supply fakes. No method may open a device.
pub trait SystemProbe {
    /// `stat(2)`, following symlinks.
    fn stat(&self, path: &Path) -> io::Result<NodeInfo>;
    /// sysfs facts of block device `rdev`.
    fn disk(&self, rdev: u64) -> io::Result<DiskFacts>;
    /// Mounted filesystems.
    fn mounts(&self) -> io::Result<Vec<MountEntry>>;
    /// Device numbers of active swap block devices.
    fn swaps(&self) -> io::Result<Vec<u64>>;
    /// `(name, fstype)` of the disk at `path` and its partitions, as lsblk sees
    /// them (empty fstype for none).
    fn signatures(&self, path: &Path) -> io::Result<Vec<(String, String)>>;
    /// Imported ZFS pools on the disk or its partitions.
    fn zfs(&self, path: &Path, rdev: u64) -> ZfsMembership;
    /// The whole disks that hold the filesystem with device number `dev`.
    fn backing_disks(&self, dev: u64) -> io::Result<BTreeSet<u64>>;
}

/// The running system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxSystem {
    pub inner: LinuxProbe,
    /// udev database directory, normally `/run/udev/data`.
    pub udev_data: PathBuf,
    /// Normally `/proc/swaps`.
    pub proc_swaps: PathBuf,
}

impl Default for LinuxSystem {
    fn default() -> Self {
        LinuxSystem {
            inner: LinuxProbe::default(),
            udev_data: PathBuf::from("/run/udev/data"),
            proc_swaps: PathBuf::from("/proc/swaps"),
        }
    }
}

fn read_trim(p: &Path) -> Option<String> {
    fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn bad(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// The serial number in a Unit Serial Number VPD page (SPC-4 7.8.15).
pub fn vpd80_serial(page: &[u8]) -> Option<String> {
    if page.len() < 4 || page[1] != 0x80 {
        return None;
    }
    let n = usize::from(u16::from_be_bytes([page[2], page[3]]));
    let body = page.get(4..4 + n.min(page.len() - 4))?;
    let s: String = body
        .iter()
        .filter(|b| b.is_ascii_graphic() || **b == b' ')
        .map(|&b| char::from(b))
        .collect();
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// `ID_SERIAL_SHORT` from a udev database record.
pub fn udev_serial(record: &str) -> Option<String> {
    record
        .lines()
        .find_map(|l| l.strip_prefix("E:ID_SERIAL_SHORT="))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Device numbers of the block devices listed in `/proc/swaps` text, through
/// `stat`.
pub fn parse_swaps(text: &str) -> Vec<PathBuf> {
    text.lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next())
        .map(|p| PathBuf::from(p.replace("\\040", " ")))
        .collect()
}

impl SystemProbe for LinuxSystem {
    fn stat(&self, path: &Path) -> io::Result<NodeInfo> {
        self.inner.stat(path)
    }

    fn disk(&self, rdev: u64) -> io::Result<DiskFacts> {
        let link = self.inner.sysfs.join("dev/block").join(format!(
            "{}:{}",
            drivesalvage_image::safety::dev_major(rdev),
            drivesalvage_image::safety::dev_minor(rdev)
        ));
        let dir = fs::canonicalize(&link)
            .map_err(|e| bad(format!("no sysfs entry {}: {e}", link.display())))?;
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let is_part = dir.join("partition").exists();
        let partition_of = if is_part {
            dir.parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
        } else {
            None
        };
        let disk_dir = if is_part {
            dir.parent().map_or_else(|| dir.clone(), Path::to_path_buf)
        } else {
            dir.clone()
        };
        let flag = |f: &str| read_trim(&dir.join(f)).is_some_and(|v| v == "1");
        let dev = disk_dir.join("device");
        let serial = fs::read_to_string(self.udev_data.join(format!(
            "b{}:{}",
            drivesalvage_image::safety::dev_major(rdev),
            drivesalvage_image::safety::dev_minor(rdev)
        )))
        .ok()
        .and_then(|r| udev_serial(&r))
        .or_else(|| read_trim(&dev.join("serial")))
        .or_else(|| {
            fs::read(dev.join("vpd_pg80"))
                .ok()
                .and_then(|p| vpd80_serial(&p))
        });
        let sectors: u64 = read_trim(&dir.join("size"))
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| bad(format!("no size in {}", dir.display())))?;
        let logical_block_size = read_trim(&disk_dir.join("queue/logical_block_size"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(512);
        let mut partitions = Vec::new();
        let mut holders = Vec::new();
        let mut add_holders = |d: &Path, who: &str| {
            for e in fs::read_dir(d.join("holders"))
                .into_iter()
                .flatten()
                .flatten()
            {
                holders.push(format!(
                    "{who} is used by {}",
                    e.file_name().to_string_lossy()
                ));
            }
        };
        add_holders(&dir, &name);
        if !is_part {
            for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.join("partition").exists() {
                    let pname = e.file_name().to_string_lossy().into_owned();
                    if let Some(r) = read_trim(&p.join("dev")).and_then(|s| parse_dev(&s)) {
                        partitions.push(Partition {
                            name: pname.clone(),
                            rdev: r,
                        });
                    }
                    add_holders(&p, &pname);
                }
            }
            partitions.sort_by(|a, b| a.name.cmp(&b.name));
        }
        Ok(DiskFacts {
            name,
            rdev,
            partition_of,
            has_device: dev.exists(),
            removable: read_trim(&disk_dir.join("removable")).is_some_and(|v| v == "1"),
            usb: disk_dir.to_string_lossy().contains("/usb"),
            read_only: flag("ro"),
            vendor: read_trim(&dev.join("vendor")).unwrap_or_default(),
            model: read_trim(&dev.join("model")).unwrap_or_default(),
            serial,
            size_bytes: sectors.saturating_mul(512),
            logical_block_size,
            partitions,
            holders,
        })
    }

    fn mounts(&self) -> io::Result<Vec<MountEntry>> {
        self.inner.mounts()
    }

    fn swaps(&self) -> io::Result<Vec<u64>> {
        let text = fs::read_to_string(&self.proc_swaps)?;
        Ok(parse_swaps(&text)
            .iter()
            .filter_map(|p| self.inner.stat(p).ok())
            .filter(|n| n.kind == drivesalvage_image::safety::NodeKind::BlockDevice)
            .map(|n| n.rdev)
            .collect())
    }

    fn signatures(&self, path: &Path) -> io::Result<Vec<(String, String)>> {
        let o = Command::new("lsblk")
            .args(["-rno", "NAME,FSTYPE", "--"])
            .arg(path)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()?;
        if !o.status.success() {
            return Err(bad(format!(
                "lsblk failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| {
                let mut f = l.split(' ');
                let name = unescape_lsblk(f.next()?);
                let fstype = f.next().map(unescape_lsblk).unwrap_or_default();
                Some((name, fstype))
            })
            .collect())
    }

    fn zfs(&self, path: &Path, rdev: u64) -> ZfsMembership {
        self.inner.zfs_membership(path, rdev)
    }

    fn backing_disks(&self, dev: u64) -> io::Result<BTreeSet<u64>> {
        self.inner.backing_disks(dev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_sources() {
        let mut p = vec![0x00, 0x80, 0x00, 0x08];
        p.extend_from_slice(b"  AB1234");
        assert_eq!(vpd80_serial(&p).as_deref(), Some("AB1234"));
        assert_eq!(vpd80_serial(&[0, 0x83, 0, 0]), None);
        assert_eq!(vpd80_serial(&[0, 0x80, 0, 4, b' ', 0, b' ', b' ']), None);
        // Truncated: the length says more than there is.
        assert_eq!(vpd80_serial(&[0, 0x80, 0, 9, b'X']).as_deref(), Some("X"));
        let rec = "S:disk/by-id/usb-X\nE:ID_MODEL=Stick\nE:ID_SERIAL_SHORT=0123ABC\n";
        assert_eq!(udev_serial(rec).as_deref(), Some("0123ABC"));
        assert_eq!(udev_serial("E:ID_SERIAL_SHORT=\n"), None);
    }

    #[test]
    fn swaps_list() {
        let t = "Filename\tType\tSize\tUsed\tPriority\n/dev/sdb2 partition 1 0 -2\n/swap\\040file file 1 0 -3\n";
        assert_eq!(
            parse_swaps(t),
            [PathBuf::from("/dev/sdb2"), PathBuf::from("/swap file")]
        );
        assert!(parse_swaps("").is_empty());
    }
}
