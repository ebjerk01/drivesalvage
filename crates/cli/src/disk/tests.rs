// SPDX-License-Identifier: GPL-3.0-or-later
// Tests of `disk parts|files|extract|info` over generated disk images.

use std::fs;

use drivesalvage_diskfs::exfat::testimg::ExImage;
use drivesalvage_diskfs::fat::testimg::{noise, FatImage};
use drivesalvage_diskfs::FsKind;
use serde_json::Value;

use super::*;
use crate::testutil::TempDir;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn mbr_entry(d: &mut [u8], i: usize, t: u8, lba: u32, n: u32) {
    let e = 446 + 16 * i;
    d[e + 4] = t;
    d[e + 8..e + 12].copy_from_slice(&lba.to_le_bytes());
    d[e + 12..e + 16].copy_from_slice(&n.to_le_bytes());
    d[510] = 0x55;
    d[511] = 0xAA;
}

struct Disk {
    image: PathBuf,
    photo: Vec<u8>,
    deleted: Vec<u8>,
    video: Vec<u8>,
    damaged_at: u64,
}

/// An MBR disk: FAT32 at 1 MiB with photos (one deleted), exFAT behind it.
fn disk(t: &TempDir) -> Disk {
    let mut f = FatImage::new(FsKind::Fat32, 140_000, 1);
    let r = f.root();
    let (dcim, _) = f.mkdir(r, "DCIM");
    let photo = noise(1, 20_000);
    let deleted = noise(2, 7000);
    f.file(dcim, "IMG_0001.JPG", &photo);
    let h = f.file(dcim, "IMG_0002.JPG", &deleted);
    let hd = f.file(dcim, "IMG_0003.JPG", &noise(3, 9000));
    f.delete(h);
    let damaged_at = 2048 * 512 + f.cluster_offset(hd.first);
    let fat = f.finish();
    let mut x = ExImage::new(32768, 3);
    let video = noise(4, 100_000);
    let xr = x.root;
    x.file(xr, "Urlaub.mp4", &video, true);
    let ex = x.finish();
    // The exFAT volume starts at 70 MiB (MiB-aligned, as partitioning tools
    // place them, so the search finds it).
    let ex_at = 70 * 2048;
    let total = ex_at + 32768 + 100;
    let mut d = vec![0u8; total * 512];
    mbr_entry(&mut d, 0, 0x0C, 2048, 140_000);
    mbr_entry(&mut d, 1, 0x07, ex_at as u32, 32768);
    d[2048 * 512..2048 * 512 + fat.len()].copy_from_slice(&fat);
    let o = ex_at * 512;
    d[o..o + ex.len()].copy_from_slice(&ex);
    let image = t.path().join("rescued.img");
    fs::write(&image, &d).unwrap();
    // The mapfile: one 512-byte area of IMG_0003.JPG not rescued.
    let size = d.len() as u64;
    let map = format!(
        "# test\n0x0 + 1\n0x0 0x{:X} +\n0x{:X} 0x200 -\n0x{:X} 0x{:X} +\n",
        damaged_at + 512,
        damaged_at + 512,
        damaged_at + 1024,
        size - damaged_at - 1024
    );
    fs::write(t.path().join("rescued.map"), map).unwrap();
    Disk {
        image,
        photo,
        deleted,
        video,
        damaged_at,
    }
}

fn json(d: &Done) -> Value {
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    serde_json::from_str(&d.out).unwrap()
}

#[test]
fn parses() {
    let a = parse(&s(&["files", "x.img", "--partition", "2", "--deleted"]))
        .unwrap()
        .unwrap();
    assert_eq!(a.select, Select::Partition(2));
    assert!(a.deleted);
    assert!(parse(&s(&["extract", "x.img"])).unwrap_err().contains("-o"));
    assert!(parse(&s(&["files", "x", "--partition", "1", "--offset", "5"])).is_err());
    assert!(parse(&s(&["parts", "x", "--deleted"])).is_err());
    assert!(parse(&s(&["bogus"])).is_err());
    assert_eq!(parse(&s(&["--help"])).unwrap(), None);
    let a = parse(&s(&["extract", "x", "-o", "d", "--path", "DCIM/"]))
        .unwrap()
        .unwrap();
    assert_eq!(a.path.as_deref(), Some("/DCIM"));
    assert!(under("/DCIM/a", "/DCIM") && !under("/DCIMX", "/DCIM") && under("/x", "/"));
}

