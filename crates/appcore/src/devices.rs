// SPDX-License-Identifier: GPL-3.0-or-later
//! The Drives page's model: what an optical drive or a disk is, what it can
//! do, how the drive database knows it and how it is connected. Optical
//! drives are described from `optical identify --json` (read-only INQUIRY,
//! GET CONFIGURATION, MODE SENSE and READ TOC style commands, sent by the
//! CLI); the connection and disk firmware revision come from sysfs (plain
//! file reads, nothing reaches a device).
//!
//! Provenance: original code. Field meanings per MMC-6 (Profile List,
//! Core feature Physical Interface Standard, CD Read feature, mode page
//! 2Ah) as already parsed by `drivesalvage-core`; the sysfs layout per the
//! Linux ABI documents (Documentation/ABI/stable/sysfs-bus-usb: `idVendor`,
//! `idProduct`, `manufacturer`, `product`, `speed`;
//! Documentation/ABI/testing/sysfs-bus-pci: `vendor`, `device`;
//! sysfs-class-scsi_host: `proc_name`; the SCSI device attributes
//! `vendor`, `model`, `rev`; Documentation/ABI/testing/sysfs-class-nvme
//! style `model`, `firmware_rev`, `transport`).

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::Result;

/// What the drive database (`crates/diag`, seed data from public sources)
/// knows about an optical drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbMatch {
    pub id: String,
    pub name: String,
    /// Read offset correction in samples (AccurateRip convention).
    pub read_offset: Option<i32>,
    pub write_offset: Option<i32>,
    pub quirks: Vec<String>,
    pub chipset: Option<String>,
    /// "low", "medium" or "high".
    pub confidence: &'static str,
    /// Seed data (from public lists, not checked on a drive here).
    pub seed: bool,
    pub sources: usize,
}

/// The drive database's entry for an INQUIRY vendor and product.
pub fn db_match(vendor: &str, product: &str) -> Option<DbMatch> {
    use drivesalvage_diag::db::Confidence;
    use drivesalvage_diag::glob;
    drivesalvage_diag::Db::builtin()
        .optical_drives
        .iter()
        .find(|d| glob::any(&d.vendor, vendor) && glob::any(&d.product, product))
        .map(|d| DbMatch {
            id: d.id.clone(),
            name: d.name.clone(),
            read_offset: d.read_offset,
            write_offset: d.write_offset,
            quirks: d.quirks.clone(),
            chipset: d.chipset.clone(),
            confidence: match d.confidence {
                Confidence::Low => "low",
                Confidence::Medium => "medium",
                Confidence::High => "high",
            },
            seed: d.seed,
            sources: d.sources.len(),
        })
}

/// The drive database's lines for the page: (label, value).
pub fn db_lines(m: &DbMatch) -> Vec<(String, String)> {
    let mut v = vec![("Entry".to_owned(), m.name.clone())];
    v.push((
        "Read offset".into(),
        m.read_offset
            .map_or("not known".into(), |o| format!("{o:+} samples")),
    ));
    if let Some(w) = m.write_offset {
        v.push(("Write offset".into(), format!("{w:+} samples")));
    }
    if let Some(c) = &m.chipset {
        v.push(("Chipset".into(), c.clone()));
    }
    v.push((
        "Quirks".into(),
        if m.quirks.is_empty() {
            "none known".into()
        } else {
            m.quirks.join(", ")
        },
    ));
    v.push((
        "Confidence".into(),
        format!(
            "{}{} ({} source{})",
            m.confidence,
            if m.seed { ", seed data" } else { "" },
            m.sources,
            if m.sources == 1 { "" } else { "s" }
        ),
    ));
    v
}

/// MMC-6 Core feature, Physical Interface Standard.
pub fn interface_name(n: u64) -> &'static str {
    match n {
        0 => "unspecified",
        1 => "SCSI",
        2 => "ATAPI",
        3..=4 | 6 => "IEEE 1394",
        5 => "Fibre Channel",
        7 => "Serial ATAPI",
        8 => "USB",
        0xffff => "vendor unique",
        _ => "other",
    }
}

