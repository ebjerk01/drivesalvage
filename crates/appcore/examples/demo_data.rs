// SPDX-License-Identifier: GPL-3.0-or-later
//! Makes real job data for trying the app and for its screenshots, with the
//! same code paths as the window, against generated media only:
//! `demo_data ROOT` creates under ROOT a source folder of files, a damaged
//! DVD backed up through the in-process virtual drive (two passes, three
//! damaged areas), its export, a converted and verified BIN/CUE, a disk
//! rescue of an image file and a cancelled one, error-correction data with
//! a damaged copy of the image, and the settings, job index
//! and work logs (XDG_CONFIG_HOME / XDG_STATE_HOME are set to ROOT/config and
//! ROOT/state). Nothing touches a real device.
//!
//! Provenance: original code over the app and CLI libraries; all media are
//! generated.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage_appcore::{images, make_job, rescue, Job, Settings};
use drivesalvage_master::{plan, Options, ScanOptions, Time, Tree};
use drivesalvage_vdrive::{in_process, DriveConfig, MediaKind, Medium, Replay, VirtualDrive};

/// A fake `sys/` and `dev/` with two disks (no device nodes, so nothing
/// can be opened), for DRIVESALVAGE_UI_SYSROOT.
fn fake_sysroot(r: &Path) -> std::io::Result<()> {
    let disks = [
        (
            "sdb",
            "devices/pci0000:00/usb2/2-1/host6/target6:0:0/6:0:0:0/block/sdb",
            "Flash Disk",
            "Generic",
            "1",
            62_521_344u64,
            "0",
        ),
        (
            "sdc",
            "devices/pci0000:00/ata3/host2/target2:0:0/2:0:0:0/block/sdc",
            "WDC WD10EZEX-08W",
            "ATA",
            "0",
            1_953_525_168,
            "1",
        ),
    ];
    fs::create_dir_all(r.join("sys/block"))?;
    fs::create_dir_all(r.join("dev"))?;
    for (name, path, model, vendor, removable, sectors, rot) in disks {
        let d = r.join("sys").join(path);
        fs::create_dir_all(d.join("device"))?;
        fs::create_dir_all(d.join("queue"))?;
        fs::write(d.join("size"), format!("{sectors}\n"))?;
        fs::write(d.join("device/model"), format!("{model}\n"))?;
        fs::write(d.join("device/vendor"), format!("{vendor}\n"))?;
        fs::write(d.join("removable"), format!("{removable}\n"))?;
        fs::write(d.join("queue/rotational"), format!("{rot}\n"))?;
        let mut vpd = vec![0u8, 0x80, 0, 12];
        vpd.extend_from_slice(format!("DEMO{name:0>8}").as_bytes());
        fs::write(d.join("device/vpd_pg80"), vpd)?;
        let link = r.join("sys/block").join(name);
        if !link.exists() {
            std::os::unix::fs::symlink(&d, link)?;
        }
    }
    Ok(())
}

