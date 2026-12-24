// SPDX-License-Identifier: GPL-3.0-or-later
//! The disks of the machine (HDD, SSD, NVMe, USB) from sysfs, and a short SMART
//! health verdict from `drivesalvage logs --json`.
//!
//! Provenance: original code from the Linux sysfs block ABI
//! (Documentation/ABI/stable/sysfs-block: `size` in 512-byte units, `removable`,
//! `queue/rotational`, `queue/logical_block_size`, `device/model`,
//! `device/vendor`), SPC-4 VPD page 80h (unit serial number: 4-byte header,
//! then the serial) and the udev database (`/run/udev/data/bMAJ:MIN`,
//! `E:ID_SERIAL_SHORT=`, and `E:ID_ATA=1` with `E:ID_MODEL_ENC=` (`\xNN`
//! escaped) and `E:ID_ATA_ROTATION_RATE_RPM=` from udev's ata_id for an ATA
//! disk's own model and media), and the SCSI transport path from sysfs
//! (`drivesalvage::scsidisk::transport_path`: host, host driver, USB bridge).
//! Nothing here sends a command to a device.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// How a disk is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bus {
    Usb,
    Sata,
    Nvme,
    Mmc,
    /// Behind a SCSI host adapter: SAS/RAID HBA or parallel SCSI.
    Scsi,
    Virtual,
    Other,
}

impl Bus {
    pub fn name(self) -> &'static str {
        match self {
            Bus::Usb => "USB",
            Bus::Sata => "SATA/SAS",
            Bus::Nvme => "NVMe",
            Bus::Mmc => "SD/MMC",
            Bus::Scsi => "SCSI/SAS",
            Bus::Virtual => "virtual",
            Bus::Other => "other",
        }
    }
}

/// One whole disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disk {
    /// Kernel name (`sdb`, `nvme0n1`).
    pub name: String,
    /// Device node.
    pub node: PathBuf,
    pub model: String,
    pub vendor: String,
    pub serial: Option<String>,
    pub size: u64,
    pub logical_block: u32,
    pub rotational: bool,
    pub removable: bool,
    pub bus: Bus,
    /// Mount points of the disk and its partitions.
    pub mounts: Vec<String>,
    /// The running system lives on it (/, /boot, /home, /usr, /var, swap).
    pub system: bool,
    /// The SCSI transport path in one line (`sd*` disks): bus, USB bridge
    /// and speed, host driver, host and H:C:T:L.
    pub transport: Option<String>,
}

impl Disk {
    /// "Samsung SSD 870 (sdb, 1.0 TB, USB)".
    pub fn title(&self) -> String {
        let model = [self.vendor.trim(), self.model.trim()]
            .iter()
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("ata"))
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        let model = if model.is_empty() {
            "Unknown disk".to_owned()
        } else {
            model
        };
        format!(
            "{model} ({}, {})",
            self.name,
            crate::human::bytes(self.size)
        )
    }

    pub fn kind(&self) -> &'static str {
        match (self.bus, self.rotational) {
            (Bus::Nvme, _) => "NVMe SSD",
            (Bus::Mmc, _) => "memory card",
            (Bus::Scsi, true) => "SCSI hard disk",
            (Bus::Scsi, false) => "SCSI SSD",
            (_, true) => "hard disk",
            (Bus::Usb, false) => "USB flash or SSD",
            (_, false) => "SSD",
        }
    }
}

