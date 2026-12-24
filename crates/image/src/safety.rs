// SPDX-License-Identifier: GPL-3.0-or-later
//! Safety pre-checks for an [`ImagePlan`]. Nothing here opens a device. The only
//! programs run are the read-only queries `lsblk` and `zpool list` (see
//! [`crate::zfs`]), and only when the source is a block device.
//!
//! # Provenance
//!
//! - GNU ddrescue manual, version 1.30 (1 January 2026): chapter 3, "Using
//!   ddrescue safely" (never rescue a read-write mounted partition, preferably not
//!   mounted at all; a device or partition used as destination is overwritten);
//!   chapter 4, "Algorithm", step 1 (an existing mapfile resumes an interrupted
//!   rescue); chapter 6, "Invoking ddrescue" (the mapfile must be in an existing
//!   directory; do not reuse an unrelated mapfile; `-b` and `-d` need the right
//!   sector size; `-f` is required for device outfiles).
//! - Linux public ABI: `stat(2)` (`st_dev`, `st_ino`, `st_rdev`, `st_blocks` in
//!   512-byte units), `makedev(3)` (the `dev_t` encoding), the kernel's sysfs
//!   block ABI documentation (`/sys/dev/block/MAJ:MIN`, the `dev`, `size`,
//!   `partition`, `slaves` and `queue/logical_block_size` attributes; `size` is in
//!   512-byte sectors), `proc_pid_mountinfo(5)` and `statvfs(3)`.
//! - OpenZFS `zpool-list(8)` (`-v` lists the vdevs, `-H` tab-separated output
//!   without headers, `-P` full device paths) and the kernel's btrfs sysfs ABI
//!   (`Documentation/ABI/testing/sysfs-fs-btrfs`: `/sys/fs/btrfs/<UUID>/devices/`
//!   links to the member devices).
//! - drivesalvage docs/SAFETY.md: images, mapfiles and case logs go on a different
//!   physical disk from the source.
//!
//! # What is checked
//!
//! | check            | refuses when                                                   |
//! |------------------|----------------------------------------------------------------|
//! | `source`         | the source is missing, not a block device or regular file     |
//! | `source-topology`| never; warns when the disks behind the source cannot be found  |
//! | `source-size`    | the source reports 0 bytes (ROM/safe-mode identity)            |
//! | `distinct-paths` | two of source, dest, mapfile and the logs are the same file    |
//! | `dest`, `mapfile`, `event-log`, `case-log` | the path is the source device, a partition of it, a device on the same physical disk, or a file on a filesystem stored there; its directory is missing; or its placement cannot be verified (see below) |
//! | `source-mounts`  | a filesystem on the source drive is mounted read-write         |
//! | `source-zfs`     | the source, a partition of it, or its parent disk is a vdev of an imported ZFS pool, or carries a `zfs_member` signature while the imported pools cannot be listed (a warning with `allow_zfs_member`) |
//! | `overwrite`      | dest exists and there is no matching mapfile to resume from    |
//! | `dest-size`      | dest is a block device smaller than the source                 |
//! | `free-space`     | never; warns when free space is below the source size          |
//! | `sector-size`    | never; warns when `--sector-size` differs from the source's, or the source's cannot be read |
//!
//! Two partitions of the same disk count as the same disk, so imaging `sdb1` to
//! `sdb2` is refused.
//!
//! **Filesystems without a block device of their own.** A file on ZFS or btrfs
//! has an anonymous `st_dev`. Its disks are found through the mount table: for
//! ZFS the pool's leaf vdevs from `zpool list -vHP`, for btrfs the devices listed
//! under `/sys/fs/btrfs/FSID/devices` for the filesystem whose mount source is
//! one of them. Every member must resolve to a block device, or the placement
//! counts as unverifiable.
//!
//! **Unverifiable placement.** When the source is a device and the physical disk
//! behind an output cannot be found (a file on tmpfs or a network filesystem, on
//! ZFS or btrfs whose devices cannot be listed; a device whose members cannot be
//! resolved), or the disks behind the
//! source itself cannot be found, nothing proves the output is off the source
//! drive. The output's check then refuses, unless
//! [`ImageOptions::allow_unverified_placement`](crate::plan::ImageOptions) is set,
//! in which case it warns; the warning stays in the report and so in the case log.
//!
//! [`prepare`] fills in the sector size from sysfs before running the checks.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;

use crate::mapfile::{BlockStatus, Mapfile};
use crate::plan::ImagePlan;
use crate::stats::human_bytes;
use crate::zfs::{self, ZfsMembership};

/// What a path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeKind {
    /// A regular file.
    Regular,
    /// A block device node.
    BlockDevice,
    /// A directory.
    Directory,
    /// Anything else (character device, FIFO, socket).
    Other,
}

/// The parts of `stat(2)` the checks use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeInfo {
    /// File type.
    pub kind: NodeKind,
    /// Device holding the file (`st_dev`).
    pub dev: u64,
    /// Inode (`st_ino`).
    pub ino: u64,
    /// Device number for device nodes (`st_rdev`).
    pub rdev: u64,
    /// Length in bytes (`st_size`; 0 for block devices).
    pub len: u64,
    /// Allocated bytes (`st_blocks` * 512).
    pub allocated: u64,
}

impl NodeInfo {
    /// Convert from `std::fs::Metadata`.
    pub fn from_metadata(m: &fs::Metadata) -> Self {
        let ft = m.file_type();
        let kind = if ft.is_file() {
            NodeKind::Regular
        } else if ft.is_block_device() {
            NodeKind::BlockDevice
        } else if ft.is_dir() {
            NodeKind::Directory
        } else {
            NodeKind::Other
        };
        NodeInfo {
            kind,
            dev: m.dev(),
            ino: m.ino(),
            rdev: m.rdev(),
            len: m.len(),
            allocated: m.blocks().saturating_mul(512),
        }
    }
}

