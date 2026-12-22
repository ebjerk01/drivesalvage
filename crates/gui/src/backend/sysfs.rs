// SPDX-License-Identifier: GPL-3.0-or-later
//! Optical drives from sysfs and their volume labels from the udev
//! database: plain file reads, no command reaches a device.
//!
//! Provenance: original code over the Linux sysfs ABI
//! (Documentation/ABI/stable/sysfs-block, the SCSI device attributes
//! `vendor` and `model`) and the udev database files under /run/udev/data
//! (`b<major>:<minor>`, `E:KEY=VALUE` lines, as written by systemd-udevd).
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use super::DriveInfo;

/// Which drives the app may use. The default is every `srN`; a filter keeps
/// the app away from drives it must not touch (tests on a machine whose
/// drives are in use): by INQUIRY vendor as sysfs shows it, or by node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub vendor: Option<String>,
    pub devices: Vec<PathBuf>,
}

impl Filter {
    /// From `DRIVESALVAGE_GUI_VENDOR` and `DRIVESALVAGE_GUI_DRIVES`
    /// (colon-separated device nodes).
    pub fn from_env() -> Filter {
        Filter {
            vendor: std::env::var("DRIVESALVAGE_GUI_VENDOR")
                .ok()
                .filter(|v| !v.trim().is_empty()),
            devices: std::env::var_os("DRIVESALVAGE_GUI_DRIVES")
                .map(|v| std::env::split_paths(&v).collect())
                .unwrap_or_default(),
        }
    }

    pub fn allows(&self, d: &DriveInfo) -> bool {
        if let Some(v) = &self.vendor {
            if d.vendor.trim() != v.trim() {
                return false;
            }
        }
        self.devices.is_empty() || self.devices.iter().any(|p| p == &d.device)
    }
}

fn attr(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// The `srN` drives under `sys` (normally `/sys`), sorted by number.
pub fn optical_drives(sys: &Path, filter: &Filter) -> Vec<DriveInfo> {
    let mut found: Vec<(u32, DriveInfo)> = fs::read_dir(sys.join("class/block"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_owned();
            let n: u32 = name.strip_prefix("sr")?.parse().ok()?;
            let dev = e.path().join("device");
            Some((
                n,
                DriveInfo {
                    device: PathBuf::from("/dev").join(&name),
                    vendor: attr(&dev.join("vendor")),
                    model: attr(&dev.join("model")),
                },
            ))
        })
        .filter(|(_, d)| filter.allows(d))
        .collect();
    found.sort_by_key(|(n, _)| *n);
    found.into_iter().map(|(_, d)| d).collect()
}

/// The file-system label udev recorded for a block device, if any.
pub fn label(sys: &Path, udev: &Path, device: &Path) -> Option<String> {
    let name = device.file_name()?.to_str()?;
    let dev = attr(&sys.join("class/block").join(name).join("dev"));
    if dev.is_empty() {
        return None;
    }
    let text = fs::read_to_string(udev.join(format!("b{dev}"))).ok()?;
    parse_label(&text)
}

/// `E:ID_FS_LABEL=...` from a udev database file. udev escapes unsafe
/// characters as `\xNN` in `ID_FS_LABEL_ENC`; the plain value is enough here.
pub fn parse_label(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("E:ID_FS_LABEL="))
        .map(|s| s.chars().filter(|c| !c.is_control()).take(128).collect())
        .filter(|s: &String| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_sys(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ds-gui-sys-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (n, vendor, model, dev) in [
            ("sr10", "DSTEST", "Virtual DVD", "11:10"),
            ("sr2", "ASUS", "BW-16D1HT", "11:2"),
            ("sda", "ATA", "Disk", "8:0"),
        ] {
            let d = root.join("class/block").join(n).join("device");
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("vendor"), format!("{vendor}  \n")).unwrap();
            fs::write(d.join("model"), model).unwrap();
            fs::write(root.join("class/block").join(n).join("dev"), dev).unwrap();
        }
        fs::create_dir_all(root.join("udev")).unwrap();
        fs::write(
            root.join("udev/b11:10"),
            "S:disk/by-id/x\nE:ID_FS_TYPE=iso9660\nE:ID_FS_LABEL=HOLIDAY_2024\n",
        )
        .unwrap();
        root
    }

    #[test]
    fn drives_are_listed_and_filtered() {
        let root = fake_sys("list");
        let all = optical_drives(&root, &Filter::default());
        assert_eq!(
            all.iter().map(|d| d.device.clone()).collect::<Vec<_>>(),
            [PathBuf::from("/dev/sr2"), PathBuf::from("/dev/sr10")]
        );
        assert_eq!(all[0].name(), "ASUS BW-16D1HT");
        let only = optical_drives(
            &root,
            &Filter {
                vendor: Some("DSTEST".into()),
                devices: Vec::new(),
            },
        );
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].device, PathBuf::from("/dev/sr10"));
        let none = optical_drives(
            &root,
            &Filter {
                vendor: Some("DSTEST".into()),
                devices: vec![PathBuf::from("/dev/sr2")],
            },
        );
        assert!(none.is_empty());
        assert_eq!(
            label(&root, &root.join("udev"), Path::new("/dev/sr10")).as_deref(),
            Some("HOLIDAY_2024")
        );
        assert_eq!(
            label(&root, &root.join("udev"), Path::new("/dev/sr2")),
            None
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hostile_udev_files_do_not_hurt() {
        assert_eq!(parse_label(""), None);
        assert_eq!(parse_label("E:ID_FS_LABEL="), None);
        assert_eq!(parse_label("E:ID_FS_LABEL=a\u{7}b"), Some("ab".into()));
        let long = format!("E:ID_FS_LABEL={}", "x".repeat(10_000));
        assert_eq!(parse_label(&long).unwrap().len(), 128);
    }
}
