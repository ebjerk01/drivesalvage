// SPDX-License-Identifier: GPL-3.0-or-later
//! The gates `write-image` applies before anything is written, and the
//! identity the operator confirms.
//!
//! Every gate is reported (pass, warning or failure) so the operator sees what
//! was checked; a single failure refuses the write. The checks only read system
//! facts through [`SystemProbe`]; none opens the target.
//!
//! Provenance: original code.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_image::safety::NodeKind;

use super::system::{DiskFacts, SystemProbe};

/// Mount points whose disks are the running system's.
pub const SYSTEM_MOUNTS: [&str; 6] = ["/", "/boot", "/boot/efi", "/usr", "/var", "/home"];

/// Signatures that mean the disk belongs to a storage stack.
const STACK_SIGNATURES: [(&str, &str); 4] = [
    ("zfs_member", "a ZFS pool"),
    ("LVM2_member", "an LVM volume group"),
    ("linux_raid_member", "an MD RAID array"),
    ("swap", "swap space"),
];

/// Outcome of one gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Warn,
    Fail,
}

/// One gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
}

/// Who the target is: shown to the operator and confirmed by [`Identity::token`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Identity {
    pub device: PathBuf,
    pub name: String,
    pub vendor: String,
    pub model: String,
    pub serial: Option<String>,
    pub size_bytes: u64,
    pub logical_block_size: u32,
    pub removable: bool,
    pub usb: bool,
    /// `st_rdev` of the node, checked again on the opened descriptor.
    #[serde(skip)]
    pub rdev: u64,
    /// What `--confirm` must say: the serial number, or `MODEL-SIZE` when the
    /// disk reports none.
    pub token: String,
}

/// The identity string to confirm for `d`.
pub fn token(d: &DiskFacts) -> String {
    match &d.serial {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            let model: String = d
                .model
                .trim()
                .chars()
                .map(|c| if c.is_whitespace() { '_' } else { c })
                .collect();
            let model = if model.is_empty() {
                d.name.clone()
            } else {
                model
            };
            format!("{model}-{}", d.size_bytes)
        }
    }
}

/// Options that change gates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckOptions {
    /// Accept a disk that is neither removable nor on USB.
    pub allow_fixed_disk: bool,
    /// Mounted partitions are unmounted (udisks) after the confirmation, so a
    /// mount is a warning instead of a failure.
    pub unmount: bool,
}

/// Everything decided before writing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub image: PathBuf,
    pub target: PathBuf,
    pub image_bytes: u64,
    /// The image rounded up to the logical block size: what is written.
    pub write_bytes: u64,
    /// Zero bytes added after the image to fill its last logical block.
    pub padding_bytes: u64,
    /// Bytes of the target after the written range, left as they are.
    pub leftover_bytes: u64,
    pub identity: Option<Identity>,
    pub checks: Vec<Check>,
    /// Partitions (device paths) that are mounted now and that `--unmount`
    /// would unmount.
    pub to_unmount: Vec<PathBuf>,
}

impl Plan {
    /// No gate failed.
    pub fn ok(&self) -> bool {
        self.identity.is_some() && self.checks.iter().all(|c| c.status != Status::Fail)
    }

    /// The failed gates.
    pub fn failures(&self) -> Vec<&Check> {
        self.checks
            .iter()
            .filter(|c| c.status == Status::Fail)
            .collect()
    }
}

struct Checks(Vec<Check>);

impl Checks {
    fn add(&mut self, name: &'static str, status: Status, detail: impl Into<String>) {
        self.0.push(Check {
            name,
            status,
            detail: detail.into(),
        });
    }
    fn pass(&mut self, name: &'static str, d: impl Into<String>) {
        self.add(name, Status::Pass, d)
    }
    fn warn(&mut self, name: &'static str, d: impl Into<String>) {
        self.add(name, Status::Warn, d)
    }
    fn fail(&mut self, name: &'static str, d: impl Into<String>) {
        self.add(name, Status::Fail, d)
    }
}

fn round_up(n: u64, to: u64) -> u64 {
    n.div_ceil(to).saturating_mul(to)
}

