// SPDX-License-Identifier: GPL-3.0-or-later
//! `--read-timeout`'s sysfs setting: set, moved after a reconnect, and restored on
//! every way out (normal restore, early return, panic, a device that went away),
//! against a fake sysfs and a temporary directory. No real sysfs is written.
//!
//! Provenance: our own tests; a fake sysfs only.

mod common;

use std::collections::HashMap;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

use drivesalvage_image::scsi_timeout::{SysfsTimeout, TimeoutAttr, TimeoutGuard};

/// Disk name to timeout; a missing name is a device that is gone.
#[derive(Clone, Default)]
struct Fake {
    values: Arc<Mutex<HashMap<String, u32>>>,
    /// Writes fail with this errno.
    deny: Arc<Mutex<Option<i32>>>,
}

impl Fake {
    fn with(disks: &[(&str, u32)]) -> Fake {
        let f = Fake::default();
        for (d, v) in disks {
            f.values.lock().unwrap().insert(d.to_string(), *v);
        }
        f
    }
    fn get(&self, d: &str) -> Option<u32> {
        self.values.lock().unwrap().get(d).copied()
    }
    fn unplug(&self, d: &str) {
        self.values.lock().unwrap().remove(d);
    }
    fn plug(&self, d: &str, v: u32) {
        self.values.lock().unwrap().insert(d.to_string(), v);
    }
}

impl TimeoutAttr for Fake {
    fn read(&self, disk: &str) -> io::Result<u32> {
        self.get(disk)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }
    fn write(&self, disk: &str, secs: u32) -> io::Result<()> {
        if let Some(e) = *self.deny.lock().unwrap() {
            return Err(io::Error::from_raw_os_error(e));
        }
        match self.values.lock().unwrap().get_mut(disk) {
            Some(v) => {
                *v = secs;
                Ok(())
            }
            None => Err(io::Error::from(io::ErrorKind::NotFound)),
        }
    }
    fn describe(&self, disk: &str) -> String {
        format!("/fake/block/{disk}/device/timeout")
    }
}

#[test]
fn set_then_restored() {
    let f = Fake::with(&[("sdb", 30)]);
    let (g, set) = TimeoutGuard::apply(Box::new(f.clone()), "sdb", 5).unwrap();
    assert_eq!(f.get("sdb"), Some(5));
    assert_eq!(
        (set.action, set.before, set.after),
        ("set", Some(30), Some(5))
    );
    let r = g.restore();
    assert_eq!(r.action, "restored");
    assert!(!r.is_failure());
    assert_eq!(f.get("sdb"), Some(30));
}

#[test]
fn restored_on_early_return_and_on_panic() {
    let f = Fake::with(&[("sdb", 30)]);
    fn fails() -> Result<(), String> {
        Err("something failed".into())
    }
    fn early(f: &Fake) -> Result<(), String> {
        let (_g, _) = TimeoutGuard::apply(Box::new(f.clone()), "sdb", 7).unwrap();
        assert_eq!(f.get("sdb"), Some(7));
        fails()?;
        unreachable!()
    }
    assert!(early(&f).is_err());
    assert_eq!(f.get("sdb"), Some(30));

    let r = catch_unwind(AssertUnwindSafe(|| {
        let (_g, _) = TimeoutGuard::apply(Box::new(f.clone()), "sdb", 7).unwrap();
        assert_eq!(f.get("sdb"), Some(7));
        panic!("boom");
    }));
    assert!(r.is_err());
    assert_eq!(f.get("sdb"), Some(30));
}

#[test]
fn follows_the_disk_to_its_new_node() {
    let f = Fake::with(&[("sdb", 30)]);
    let (mut g, _) = TimeoutGuard::apply(Box::new(f.clone()), "sdb", 5).unwrap();
    // Unplugged: the setting went with the node. Back as sdc with the default.
    f.unplug("sdb");
    f.plug("sdc", 30);
    let ch = g.move_to("sdc").unwrap();
    assert_eq!(ch.len(), 2);
    assert_eq!(ch[0].action, "gone");
    assert!(!ch[0].is_failure());
    assert_eq!(ch[1].action, "moved");
    assert_eq!(f.get("sdc"), Some(5));
    assert_eq!(g.disk(), "sdc");
    // Gone again before the end: restoring is moot, not a failure.
    f.unplug("sdc");
    let r = g.restore();
    assert_eq!(r.action, "gone");
    assert!(!r.is_failure());

    // Back under the same name: the new node's value is the one to restore.
    let f = Fake::with(&[("sdb", 45)]);
    let (mut g, _) = TimeoutGuard::apply(Box::new(f.clone()), "sdb", 5).unwrap();
    f.unplug("sdb");
    f.plug("sdb", 30);
    let ch = g.move_to("sdb").unwrap();
    assert_eq!(ch.len(), 1);
    assert_eq!(f.get("sdb"), Some(5));
    drop(g);
    assert_eq!(f.get("sdb"), Some(30));

    // The same node that never went away keeps its original.
    let f = Fake::with(&[("sdb", 45)]);
    let (mut g, _) = TimeoutGuard::apply(Box::new(f.clone()), "sdb", 5).unwrap();
    g.move_to("sdb").unwrap();
    assert_eq!(g.original(), 45);
    assert_eq!(g.restore().action, "restored");
    assert_eq!(f.get("sdb"), Some(45));
}

#[test]
fn refusals_and_failed_restores_are_reported() {
    // Not root: nothing changes and the error says why.
    let f = Fake::with(&[("sdb", 30)]);
    *f.deny.lock().unwrap() = Some(libc::EACCES);
    let e = TimeoutGuard::apply(Box::new(f.clone()), "sdb", 5).unwrap_err();
    assert!(e.to_string().contains("needs root"), "{e}");
    assert_eq!(f.get("sdb"), Some(30));
    // No such attribute (an NVMe disk, a file): refused.
    let f = Fake::default();
    assert!(TimeoutGuard::apply(Box::new(f), "nvme0n1", 5).is_err());
    // A restore that fails while the device is there is a loud failure.
    let f = Fake::with(&[("sdb", 30)]);
    let (g, _) = TimeoutGuard::apply(Box::new(f.clone()), "sdb", 5).unwrap();
    *f.deny.lock().unwrap() = Some(libc::EPERM);
    let r = g.restore();
    assert!(r.is_failure());
    assert!(r.detail.contains("WARNING") && r.detail.contains("echo 30"));
}

#[test]
fn the_sysfs_attribute_is_read_and_written_in_place() {
    let tmp = common::TempDir::new("sysfs-timeout");
    let dev = tmp.join("block/sdb/device");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(dev.join("timeout"), "30\n").unwrap();
    let s = SysfsTimeout {
        sysfs: tmp.path().to_path_buf(),
    };
    assert_eq!(s.read("sdb").unwrap(), 30);
    {
        let (_g, _) = TimeoutGuard::apply(Box::new(s.clone()), "sdb", 8).unwrap();
        assert_eq!(std::fs::read_to_string(dev.join("timeout")).unwrap(), "8\n");
    }
    assert_eq!(
        std::fs::read_to_string(dev.join("timeout")).unwrap(),
        "30\n"
    );
    // A missing attribute is never created, and odd names are refused.
    assert!(s.write("sdc", 5).is_err());
    assert!(!tmp.join("block/sdc").exists());
    for bad in ["", "../sdb", "..", "sd/b"] {
        assert!(s.read(bad).is_err(), "{bad}");
    }
}