/// An optical drive as `optical identify` saw it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpticalView {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub serial: Option<String>,
    /// The Firmware Information feature's date.
    pub firmware_date: Option<String>,
    pub interface: Option<String>,
    /// Every medium profile the drive lists (MMC Profile List).
    pub profiles: Vec<String>,
    /// Media it reports writing (mode page 2Ah), when reported.
    pub writes: Vec<String>,
    /// What it can do: (label, value, good) — `good` false marks a
    /// limitation worth noticing.
    pub capabilities: Vec<(String, String, bool)>,
    /// The medium now: "DVD-R", "no disc".
    pub medium: String,
    /// Steps of the identify that failed.
    pub errors: Vec<String>,
}

fn s(v: &Value) -> String {
    v.as_str()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn yes(b: bool) -> String {
    if b { "yes" } else { "no" }.into()
}

/// The view of an `optical identify --json` output (its `result`, or the
/// whole envelope).
pub fn optical_view(v: &Value) -> Result<OpticalView> {
    let r = if v.get("result").is_some() {
        &v["result"]
    } else {
        v
    };
    let inq = &r["inquiry"];
    if !inq.is_object() {
        return Err("not an optical identify report".into());
    }
    let conf = &r["configuration"];
    let page = &r["capabilities_page"];
    let sum = &r["summary"];
    let mut o = OpticalView {
        vendor: s(&inq["vendor"]),
        product: s(&inq["product"]),
        revision: s(&inq["revision"]),
        serial: Some(s(&r["serial"]))
            .filter(|x| !x.is_empty())
            .or_else(|| Some(s(&conf["serial_number"])).filter(|x| !x.is_empty())),
        firmware_date: Some(s(&conf["firmware_date"])).filter(|x| !x.is_empty()),
        interface: conf["physical_interface"]
            .as_u64()
            .map(|n| interface_name(n).to_owned()),
        ..OpticalView::default()
    };
    o.profiles = conf["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .take(64)
        .map(|p| s(&p["name"]))
        .filter(|n| !n.is_empty())
        .collect();
    o.profiles.dedup();
    if page.is_object() {
        for (k, name) in [
            ("cd_r_write", "CD-R"),
            ("cd_rw_write", "CD-RW"),
            ("dvd_r_write", "DVD-R"),
            ("dvd_ram_write", "DVD-RAM"),
        ] {
            if page[k] == true {
                o.writes.push(name.into());
            }
        }
    }
    let mut cap = |l: &str, v: String, good: bool| o.capabilities.push((l.into(), v, good));
    match sum["c2_pointers"].as_bool() {
        Some(b) => cap("C2 error pointers", yes(b), b),
        None => cap("C2 error pointers", "not reported".into(), false),
    }
    let raw = sum["raw_cd_read"] == true;
    cap("Raw CD read (READ CD)", yes(raw), raw);
    if conf["cd_read"].is_object() {
        cap("CD-TEXT", yes(conf["cd_read"]["cd_text"] == true), true);
    }
    if page.is_object() {
        let acc = page["cdda_accurate"] == true;
        cap("Accurate audio stream", yes(acc), acc);
        cap(
            "ISRC / catalogue number",
            format!(
                "{} / {}",
                yes(page["isrc"] == true),
                yes(page["upc"] == true)
            ),
            true,
        );
        if let Some(b) = page["buffer_kib"].as_u64().filter(|b| *b > 0) {
            cap("Buffer", format!("{b} KiB"), true);
        }
        cap(
            "Loading",
            match page["loading_mechanism"].as_u64() {
                Some(0) => "caddy",
                Some(1) => "tray",
                Some(2) => "pop-up",
                Some(4) | Some(5) => "changer",
                _ => "other",
            }
            .into(),
            true,
        );
    }
    if sum["read_continuous"] == true {
        cap(
            "Read continuous (RC)",
            "on: cooked reads are refused".into(),
            false,
        );
    }
    let prot: Vec<String> = sum["protection_features"]
        .as_array()
        .into_iter()
        .flatten()
        .take(16)
        .map(s)
        .collect();
    if !prot.is_empty() {
        cap("Protection features (reported only)", prot.join(", "), true);
    }
    o.medium = if r["ready"] == true {
        Some(s(&conf["current_profile_name"]))
            .filter(|n| !n.is_empty() && n != "none")
            .unwrap_or_else(|| "a disc".into())
    } else {
        "no disc".into()
    };
    o.errors = r["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .take(32)
        .map(|e| format!("{}: {}", s(&e["step"]), s(&e["error"])))
        .collect();
    Ok(o)
}

/// `optical identify DEVICE --json` (read-only commands) as a view.
pub fn optical_identify(dev: &Path) -> Result<OpticalView> {
    let d = drivesalvage::api::run(&[
        "optical".into(),
        "identify".into(),
        dev.display().to_string(),
        "--json".into(),
    ]);
    let v: Value = serde_json::from_str(&d.out).map_err(|_| {
        crate::human::error(if d.err.trim().is_empty() {
            "the drive did not answer"
        } else {
            &d.err
        })
    })?;
    optical_view(&v)
}

/// One step of the way from the computer to a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    /// "PCI", "USB", "SCSI host", "NVMe", "Platform", "Device".
    pub kind: &'static str,
    pub name: String,
    pub detail: String,
}

fn attr(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name))
        .map(|s| {
            s.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(120)
                .collect()
        })
        .unwrap_or_default()
}

