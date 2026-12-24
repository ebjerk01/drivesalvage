// SPDX-License-Identifier: GPL-3.0-or-later
//! Safety pre-check tests. Devices are simulated by a fake [`Probe`]; real paths
//! are temporary files and directories. No device is opened or stat'ed.
//!
//! Provenance: our own tests; fake devices only.

mod common;

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};

use common::TempDir;
use drivesalvage_image::safety::{
    makedev, parse_mount_sources, FsMembers, MountEntry, NodeInfo, NodeKind,
};
use drivesalvage_image::zfs::ZfsMembership;
use drivesalvage_image::{
    preflight, prepare, ImageOptions, ImagePlan, LinuxProbe, Outcome, PreflightReport, Probe,
};

const GIB: u64 = 1 << 30;

fn sdx() -> u64 {
    makedev(8, 16)
}
fn sdx1() -> u64 {
    makedev(8, 17)
}
fn sdy() -> u64 {
    makedev(8, 32)
}
fn sdy1() -> u64 {
    makedev(8, 33)
}

/// Fake system: two disks, `sdx` (source, 100 GiB) and `sdy` (other, 200 GiB),
/// one partition each. Paths under `/fake/` are fake nodes; other paths are
/// stat'ed for real (temporary files only).
struct Fake {
    nodes: HashMap<PathBuf, NodeInfo>,
    disks: HashMap<u64, BTreeSet<u64>>,
    sizes: HashMap<u64, u64>,
    /// Logical sector size of every fake device; `None`: unreadable.
    lbs: Option<u32>,
    free: u64,
    mounts: Vec<MountEntry>,
    /// What the ZFS queries report for any device.
    zfs: ZfsMembership,
    /// The devices under the temp dir's filesystem, as for a ZFS pool.
    members: Option<FsMembers>,
}

fn block(rdev: u64) -> NodeInfo {
    NodeInfo {
        kind: NodeKind::BlockDevice,
        dev: 5,
        ino: rdev,
        rdev,
        len: 0,
        allocated: 0,
    }
}

impl Fake {
    /// `tmp_on` is the disk that holds the temp dir's filesystem (None: unknown).
    fn new(tmp: &TempDir, tmp_on: Option<u64>) -> Self {
        let mut nodes = HashMap::new();
        for (name, dev) in [
            ("sdx", sdx()),
            ("sdx1", sdx1()),
            ("sdy", sdy()),
            ("sdy1", sdy1()),
        ] {
            nodes.insert(PathBuf::from(format!("/fake/dev/{name}")), block(dev));
        }
        nodes.insert(
            PathBuf::from("/fake/dev"),
            NodeInfo {
                kind: NodeKind::Directory,
                dev: 5,
                ino: 1,
                rdev: 0,
                len: 0,
                allocated: 0,
            },
        );
        let mut disks = HashMap::new();
        disks.insert(sdx(), BTreeSet::from([sdx()]));
        disks.insert(sdx1(), BTreeSet::from([sdx()]));
        disks.insert(sdy(), BTreeSet::from([sdy()]));
        disks.insert(sdy1(), BTreeSet::from([sdy()]));
        if let Some(d) = tmp_on {
            let fs_dev = std::fs::metadata(tmp.path()).unwrap().dev();
            disks.insert(fs_dev, BTreeSet::from([d]));
        }
        let sizes = HashMap::from([
            (sdx(), 100 * GIB),
            (sdx1(), 99 * GIB),
            (sdy(), 200 * GIB),
            (sdy1(), 199 * GIB),
        ]);
        Fake {
            nodes,
            disks,
            sizes,
            lbs: Some(512),
            free: 1 << 50,
            mounts: Vec::new(),
            zfs: ZfsMembership::none(),
            members: None,
        }
    }
}

fn nf() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "fake: unknown")
}