/// `dir/photos.iso` and `dir/photos.map`: three generated photos and a PNG;
/// one sector of the first two photos unreadable.
fn photos(dir: &Path) -> std::io::Result<()> {
    use drivesalvage_salvage::testkit::{jpeg_encode, png_encode, JpegSpec};
    let src = dir.join("source/DCIM/100HOLID");
    fs::create_dir_all(&src)?;
    let (w, h) = (640usize, 480usize);
    let mut pics = Vec::new();
    for (n, shift) in [(1u8, 0usize), (2, 90), (3, 180)] {
        let rgb: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                let sky = y < h / 2;
                [
                    if sky {
                        (80 + y / 4) as u8
                    } else {
                        (40 + (x + shift) % 120) as u8
                    },
                    if sky {
                        (140 + y / 6) as u8
                    } else {
                        (110 + (y % 60)) as u8
                    },
                    if sky {
                        230
                    } else {
                        (50 + (x / 8 + shift) % 60) as u8
                    },
                ]
            })
            .collect();
        let jpg = jpeg_encode(w, h, &rgb, &JpegSpec::color420());
        fs::write(src.join(format!("IMG_000{n}.JPG")), &jpg)?;
        pics.push(jpg);
    }
    let raw: Vec<u8> = (0..128 * 128 * 3).map(|i| (i % 251) as u8).collect();
    fs::write(
        dir.join("source/map.png"),
        png_encode(128, 128, 8, 2, &raw, None, 4096),
    )?;
    let mut tree = Tree::from_dir(&dir.join("source"), &ScanOptions::default())
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .tree;
    let time =
        Time::parse("2024-07-14T12:00:00Z").map_err(|e| std::io::Error::other(e.to_string()))?;
    tree.set_times(time);
    let iso = dir.join("photos.iso");
    let mut o = Options::new(time);
    o.ids.volume = "PHOTOS_2024".into();
    plan(&tree, &o)
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .write_iso(&iso, false, &mut |_| {})
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    // One sector about 60 % into each of the first two photos (found by its
    // content: the photos' headers are alike).
    let bytes = fs::read(&iso)?;
    let mut bad: Vec<u64> = pics[..2]
        .iter()
        .filter_map(|j| {
            let k = (j.len() * 6 / 10) / 2048 * 2048;
            let chunk = &j[k..k + 2048];
            bytes
                .chunks(2048)
                .position(|s| s == chunk)
                .map(|i| i as u64 * 2048)
        })
        .collect();
    bad.sort_unstable();
    bad.dedup();
    let size = bytes.len() as u64;
    let mut map = String::from("0x0 +\n");
    let mut pos = 0;
    for b in bad {
        map.push_str(&format!("{pos:#x} {:#x} +\n{b:#x} 0x800 -\n", b - pos));
        pos = b + 2048;
    }
    map.push_str(&format!("{pos:#x} {:#x} +\n", size - pos));
    fs::write(dir.join("photos.map"), map)?;
    fs::remove_dir_all(dir.join("source"))
}