fn is_pci_addr(n: &str) -> bool {
    let b = n.as_bytes();
    b.len() == 12
        && b[4] == b':'
        && b[7] == b':'
        && b[10] == b'.'
        && n.chars()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7 | 10) || c.is_ascii_hexdigit())
}

fn hex_id(v: &str) -> String {
    v.trim_start_matches("0x").to_owned()
}

/// The connection of block device `block` (`sr1`, `sdb`, `nvme0n1`) from
/// sysfs under `sys`: the PCI controller, USB devices, SCSI host (and its
/// driver) and the device, in order.
pub fn transport_path(sys: &Path, block: &str) -> Vec<Hop> {
    if block.is_empty() || block.contains('/') || block.contains("..") {
        return Vec::new();
    }
    let Ok(real) = fs::canonicalize(sys.join("class/block").join(block).join("device")) else {
        return Vec::new();
    };
    let mut hops = Vec::new();
    let mut dir = PathBuf::new();
    for c in real.components() {
        dir.push(c);
        let Some(n) = c.as_os_str().to_str() else {
            continue;
        };
        if is_pci_addr(n) {
            let class = attr(&dir, "class");
            let what = match class.get(..6) {
                Some("0x0c03") => "USB controller",
                Some("0x0106") => "SATA controller",
                Some("0x0108") => "NVMe controller",
                Some("0x0104") => "RAID controller",
                Some("0x0107") | Some("0x0100") => "SCSI/SAS controller",
                Some("0x0604") => "PCI bridge",
                _ => "PCI device",
            };
            if what == "PCI bridge" {
                continue;
            }
            hops.push(Hop {
                kind: "PCI",
                name: what.into(),
                detail: format!(
                    "{n} · {}:{}",
                    hex_id(&attr(&dir, "vendor")),
                    hex_id(&attr(&dir, "device"))
                ),
            });
        } else if dir.join("idVendor").is_file() && !n.starts_with("usb") {
            let name = [attr(&dir, "manufacturer"), attr(&dir, "product")]
                .into_iter()
                .filter(|x| !x.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let speed = attr(&dir, "speed");
            hops.push(Hop {
                kind: "USB",
                name: if name.is_empty() {
                    "USB device".into()
                } else {
                    name
                },
                detail: format!(
                    "{}:{} · port {n}{}",
                    attr(&dir, "idVendor"),
                    attr(&dir, "idProduct"),
                    if speed.is_empty() {
                        String::new()
                    } else {
                        format!(" · {speed} Mbit/s")
                    }
                ),
            });
        } else if n.starts_with("host") && n[4..].chars().all(|c| c.is_ascii_digit()) && n.len() > 4
        {
            let driver = attr(&dir.join("scsi_host").join(n), "proc_name");
            hops.push(Hop {
                kind: "SCSI host",
                name: n.into(),
                detail: if driver.is_empty() {
                    "driver not known".into()
                } else {
                    format!("driver {driver}")
                },
            });
        } else if n.starts_with("nvme") && n[4..].chars().all(|c| c.is_ascii_digit()) && n.len() > 4
        {
            hops.push(Hop {
                kind: "NVMe",
                name: n.into(),
                detail: [
                    attr(&dir, "model"),
                    attr(&dir, "transport"),
                    attr(&dir, "firmware_rev"),
                ]
                .into_iter()
                .filter(|x| !x.is_empty())
                .collect::<Vec<_>>()
                .join(" · "),
            });
        } else if n == "platform" || n == "virtual" {
            hops.push(Hop {
                kind: "Platform",
                name: n.into(),
                detail: "not a physical bus (a virtual or platform device)".into(),
            });
        }
    }
    // The device itself: a SCSI address H:C:T:L.
    let last = real
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_owned();
    if last.split(':').count() == 4 && last.split(':').all(|p| p.parse::<u32>().is_ok()) {
        hops.push(Hop {
            kind: "Device",
            name: format!("SCSI {last}"),
            detail: [
                attr(&real, "vendor"),
                attr(&real, "model"),
                attr(&real, "rev"),
            ]
            .into_iter()
            .filter(|x| !x.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        });
    }
    hops
}

/// The firmware revision of a block device without asking the device: for
/// an ATA disk the whole revision udev's ata_id read (`E:ID_REVISION=` in
/// `/run/udev/data/bMAJ:MIN` next to `sys`; SCSI `rev` holds only 4
/// characters of it, or the USB bridge's own, often empty), else sysfs (SCSI
/// `rev`, NVMe `firmware_rev`).
pub fn firmware_revision(sys: &Path, block: &str) -> Option<String> {
    if block.contains('/') || block.contains("..") {
        return None;
    }
    if let Some(r) = udev_ata_revision(sys, block) {
        return Some(r);
    }
    let dev = sys.join("class/block").join(block).join("device");
    [attr(&dev, "rev"), attr(&dev, "firmware_rev")]
        .into_iter()
        .find(|x| !x.is_empty())
}

fn udev_ata_revision(sys: &Path, block: &str) -> Option<String> {
    let majmin = fs::read_to_string(sys.join("class/block").join(block).join("dev")).ok()?;
    let data = sys
        .parent()?
        .join("run/udev/data")
        .join(format!("b{}", majmin.trim()));
    let text = fs::read_to_string(data).ok()?;
    let var = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix("E:")?.strip_prefix(k)?.strip_prefix('='))
    };
    if var("ID_ATA") != Some("1") {
        return None;
    }
    var("ID_REVISION")
        .map(|r| {
            r.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(40)
                .collect::<String>()
        })
        .filter(|r| !r.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_identify_report_as_a_view() {
        let v = json!({"result": {
            "inquiry": {"vendor": "DSTEST  ", "product": "Virtual BD-RE", "revision": "1.00"},
            "configuration": {
                "current_profile_name": "DVD-R",
                "physical_interface": 8,
                "profiles": [{"name": "CD-ROM"}, {"name": "CD-R"}, {"name": "DVD-R"}],
                "cd_read": {"cd_text": true, "c2_flags": true},
                "firmware_date": "2024-01-02 03:04:05"
            },
            "capabilities_page": {"cd_r_write": true, "cdda_accurate": true, "isrc": true,
                "upc": false, "buffer_kib": 2048, "loading_mechanism": 1},
            "summary": {"c2_pointers": true, "raw_cd_read": true, "read_continuous": true,
                "protection_features": ["CSS"]},
            "ready": true,
            "errors": [{"step": "READ TOC", "error": "timeout"}]
        }});
        let o = optical_view(&v).unwrap();
        assert_eq!(o.vendor, "DSTEST");
        assert_eq!(o.interface.as_deref(), Some("USB"));
        assert_eq!(o.profiles, ["CD-ROM", "CD-R", "DVD-R"]);
        assert_eq!(o.writes, ["CD-R"]);
        assert_eq!(o.medium, "DVD-R");
        assert!(o
            .capabilities
            .iter()
            .any(|c| c.0 == "Buffer" && c.1 == "2048 KiB"));
        assert!(o
            .capabilities
            .iter()
            .any(|c| c.0.starts_with("Read continuous") && !c.2));
        assert_eq!(o.errors, ["READ TOC: timeout"]);
        assert!(optical_view(&json!({"x": 1})).is_err());
        // Hostile values are cut, not trusted.
        let h = json!({"inquiry": {"vendor": "\u{7}".repeat(5000)}, "configuration": {"profiles": "x"}});
        let o = optical_view(&h).unwrap();
        assert!(o.vendor.is_empty() && o.profiles.is_empty() && o.medium == "no disc");
    }

    #[test]
    fn database_lines() {
        let m = DbMatch {
            id: "x".into(),
            name: "Demo drive".into(),
            read_offset: Some(6),
            write_offset: None,
            quirks: vec![],
            chipset: None,
            confidence: "medium",
            seed: true,
            sources: 1,
        };
        let l = db_lines(&m);
        assert_eq!(l[1].1, "+6 samples");
        assert_eq!(l.last().unwrap().1, "medium, seed data (1 source)");
        assert!(db_match("NO SUCH VENDOR", "NO SUCH DRIVE").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn connection_from_a_fake_sysfs() {
        let root = std::env::temp_dir().join(format!("ds-appcore-sys-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let pci = root.join("devices/pci0000:00/0000:00:14.0");
        let usb = pci.join("usb2/2-1");
        let dev = usb.join("2-1:1.0/host6/target6:0:0/6:0:0:0");
        fs::create_dir_all(&dev).unwrap();
        fs::create_dir_all(usb.join("2-1:1.0/host6/scsi_host/host6")).unwrap();
        let w = |p: PathBuf, s: &str| fs::write(p, s).unwrap();
        w(pci.join("class"), "0x0c0330\n");
        w(pci.join("vendor"), "0x8086\n");
        w(pci.join("device"), "0xa36d\n");
        w(usb.join("idVendor"), "152d\n");
        w(usb.join("idProduct"), "2338\n");
        w(usb.join("product"), "USB to ATA/ATAPI Bridge\n");
        w(usb.join("speed"), "480\n");
        w(
            usb.join("2-1:1.0/host6/scsi_host/host6/proc_name"),
            "usb-storage\n",
        );
        w(dev.join("vendor"), "DSTEST  \n");
        w(dev.join("model"), "Virtual DVD\n");
        w(dev.join("rev"), "1.00\n");
        fs::create_dir_all(root.join("class/block/sr5")).unwrap();
        std::os::unix::fs::symlink(&dev, root.join("class/block/sr5/device")).unwrap();
        let hops = transport_path(&root, "sr5");
        let kinds: Vec<_> = hops.iter().map(|h| h.kind).collect();
        assert_eq!(kinds, ["PCI", "USB", "SCSI host", "Device"], "{hops:?}");
        assert_eq!(hops[0].name, "USB controller");
        assert!(hops[1].detail.starts_with("152d:2338") && hops[1].detail.ends_with("480 Mbit/s"));
        assert_eq!(hops[2].detail, "driver usb-storage");
        assert_eq!(hops[3].detail, "DSTEST Virtual DVD 1.00");
        assert_eq!(firmware_revision(&root, "sr5").as_deref(), Some("1.00"));
        assert!(transport_path(&root, "../etc").is_empty());
        assert!(transport_path(&root, "sr9").is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ata_firmware_from_udev_behind_a_bridge() {
        // A JMicron JM20337 leaves SCSI `rev` empty; ata_id has the disk's.
        let t = std::env::temp_dir().join(format!("ds-appcore-fw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        let sys = t.join("sys");
        let dev = sys.join("devices/usb/host6/6:0:0:0");
        fs::create_dir_all(sys.join("class/block/sdb")).unwrap();
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("rev"), "    \n").unwrap();
        fs::write(sys.join("class/block/sdb/dev"), "8:16\n").unwrap();
        std::os::unix::fs::symlink(&dev, sys.join("class/block/sdb/device")).unwrap();
        assert_eq!(firmware_revision(&sys, "sdb"), None);
        let udev = t.join("run/udev/data");
        fs::create_dir_all(&udev).unwrap();
        fs::write(udev.join("b8:16"), "E:ID_ATA=1\nE:ID_REVISION=HP3215A2\n").unwrap();
        assert_eq!(firmware_revision(&sys, "sdb").as_deref(), Some("HP3215A2"));
        // Not an ATA disk: udev's revision is not used.
        fs::write(udev.join("b8:16"), "E:ID_REVISION=XYZ\n").unwrap();
        assert_eq!(firmware_revision(&sys, "sdb"), None);
        fs::remove_dir_all(t).unwrap();
    }
}