impl Probe for Fake {
    fn stat(&self, path: &Path) -> io::Result<NodeInfo> {
        if let Some(n) = self.nodes.get(path) {
            return Ok(*n);
        }
        assert!(
            !path.starts_with("/dev"),
            "test must not stat real devices: {}",
            path.display()
        );
        if path.starts_with("/fake") {
            return Err(nf());
        }
        std::fs::metadata(path).map(|m| NodeInfo::from_metadata(&m))
    }
    fn device_size(&self, dev: u64) -> io::Result<u64> {
        self.sizes.get(&dev).copied().ok_or_else(nf)
    }
    fn logical_block_size(&self, _dev: u64) -> io::Result<u32> {
        self.lbs.ok_or_else(nf)
    }
    fn backing_disks(&self, dev: u64) -> io::Result<BTreeSet<u64>> {
        self.disks.get(&dev).cloned().ok_or_else(nf)
    }
    fn free_bytes(&self, _dir: &Path) -> io::Result<u64> {
        Ok(self.free)
    }
    fn mounts(&self) -> io::Result<Vec<MountEntry>> {
        Ok(self.mounts.clone())
    }
    fn zfs_membership(&self, _path: &Path, _dev: u64) -> ZfsMembership {
        self.zfs.clone()
    }
    fn filesystem_members(&self, _path: &Path, _fs_dev: u64) -> Option<FsMembers> {
        self.members.clone()
    }
}

#[test]
fn imported_zfs_pool_member_is_refused_unless_allowed() {
    let tmp = TempDir::new("zfs");
    let mut fake = Fake::new(&tmp, Some(sdy()));
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "source-zfs"), Outcome::Pass, "{r}");

    fake.zfs = ZfsMembership {
        signatures: Some(vec!["sdx1".into()]),
        imported: Some(vec![("tank".into(), "/dev/disk/by-id/x-part1".into())]),
        notes: Vec::new(),
    };
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "source-zfs"), Outcome::Refuse, "{r}");
    assert!(
        r.to_string().contains("tank (/dev/disk/by-id/x-part1)"),
        "{r}"
    );
    assert!(r.to_string().contains("--allow-zfs-member"), "{r}");

    let allowed = plan_in(&tmp, "/fake/dev/sdx").with_options(ImageOptions {
        allow_zfs_member: true,
        ..ImageOptions::default()
    });
    let r = preflight(&allowed, &fake);
    assert_eq!(outcome(&r, "source-zfs"), Outcome::Warn, "{r}");
    assert!(!r.is_refused(), "{r}");

    // A ZFS label, but no imported pool uses it: a warning.
    fake.zfs.imported = Some(Vec::new());
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "source-zfs"), Outcome::Warn, "{r}");

    // A ZFS label and the pools cannot be listed: refused (cannot prove safe).
    fake.zfs.imported = None;
    fake.zfs.notes = vec!["cannot run zpool: denied".into()];
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "source-zfs"), Outcome::Refuse, "{r}");
    assert!(r.to_string().contains("cannot run zpool"), "{r}");

    // Nothing can be queried: a warning.
    fake.zfs.signatures = None;
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "source-zfs"), Outcome::Warn, "{r}");

    // An image file source is not checked.
    let img = tmp.join("src.img");
    std::fs::write(&img, [0u8; 4096]).unwrap();
    let r = preflight(&plan_in(&tmp, img.to_str().unwrap()), &fake);
    assert!(r.outcome("source-zfs").is_none(), "{r}");
}

fn outcome(r: &PreflightReport, name: &str) -> Outcome {
    r.outcome(name)
        .unwrap_or_else(|| panic!("no check {name}:\n{r}"))
}

fn plan_in(tmp: &TempDir, source: &str) -> ImagePlan {
    ImagePlan::new(source, tmp.join("disk.img"), tmp.join("disk.map"))
        .with_case_log(tmp.join("case.jsonl"))
}

fn write_map(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
}

#[test]
fn new_image_on_another_disk_passes() {
    let tmp = TempDir::new("ok");
    let fake = Fake::new(&tmp, Some(sdy()));
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert!(!r.is_refused(), "{r}");
    assert_eq!(r.warnings().count(), 0, "{r}");
    for name in [
        "source",
        "source-size",
        "distinct-paths",
        "dest",
        "mapfile",
        "case-log",
    ] {
        assert_eq!(outcome(&r, name), Outcome::Pass, "{name}\n{r}");
    }
    for name in [
        "source-mounts",
        "source-zfs",
        "sector-size",
        "overwrite",
        "free-space",
    ] {
        assert_eq!(outcome(&r, name), Outcome::Pass, "{name}\n{r}");
    }
    assert_eq!(r.source_size, Some(100 * GIB));
    assert!(!r.resume);
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["checks"][0]["outcome"], "pass");
}