/// One mounted filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// Device number of the mount (`st_dev` of files in it).
    pub dev: u64,
    /// Mount point.
    pub mount_point: PathBuf,
    /// Mounted read-only.
    pub read_only: bool,
}

/// The system facts the checks need. [`LinuxProbe`] reads them from the running
/// system; tests supply fakes. No method may open a device.
pub trait Probe {
    /// `stat(2)` the path, following symlinks.
    fn stat(&self, path: &Path) -> io::Result<NodeInfo>;
    /// Size in bytes of block device `dev`.
    fn device_size(&self, dev: u64) -> io::Result<u64>;
    /// Logical sector size in bytes of block device `dev`.
    fn logical_block_size(&self, dev: u64) -> io::Result<u32>;
    /// The whole physical disks that block device `dev` is stored on: its parent
    /// disk if it is a partition, the disks under it if it is a stacked device
    /// (device mapper, md), or itself if it is a whole disk. An error means unknown.
    fn backing_disks(&self, dev: u64) -> io::Result<BTreeSet<u64>>;
    /// Bytes available to an unprivileged user in the filesystem holding `dir`.
    fn free_bytes(&self, dir: &Path) -> io::Result<u64>;
    /// Mounted filesystems.
    fn mounts(&self) -> io::Result<Vec<MountEntry>>;
    /// Whether block device `dev` (at `path`), a partition of it, or the disk it
    /// is a partition of belongs to an imported ZFS pool (see [`crate::zfs`]).
    /// The default reports no membership; [`LinuxProbe`] asks `lsblk` and
    /// `zpool`.
    fn zfs_membership(&self, _path: &Path, _dev: u64) -> ZfsMembership {
        ZfsMembership::none()
    }
    /// The block devices under a filesystem that has no block device of its
    /// own (`fs_dev` is its `st_dev`, `path` a file or folder in it): the vdevs
    /// of a ZFS pool, the devices of a btrfs filesystem. `None` when unknown or
    /// not such a filesystem. The default knows none; [`LinuxProbe`] reads the
    /// mount table, `zpool list` and `/sys/fs/btrfs`.
    fn filesystem_members(&self, _path: &Path, _fs_dev: u64) -> Option<FsMembers> {
        None
    }
    /// Whether block device `dev` is a partition (sysfs `partition` attribute).
    /// `None` when unknown; the default knows nothing.
    fn is_partition(&self, _dev: u64) -> Option<bool> {
        None
    }
}

/// The block devices a ZFS or btrfs filesystem is stored on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsMembers {
    /// What the filesystem is, for the report (`ZFS pool tank`, `btrfs`).
    pub what: String,
    /// Device numbers of its block devices (vdevs, btrfs devices); every one
    /// must be known, or the probe returns `None`.
    pub devices: Vec<u64>,
}

/// One line of the mount table with the fields [`MountEntry`] leaves out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountSource {
    /// Device number of the mount (`st_dev` of files in it).
    pub dev: u64,
    /// Filesystem type (`zfs`, `btrfs`, `ext4`, ...).
    pub fs_type: String,
    /// Mount source (`pool/dataset` for ZFS, a device path for btrfs).
    pub source: String,
}

/// Parse `/proc/PID/mountinfo` text into the filesystem type and source of each
/// mount (the fields after the ` - ` separator). Malformed lines are skipped.
pub fn parse_mount_sources(text: &str) -> Vec<MountSource> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(' ').collect();
            let dash = f.iter().position(|x| *x == "-")?;
            if dash < 6 {
                return None;
            }
            Some(MountSource {
                dev: parse_dev(f.get(2)?)?,
                fs_type: unescape_mount_path(f.get(dash + 1)?)
                    .to_string_lossy()
                    .into_owned(),
                source: unescape_mount_path(f.get(dash + 2)?)
                    .to_string_lossy()
                    .into_owned(),
            })
        })
        .collect()
}