fn read(p: &Path) -> Option<String> {
    fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Names of disks worth imaging (no loop, RAM, zram, device-mapper, ZFS
/// volume or optical devices).
pub fn is_disk_name(n: &str) -> bool {
    let skip = ["loop", "ram", "zram", "dm-", "md", "zd", "sr", "fd", "nbd"];
    !skip.iter().any(|p| n.starts_with(p))
}

/// The serial from VPD page 80h (SPC-4 7.8.15): byte 3 is the length.
pub fn vpd80_serial(b: &[u8]) -> Option<String> {
    let len = usize::from(*b.get(3)?);
    let s = b.get(4..4 + len.min(b.len().saturating_sub(4)))?;
    let s: String = String::from_utf8_lossy(s)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let s = s.trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// Every disk under `sys` (normally `/sys`), with mount information from
/// `mounts` (the text of /proc/self/mounts) and `swaps` (/proc/swaps), and
/// udev data under `udev` (normally /run/udev/data).
pub fn scan(sys: &Path, udev: &Path, mounts: &str, swaps: &str) -> Vec<Disk> {
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir(sys.join("block")) else {
        return out;
    };
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !is_disk_name(&name) {
            continue;
        }
        let base = e.path();
        let real = fs::canonicalize(&base).unwrap_or_else(|_| base.clone());
        let real_s = real.to_string_lossy();
        let path = name
            .starts_with("sd")
            .then(|| drivesalvage::scsidisk::transport_path(sys, &name))
            .flatten();
        let scsi_hba = path
            .as_ref()
            .is_some_and(|p| matches!(p.bus, "SAS/RAID HBA" | "parallel SCSI (SPI)"));
        let bus = if real_s.contains("/usb") {
            Bus::Usb
        } else if name.starts_with("nvme") {
            Bus::Nvme
        } else if name.starts_with("mmcblk") {
            Bus::Mmc
        } else if scsi_hba {
            Bus::Scsi
        } else if real_s.contains("/virtual/") || real_s.contains("/pseudo") {
            Bus::Virtual
        } else if real_s.contains("/ata") || name.starts_with("sd") {
            Bus::Sata
        } else {
            Bus::Other
        };
        let size = read(&base.join("size"))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
            .saturating_mul(512);
        if size == 0 {
            continue;
        }
        let dev = base.join("device");
        let mut model = read(&dev.join("model")).unwrap_or_default();
        let mut vendor = read(&dev.join("vendor")).unwrap_or_default();
        let udev_text = read(&base.join("dev"))
            .and_then(|majmin| fs::read_to_string(udev.join(format!("b{majmin}"))).ok())
            .unwrap_or_default();
        let udev_var = |key: &str| {
            udev_text
                .lines()
                .find_map(|l| l.strip_prefix("E:")?.strip_prefix(key)?.strip_prefix('='))
                .map(str::to_owned)
        };
        // An ATA disk (udev's ata_id answered, also behind a USB bridge): its
        // own model from ATA IDENTIFY. INQUIRY says "ATA" with the model cut
        // to 16 characters, or a USB bridge's split of it ("WXC-R1-2" +
        // "56GB" for "WXC-R1-256GB").
        let mut rotational = read(&base.join("queue/rotational")).as_deref() == Some("1");
        if udev_var("ID_ATA").as_deref() == Some("1") {
            if let Some(m) = udev_var("ID_MODEL_ENC")
                .map(|m| udev_unescape(&m).trim().to_owned())
                .filter(|m| !m.is_empty())
            {
                model = m;
                vendor = "ATA".to_owned();
            }
            // The kernel marks every usb-storage disk rotational; IDENTIFY's
            // nominal media rotation rate (0 = solid state) knows better.
            if let Some(rpm) = udev_var("ID_ATA_ROTATION_RATE_RPM") {
                rotational = rpm.trim() != "0";
            }
        }
        let udev_serial = || udev_var("ID_SERIAL_SHORT");
        let serial = read(&dev.join("serial"))
            .or_else(|| {
                fs::read(dev.join("vpd_pg80"))
                    .ok()
                    .and_then(|b| vpd80_serial(&b))
            })
            .or_else(udev_serial);
        let parts: Vec<String> = fs::read_dir(&base)
            .into_iter()
            .flatten()
            .flatten()
            .map(|p| p.file_name().to_string_lossy().into_owned())
            .filter(|p| p.starts_with(&name))
            .collect();
        let belongs = |devname: &str| {
            devname
                .strip_prefix("/dev/")
                .is_some_and(|d| d == name || parts.iter().any(|p| p == d))
        };
        let mut mounts_of = Vec::new();
        for l in mounts.lines() {
            let mut f = l.split_whitespace();
            if let (Some(d), Some(m)) = (f.next(), f.next()) {
                if belongs(d) {
                    mounts_of.push(m.replace("\\040", " "));
                }
            }
        }
        let swap = swaps
            .lines()
            .skip(1)
            .filter_map(|l| l.split_whitespace().next())
            .any(belongs);
        let system = swap
            || mounts_of.iter().any(|m| {
                ["/", "/boot", "/boot/efi", "/home", "/usr", "/var"].contains(&m.as_str())
            });
        out.push(Disk {
            node: PathBuf::from("/dev").join(&name),
            model,
            vendor,
            serial,
            size,
            logical_block: read(&base.join("queue/logical_block_size"))
                .and_then(|s| s.parse().ok())
                .unwrap_or(512),
            rotational,
            removable: read(&base.join("removable")).as_deref() == Some("1"),
            bus,
            mounts: mounts_of,
            system,
            transport: path.map(|p| p.summary()),
            name,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Undo udev's `\xNN` escapes (`ID_MODEL_ENC` and the like). Invalid
/// escapes and bytes that do not make UTF-8 are kept as they are or replaced.
pub fn udev_unescape(s: &str) -> String {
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

/// The root the device lists come from: `/`, or `DRIVESALVAGE_UI_SYSROOT`
/// (a fake `sys/` and `dev/` tree for tests and screenshots, so no real
/// device is ever opened by them).
pub fn sys_root() -> PathBuf {
    std::env::var_os("DRIVESALVAGE_UI_SYSROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// The disks of this machine.
pub fn list() -> Vec<Disk> {
    let root = sys_root();
    let mut disks = scan(
        &root.join("sys"),
        &root.join("run/udev/data"),
        &fs::read_to_string("/proc/self/mounts").unwrap_or_default(),
        &fs::read_to_string("/proc/swaps").unwrap_or_default(),
    );
    if root != Path::new("/") {
        for d in &mut disks {
            d.node = root.join("dev").join(&d.name);
        }
    }
    disks
}

/// Optical drives (`/dev/srN`).
pub fn optical_drives() -> Vec<PathBuf> {
    let mut r: Vec<_> = fs::read_dir(sys_root().join("dev"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_prefix("sr"))
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|e| e.path())
        .collect();
    r.sort();
    r
}

/// How healthy SMART says a disk is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Good,
    Unknown,
    Warning,
    Failing,
}

/// A SMART verdict with its reasons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Health {
    pub level: Level,
    pub text: String,
}

impl Health {
    pub fn unknown(why: impl Into<String>) -> Health {
        Health {
            level: Level::Unknown,
            text: why.into(),
        }
    }
}

/// The verdict from `logs --json` output (`result` of the envelope). Counts
/// the conventional ATA attributes for reallocated (5), reported
/// uncorrectable (187), pending (197) and offline-uncorrectable (198)
/// sectors, the last self-test result, and the NVMe critical warnings and
/// media errors. SCSI disks carry their own verdict (`health.verdict`:
/// good, watch, failing, unknown), used as it is.
pub fn health(logs: &Value) -> Health {
    let r = &logs["result"];
    let mut reasons = Vec::new();
    let mut level = Level::Good;
    let mut worse = |l: Level, why: String, reasons: &mut Vec<String>| {
        level = level.max(l);
        reasons.push(why);
    };
    if let Some(v) = r["health"]["verdict"].as_str() {
        // SCSI (`logs --type scsi`): the verdict is already made.
        let level = match v {
            "good" => Level::Good,
            "watch" => Level::Warning,
            "failing" => Level::Failing,
            _ => Level::Unknown,
        };
        let why: Vec<&str> = r["health"]["reasons"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        return Health {
            level,
            text: if why.is_empty() {
                "no warnings".into()
            } else {
                why.join("; ")
            },
        };
    }
    if let Some(h) = r.get("smart_health").filter(|h| !h.is_null()) {
        let warnings: Vec<&str> = h["critical_warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !warnings.is_empty() {
            worse(
                Level::Failing,
                format!("critical warning: {}", warnings.join(", ")),
                &mut reasons,
            );
        }
        if let Some(n) = h["media_errors"].as_u64().filter(|n| *n > 0) {
            worse(Level::Warning, format!("{n} media errors"), &mut reasons);
        }
        if let Some(n) = h["percentage_used"].as_u64().filter(|n| *n >= 90) {
            worse(
                Level::Warning,
                format!("{n}% of rated life used"),
                &mut reasons,
            );
        }
    } else if let Some(s) = r.get("smart").filter(|s| !s.is_null()) {
        for a in s["attributes"].as_array().into_iter().flatten() {
            let raw = a["raw"].as_u64().unwrap_or(0) & 0xFFFF_FFFF;
            let what = match a["id"].as_u64() {
                Some(5) => "reallocated sectors",
                Some(187) => "reported uncorrectable errors",
                Some(197) => "pending sectors",
                Some(198) => "offline uncorrectable sectors",
                _ => continue,
            };
            if raw > 0 {
                let l = if raw >= 100 || what == "pending sectors" {
                    Level::Failing
                } else {
                    Level::Warning
                };
                worse(l, format!("{raw} {what}"), &mut reasons);
            }
        }
        let st = s["self_test_status"].as_u64().unwrap_or(0);
        // ACS-3 7.30.6.3: 3..=8 are failed self-tests.
        if (3..=8).contains(&st) {
            worse(
                Level::Failing,
                format!(
                    "last self-test: {}",
                    s["self_test_status_text"].as_str().unwrap_or("failed")
                ),
                &mut reasons,
            );
        }
    } else {
        return Health::unknown("no SMART data");
    }
    Health {
        level,
        text: if reasons.is_empty() {
            "no warnings".into()
        } else {
            reasons.join("; ")
        },
    }
}

/// Read SMART through `drivesalvage logs` (read-only commands; needs access
/// to the device node, usually root). Runs on a worker thread.
pub fn smart(node: &Path) -> (Health, String) {
    let n = node.to_string_lossy().into_owned();
    let d = drivesalvage::api::run(&["logs".into(), n.clone(), "--json".into()]);
    match serde_json::from_str::<Value>(&d.out) {
        Ok(v) if v.get("result").is_some() => {
            let text = drivesalvage::api::run(&["logs".into(), n]).out;
            (health(&v), text)
        }
        Ok(v) => {
            let e = v["fatal_error"]["error"]
                .as_str()
                .unwrap_or("SMART not available")
                .to_owned();
            (Health::unknown(crate::human::error(&e)), e)
        }
        Err(_) => {
            let e = if d.err.is_empty() { d.out } else { d.err };
            (Health::unknown(crate::human::error(&e)), e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn w(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    #[test]
    fn scans_a_fake_sysfs() {
        let t = std::env::temp_dir().join(format!("ds-ui-sys-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        let dev = t.join("devices/pci0/usb1/1-1/host0/target0/0:0:0:0/block/sdb");
        w(&dev.join("size"), "1953525168\n");
        w(&dev.join("device/model"), "Portable SSD    \n");
        w(&dev.join("device/vendor"), "Samsung \n");
        w(&dev.join("dev"), "8:16\n");
        w(&dev.join("queue/rotational"), "0\n");
        w(&dev.join("removable"), "0\n");
        fs::create_dir_all(dev.join("sdb1")).unwrap();
        let mut vpd = vec![0, 0x80, 0, 6];
        vpd.extend_from_slice(b"S5ABC1");
        w(&dev.join("device/vpd_pg80"), "");
        fs::write(dev.join("device/vpd_pg80"), vpd).unwrap();
        let nv = t.join("devices/pci0/nvme/nvme0/nvme0n1");
        w(&nv.join("size"), "1000215216\n");
        w(&nv.join("device/model"), "PM981\n");
        w(&nv.join("device/serial"), "NV123 \n");
        w(&nv.join("queue/rotational"), "0\n");
        let lo = t.join("devices/virtual/block/loop0");
        w(&lo.join("size"), "100\n");
        fs::create_dir_all(t.join("sys/block")).unwrap();
        for (name, target) in [("sdb", &dev), ("nvme0n1", &nv), ("loop0", &lo)] {
            std::os::unix::fs::symlink(target, t.join("sys/block").join(name)).unwrap();
        }
        let mounts = "/dev/sdb1 /media/x\\040y ext4 rw 0 0\n/dev/nvme0n1p2 / ext4 rw 0 0\n";
        let disks = scan(&t.join("sys"), &t.join("udev"), mounts, "Filename\n");
        assert_eq!(disks.len(), 2);
        let (n, s) = (&disks[0], &disks[1]);
        assert_eq!(s.name, "sdb");
        assert_eq!(s.bus, Bus::Usb);
        assert_eq!(s.serial.as_deref(), Some("S5ABC1"));
        assert_eq!(s.size, 1953525168 * 512);
        assert_eq!(s.mounts, vec!["/media/x y"]);
        assert!(!s.system);
        assert_eq!(s.kind(), "USB flash or SSD");
        // No sys/class/block in this tree: no transport path.
        assert_eq!(s.transport, None);
        assert!(s.title().starts_with("Samsung Portable SSD (sdb, "));
        assert_eq!(n.bus, Bus::Nvme);
        assert_eq!(n.serial.as_deref(), Some("NV123"));
        // A partition named like the disk is not mounted, so not a system disk.
        assert!(!n.system);
        fs::remove_dir_all(t).unwrap();
    }

    #[test]
    fn ata_disk_behind_a_bridge_gets_its_own_model() {
        // Seen on a JMicron JM20337: INQUIRY splits the ATA model into the
        // vendor and product fields; udev's ata_id has the whole model.
        let t = std::env::temp_dir().join(format!("ds-ui-sys-ata-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        let dev = t.join("devices/pci0/usb1/1-2/host6/target6:0:0/6:0:0:0/block/sdb");
        w(&dev.join("size"), "500118192\n");
        w(&dev.join("device/model"), "56GB            \n");
        w(&dev.join("device/vendor"), "WXC-R1-2\n");
        w(&dev.join("dev"), "8:16\n");
        w(&dev.join("queue/rotational"), "1\n");
        w(
            &t.join("udev/b8:16"),
            "S:disk/by-id/x\nE:ID_ATA=1\nE:ID_MODEL=WXC-R1-256GB\n\
             E:ID_MODEL_ENC=WXC-R1-256GB\\x20\\x20\\x20\nE:ID_SERIAL_SHORT=SER1\n\
             E:ID_ATA_ROTATION_RATE_RPM=0\n",
        );
        fs::create_dir_all(t.join("sys/block")).unwrap();
        std::os::unix::fs::symlink(&dev, t.join("sys/block/sdb")).unwrap();
        let disks = scan(&t.join("sys"), &t.join("udev"), "", "Filename\n");
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].model, "WXC-R1-256GB");
        assert_eq!(disks[0].serial.as_deref(), Some("SER1"));
        // An SSD, although the kernel says rotational for usb-storage.
        assert!(!disks[0].rotational);
        assert!(
            disks[0].title().starts_with("WXC-R1-256GB (sdb, "),
            "{}",
            disks[0].title()
        );
        // Without ata_id's answer the INQUIRY strings stay.
        w(&t.join("udev/b8:16"), "E:ID_SERIAL_SHORT=SER1\n");
        let disks = scan(&t.join("sys"), &t.join("udev"), "", "Filename\n");
        assert_eq!(
            (disks[0].vendor.as_str(), disks[0].model.as_str()),
            ("WXC-R1-2", "56GB")
        );
        assert!(disks[0].rotational);
        assert_eq!(udev_unescape("A\\x20B\\xZZ\\x"), "A B\\xZZ\\x");
        fs::remove_dir_all(t).unwrap();
    }

    #[test]
    fn vpd_serial_is_bounded() {
        assert_eq!(
            vpd80_serial(&[0, 0x80, 0, 200, b'A', b'B']).as_deref(),
            Some("AB")
        );
        assert_eq!(vpd80_serial(&[0, 0x80]), None);
        assert_eq!(vpd80_serial(&[0, 0x80, 0, 2, b' ', 0]), None);
    }

    #[test]
    fn smart_verdicts() {
        let ata = |raw5: u64, st: u64| {
            json!({"result": {"smart": {"attributes": [
                {"id": 5, "raw": raw5}, {"id": 9, "raw": 12345}
            ], "self_test_status": st, "self_test_status_text": "read failure"}}})
        };
        assert_eq!(health(&ata(0, 0)).level, Level::Good);
        let h = health(&ata(8, 0));
        assert_eq!(h.level, Level::Warning);
        assert_eq!(h.text, "8 reallocated sectors");
        assert_eq!(health(&ata(0, 7)).level, Level::Failing);
        let nv = json!({"result": {"smart_health": {"critical_warnings": ["spare below threshold"], "media_errors": 2, "percentage_used": 3}}});
        let h = health(&nv);
        assert_eq!(h.level, Level::Failing);
        assert!(h.text.contains("2 media errors"));
        assert_eq!(health(&json!({"result": {}})).level, Level::Unknown);
        // SCSI: the verdict of `logs --type scsi` is used as it is.
        let scsi = |v: &str, why: &[&str]| json!({"result": {"vendor": "SEAGATE", "health": {"verdict": v, "reasons": why}}});
        let h = health(&scsi("watch", &["4 grown defects", "temperature 62 C"]));
        assert_eq!(h.level, Level::Warning);
        assert_eq!(h.text, "4 grown defects; temperature 62 C");
        assert_eq!(
            health(&scsi("failing", &["failure predicted"])).level,
            Level::Failing
        );
        let h = health(&scsi("good", &[]));
        assert_eq!((h.level, h.text.as_str()), (Level::Good, "no warnings"));
        assert_eq!(health(&scsi("unknown", &[])).level, Level::Unknown);
    }

    #[test]
    fn scsi_disks_have_their_own_kind() {
        let mut d = Disk {
            name: "sdc".into(),
            node: "/dev/sdc".into(),
            model: "ST373455LW".into(),
            vendor: "SEAGATE".into(),
            serial: None,
            size: 73 << 30,
            logical_block: 512,
            rotational: true,
            removable: false,
            bus: Bus::Scsi,
            mounts: Vec::new(),
            system: false,
            transport: Some("parallel SCSI (SPI), aic7xxx, host2 2:0:3:0".into()),
        };
        assert_eq!(d.kind(), "SCSI hard disk");
        assert_eq!(d.bus.name(), "SCSI/SAS");
        d.rotational = false;
        assert_eq!(d.kind(), "SCSI SSD");
    }
}
