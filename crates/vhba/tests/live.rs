// SPDX-License-Identifier: GPL-3.0-or-later
//! Live tests against the real vhba kernel module. They create virtual drives
//! with vendor `DSTEST` only, and run only when `DS_VHBA_LIVE=1` (and
//! `/dev/vhba_ctl` is usable); otherwise they pass without doing anything.
//! The drives are found by their SCSI address, never by guessing node names.
//!
//! Provenance: our own tests against the vhba kernel module's control device.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use drivesalvage_vhba::drive::RunningDrive;
use drivesalvage_vhba::{paths, sysfs, DriveSpec, TEST_VENDOR};

fn live() -> bool {
    let on = std::env::var("DS_VHBA_LIVE").as_deref() == Ok("1");
    if !on {
        eprintln!("skipped: set DS_VHBA_LIVE=1 (docs/VTEST.md)");
    }
    on
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-vhba-live-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn iso(dir: &Path, sectors: u32) -> (PathBuf, Vec<u8>) {
    let data: Vec<u8> = (0..sectors * 2048)
        .map(|i| ((i / 2048) as u8) ^ (i as u8).wrapping_mul(31))
        .collect();
    let p = dir.join("live.iso");
    fs::write(&p, &data).unwrap();
    (p, data)
}

fn spec(image: &Path) -> DriveSpec {
    let mut s = DriveSpec::new(image);
    s.vendor = TEST_VENDOR.into();
    s.normalised().unwrap()
}

#[test]
fn an_image_becomes_a_real_drive() {
    if !live() {
        return;
    }
    let dir = tmp("basic");
    let (img, data) = iso(&dir, 300);
    let mut d = RunningDrive::start(90, spec(&img), &paths::control()).unwrap();
    let addr = d.address.to_string();
    let vendor = fs::read_to_string(sysfs::device_dir(&addr).join("vendor")).unwrap();
    assert_eq!(vendor.trim(), TEST_VENDOR);
    let model = fs::read_to_string(sysfs::device_dir(&addr).join("model")).unwrap();
    assert_eq!(model.trim(), "VIRTUAL OPTICAL");
    let block = d.nodes.block.clone().unwrap();
    assert!(d.nodes.generic.is_some());

    // The kernel reads the disc through sr: whole image, then a seek.
    let mut f = fs::File::open(&block).unwrap_or_else(|e| panic!("{}: {e}", block.display()));
    let mut got = Vec::new();
    f.read_to_end(&mut got).unwrap();
    assert_eq!(got.len(), data.len());
    assert!(got == data, "the block device returns the image");
    let mut s = [0u8; 2048];
    f.seek(SeekFrom::Start(123 * 2048)).unwrap();
    f.read_exact(&mut s).unwrap();
    assert_eq!(&s[..], &data[123 * 2048..124 * 2048]);
    drop(f);

    // Eject opens the tray; the kernel then reports no medium.
    d.eject().unwrap();
    assert!(d.info().state.tray_open);
    d.close().unwrap();
    assert!(!d.info().state.tray_open);

    // A disc change: the kernel notices (unit attention, media event) and
    // reads the new disc.
    let other = dir.join("other.iso");
    let data2: Vec<u8> = (0..100 * 2048u32).map(|i| (i % 7) as u8).collect();
    fs::write(&other, &data2).unwrap();
    d.insert(spec(&other)).unwrap();
    let mut got = Vec::new();
    for _ in 0..50 {
        got.clear();
        if let Ok(mut f) = fs::File::open(&block) {
            if f.read_to_end(&mut got).is_ok() && got.len() == data2.len() {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(got == data2, "the new disc is read ({} bytes)", got.len());
    assert_eq!(d.info().state.capacity, Some(100));

    let stats = d.info().stats.unwrap();
    assert!(stats.commands > 10, "{stats:?}");
    assert_eq!(stats.bad_requests, 0);
    d.shutdown();
    assert!(!sysfs::device_dir(&addr).exists(), "the target is removed");
    fs::remove_dir_all(dir).ok();
}

#[test]
fn replayed_damage_reaches_the_kernel() {
    if !live() {
        return;
    }
    let dir = tmp("damage");
    let (img, data) = iso(&dir, 200);
    // A ddrescue mapfile: sectors 100..104 bad.
    let map = dir.join("live.map");
    fs::write(
        &map,
        format!(
            "# Mapfile\n0x0 +\n0x0 0x{:x} +\n0x{:x} 0x{:x} -\n0x{:x} 0x{:x} +\n",
            100 * 2048,
            100 * 2048,
            4 * 2048,
            104 * 2048,
            96 * 2048
        ),
    )
    .unwrap();
    let mut s = spec(&img);
    s.replay = Some(fs::canonicalize(&map).unwrap());
    let mut d = RunningDrive::start(91, s, &paths::control()).unwrap();
    assert!(d.info().state.replay.is_some());
    let block = d.nodes.block.clone().unwrap();
    let mut f = fs::File::open(&block).unwrap_or_else(|e| panic!("{}: {e}", block.display()));
    let mut b = [0u8; 2048];
    f.seek(SeekFrom::Start(99 * 2048)).unwrap();
    f.read_exact(&mut b).unwrap();
    assert_eq!(&b[..], &data[99 * 2048..100 * 2048]);
    // Through the page cache the kernel reads ahead; a read of a bad sector
    // fails with EIO whatever the request size.
    f.seek(SeekFrom::Start(101 * 2048)).unwrap();
    let e = f.read_exact(&mut b).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(5), "{e}");
    f.seek(SeekFrom::Start(150 * 2048)).unwrap();
    f.read_exact(&mut b).unwrap();
    assert_eq!(&b[..], &data[150 * 2048..151 * 2048]);
    drop(f);
    assert!(d.info().stats.unwrap().check_conditions > 0);
    d.shutdown();
    fs::remove_dir_all(dir).ok();
}

#[test]
fn several_drives_at_once() {
    if !live() {
        return;
    }
    let dir = tmp("several");
    let (img, _) = iso(&dir, 64);
    let mut drives: Vec<RunningDrive> = (92..95)
        .map(|slot| RunningDrive::start(slot, spec(&img), &paths::control()).unwrap())
        .collect();
    let blocks: Vec<PathBuf> = drives
        .iter()
        .map(|d| d.nodes.block.clone().unwrap())
        .collect();
    let mut uniq = blocks.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), 3, "{blocks:?}");
    for d in &mut drives {
        d.shutdown();
    }
    fs::remove_dir_all(dir).ok();
}