#[test]
fn missing_source_or_wrong_kind_is_refused() {
    let tmp = TempDir::new("nosrc");
    let fake = Fake::new(&tmp, Some(sdy()));
    let r = preflight(&plan_in(&tmp, "/fake/dev/nothing"), &fake);
    assert_eq!(outcome(&r, "source"), Outcome::Refuse);
    let r = preflight(&plan_in(&tmp, tmp.path().to_str().unwrap()), &fake);
    assert_eq!(
        outcome(&r, "source"),
        Outcome::Refuse,
        "a directory is not a source"
    );
}

#[test]
fn zero_byte_source_is_refused() {
    let tmp = TempDir::new("zero");
    let mut fake = Fake::new(&tmp, Some(sdy()));
    fake.sizes.insert(sdx(), 0);
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "source-size"), Outcome::Refuse, "{r}");
}

#[test]
fn dest_equal_to_source_is_refused() {
    let tmp = TempDir::new("same");
    let fake = Fake::new(&tmp, Some(sdy()));
    let opts = ImageOptions {
        allow_device_dest: true,
        ..ImageOptions::default()
    };
    let plan = ImagePlan::new("/fake/dev/sdx", "/fake/dev/sdx", tmp.join("m")).with_options(opts);
    let r = preflight(&plan, &fake);
    assert_eq!(outcome(&r, "distinct-paths"), Outcome::Refuse, "{r}");
    assert_eq!(outcome(&r, "dest"), Outcome::Refuse, "{r}");
}

#[test]
fn mapfile_equal_to_dest_is_refused() {
    let tmp = TempDir::new("samemap");
    let fake = Fake::new(&tmp, Some(sdy()));
    let plan = ImagePlan::new("/fake/dev/sdx", tmp.join("x"), tmp.join("x"));
    assert_eq!(
        outcome(&preflight(&plan, &fake), "distinct-paths"),
        Outcome::Refuse
    );
    // Through a symlink to the same existing file.
    std::fs::write(tmp.join("real.img"), b"").unwrap();
    symlink(tmp.join("real.img"), tmp.join("link.map")).unwrap();
    let plan = ImagePlan::new("/fake/dev/sdx", tmp.join("real.img"), tmp.join("link.map"));
    assert_eq!(
        outcome(&preflight(&plan, &fake), "distinct-paths"),
        Outcome::Refuse
    );
}

#[test]
fn partition_of_source_or_its_disk_is_refused() {
    let tmp = TempDir::new("part");
    let fake = Fake::new(&tmp, Some(sdy()));
    let opts = ImageOptions {
        allow_device_dest: true,
        ..ImageOptions::default()
    };
    for (src, dest) in [
        ("/fake/dev/sdx", "/fake/dev/sdx1"),
        ("/fake/dev/sdx1", "/fake/dev/sdx"),
    ] {
        let plan = ImagePlan::new(src, dest, tmp.join("m")).with_options(opts.clone());
        let r = preflight(&plan, &fake);
        assert_eq!(outcome(&r, "dest"), Outcome::Refuse, "{src} -> {dest}\n{r}");
    }
    // A partition on a different disk is fine once allowed.
    let plan = ImagePlan::new("/fake/dev/sdx1", "/fake/dev/sdy1", tmp.join("m")).with_options(opts);
    let r = preflight(&plan, &fake);
    assert!(!r.is_refused(), "{r}");
    assert_eq!(outcome(&r, "overwrite"), Outcome::Warn);
}

#[test]
fn device_dest_needs_explicit_permission() {
    let tmp = TempDir::new("devdest");
    let fake = Fake::new(&tmp, Some(sdy()));
    let plan = ImagePlan::new("/fake/dev/sdx", "/fake/dev/sdy", tmp.join("m"));
    let r = preflight(&plan, &fake);
    assert_eq!(outcome(&r, "overwrite"), Outcome::Refuse, "{r}");
    let plan = plan.with_options(ImageOptions {
        allow_device_dest: true,
        ..ImageOptions::default()
    });
    let r = preflight(&plan, &fake);
    assert!(!r.is_refused(), "{r}");
    assert_eq!(
        outcome(&r, "dest-size"),
        Outcome::Pass,
        "200 GiB dest holds a 100 GiB source"
    );
    assert!(r.outcome("free-space").is_none(), "{r}");
}