fn main() -> Result<(), String> {
    let root = std::env::args().nth(1).ok_or("usage: demo_data ROOT")?;
    let root = Path::new(&root);
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let root = fs::canonicalize(root).map_err(|e| e.to_string())?;
    std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
    std::env::set_var("XDG_STATE_HOME", root.join("state"));
    let e = |e: std::io::Error| e.to_string();

    // A folder of "photos".
    let src = root.join("Holiday photos");
    fs::create_dir_all(src.join("2024")).map_err(e)?;
    for i in 0..14u32 {
        let data: Vec<u8> = (0..150_000u32)
            .map(|b| (b.wrapping_mul(31) ^ i) as u8)
            .collect();
        let dir = if i < 8 { src.join("2024") } else { src.clone() };
        fs::write(dir.join(format!("IMG_{:04}.JPG", 1000 + i)), data).map_err(e)?;
    }
    fs::write(src.join("README.txt"), "Summer 2024\n").map_err(e)?;

    // Master it into a DVD image.
    let iso = root.join("holiday.iso");
    if !iso.exists() {
        let mut tree = Tree::from_dir(&src, &ScanOptions::default())
            .map_err(|e| e.to_string())?
            .tree;
        let t = Time::parse("2024-08-01T12:00:00Z").map_err(|e| e.to_string())?;
        tree.set_times(t);
        let mut o = Options::new(t);
        o.ids.volume = "HOLIDAY_2024".into();
        o.joliet = true;
        o.rock_ridge = true;
        plan(&tree, &o)
            .map_err(|e| e.to_string())?
            .write_iso(&iso, false, &mut |_| {})
            .map_err(|e| e.to_string())?;
    }

    // Back it up from a virtual drive whose disc has three damaged areas.
    let backups = root.join("Backups");
    let rescues = root.join("Rescues");
    fs::create_dir_all(&backups).map_err(e)?;
    fs::create_dir_all(&rescues).map_err(e)?;
    let settings = Settings {
        backup_folder: Some(backups.clone()),
        rescue_folder: Some(rescues.clone()),
        passes: 2,
        ..Settings::default()
    };
    settings
        .save(&drivesalvage_appcore::settings::path())
        .map_err(|e| e.to_string())?;
    let mut medium = Medium::open(&iso, Some(MediaKind::DvdRom)).map_err(|e| e.to_string())?;
    medium
        .set_replay(Replay::from_bad_ranges(
            [60..64, 300..302, 700..760].into_iter().collect(),
            "demo damage",
        ))
        .map_err(|e| e.to_string())?;
    let mut drive = in_process(VirtualDrive::with_medium(DriveConfig::default(), medium));
    let folder = make_job(&backups, "HOLIDAY_2024")?;
    let job = Job {
        project: folder.join("disc.dsr"),
        label: "HOLIDAY_2024".into(),
        device: "/dev/sr-virtual".into(),
        extract: true,
        read: true,
        settings: settings.clone(),
    };
    let stop = AtomicBool::new(false);
    let out = job.run(Some((&mut drive, Some(65536))), &stop, &mut |_| {})?;
    println!("backup: {} ({})", out.verdict, out.folder.display());

    // Image jobs on the backup's ISO.
    let backup_iso = out.folder.join("HOLIDAY_2024.iso");
    let cue = root.join("holiday-converted.cue");
    if !cue.exists() {
        let r = images::convert(&backup_iso, &cue, false, &stop, &mut |_| {})?;
        println!("convert: {}", r.verdict);
        let v = images::verify(&cue, &stop, &mut |_| {})?;
        println!("verify: {}", v.verdict);
    }

    // Error-correction data for the clean image, and a copy of it with two
    // damaged areas for the Error correction page to verify and repair.
    let iso = root.join("holiday.iso");
    let ecc_file = root.join("holiday-damaged.iso.ecc");
    if !ecc_file.exists() {
        let r =
            drivesalvage_appcore::ecc::create(&iso, &ecc_file, "normal", true, &stop, &mut |_| {})?;
        println!("ecc: {}", r.verdict);
    }
    let mut damaged = fs::read(&iso).map_err(e)?;
    for range in [100 * 2048..103 * 2048, 900 * 2048..901 * 2048] {
        if range.end <= damaged.len() {
            damaged[range].fill(0xA5);
        }
    }
    fs::write(root.join("holiday-damaged.iso"), damaged).map_err(e)?;
    println!("ecc-image: {}", root.join("holiday-damaged.iso").display());

    // A photo CD image with unreadable sectors in two of its pictures, for
    // the Salvage page.
    photos(&root.join("photos")).map_err(e)?;
    println!(
        "salvage-image: {}",
        root.join("photos/photos.iso").display()
    );
    // A memory card image with a damaged photo and deleted files, for Files.
    let card = drivesalvage_appcore::diskfiles::demo::card(&root.join("card")).map_err(e)?;
    println!("disk-image: {}", card.display());

    // A disk rescue of an image file, and one cancelled at once.
    let disk = root.join("usb-stick.img");
    let data: Vec<u8> = (0..(16u32 << 20)).map(|i| (i % 253) as u8).collect();
    fs::write(&disk, data).map_err(e)?;
    let mut o = rescue::Options::new(&disk, &rescues.join("usb-stick"), "usb-stick");
    o.allow_unverified_placement = true;
    let r = rescue::run(&o, &stop, &mut |_| {})?;
    println!("rescue: {}", r.verdict);
    let mut o2 = rescue::Options::new(&disk, &rescues.join("usb-stick-2"), "usb-stick-2");
    o2.allow_unverified_placement = true;
    let cancel = AtomicBool::new(true);
    let r = rescue::run(&o2, &cancel, &mut |_| {});
    println!("cancelled rescue: {r:?}");
    cancel.store(false, Ordering::Relaxed);
    // A saved smartctl report of a (made-up) failing disk, for Diagnose.
    let smart = root.join("failing-disk-smartctl.json");
    fs::write(&smart, drivesalvage_appcore::diagnose::DEMO_SMARTCTL).map_err(e)?;
    println!("diag-json: {}", smart.display());
    fake_sysroot(&root.join("sysroot")).map_err(e)?;
    println!("sysroot: {}", root.join("sysroot").display());
    println!("project: {}", job.project.display());
    Ok(())
}