/// Major number of a Linux `dev_t`.
pub fn dev_major(dev: u64) -> u64 {
    ((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0x0fff)
}

/// Minor number of a Linux `dev_t`.
pub fn dev_minor(dev: u64) -> u64 {
    ((dev >> 12) & 0xffff_ff00) | (dev & 0xff)
}

/// Build a Linux `dev_t` from major and minor numbers.
pub fn makedev(major: u64, minor: u64) -> u64 {
    ((major & 0xffff_f000) << 32)
        | ((major & 0x0fff) << 8)
        | ((minor & 0xffff_ff00) << 12)
        | (minor & 0xff)
}

fn dev_name(dev: u64) -> String {
    format!("{}:{}", dev_major(dev), dev_minor(dev))
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Parse a `MAJ:MIN` string as found in sysfs `dev` files and mountinfo.
pub fn parse_dev(s: &str) -> Option<u64> {
    let (ma, mi) = s.trim().split_once(':')?;
    Some(makedev(ma.parse().ok()?, mi.parse().ok()?))
}

/// The real system: `stat`, sysfs, `/proc/self/mountinfo` and `statvfs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxProbe {
    /// sysfs mount point, normally `/sys`.
    pub sysfs: PathBuf,
    /// mountinfo file, normally `/proc/self/mountinfo`.
    pub mountinfo: PathBuf,
}

impl Default for LinuxProbe {
    fn default() -> Self {
        LinuxProbe {
            sysfs: PathBuf::from("/sys"),
            mountinfo: PathBuf::from("/proc/self/mountinfo"),
        }
    }
}

impl LinuxProbe {
    /// The canonical sysfs directory of block device `dev`.
    fn dev_dir(&self, dev: u64) -> io::Result<PathBuf> {
        fs::canonicalize(self.sysfs.join("dev/block").join(dev_name(dev)))
    }

    fn read_dev_file(path: &Path) -> io::Result<u64> {
        let s = fs::read_to_string(path)?;
        parse_dev(&s).ok_or_else(|| invalid(format!("bad device number in {}", path.display())))
    }

    /// For a partition directory, the parent disk directory.
    fn partition_parent(dir: &Path) -> Option<&Path> {
        if dir.join("partition").exists() {
            dir.parent()
        } else {
            None
        }
    }
}

impl Probe for LinuxProbe {
    fn stat(&self, path: &Path) -> io::Result<NodeInfo> {
        fs::metadata(path).map(|m| NodeInfo::from_metadata(&m))
    }

    fn device_size(&self, dev: u64) -> io::Result<u64> {
        let p = self.dev_dir(dev)?.join("size");
        let s = fs::read_to_string(&p)?;
        let sectors: u64 = s
            .trim()
            .parse()
            .map_err(|_| invalid(format!("bad size in {}", p.display())))?;
        sectors
            .checked_mul(512)
            .ok_or_else(|| invalid(format!("size overflow in {}", p.display())))
    }

    fn logical_block_size(&self, dev: u64) -> io::Result<u32> {
        let dir = self.dev_dir(dev)?;
        let disk = LinuxProbe::partition_parent(&dir).unwrap_or(dir.as_path());
        let p = disk.join("queue/logical_block_size");
        let s = fs::read_to_string(&p)?;
        s.trim()
            .parse()
            .map_err(|_| invalid(format!("bad value in {}", p.display())))
    }

    fn backing_disks(&self, dev: u64) -> io::Result<BTreeSet<u64>> {
        let mut disks = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut todo = vec![dev];
        while let Some(d) = todo.pop() {
            if !seen.insert(d) {
                continue;
            }
            let dir = self.dev_dir(d)?;
            if let Some(parent) = LinuxProbe::partition_parent(&dir) {
                todo.push(LinuxProbe::read_dev_file(&parent.join("dev"))?);
                continue;
            }
            let mut stacked = false;
            if let Ok(entries) = fs::read_dir(dir.join("slaves")) {
                for e in entries {
                    let slave = fs::canonicalize(e?.path())?;
                    todo.push(LinuxProbe::read_dev_file(&slave.join("dev"))?);
                    stacked = true;
                }
            }
            if !stacked {
                disks.insert(d);
            }
        }
        Ok(disks)
    }

    fn free_bytes(&self, dir: &Path) -> io::Result<u64> {
        let st = rustix::fs::statvfs(dir).map_err(io::Error::from)?;
        Ok(st.f_bavail.saturating_mul(st.f_frsize))
    }

    fn mounts(&self) -> io::Result<Vec<MountEntry>> {
        Ok(parse_mountinfo(&fs::read_to_string(&self.mountinfo)?))
    }

    fn zfs_membership(&self, path: &Path, dev: u64) -> ZfsMembership {
        let mut m = ZfsMembership::default();
        // The source, its partitions, and the disk it is a partition of.
        let mut related = BTreeSet::from([dev]);
        if let Ok(dir) = self.dev_dir(dev) {
            if let Some(parent) = LinuxProbe::partition_parent(&dir) {
                if let Ok(p) = LinuxProbe::read_dev_file(&parent.join("dev")) {
                    related.insert(p);
                }
            }
            for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.join("partition").exists() {
                    if let Ok(d) = LinuxProbe::read_dev_file(&p.join("dev")) {
                        related.insert(d);
                    }
                }
            }
        }
        let run = |cmd: &str, args: &[&OsStr]| {
            Command::new(cmd)
                .args(args)
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .output()
        };
        let stderr =
            |o: &std::process::Output| String::from_utf8_lossy(&o.stderr).trim().to_string();
        let lsblk_args = [
            OsStr::new("-rno"),
            OsStr::new("NAME,FSTYPE"),
            OsStr::new("--"),
            path.as_os_str(),
        ];
        match run("lsblk", &lsblk_args) {
            Ok(o) if o.status.success() => {
                m.signatures = Some(zfs::parse_lsblk_zfs(&String::from_utf8_lossy(&o.stdout)));
            }
            Ok(o) => m.notes.push(format!("lsblk failed: {}", stderr(&o))),
            Err(e) => m.notes.push(format!("cannot run lsblk: {e}")),
        }
        match run("zpool", &[OsStr::new("list"), OsStr::new("-vHP")]) {
            Ok(o) if o.status.success() => {
                let hits = zfs::parse_zpool_vdevs(&String::from_utf8_lossy(&o.stdout))
                    .into_iter()
                    .filter(|(_, vdev)| {
                        fs::metadata(vdev).is_ok_and(|md| {
                            md.file_type().is_block_device() && related.contains(&md.rdev())
                        })
                    })
                    .collect();
                m.imported = Some(hits);
            }
            Ok(o) => m.notes.push(format!("zpool list failed: {}", stderr(&o))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if self.sysfs.join("module/zfs").exists() {
                    m.notes
                        .push("the ZFS module is loaded but the zpool command is missing".into());
                } else {
                    // No zpool command and no ZFS kernel module: nothing can be
                    // imported.
                    m.imported = Some(Vec::new());
                    m.notes.push("ZFS is not loaded".into());
                }
            }
            Err(e) => m.notes.push(format!("cannot run zpool: {e}")),
        }
        m
    }

    fn is_partition(&self, dev: u64) -> Option<bool> {
        self.dev_dir(dev).ok().map(|d| d.join("partition").exists())
    }

    fn filesystem_members(&self, _path: &Path, fs_dev: u64) -> Option<FsMembers> {
        let text = fs::read_to_string(&self.mountinfo).ok()?;
        let m = parse_mount_sources(&text)
            .into_iter()
            .find(|m| m.dev == fs_dev)?;
        match m.fs_type.as_str() {
            "zfs" => {
                let pool = m.source.split('/').next().unwrap_or("");
                if !pool.starts_with(|c: char| c.is_ascii_alphabetic()) {
                    return None;
                }
                let o = Command::new("zpool")
                    .args(["list", "-vHP"])
                    .env("LC_ALL", "C")
                    .stdin(Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success())?;
                let vdevs: Vec<String> =
                    zfs::parse_zpool_vdevs(&String::from_utf8_lossy(&o.stdout))
                        .into_iter()
                        .filter(|(p, _)| p == pool)
                        .map(|(_, v)| v)
                        .collect();
                if vdevs.is_empty() {
                    return None;
                }
                let mut devices = Vec::new();
                for v in vdevs {
                    // A file vdev or a missing device: the pool's disks are unknown.
                    let md = fs::metadata(&v).ok()?;
                    if !md.file_type().is_block_device() {
                        return None;
                    }
                    devices.push(md.rdev());
                }
                Some(FsMembers {
                    what: format!("ZFS pool {pool}"),
                    devices,
                })
            }
            "btrfs" => {
                let md = fs::metadata(&m.source).ok()?;
                if !md.file_type().is_block_device() {
                    return None;
                }
                let mounted = md.rdev();
                // /sys/fs/btrfs/FSID/devices/NAME links to each device's sysfs
                // directory; the filesystem is the one that lists the mounted one.
                for fsid in fs::read_dir(self.sysfs.join("fs/btrfs")).ok()?.flatten() {
                    let Ok(entries) = fs::read_dir(fsid.path().join("devices")) else {
                        continue;
                    };
                    let mut devices = Vec::new();
                    for e in entries.flatten() {
                        devices.push(LinuxProbe::read_dev_file(&e.path().join("dev")).ok()?);
                    }
                    if devices.contains(&mounted) {
                        return Some(FsMembers {
                            what: "btrfs".into(),
                            devices,
                        });
                    }
                }
                None
            }
            _ => None,
        }
    }
}