#[test]
fn smaller_device_dest_is_refused() {
    let tmp = TempDir::new("smalldev");
    let mut fake = Fake::new(&tmp, Some(sdy()));
    let opts = ImageOptions {
        allow_device_dest: true,
        ..ImageOptions::default()
    };
    let plan = ImagePlan::new("/fake/dev/sdx", "/fake/dev/sdy", tmp.join("m")).with_options(opts);
    // One byte short is already too small.
    fake.sizes.insert(sdy(), 100 * GIB - 1);
    let r = preflight(&plan, &fake);
    assert_eq!(outcome(&r, "dest-size"), Outcome::Refuse, "{r}");
    assert!(r.is_refused());
    // Exactly the source size fits.
    fake.sizes.insert(sdy(), 100 * GIB);
    let r = preflight(&plan, &fake);
    assert_eq!(outcome(&r, "dest-size"), Outcome::Pass, "{r}");
    assert!(!r.is_refused(), "{r}");
    // An unreadable dest size only warns.
    fake.sizes.remove(&sdy());
    let r = preflight(&plan, &fake);
    assert_eq!(outcome(&r, "dest-size"), Outcome::Warn, "{r}");
}

#[test]
fn mapfile_or_log_as_device_is_refused() {
    let tmp = TempDir::new("mapdev");
    let fake = Fake::new(&tmp, Some(sdy()));
    let plan = ImagePlan::new("/fake/dev/sdx", tmp.join("i"), "/fake/dev/sdy");
    assert_eq!(
        outcome(&preflight(&plan, &fake), "mapfile"),
        Outcome::Refuse
    );
    let plan = ImagePlan::new("/fake/dev/sdx", tmp.join("i"), tmp.join("m"))
        .with_case_log("/fake/dev/sdy1");
    assert_eq!(
        outcome(&preflight(&plan, &fake), "case-log"),
        Outcome::Refuse
    );
}

#[test]
fn files_on_the_source_drive_are_refused() {
    let tmp = TempDir::new("onsrc");
    // The temp filesystem lives on a partition of the source disk.
    let fake = Fake::new(&tmp, Some(sdx()));
    let opts = ImageOptions {
        event_log: Some(tmp.join("events.log")),
        ..ImageOptions::default()
    };
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx").with_options(opts), &fake);
    for name in ["dest", "mapfile", "event-log", "case-log"] {
        assert_eq!(outcome(&r, name), Outcome::Refuse, "{name}\n{r}");
    }
    // Imaging only partition 1 does not make the rest of the disk a safe target.
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx1"), &fake);
    assert_eq!(outcome(&r, "dest"), Outcome::Refuse, "{r}");
}

#[test]
fn unknown_filesystem_disk_is_refused_unless_allowed() {
    // The temp dir's filesystem has no resolvable disk, as on ZFS or btrfs.
    let tmp = TempDir::new("unknownfs");
    let fake = Fake::new(&tmp, None);
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert!(r.is_refused(), "{r}");
    for name in ["dest", "mapfile", "case-log"] {
        assert_eq!(outcome(&r, name), Outcome::Refuse, "{name}\n{r}");
    }
    assert!(r
        .refusals()
        .any(|c| c.detail.contains("--allow-unverified-placement")));

    let opts = ImageOptions {
        allow_unverified_placement: true,
        ..ImageOptions::default()
    };
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx").with_options(opts), &fake);
    assert!(!r.is_refused(), "{r}");
    for name in ["dest", "mapfile", "case-log"] {
        assert_eq!(outcome(&r, name), Outcome::Warn, "{name}\n{r}");
    }
    assert!(r.warnings().any(|c| c.detail.contains("check by hand")));
    // The warning is part of the serialised report that goes into the case log.
    let json = serde_json::to_string(&r).unwrap();
    assert!(json.contains("allow_unverified_placement"), "{json}");
}