#[test]
fn parts_files_info() {
    let t = TempDir::new("disk-files");
    let d = disk(&t);
    let img = d.image.to_str().unwrap();
    let v = json(&run_with(
        &s(&["parts", img, "--json"]),
        &|| false,
        &mut io::sink(),
    ));
    assert_eq!(v["table"]["scheme"], "mbr");
    assert_eq!(v["table"]["partitions"][0]["fs"], "fat32");
    assert_eq!(v["table"]["partitions"][1]["fs"], "ex_fat");
    assert!(v["mapfile"].as_str().unwrap().ends_with("rescued.map"));
    let v = json(&run_with(
        &s(&["files", img, "--deleted", "--json"]),
        &|| false,
        &mut io::sink(),
    ));
    let vols = v["volumes"].as_array().unwrap();
    assert_eq!(vols.len(), 2);
    let fat = &vols[0]["file_system"];
    let e = fat["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "/DCIM/IMG_0003.JPG")
        .unwrap();
    assert_eq!(e["status"], "damaged");
    assert_eq!(fat["deleted"][0]["path"], "/DCIM/_MG_0002.JPG");
    assert_eq!(fat["deleted"][0]["recovery"], "good");
    assert_eq!(v["totals"]["deleted_good"], 1);
    // Human output.
    let h = run_with(&s(&["info", img]), &|| false, &mut io::sink());
    assert_eq!(h.code, 0, "{}", h.err);
    assert!(h.out.contains("Table:    MBR"), "{}", h.out);
    assert!(h.out.contains("In short: 1 photo intact, 1 other file intact, 1 damaged, 1 deleted file can probably be recovered"), "{}", h.out);
    // One partition only, by number; no mapfile.
    let v = json(&run_with(
        &s(&["files", img, "--partition", "2", "--no-map", "--json"]),
        &|| false,
        &mut io::sink(),
    ));
    assert_eq!(v["volumes"].as_array().unwrap().len(), 1);
    assert_eq!(v["volumes"][0]["file_system"]["kind"], "ex_fat");
    assert!(v.get("mapfile").is_none());
    let bad = run_with(
        &s(&["files", img, "--partition", "7"]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(bad.code, 1);
    assert!(bad.err.contains("partition(s) 1, 2"), "{}", bad.err);
    let _ = d.damaged_at;
}

#[test]
fn extract_live_damaged_and_deleted() {
    let t = TempDir::new("disk-extract");
    let d = disk(&t);
    let img = d.image.to_str().unwrap();
    let out = t.path().join("out");
    let o = out.to_str().unwrap();
    let mut live = Vec::new();
    let r = run_with(
        &s(&[
            "extract",
            img,
            "-o",
            o,
            "--deleted",
            "--include-damaged",
            "--progress",
            "jsonl",
        ]),
        &|| false,
        &mut live,
    );
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let p1 = out.join("partition-1");
    assert_eq!(fs::read(p1.join("DCIM/IMG_0001.JPG")).unwrap(), d.photo);
    assert!(p1.join("DCIM/IMG_0003.JPG.damage.json").is_file());
    assert_eq!(
        fs::read(p1.join("_deleted/DCIM/_MG_0002.JPG")).unwrap(),
        d.deleted
    );
    let side: Value = serde_json::from_slice(
        &fs::read(p1.join("_deleted/DCIM/_MG_0002.JPG.recovery.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(side["recovery"], "good");
    assert_eq!(
        fs::read(out.join("partition-2/Urlaub.mp4")).unwrap(),
        d.video
    );
    let lines: Vec<Value> = String::from_utf8(live)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(lines.iter().any(|l| l["progress"]["stage"] == "extract"));
    // Never overwrites.
    let again = run_with(&s(&["extract", img, "-o", o]), &|| false, &mut io::sink());
    assert_eq!(again.code, 1);
    assert!(again.out.contains("error"), "{}", again.out);
    // Only one folder of one partition; damaged files skipped by default.
    let out2 = t.path().join("out2");
    let r = run_with(
        &s(&[
            "extract",
            img,
            "-o",
            out2.to_str().unwrap(),
            "--partition",
            "1",
            "--path",
            "/DCIM",
        ]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(out2.join("DCIM/IMG_0001.JPG").is_file());
    assert!(!out2.join("DCIM/IMG_0003.JPG").exists());
    assert!(r.out.contains("1 damaged file(s) skipped"), "{}", r.out);
    // Cancelled at once: nothing copied.
    let out3 = t.path().join("out3");
    let r = run_with(
        &s(&["extract", img, "-o", out3.to_str().unwrap()]),
        &|| true,
        &mut io::sink(),
    );
    assert_eq!(r.code, 1);
}

#[test]
fn search_finds_a_wiped_table() {
    let t = TempDir::new("disk-search");
    let d = disk(&t);
    let mut raw = fs::read(&d.image).unwrap();
    raw[..512].fill(0);
    fs::write(&d.image, &raw).unwrap();
    let img = d.image.to_str().unwrap();
    let r = run_with(&s(&["parts", img]), &|| false, &mut io::sink());
    assert_eq!(r.code, 1);
    let v = json(&run_with(
        &s(&["parts", img, "--search", "--json"]),
        &|| false,
        &mut io::sink(),
    ));
    let p = v["table"]["partitions"].as_array().unwrap();
    assert_eq!(p.len(), 2, "{v}");
    assert_eq!(p[0]["offset"], 2048 * 512);
    assert_eq!(p[0]["found_by_search"], true);
    assert_eq!(p[1]["fs"], "ex_fat");
    // Files of a found volume by its offset.
    let v = json(&run_with(
        &s(&[
            "files",
            img,
            "--offset",
            &(2048 * 512).to_string(),
            "--json",
        ]),
        &|| false,
        &mut io::sink(),
    ));
    assert_eq!(v["volumes"][0]["file_system"]["kind"], "fat32");
}

#[test]
fn a_card_without_a_table_and_a_found_mapfile() {
    let t = TempDir::new("disk-card");
    let mut f = FatImage::new(FsKind::Fat16, 40_000, 4);
    let r = f.root();
    let a = noise(7, 3000);
    f.file(r, "notes.txt", &a);
    let img = t.path().join("card.img");
    fs::write(&img, f.finish()).unwrap();
    assert_eq!(find_map(&img), None);
    fs::write(t.path().join("card.img.map"), "0x0 + 1\n0x0 0x1000000 +\n").unwrap();
    assert_eq!(find_map(&img), Some(t.path().join("card.img.map")));
    let h = run_with(
        &s(&["files", img.to_str().unwrap()]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(h.code, 0, "{}", h.err);
    assert!(h.out.contains("found next to the image"), "{}", h.out);
    assert!(h.out.contains("/notes.txt"), "{}", h.out);
    assert!(h.out.contains("Table:    none"), "{}", h.out);
    let out = t.path().join("o");
    let r = run_with(
        &s(&[
            "extract",
            img.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
        ]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(fs::read(out.join("notes.txt")).unwrap(), a);
    // Not a disk image at all.
    let junk = t.path().join("junk.img");
    fs::write(&junk, noise(9, 4096)).unwrap();
    let r = run_with(
        &s(&["files", junk.to_str().unwrap()]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(r.code, 1);
    assert!(r.err.contains("try --search"));
}

#[test]
fn plain_words() {
    let t = Totals {
        files: 1253,
        intact: 1204 + 37,
        damaged: 12,
        photos_intact: 1204,
        photos_damaged: 12,
        deleted_good: 30,
        deleted_partial: 7,
        ..Totals::default()
    };
    assert_eq!(
        plain_summary(&t, true),
        "1,204 photos intact, 37 other files intact, 12 damaged, 37 deleted files can probably \
         be recovered (7 only in part)"
    );
    assert_eq!(plain_summary(&Totals::default(), false), "no files found");
}