/// Decode the octal escapes (`\040` and so on) used in mountinfo paths.
fn unescape_mount_path(s: &str) -> PathBuf {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') as u32 * 64
                + (b[i + 2] - b'0') as u32 * 8
                + (b[i + 3] - b'0') as u32;
            out.push(v as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

/// Parse `/proc/PID/mountinfo` text. Malformed lines are skipped.
pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(' ').collect();
            if f.len() < 6 {
                return None;
            }
            Some(MountEntry {
                dev: parse_dev(f[2])?,
                mount_point: unescape_mount_path(f[4]),
                read_only: f[5].split(',').any(|o| o == "ro"),
            })
        })
        .collect()
}

/// Result of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// Fine.
    Pass,
    /// Allowed, but the user should look.
    Warn,
    /// The plan must not run.
    Refuse,
}

/// One named check and its result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// Check name (see the module table).
    pub name: String,
    /// Result.
    pub outcome: Outcome,
    /// Explanation for the user.
    pub detail: String,
}

/// All check results for a plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PreflightReport {
    /// Checks in the order they ran.
    pub checks: Vec<Check>,
    /// Source size in bytes, when known.
    pub source_size: Option<u64>,
    /// True when dest and mapfile exist and match, so the run resumes.
    pub resume: bool,
}

impl PreflightReport {
    fn push(&mut self, name: &str, outcome: Outcome, detail: impl Into<String>) {
        self.checks.push(Check {
            name: name.to_string(),
            outcome,
            detail: detail.into(),
        });
    }

    /// Whether any check refused the plan.
    pub fn is_refused(&self) -> bool {
        self.checks.iter().any(|c| c.outcome == Outcome::Refuse)
    }

    /// The refusing checks.
    pub fn refusals(&self) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(|c| c.outcome == Outcome::Refuse)
    }

    /// The warnings.
    pub fn warnings(&self) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(|c| c.outcome == Outcome::Warn)
    }

    /// The outcome of the named check, if it ran (the last one wins).
    pub fn outcome(&self, name: &str) -> Option<Outcome> {
        self.checks
            .iter()
            .rev()
            .find(|c| c.name == name)
            .map(|c| c.outcome)
    }
}

impl fmt::Display for PreflightReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for c in &self.checks {
            let tag = match c.outcome {
                Outcome::Pass => "PASS",
                Outcome::Warn => "WARN",
                Outcome::Refuse => "REFUSE",
            };
            writeln!(f, "[{tag:>6}] {}: {}", c.name, c.detail)?;
        }
        Ok(())
    }
}

struct Source {
    node: NodeInfo,
    /// The source device and every physical disk under it (empty for a file).
    disks: BTreeSet<u64>,
    /// Whether the physical disks under a source device were found.
    topology_known: bool,
    size: Option<u64>,
}

impl Source {
    fn is_device(&self) -> bool {
        self.node.kind == NodeKind::BlockDevice
    }
}

fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Resolve symlinks and `..` where the path (or its directory) exists.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(p) = fs::canonicalize(path) {
        return p;
    }
    match (fs::canonicalize(parent_dir(path)), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

fn disk_list(disks: &BTreeSet<u64>) -> String {
    disks
        .iter()
        .map(|&d| dev_name(d))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Complete `plan` from the system, then run [`preflight`] on it. Use this when
/// building a plan to show or run.
///
/// Today this fills in [`ImageOptions::sector_size`](crate::plan::ImageOptions)
/// when it is `None` and the source is a block device: it is set to the source's
/// logical sector size from [`Probe::logical_block_size`] (sysfs
/// `queue/logical_block_size`). When that cannot be read, or is not a power of two
/// of at least 512, the option stays `None` and the `sector-size` check warns.
pub fn prepare(mut plan: ImagePlan, probe: &dyn Probe) -> (ImagePlan, PreflightReport) {
    if plan.options.sector_size.is_none() {
        let lbs = probe
            .stat(&plan.source)
            .ok()
            .filter(|n| n.kind == NodeKind::BlockDevice)
            .and_then(|n| probe.logical_block_size(n.rdev).ok())
            .filter(|&l| l >= 512 && l.is_power_of_two());
        if lbs.is_some() {
            plan.options.sector_size = lbs;
        }
    }
    let report = preflight(&plan, probe);
    (plan, report)
}

/// Run every safety check on `plan`. The plan must not run if
/// [`PreflightReport::is_refused`].
pub fn preflight(plan: &ImagePlan, probe: &dyn Probe) -> PreflightReport {
    let mut r = PreflightReport::default();
    let Some(src) = check_source(plan, probe, &mut r) else {
        return r;
    };
    r.source_size = src.size;
    check_distinct(plan, probe, &mut r);
    let mut outputs: Vec<(&str, &Path, bool)> = vec![
        ("dest", plan.dest.as_path(), true),
        ("mapfile", plan.mapfile.as_path(), false),
    ];
    if let Some(p) = &plan.options.event_log {
        outputs.push(("event-log", p.as_path(), false));
    }
    if let Some(p) = &plan.case_log {
        outputs.push(("case-log", p.as_path(), false));
    }
    let allow_unverified = plan.options.allow_unverified_placement;
    for (name, path, device_ok) in outputs {
        check_placement(name, path, device_ok, allow_unverified, &src, probe, &mut r);
    }
    if src.is_device() {
        check_mounts(&src, probe, &mut r);
        check_zfs(plan, &src, probe, &mut r);
        check_sector_size(plan, &src, probe, &mut r);
    }
    check_overwrite(plan, &src, probe, &mut r);
    check_space(plan, &src, probe, &mut r);
    r
}

fn check_source(plan: &ImagePlan, probe: &dyn Probe, r: &mut PreflightReport) -> Option<Source> {
    let shown = plan.source.display();
    let node = match probe.stat(&plan.source) {
        Ok(n) => n,
        Err(e) => {
            r.push(
                "source",
                Outcome::Refuse,
                format!("cannot stat {shown}: {e}"),
            );
            return None;
        }
    };
    let src = match node.kind {
        NodeKind::BlockDevice => {
            let mut disks = BTreeSet::from([node.rdev]);
            let topology_known = match probe.backing_disks(node.rdev) {
                Ok(d) if !d.is_empty() => {
                    disks.extend(d);
                    true
                }
                Ok(_) => {
                    r.push(
                        "source-topology",
                        Outcome::Warn,
                        format!("no physical disk found behind {shown}; output placement cannot be verified"),
                    );
                    false
                }
                Err(e) => {
                    r.push(
                        "source-topology",
                        Outcome::Warn,
                        format!("cannot find the physical disk behind {shown}: {e}; output placement cannot be verified"),
                    );
                    false
                }
            };
            let size = match probe.device_size(node.rdev) {
                Ok(s) => Some(s),
                Err(e) => {
                    r.push(
                        "source-size",
                        Outcome::Warn,
                        format!("cannot read the size of {shown}: {e}"),
                    );
                    None
                }
            };
            r.push(
                "source",
                Outcome::Pass,
                format!(
                    "{shown}: block device {} on disk(s) {}",
                    dev_name(node.rdev),
                    disk_list(&disks)
                ),
            );
            Source {
                node,
                disks,
                topology_known,
                size,
            }
        }
        NodeKind::Regular => {
            r.push(
                "source",
                Outcome::Pass,
                format!("{shown}: regular file (an image)"),
            );
            Source {
                node,
                disks: BTreeSet::new(),
                topology_known: true,
                size: Some(node.len),
            }
        }
        _ => {
            r.push(
                "source",
                Outcome::Refuse,
                format!("{shown} is not a block device or a regular file"),
            );
            return None;
        }
    };
    match src.size {
        Some(0) => r.push(
            "source-size",
            Outcome::Refuse,
            "the source reports 0 bytes; a drive in ROM or safe mode often does. Diagnose it instead of imaging",
        ),
        Some(s) => r.push("source-size", Outcome::Pass, format!("{} ({s} bytes)", human_bytes(s))),
        None => {}
    }
    Some(src)
}

fn check_distinct(plan: &ImagePlan, probe: &dyn Probe, r: &mut PreflightReport) {
    let mut named: Vec<(&str, &Path)> = vec![
        ("source", plan.source.as_path()),
        ("dest", plan.dest.as_path()),
        ("mapfile", plan.mapfile.as_path()),
    ];
    if let Some(p) = &plan.options.event_log {
        named.push(("event-log", p.as_path()));
    }
    if let Some(p) = &plan.case_log {
        named.push(("case-log", p.as_path()));
    }
    let info: Vec<(PathBuf, Option<NodeInfo>)> = named
        .iter()
        .map(|(_, p)| (resolve(p), probe.stat(p).ok()))
        .collect();
    let mut clash = false;
    for i in 0..named.len() {
        for j in i + 1..named.len() {
            let same_path = info[i].0 == info[j].0;
            let same_node = match (info[i].1, info[j].1) {
                (Some(a), Some(b)) => {
                    (a.dev, a.ino) == (b.dev, b.ino)
                        || (a.kind == NodeKind::BlockDevice
                            && b.kind == NodeKind::BlockDevice
                            && a.rdev == b.rdev)
                }
                _ => false,
            };
            if same_path || same_node {
                clash = true;
                r.push(
                    "distinct-paths",
                    Outcome::Refuse,
                    format!(
                        "{} and {} are the same file ({})",
                        named[i].0,
                        named[j].0,
                        named[i].1.display()
                    ),
                );
            }
        }
    }
    if !clash {
        r.push(
            "distinct-paths",
            Outcome::Pass,
            "source, dest, mapfile and logs are all different files",
        );
    }
}

/// Record an output whose physical disk cannot be proven to differ from the
/// source's: a refusal, or a warning when the operator allowed it.
fn unverified(name: &str, allow: bool, detail: String, r: &mut PreflightReport) {
    if allow {
        r.push(
            name,
            Outcome::Warn,
            format!(
                "{detail}. Allowed by allow_unverified_placement (--allow-unverified-placement): \
                 check by hand that it is not on the source drive"
            ),
        );
    } else {
        r.push(
            name,
            Outcome::Refuse,
            format!(
                "{detail}, so it cannot be proven to be off the source drive. Put it on a \
                 filesystem on a plain disk, partition, LVM or md device, or check by hand and \
                 set allow_unverified_placement (--allow-unverified-placement)"
            ),
        );
    }
}

fn check_placement(
    name: &str,
    path: &Path,
    device_ok: bool,
    allow_unverified: bool,
    src: &Source,
    probe: &dyn Probe,
    r: &mut PreflightReport,
) {
    let shown = path.display();
    let fs_dev = match probe.stat(path) {
        Ok(n) => match n.kind {
            NodeKind::BlockDevice => {
                if !device_ok {
                    r.push(
                        name,
                        Outcome::Refuse,
                        format!("{shown} is a block device; it must be a regular file"),
                    );
                    return;
                }
                let mut disks = BTreeSet::from([n.rdev]);
                let known = match probe.backing_disks(n.rdev) {
                    Ok(d) if !d.is_empty() => {
                        disks.extend(d);
                        true
                    }
                    _ => false,
                };
                if !src.disks.is_disjoint(&disks) {
                    r.push(
                        name,
                        Outcome::Refuse,
                        format!("{shown} is the source device, a partition of it, or on the same physical disk"),
                    );
                } else if !known {
                    unverified(
                        name,
                        allow_unverified,
                        format!(
                            "cannot find the physical disk behind {shown} (device {})",
                            dev_name(n.rdev)
                        ),
                        r,
                    );
                } else if !src.topology_known {
                    unverified(
                        name,
                        allow_unverified,
                        format!("{shown}: the physical disk behind the source is unknown"),
                        r,
                    );
                } else {
                    r.push(
                        name,
                        Outcome::Pass,
                        format!("{shown}: block device on disk(s) {}", disk_list(&disks)),
                    );
                }
                return;
            }
            NodeKind::Regular => n.dev,
            NodeKind::Directory => {
                r.push(name, Outcome::Refuse, format!("{shown} is a directory"));
                return;
            }
            NodeKind::Other => {
                r.push(
                    name,
                    Outcome::Refuse,
                    format!("{shown} is not a regular file"),
                );
                return;
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let dir = parent_dir(path);
            match probe.stat(&dir) {
                Ok(d) if d.kind == NodeKind::Directory => d.dev,
                Ok(_) => {
                    r.push(
                        name,
                        Outcome::Refuse,
                        format!("{} is not a directory", dir.display()),
                    );
                    return;
                }
                Err(e) => {
                    r.push(
                        name,
                        Outcome::Refuse,
                        format!("directory {} is not usable: {e}", dir.display()),
                    );
                    return;
                }
            }
        }
        Err(e) => {
            r.push(name, Outcome::Refuse, format!("cannot stat {shown}: {e}"));
            return;
        }
    };
    if !src.is_device() {
        r.push(
            name,
            Outcome::Pass,
            format!("{shown}: source is an image file, any disk will do"),
        );
        return;
    }
    match probe.backing_disks(fs_dev) {
        Ok(mut disks) if !disks.is_empty() => {
            disks.insert(fs_dev);
            if !src.disks.is_disjoint(&disks) {
                r.push(
                    name,
                    Outcome::Refuse,
                    format!("{shown} is on a filesystem stored on the source drive"),
                );
            } else if !src.topology_known {
                unverified(
                    name,
                    allow_unverified,
                    format!(
                        "{shown} is on disk(s) {}, but the physical disk behind the source is unknown",
                        disk_list(&disks)
                    ),
                    r,
                );
            } else {
                r.push(
                    name,
                    Outcome::Pass,
                    format!("{shown}: on disk(s) {}", disk_list(&disks)),
                );
            }
        }
        _ => {
            let fs_path = if path.exists() {
                path.to_path_buf()
            } else {
                parent_dir(path)
            };
            if let Some(fm) = probe
                .filesystem_members(&fs_path, fs_dev)
                .filter(|fm| !fm.devices.is_empty())
            {
                let mut disks = BTreeSet::new();
                let mut known = true;
                for d in &fm.devices {
                    disks.insert(*d);
                    match probe.backing_disks(*d) {
                        Ok(b) if !b.is_empty() => disks.extend(b),
                        _ => known = false,
                    }
                }
                let what = &fm.what;
                if !src.disks.is_disjoint(&disks) {
                    r.push(
                        name,
                        Outcome::Refuse,
                        format!("{shown} is on {what}, which is stored on the source drive"),
                    );
                } else if !known || !src.topology_known {
                    unverified(
                        name,
                        allow_unverified,
                        format!(
                            "{shown} is on {what} (disk(s) {}), but {}",
                            disk_list(&disks),
                            if known {
                                "the physical disk behind the source is unknown"
                            } else {
                                "not every disk under it could be found"
                            }
                        ),
                        r,
                    );
                } else {
                    r.push(
                        name,
                        Outcome::Pass,
                        format!("{shown}: on {what}, disk(s) {}", disk_list(&disks)),
                    );
                }
                return;
            }
            unverified(
                name,
                allow_unverified,
                format!(
                    "cannot tell which disk holds {shown} (filesystem device {}; tmpfs, network \
                     filesystems and ZFS or btrfs whose devices cannot be listed hide it)",
                    dev_name(fs_dev)
                ),
                r,
            )
        }
    }
}

fn check_mounts(src: &Source, probe: &dyn Probe, r: &mut PreflightReport) {
    let mounts = match probe.mounts() {
        Ok(m) => m,
        Err(e) => {
            r.push(
                "source-mounts",
                Outcome::Warn,
                format!("cannot read the mount table: {e}"),
            );
            return;
        }
    };
    let (mut rw, mut ro) = (Vec::new(), Vec::new());
    for m in mounts {
        let mut disks = BTreeSet::from([m.dev]);
        if let Ok(d) = probe.backing_disks(m.dev) {
            disks.extend(d);
        }
        if !src.disks.is_disjoint(&disks) {
            let list = if m.read_only { &mut ro } else { &mut rw };
            list.push(m.mount_point.display().to_string());
        }
    }
    if !rw.is_empty() {
        r.push(
            "source-mounts",
            Outcome::Refuse,
            format!(
                "filesystems on the source drive are mounted read-write at {}; unmount them first \
                 (the ddrescue manual: never rescue a read-write mounted partition)",
                rw.join(", ")
            ),
        );
    } else if !ro.is_empty() {
        r.push(
            "source-mounts",
            Outcome::Warn,
            format!(
                "filesystems on the source drive are mounted read-only at {}; it is best not mounted at all",
                ro.join(", ")
            ),
        );
    } else {
        r.push(
            "source-mounts",
            Outcome::Pass,
            "no filesystem on the source drive is mounted",
        );
    }
}

fn check_zfs(plan: &ImagePlan, src: &Source, probe: &dyn Probe, r: &mut PreflightReport) {
    const C: &str = "source-zfs";
    let m = probe.zfs_membership(&plan.source, src.node.rdev);
    let allow = plan.options.allow_zfs_member;
    let notes = if m.notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", m.notes.join("; "))
    };
    let refusal = |detail: String| {
        if allow {
            (
                Outcome::Warn,
                format!("{detail} [allowed by --allow-zfs-member]"),
            )
        } else {
            (
                Outcome::Refuse,
                format!("{detail}. Override with --allow-zfs-member"),
            )
        }
    };
    let (outcome, detail) = match (&m.imported, &m.signatures) {
        (Some(hits), _) if !hits.is_empty() => {
            let list: Vec<String> = hits.iter().map(|(p, v)| format!("{p} ({v})")).collect();
            refusal(format!(
                "the source belongs to imported ZFS pool(s) {}; the pool keeps writing to it, so \
                 an image would be inconsistent. Export the pool first (zpool export POOL)",
                list.join(", ")
            ))
        }
        (Some(_), Some(sigs)) if !sigs.is_empty() => (
            Outcome::Warn,
            format!(
                "{} carry a zfs_member signature, but no imported pool uses them{notes}",
                sigs.join(", ")
            ),
        ),
        (Some(_), _) => (
            Outcome::Pass,
            format!("not part of an imported ZFS pool{notes}"),
        ),
        (None, Some(sigs)) if !sigs.is_empty() => refusal(format!(
            "{} carry a zfs_member signature and the imported pools cannot be listed{notes}",
            sigs.join(", ")
        )),
        (None, Some(_)) => (Outcome::Pass, format!("no zfs_member signature{notes}")),
        (None, None) => (
            Outcome::Warn,
            format!("cannot check for ZFS pool membership{notes}"),
        ),
    };
    r.push(C, outcome, detail);
}

fn check_sector_size(plan: &ImagePlan, src: &Source, probe: &dyn Probe, r: &mut PreflightReport) {
    let configured = plan.options.sector_size.unwrap_or(512);
    match probe.logical_block_size(src.node.rdev) {
        Ok(lbs) if lbs == configured => r.push(
            "sector-size",
            Outcome::Pass,
            format!("{lbs}-byte logical sectors"),
        ),
        Ok(lbs) => r.push(
            "sector-size",
            Outcome::Warn,
            format!(
                "the source has {lbs}-byte logical sectors but ddrescue will use {configured}; \
                 set sector_size to {lbs}{}",
                if plan.options.direct_io_on_retry {
                    " or --idirect reads may fail as unaligned"
                } else {
                    ""
                }
            ),
        ),
        Err(e) => r.push(
            "sector-size",
            Outcome::Warn,
            format!(
                "cannot read the source's logical sector size: {e}; ddrescue will use {configured} \
                 bytes{}. Check it by hand on a 4Kn drive",
                if plan.options.sector_size.is_none() {
                    " (its default)"
                } else {
                    ""
                }
            ),
        ),
    }
}

/// Whether an existing mapfile belongs with the existing dest. Returns a note on
/// success and the reason on failure.
fn mapfile_matches(
    map: &Mapfile,
    source_size: Option<u64>,
    dest_len: Option<u64>,
) -> Result<String, String> {
    if map.blocks.is_empty() {
        return Err("the mapfile lists no blocks".into());
    }
    if !map.has_progress() {
        return Err(
            "the mapfile records no progress, so the existing dest would be overwritten".into(),
        );
    }
    let end = map.domain_end();
    if let Some(ss) = source_size {
        if end > ss {
            return Err(format!(
                "the mapfile covers {end} bytes but the source has only {ss}"
            ));
        }
        if let Some(dl) = dest_len.filter(|&dl| dl > ss) {
            return Err(format!(
                "dest ({dl} bytes) is larger than the source ({ss} bytes)"
            ));
        }
    }
    if let Some(dl) = dest_len {
        let rescued_end = map
            .blocks
            .iter()
            .filter(|b| b.status == BlockStatus::Finished)
            .map(|b| b.end())
            .max()
            .unwrap_or(0);
        if rescued_end > dl {
            return Err(format!(
                "the mapfile records rescued data up to byte {rescued_end} but dest has only {dl}"
            ));
        }
    }
    let mut note = format!(
        "resuming: the mapfile covers {}",
        human_bytes(map.domain_size())
    );
    if let Some(ss) = source_size.filter(|&ss| end < ss) {
        note.push_str(&format!(
            " of {} (an earlier run was limited)",
            human_bytes(ss)
        ));
    }
    Ok(note)
}

fn check_overwrite(plan: &ImagePlan, src: &Source, probe: &dyn Probe, r: &mut PreflightReport) {
    let map = match probe.stat(&plan.mapfile) {
        Ok(n) if n.kind == NodeKind::Regular => Some(Mapfile::load(&plan.mapfile)),
        _ => None,
    };
    let dest = match probe.stat(&plan.dest) {
        Ok(n) => Some(n),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return, // already refused by the placement check
    };
    const C: &str = "overwrite";
    let Some(dest) = dest else {
        match map {
            None => r.push(C, Outcome::Pass, "new image: dest and mapfile do not exist yet"),
            Some(Err(e)) => r.push(C, Outcome::Refuse, format!("the existing mapfile is not usable: {e}")),
            Some(Ok(m)) if m.has_progress() => r.push(
                C,
                Outcome::Refuse,
                "the mapfile records tried areas but dest does not exist; ddrescue would skip those \
                 areas and leave holes in a new image. Use a new mapfile or restore the image",
            ),
            Some(Ok(_)) => r.push(C, Outcome::Warn, "the mapfile exists but records no progress; it will be reused"),
        }
        return;
    };
    let is_device = match dest.kind {
        NodeKind::Regular => false,
        NodeKind::BlockDevice => true,
        _ => return, // already refused by the placement check
    };
    if is_device && !plan.options.allow_device_dest {
        r.push(
            C,
            Outcome::Refuse,
            "dest is a block device and everything on it will be overwritten; set allow_device_dest to confirm",
        );
        return;
    }
    let dest_len = (!is_device).then_some(dest.len);
    match map {
        None if is_device => r.push(C, Outcome::Warn, "dest device will be overwritten (allow_device_dest is set)"),
        None if dest.len == 0 => r.push(C, Outcome::Warn, "dest exists but is empty; it will be written"),
        None => r.push(
            C,
            Outcome::Refuse,
            "dest exists and there is no mapfile; refusing to overwrite it. Choose a new dest, or give \
             the mapfile of the run that wrote it to resume",
        ),
        Some(Err(e)) => r.push(C, Outcome::Refuse, format!("dest exists and the mapfile is not usable: {e}")),
        // A run interrupted before its first read leaves exactly this.
        Some(Ok(m)) if !is_device && dest.len == 0 && !m.has_progress() => r.push(
            C,
            Outcome::Warn,
            "dest is empty and the mapfile records no progress; the rescue starts over",
        ),
        Some(Ok(m)) => match mapfile_matches(&m, src.size, dest_len) {
            Ok(note) => {
                r.resume = true;
                r.push(C, Outcome::Pass, note);
            }
            Err(why) => r.push(C, Outcome::Refuse, format!("dest exists and the mapfile does not match it: {why}")),
        },
    }
}

/// `dest-size` for a device dest, `free-space` for a file dest.
fn check_space(plan: &ImagePlan, src: &Source, probe: &dyn Probe, r: &mut PreflightReport) {
    let dest = probe.stat(&plan.dest).ok();
    let dest_device = dest.filter(|d| d.kind == NodeKind::BlockDevice);
    let name: &str = if dest_device.is_some() {
        "dest-size"
    } else {
        "free-space"
    };
    let Some(total) = src.size else {
        r.push(
            name,
            Outcome::Warn,
            "the source size is unknown, so the space for the image was not checked",
        );
        return;
    };
    // With --input-position / --size only that part is read and written (a
    // sparse image), so only that part needs room; a device dest must still
    // reach the end of the domain.
    let (need, reach) = match plan.options.domain {
        Some((pos, size)) => {
            let rest = total.saturating_sub(pos);
            let part = size.map_or(rest, |s| s.min(rest));
            (part, pos.saturating_add(part))
        }
        None => (total, total),
    };
    if let Some(d) = dest_device {
        match probe.device_size(d.rdev) {
            Ok(size) if size < reach => r.push(
                name,
                Outcome::Refuse,
                format!(
                    "dest device holds {} ({size} bytes) but the image reaches {} ({reach} \
                     bytes); the image would be cut short",
                    human_bytes(size),
                    human_bytes(reach)
                ),
            ),
            Ok(size) => r.push(
                name,
                Outcome::Pass,
                format!("dest device holds {}", human_bytes(size)),
            ),
            Err(e) => r.push(
                name,
                Outcome::Warn,
                format!("cannot read the dest device size: {e}"),
            ),
        }
        return;
    }
    let already = dest
        .filter(|d| d.kind == NodeKind::Regular)
        .map_or(0, |d| d.allocated);
    let still = need.saturating_sub(already);
    let dir = parent_dir(&plan.dest);
    match probe.free_bytes(&dir) {
        Ok(free) if free < still => r.push(
            name,
            Outcome::Warn,
            format!(
                "{} free at {} but the image may need {} more",
                human_bytes(free),
                dir.display(),
                human_bytes(still)
            ),
        ),
        Ok(free) => r.push(
            name,
            Outcome::Pass,
            format!("{} free at {}", human_bytes(free), dir.display()),
        ),
        Err(e) => r.push(
            name,
            Outcome::Warn,
            format!("cannot read free space at {}: {e}", dir.display()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_t_round_trip() {
        for (ma, mi) in [
            (8, 0),
            (8, 17),
            (259, 3),
            (253, 0),
            (4095, 255),
            (4096, 1 << 19),
        ] {
            let d = makedev(ma, mi);
            assert_eq!((dev_major(d), dev_minor(d)), (ma, mi));
        }
        assert_eq!(makedev(8, 1), 0x801);
        assert_eq!(parse_dev("8:16\n"), Some(makedev(8, 16)));
        assert_eq!(parse_dev("8-16"), None);
    }

    #[test]
    fn mountinfo() {
        let text = "22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw\n\
                    30 22 8:17 / /mnt/my\\040disk ro,nosuid - vfat /dev/sdb1 ro\n\
                    garbage\n";
        let m = parse_mountinfo(text);
        assert_eq!(m.len(), 2);
        assert_eq!(
            m[0],
            MountEntry {
                dev: makedev(8, 2),
                mount_point: "/".into(),
                read_only: false
            }
        );
        assert_eq!(m[1].mount_point, PathBuf::from("/mnt/my disk"));
        assert!(m[1].read_only);
    }
}