#[test]
fn output_on_zfs_or_btrfs_is_placed_through_its_member_devices() {
    // The temp dir's filesystem has no block device (ZFS, btrfs), but the
    // probe lists the pool's devices: a partition of the other disk.
    let tmp = TempDir::new("poolfs");
    let mut fake = Fake::new(&tmp, None);
    fake.members = Some(FsMembers {
        what: "ZFS pool tank".into(),
        devices: vec![sdy1()],
    });
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert!(!r.is_refused(), "{r}");
    for name in ["dest", "mapfile", "case-log"] {
        assert_eq!(outcome(&r, name), Outcome::Pass, "{name}\n{r}");
    }
    assert!(
        r.checks.iter().any(|c| c.detail.contains("ZFS pool tank")),
        "{r}"
    );

    // The pool is on the source drive: refused, even with the override.
    fake.members = Some(FsMembers {
        what: "ZFS pool tank".into(),
        devices: vec![sdy1(), sdx1()],
    });
    let opts = ImageOptions {
        allow_unverified_placement: true,
        ..ImageOptions::default()
    };
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx").with_options(opts), &fake);
    assert_eq!(outcome(&r, "dest"), Outcome::Refuse, "{r}");
    assert!(r
        .refusals()
        .any(|c| c.detail.contains("stored on the source drive")));

    // A member whose disk cannot be found: unverifiable, as before.
    fake.members = Some(FsMembers {
        what: "btrfs".into(),
        devices: vec![makedev(259, 99)],
    });
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "dest"), Outcome::Refuse, "{r}");
    assert!(r
        .refusals()
        .any(|c| c.detail.contains("--allow-unverified-placement")));
}

#[test]
fn mount_sources_are_parsed() {
    let text = "59 43 0:48 / /srv/tank rw,noatime shared:123 - zfs tank rw,xattr\n\
                63 59 0:49 / /srv/a\\040b rw - zfs tank/a\\040b rw\n\
                70 1 0:51 /@home /home rw,relatime - btrfs /dev/sdy1 rw,space_cache\n\
                garbage line\n\
                1 2 x:y / / rw - ext4 /dev/sda1 rw\n";
    let m = parse_mount_sources(text);
    assert_eq!(m.len(), 3, "{m:?}");
    assert_eq!(
        (m[0].dev, m[0].fs_type.as_str(), m[0].source.as_str()),
        (makedev(0, 48), "zfs", "tank")
    );
    assert_eq!(m[1].source, "tank/a b");
    assert_eq!(
        (m[2].fs_type.as_str(), m[2].source.as_str()),
        ("btrfs", "/dev/sdy1")
    );
}

#[test]
fn image_file_source_needs_no_placement_proof() {
    // Copying an image file: any disk will do, even one that cannot be resolved.
    let tmp = TempDir::new("filesrc-unknownfs");
    let fake = Fake::new(&tmp, None);
    let src = tmp.join("source.img");
    std::fs::write(&src, [0u8; 4096]).unwrap();
    let r = preflight(&plan_in(&tmp, src.to_str().unwrap()), &fake);
    assert!(!r.is_refused(), "{r}");
    assert_eq!(outcome(&r, "dest"), Outcome::Pass, "{r}");
}

#[test]
fn unknown_source_topology_is_refused_unless_allowed() {
    let tmp = TempDir::new("srctopo");
    let mut fake = Fake::new(&tmp, Some(sdy()));
    fake.disks.remove(&sdx1());
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx1"), &fake);
    assert_eq!(outcome(&r, "source-topology"), Outcome::Warn, "{r}");
    assert_eq!(outcome(&r, "dest"), Outcome::Refuse, "{r}");
    let opts = ImageOptions {
        allow_unverified_placement: true,
        ..ImageOptions::default()
    };
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx1").with_options(opts), &fake);
    assert!(!r.is_refused(), "{r}");
    assert_eq!(outcome(&r, "dest"), Outcome::Warn, "{r}");
    // A file known to be on the source device is refused even with the override.
    let mut fake = Fake::new(&tmp, Some(sdx1()));
    fake.disks.remove(&sdx1());
    let opts = ImageOptions {
        allow_unverified_placement: true,
        ..ImageOptions::default()
    };
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx1").with_options(opts), &fake);
    assert_eq!(outcome(&r, "dest"), Outcome::Refuse, "{r}");
}