/// Runs every gate for writing `image` to `target`.
pub fn check(image: &Path, target: &Path, opts: CheckOptions, sys: &dyn SystemProbe) -> Plan {
    let mut c = Checks(Vec::new());
    let mut plan = Plan {
        image: image.to_path_buf(),
        target: target.to_path_buf(),
        image_bytes: 0,
        write_bytes: 0,
        padding_bytes: 0,
        leftover_bytes: 0,
        identity: None,
        checks: Vec::new(),
        to_unmount: Vec::new(),
    };

    // The image.
    let img = match sys.stat(image) {
        Ok(n) if n.kind == NodeKind::Regular && n.len > 0 => {
            c.pass("image", format!("regular file, {} bytes", n.len));
            plan.image_bytes = n.len;
            Some(n)
        }
        Ok(n) if n.kind == NodeKind::Regular => {
            c.fail("image", "the image is empty");
            Some(n)
        }
        Ok(_) => {
            c.fail(
                "image",
                "the image must be a regular file (a device is never a source here; image it \
                 to a file first with drivesalvage image)",
            );
            None
        }
        Err(e) => {
            c.fail("image", format!("cannot read {}: {e}", image.display()));
            None
        }
    };

    // The target node.
    let node = match sys.stat(target) {
        Ok(n) if n.kind == NodeKind::BlockDevice => n,
        Ok(_) => {
            c.fail(
                "target",
                format!("{} is not a block device", target.display()),
            );
            plan.checks = c.0;
            return plan;
        }
        Err(e) => {
            c.fail("target", format!("cannot stat {}: {e}", target.display()));
            plan.checks = c.0;
            return plan;
        }
    };
    let d = match sys.disk(node.rdev) {
        Ok(d) => d,
        Err(e) => {
            c.fail(
                "target",
                format!("cannot read the sysfs facts of {}: {e}", target.display()),
            );
            plan.checks = c.0;
            return plan;
        }
    };
    if let Some(parent) = &d.partition_of {
        c.fail(
            "whole disk",
            format!(
                "{} is partition {} of /dev/{parent}: give the whole disk (/dev/{parent}); an \
                 image carries its own partition table",
                target.display(),
                d.name
            ),
        );
        plan.checks = c.0;
        return plan;
    }
    if d.name.starts_with("sr") {
        c.fail(
            "whole disk",
            format!("{} is an optical drive: use drivesalvage burn", d.name),
        );
        plan.checks = c.0;
        return plan;
    }
    if !d.has_device {
        c.fail(
            "whole disk",
            format!(
                "{} is not backed by hardware (loop, device mapper, MD, zram...): write-image \
                 only writes to real disks",
                d.name
            ),
        );
        plan.checks = c.0;
        return plan;
    }
    c.pass("whole disk", format!("{} is a whole disk", d.name));
    let ident = Identity {
        device: target.to_path_buf(),
        name: d.name.clone(),
        vendor: d.vendor.clone(),
        model: d.model.clone(),
        serial: d.serial.clone(),
        size_bytes: d.size_bytes,
        logical_block_size: d.logical_block_size,
        removable: d.removable,
        usb: d.usb,
        rdev: node.rdev,
        token: token(&d),
    };

    if d.read_only {
        c.fail(
            "writable",
            "the disk is read-only (write-protect switch or ro flag)",
        );
    } else {
        c.pass("writable", "not read-only");
    }

    // Removable or USB.
    let kind = match (d.removable, d.usb) {
        (true, true) => "removable, USB",
        (true, false) => "removable",
        (false, true) => "USB",
        (false, false) => "fixed",
    };
    if d.removable || d.usb {
        c.pass("removable or USB", kind);
    } else if opts.allow_fixed_disk {
        c.warn(
            "removable or USB",
            "a fixed (internal) disk; allowed by --allow-fixed-disk",
        );
    } else {
        c.fail(
            "removable or USB",
            "a fixed (internal) disk, neither removable nor on USB: refused unless \
             --allow-fixed-disk",
        );
    }

    // Mounted, swap, holders.
    let mut family: BTreeSet<u64> = BTreeSet::from([d.rdev]);
    family.extend(d.partitions.iter().map(|p| p.rdev));
    let name_of = |rdev: u64| -> String {
        if rdev == d.rdev {
            d.name.clone()
        } else {
            d.partitions
                .iter()
                .find(|p| p.rdev == rdev)
                .map_or_else(|| "?".into(), |p| p.name.clone())
        }
    };
    match sys.mounts() {
        Ok(m) => {
            let hits: Vec<_> = m.iter().filter(|e| family.contains(&e.dev)).collect();
            if hits.is_empty() {
                c.pass("not mounted", "no filesystem of the disk is mounted");
            } else {
                let list = hits
                    .iter()
                    .map(|e| format!("{} on {}", name_of(e.dev), e.mount_point.display()))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut parts: Vec<PathBuf> = hits
                    .iter()
                    .map(|e| PathBuf::from(format!("/dev/{}", name_of(e.dev))))
                    .collect();
                parts.sort();
                parts.dedup();
                if opts.unmount {
                    c.warn(
                        "not mounted",
                        format!("mounted: {list}; --unmount unmounts it after the confirmation"),
                    );
                } else {
                    c.fail(
                        "not mounted",
                        format!(
                            "mounted: {list}; unmount it first (udisksctl unmount -b DEV), or \
                             pass --unmount"
                        ),
                    );
                }
                plan.to_unmount = parts;
            }
        }
        Err(e) => c.fail("not mounted", format!("cannot read the mount table: {e}")),
    }
    match sys.swaps() {
        Ok(s) => match s.iter().find(|r| family.contains(*r)) {
            Some(&r) => c.fail(
                "not swap",
                format!("{} is active swap; swapoff it first", name_of(r)),
            ),
            None => c.pass("not swap", "no active swap on the disk"),
        },
        Err(e) => c.fail("not swap", format!("cannot read /proc/swaps: {e}")),
    }
    if d.holders.is_empty() {
        c.pass(
            "not held",
            "no device mapper, LVM or MD device uses the disk",
        );
    } else {
        c.fail(
            "not held",
            format!(
                "{}: deactivate it first (vgchange -an, mdadm --stop, cryptsetup close)",
                d.holders.join(", ")
            ),
        );
    }
    match sys.signatures(target) {
        Ok(sigs) => {
            let found: Vec<String> = sigs
                .iter()
                .filter_map(|(n, t)| {
                    STACK_SIGNATURES
                        .iter()
                        .find(|(s, _)| s == t)
                        .map(|(s, what)| format!("{n}: {s} ({what})"))
                })
                .collect();
            if found.is_empty() {
                c.pass("storage signatures", "no ZFS, LVM, MD or swap signature");
            } else {
                c.warn(
                    "storage signatures",
                    format!(
                        "{} - not in use now, but its data will be destroyed",
                        found.join(", ")
                    ),
                );
            }
        }
        Err(e) => c.warn("storage signatures", format!("not checked: {e}")),
    }
    let z = sys.zfs(target, d.rdev);
    match &z.imported {
        Some(h) if !h.is_empty() => c.fail(
            "not in ZFS",
            format!(
                "used by imported pool(s): {}",
                h.iter()
                    .map(|(p, v)| format!("{p} ({v})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        Some(_) => c.pass("not in ZFS", "no imported pool uses the disk"),
        None => c.warn(
            "not in ZFS",
            format!("imported pools could not be listed: {}", z.notes.join("; ")),
        ),
    }

    // The system's disks and the image's.
    let mut system_hit = Vec::new();
    let mut unknown = Vec::new();
    for m in SYSTEM_MOUNTS {
        let Ok(n) = sys.stat(Path::new(m)) else {
            continue;
        };
        match sys.backing_disks(n.dev) {
            Ok(disks) if disks.contains(&d.rdev) => system_hit.push(m),
            Ok(_) => {}
            Err(_) => unknown.push(m),
        }
    }
    if !system_hit.is_empty() {
        c.fail(
            "not a system disk",
            format!("holds the running system ({})", system_hit.join(", ")),
        );
    } else if unknown.contains(&"/") {
        c.warn(
            "not a system disk",
            format!(
                "could not tell which disk holds {} (ZFS, network or overlay root?); the \
                 other gates still apply",
                unknown.join(", ")
            ),
        );
    } else {
        c.pass(
            "not a system disk",
            "does not hold /, /boot, /usr, /var or /home",
        );
    }
    if let Some(img) = &img {
        match sys.backing_disks(img.dev) {
            Ok(disks) if disks.contains(&d.rdev) => c.fail(
                "source is not the target",
                "the image file is stored on the target disk: copy it elsewhere first",
            ),
            Ok(_) => c.pass("source is not the target", "the image is on another disk"),
            Err(e) => c.warn(
                "source is not the target",
                format!("could not tell which disk holds the image: {e}"),
            ),
        }
    }

    // Size.
    let lbs = u64::from(d.logical_block_size.max(1));
    plan.write_bytes = round_up(plan.image_bytes, lbs);
    plan.padding_bytes = plan.write_bytes - plan.image_bytes;
    if plan.write_bytes > d.size_bytes {
        c.fail(
            "size",
            format!(
                "the image needs {} bytes, the disk has {}",
                plan.write_bytes, d.size_bytes
            ),
        );
    } else if plan.image_bytes > 0 {
        plan.leftover_bytes = d.size_bytes - plan.write_bytes;
        c.pass(
            "size",
            format!(
                "{} of {} bytes used; the {} bytes after it are left as they are",
                plan.write_bytes, d.size_bytes, plan.leftover_bytes
            ),
        );
    }
    plan.identity = Some(ident);
    plan.checks = c.0;
    plan
}