#[test]
fn device_dest_with_unknown_disks_is_refused_unless_allowed() {
    let tmp = TempDir::new("devtopo");
    let mut fake = Fake::new(&tmp, Some(sdy()));
    fake.disks.remove(&sdy());
    let opts = ImageOptions {
        allow_device_dest: true,
        ..ImageOptions::default()
    };
    let plan =
        ImagePlan::new("/fake/dev/sdx", "/fake/dev/sdy", tmp.join("m")).with_options(opts.clone());
    assert_eq!(outcome(&preflight(&plan, &fake), "dest"), Outcome::Refuse);
    let plan = plan.with_options(ImageOptions {
        allow_unverified_placement: true,
        ..opts.clone()
    });
    assert_eq!(outcome(&preflight(&plan, &fake), "dest"), Outcome::Warn);
    // The source device itself is refused even when its disks are unknown.
    let plan = ImagePlan::new("/fake/dev/sdx", "/fake/dev/sdx", tmp.join("m")).with_options(
        ImageOptions {
            allow_unverified_placement: true,
            ..opts
        },
    );
    assert_eq!(outcome(&preflight(&plan, &fake), "dest"), Outcome::Refuse);
}

#[test]
fn missing_directory_is_refused() {
    let tmp = TempDir::new("nodir");
    let fake = Fake::new(&tmp, Some(sdy()));
    let plan = ImagePlan::new("/fake/dev/sdx", tmp.join("i"), tmp.join("no/such/dir/m"));
    let r = preflight(&plan, &fake);
    assert_eq!(outcome(&r, "mapfile"), Outcome::Refuse, "{r}");
    let plan = ImagePlan::new("/fake/dev/sdx", tmp.path(), tmp.join("m"));
    assert_eq!(
        outcome(&preflight(&plan, &fake), "dest"),
        Outcome::Refuse,
        "dest is a directory"
    );
}

const SMALL_MAP: &str = "0x1000 ? 1\n0 0x1000 +\n0x1000 0x1000 ?\n";

#[test]
fn existing_dest_without_mapfile_is_refused() {
    let tmp = TempDir::new("exists");
    let fake = Fake::new(&tmp, Some(sdy()));
    std::fs::write(tmp.join("disk.img"), [1u8; 4096]).unwrap();
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "overwrite"), Outcome::Refuse, "{r}");
    assert!(!r.resume);
}

#[test]
fn empty_existing_dest_warns() {
    let tmp = TempDir::new("empty");
    let fake = Fake::new(&tmp, Some(sdy()));
    std::fs::write(tmp.join("disk.img"), b"").unwrap();
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "overwrite"), Outcome::Warn, "{r}");
}

#[test]
fn resume_with_matching_mapfile() {
    let tmp = TempDir::new("resume");
    let fake = Fake::new(&tmp, Some(sdy()));
    std::fs::write(tmp.join("disk.img"), [1u8; 0x2000]).unwrap();
    write_map(&tmp.join("disk.map"), SMALL_MAP);
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert!(!r.is_refused(), "{r}");
    assert!(r.resume);
    assert_eq!(outcome(&r, "overwrite"), Outcome::Pass);
}

#[test]
fn resume_with_mismatched_mapfile_is_refused() {
    let tmp = TempDir::new("mismatch");
    let fake = Fake::new(&tmp, Some(sdy()));
    std::fs::write(tmp.join("disk.img"), [1u8; 0x2000]).unwrap();
    let cases = [
        // Covers more than the 100 GiB source.
        format!("0 + 1\n0 {} +\n", 101 * GIB),
        // Records rescued data beyond the end of dest.
        "0 + 1\n0 0x4000 +\n".to_string(),
        // Records no progress: the old dest would be overwritten.
        "0 ? 1\n0 0x4000 ?\n".to_string(),
        // Not a mapfile.
        "hello world\n".to_string(),
    ];
    for text in cases {
        write_map(&tmp.join("disk.map"), &text);
        let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
        assert_eq!(outcome(&r, "overwrite"), Outcome::Refuse, "{text}\n{r}");
        assert!(!r.resume);
    }
}

#[test]
fn mapfile_with_progress_but_no_dest_is_refused() {
    let tmp = TempDir::new("orphan");
    let fake = Fake::new(&tmp, Some(sdy()));
    write_map(&tmp.join("disk.map"), SMALL_MAP);
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "overwrite"), Outcome::Refuse, "{r}");
    write_map(&tmp.join("disk.map"), "0 ? 1\n0 0x1000 ?\n");
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "overwrite"), Outcome::Warn, "{r}");
}

#[test]
fn low_free_space_only_warns() {
    let tmp = TempDir::new("free");
    let mut fake = Fake::new(&tmp, Some(sdy()));
    fake.free = 10 * GIB;
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert!(!r.is_refused(), "{r}");
    assert_eq!(outcome(&r, "free-space"), Outcome::Warn);
}

#[test]
fn mounted_source_is_refused_or_warned() {
    let tmp = TempDir::new("mounts");
    let mut fake = Fake::new(&tmp, Some(sdy()));
    fake.mounts = vec![
        MountEntry {
            dev: sdy1(),
            mount_point: "/srv".into(),
            read_only: false,
        },
        MountEntry {
            dev: sdx1(),
            mount_point: "/media/old".into(),
            read_only: true,
        },
        MountEntry {
            dev: makedev(0, 42),
            mount_point: "/tank".into(),
            read_only: false,
        },
    ];
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "source-mounts"), Outcome::Warn, "{r}");
    fake.mounts[1].read_only = false;
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "source-mounts"), Outcome::Refuse, "{r}");
    assert!(r.refusals().any(|c| c.detail.contains("/media/old")));
}

#[test]
fn sector_size_mismatch_warns() {
    let tmp = TempDir::new("lbs");
    let mut fake = Fake::new(&tmp, Some(sdy()));
    fake.lbs = Some(4096);
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(outcome(&r, "sector-size"), Outcome::Warn);
    let opts = ImageOptions {
        sector_size: Some(4096),
        ..ImageOptions::default()
    };
    let r = preflight(&plan_in(&tmp, "/fake/dev/sdx").with_options(opts), &fake);
    assert_eq!(outcome(&r, "sector-size"), Outcome::Pass);
}

#[test]
fn prepare_fills_in_the_sector_size() {
    let tmp = TempDir::new("autolbs");
    let mut fake = Fake::new(&tmp, Some(sdy()));
    fake.lbs = Some(4096);
    let (plan, r) = prepare(plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(plan.options.sector_size, Some(4096));
    assert_eq!(outcome(&r, "sector-size"), Outcome::Pass, "{r}");
    assert!(!r.is_refused(), "{r}");
    assert_eq!(r.warnings().count(), 0, "{r}");
    for pass in plan.passes() {
        assert!(pass.shell_line().contains("--sector-size=4096"), "{pass:?}");
    }
    // An explicit value is kept, and a mismatch still warns.
    let opts = ImageOptions {
        sector_size: Some(512),
        ..ImageOptions::default()
    };
    let (plan, r) = prepare(plan_in(&tmp, "/fake/dev/sdx").with_options(opts), &fake);
    assert_eq!(plan.options.sector_size, Some(512));
    assert_eq!(outcome(&r, "sector-size"), Outcome::Warn, "{r}");
}

#[test]
fn unreadable_sector_size_warns_and_is_left_unset() {
    let tmp = TempDir::new("nolbs");
    let mut fake = Fake::new(&tmp, Some(sdy()));
    fake.lbs = None;
    let (plan, r) = prepare(plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(plan.options.sector_size, None);
    assert_eq!(outcome(&r, "sector-size"), Outcome::Warn, "{r}");
    assert!(!r.is_refused(), "{r}");
    // Nonsense values are not used either.
    fake.lbs = Some(1000);
    let (plan, _) = prepare(plan_in(&tmp, "/fake/dev/sdx"), &fake);
    assert_eq!(plan.options.sector_size, None);
}

#[test]
fn prepare_leaves_file_sources_alone() {
    let tmp = TempDir::new("filelbs");
    let fake = Fake::new(&tmp, Some(sdy()));
    let src = tmp.join("source.img");
    std::fs::write(&src, [0u8; 4096]).unwrap();
    let (plan, r) = prepare(plan_in(&tmp, src.to_str().unwrap()), &fake);
    assert_eq!(plan.options.sector_size, None);
    assert!(r.outcome("sector-size").is_none(), "{r}");
}

#[test]
fn image_file_source_with_real_probe() {
    // Copying an image file to another file uses the real probe: stat and statvfs on
    // temporary files only, no device.
    let tmp = TempDir::new("filesrc");
    let src = tmp.join("source.img");
    std::fs::write(&src, [7u8; 8192]).unwrap();
    let probe = LinuxProbe::default();
    let plan = ImagePlan::new(&src, tmp.join("copy.img"), tmp.join("copy.map"));
    let r = preflight(&plan, &probe);
    assert!(!r.is_refused(), "{r}");
    assert_eq!(r.source_size, Some(8192));
    assert_eq!(outcome(&r, "free-space"), Outcome::Pass, "{r}");
    let plan = ImagePlan::new(&src, &src, tmp.join("copy.map"));
    assert_eq!(
        outcome(&preflight(&plan, &probe), "distinct-paths"),
        Outcome::Refuse
    );
}

#[test]
fn linux_probe_reads_a_fake_sysfs_tree() {
    // A sysfs-shaped tree in a temp dir: sda with partition sda1, sdb, and dm-0
    // stacked on sda1 and sdb.
    let tmp = TempDir::new("sysfs");
    let sys = tmp.path();
    let disk_a = sys.join("devices/pci0/block/sda");
    let part_a = disk_a.join("sda1");
    let disk_b = sys.join("devices/pci1/block/sdb");
    let dm = sys.join("devices/virtual/block/dm-0");
    for d in [
        &part_a,
        &disk_b,
        &dm.join("slaves"),
        &disk_a.join("queue"),
        &disk_b.join("queue"),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::create_dir_all(sys.join("dev/block")).unwrap();
    let put = |p: PathBuf, s: &str| std::fs::write(p, s).unwrap();
    put(disk_a.join("dev"), "8:0\n");
    put(disk_a.join("size"), "1000\n");
    put(disk_a.join("queue/logical_block_size"), "4096\n");
    put(part_a.join("dev"), "8:1\n");
    put(part_a.join("size"), "800\n");
    put(part_a.join("partition"), "1\n");
    put(disk_b.join("dev"), "8:16\n");
    put(disk_b.join("size"), "2000\n");
    put(disk_b.join("queue/logical_block_size"), "512\n");
    put(dm.join("dev"), "253:0\n");
    put(dm.join("size"), "2800\n");
    symlink(&part_a, dm.join("slaves/sda1")).unwrap();
    symlink(&disk_b, dm.join("slaves/sdb")).unwrap();
    for (name, target) in [
        ("8:0", &disk_a),
        ("8:1", &part_a),
        ("8:16", &disk_b),
        ("253:0", &dm),
    ] {
        symlink(target, sys.join("dev/block").join(name)).unwrap();
    }
    let mountinfo = tmp.join("mountinfo");
    put(
        mountinfo.clone(),
        "25 1 253:0 / /data rw,relatime - ext4 /dev/mapper/vg-data rw\n",
    );
    let probe = LinuxProbe {
        sysfs: sys.to_path_buf(),
        mountinfo,
    };

    let (sda, sda1, sdb, dm0) = (
        makedev(8, 0),
        makedev(8, 1),
        makedev(8, 16),
        makedev(253, 0),
    );
    assert_eq!(probe.backing_disks(sda).unwrap(), BTreeSet::from([sda]));
    assert_eq!(probe.backing_disks(sda1).unwrap(), BTreeSet::from([sda]));
    assert_eq!(
        probe.backing_disks(dm0).unwrap(),
        BTreeSet::from([sda, sdb])
    );
    assert!(
        probe.backing_disks(makedev(0, 50)).is_err(),
        "anonymous devices are unknown"
    );
    assert_eq!(probe.device_size(sda1).unwrap(), 800 * 512);
    assert_eq!(probe.device_size(dm0).unwrap(), 2800 * 512);
    assert_eq!(
        probe.logical_block_size(sda1).unwrap(),
        4096,
        "partitions use the disk's queue"
    );
    assert_eq!(probe.logical_block_size(sdb).unwrap(), 512);
    let m = probe.mounts().unwrap();
    assert_eq!((m[0].dev, m[0].read_only), (dm0, false));
    assert!(probe.free_bytes(tmp.path()).unwrap() > 0);
}
