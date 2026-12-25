// SPDX-License-Identifier: GPL-3.0-or-later
// Tests of `acronis info|verify|export`, `disk files|extract` on a .tibx and
// `unpack list|extract` on a .tib, over synthetic backups written by
// drivesalvage_acronis::testkit (a FAT16 volume in an MBR partition).

use std::fs;

use drivesalvage_acronis::testkit::{self, Enc, Layout, Tb, Tx};
use drivesalvage_diskfs::fat::testimg::{noise, FatImage};
use drivesalvage_diskfs::FsKind;
use serde_json::Value;

use super::*;
use crate::testutil::TempDir;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn json(d: &Done) -> Value {
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    serde_json::from_str(&d.out).unwrap()
}

const FIRST: u64 = 2048;
const CHUNK: usize = 4096;

struct Backup {
    path: PathBuf,
    disk: Vec<u8>,
    photo: Vec<u8>,
    hurt: Vec<u8>,
    /// Chunk id of a piece wholly inside the second photo.
    hurt_chunk: u64,
    tx: Tx,
}

/// A .tibx of an MBR disk with one FAT16 partition holding two photos, in
/// 4 KiB chunks.
fn backup(t: &TempDir, enc: Option<Enc>) -> Backup {
    let mut f = FatImage::new(FsKind::Fat16, 20_000, 1);
    let r = f.root();
    let (dcim, _) = f.mkdir(r, "DCIM");
    let photo = noise(1, 20_000);
    let hurt = noise(2, 9000);
    f.file(dcim, "IMG_0001.JPG", &photo);
    let h = f.file(dcim, "IMG_0002.JPG", &hurt);
    let hurt_at = f.cluster_offset(h.first);
    let fat = f.finish();
    let sectors = FIRST + fat.len() as u64 / 512;
    let mut mbr = vec![0u8; 512];
    mbr[446 + 4] = 0x06;
    mbr[446 + 8..446 + 12].copy_from_slice(&(FIRST as u32).to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&((fat.len() / 512) as u32).to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    let mut tx = Tx::new(enc);
    tx.version(1, 0x01, 1_798_150_000_000);
    // Chunk ids: 1 disk descriptor, 2 MBR, 3 partition descriptor, 4.. the
    // partition's 4 KiB pieces (none of a FAT volume's is all zeros here
    // except the free space at its end, which is not stored as a chunk).
    tx.disk(1, sectors, &mbr, &[(1, FIRST, &fat, 0x06)], CHUNK);
    let mut disk = vec![0u8; (sectors * 512) as usize];
    disk[..512].copy_from_slice(&mbr);
    disk[(FIRST * 512) as usize..].copy_from_slice(&fat);
    // Which chunk holds byte `hurt_at` of the partition: count the non-zero
    // pieces before it.
    // The piece wholly inside the second photo (9000 bytes from hurt_at).
    let piece = ((hurt_at + CHUNK as u64) / CHUNK as u64) as usize;
    let nonzero_before = fat
        .chunks(CHUNK)
        .take(piece)
        .filter(|c| c.iter().any(|&b| b != 0))
        .count() as u64;
    let paths = tx.write(t.path(), "Disk", &Layout::default());
    Backup {
        path: paths[0].clone(),
        disk,
        photo,
        hurt,
        hurt_chunk: 4 + nonzero_before,
        tx,
    }
}

#[test]
fn info_verify_and_export() {
    let t = TempDir::new("acronis-export");
    let b = backup(&t, None);
    let p = b.path.to_str().unwrap();
    let v = json(&run_with(
        &s(&["info", p, "--json"]),
        &|| false,
        &mut io::sink(),
    ));
    assert_eq!(v["kind"], "tibx");
    assert_eq!(
        v["info"]["versions"][0]["disks"][0]["partitions"][0]["offset"],
        FIRST * 512
    );
    let d = run_with(&s(&["info", p]), &|| false, &mut io::sink());
    assert!(d.out.contains("part1"), "{}", d.out);
    let v = json(&run_with(
        &s(&["verify", p, "--json"]),
        &|| false,
        &mut io::sink(),
    ));
    assert_eq!(v["ok"], true);
    // The whole disk as an image plus mapfile.
    let out = t.path().join("disk.img");
    let o = out.to_str().unwrap();
    let v = json(&run_with(
        &s(&["export", p, "-o", o, "--json", "--progress", "none"]),
        &|| false,
        &mut io::sink(),
    ));
    assert_eq!(v["unreadable_bytes"], 0);
    assert_eq!(fs::read(&out).unwrap(), b.disk);
    let map = fs::read_to_string(t.path().join("disk.img.map")).unwrap();
    assert!(!map.contains(" -\n"), "{map}");
    // Never replaced without --force.
    let d = run_with(&s(&["export", p, "-o", o]), &|| false, &mut io::sink());
    assert_eq!(d.code, 1);
    assert!(d.err.contains("exists"), "{}", d.err);
    // One partition.
    let part = t.path().join("part.img");
    let d = run_with(
        &s(&[
            "export",
            p,
            "-o",
            part.to_str().unwrap(),
            "--backup-part",
            "1",
            "--progress",
            "none",
        ]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(d.code, 0, "{}", d.err);
    assert_eq!(fs::read(&part).unwrap(), b.disk[(FIRST * 512) as usize..]);
    // Usage errors.
    let d = run_with(
        &s(&["export", p, "-o", "x", "--backup-version", "7"]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(d.code, 1);
    assert!(d.err.contains("no backup version 7"), "{}", d.err);
    assert_eq!(
        run_with(&s(&["export", p]), &|| false, &mut io::sink()).code,
        2
    );
    let d = run_with(
        &s(&["info", p, "--password", "x"]),
        &|| false,
        &mut io::sink(),
    );
    assert!(
        d.err.contains("never accepted on the command line"),
        "{}",
        d.err
    );
}

/// Damage the first page of a chunk (its checksum no longer matches).
fn damage_chunk(b: &Backup, chunk: u64) {
    let mut bytes = fs::read(&b.path).unwrap();
    let at = (b.tx.chunk_page(chunk) * 4096 + 200) as usize;
    bytes[at] ^= 0xFF;
    fs::write(&b.path, bytes).unwrap();
}

#[test]
fn disk_files_and_extract_rate_damage_from_bad_chunks() {
    let t = TempDir::new("acronis-disk");
    let b = backup(&t, None);
    damage_chunk(&b, b.hurt_chunk);
    let p = b.path.to_str().unwrap();
    let v = json(&crate::disk::run_with(
        &s(&["files", p, "--json"]),
        &|| false,
        &mut io::sink(),
    ));
    assert_eq!(v["container"], "tibx");
    let entries = v["volumes"][0]["file_system"]["entries"]
        .as_array()
        .unwrap();
    let st = |name: &str| {
        entries
            .iter()
            .find(|x| x["path"] == name)
            .unwrap_or_else(|| panic!("{name} in {entries:?}"))["status"]
            .clone()
    };
    assert_eq!(st("/DCIM/IMG_0001.JPG"), "intact");
    assert_eq!(st("/DCIM/IMG_0002.JPG"), "damaged");
    let out = t.path().join("out");
    let d = crate::disk::run_with(
        &s(&[
            "extract",
            p,
            "-o",
            out.to_str().unwrap(),
            "--include-damaged",
            "--progress",
            "none",
        ]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    assert_eq!(fs::read(out.join("DCIM/IMG_0001.JPG")).unwrap(), b.photo);
    let h = fs::read(out.join("DCIM/IMG_0002.JPG")).unwrap();
    assert_eq!(h.len(), b.hurt.len());
    assert_ne!(h, b.hurt);
    // verify fails (exit 1) and export maps the hole.
    assert_eq!(
        run_with(&s(&["verify", p]), &|| false, &mut io::sink()).code,
        1
    );
    let img = t.path().join("d.img");
    let v = json(&run_with(
        &s(&[
            "export",
            p,
            "-o",
            img.to_str().unwrap(),
            "--json",
            "--progress",
            "none",
        ]),
        &|| false,
        &mut io::sink(),
    ));
    assert_eq!(v["unreadable_bytes"], CHUNK);
    let map = fs::read_to_string(t.path().join("d.img.map")).unwrap();
    let bad: Vec<Vec<&str>> = map
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|f| f.len() == 3 && f[2] == "-")
        .collect();
    assert_eq!(bad.len(), 1, "{map}");
    assert_eq!(
        u64::from_str_radix(bad[0][1].trim_start_matches("0x"), 16).unwrap(),
        CHUNK as u64
    );
    // --backup-* only for .tibx.
    let d = crate::disk::run_with(
        &s(&["files", img.to_str().unwrap(), "--backup-version", "1"]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(d.code, 1);
}

#[test]
fn encrypted_backup_needs_the_password() {
    let t = TempDir::new("acronis-enc");
    let b = backup(
        &t,
        Some(Enc {
            alg: 3,
            password: b"correct horse".to_vec(),
        }),
    );
    let p = b.path.to_str().unwrap();
    let key = t.path().join("pw.txt");
    fs::write(&key, b"correct horse\n").unwrap();
    let wrong = t.path().join("wrong.txt");
    fs::write(&wrong, b"nope").unwrap();
    let v = json(&run_with(
        &s(&["info", p, "--json"]),
        &|| false,
        &mut io::sink(),
    ));
    assert_eq!(v["info"]["locked"], true);
    let d = run_with(
        &s(&["export", p, "-o", "x.img"]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(d.code, 1);
    assert!(d.err.contains("--key-file"), "{}", d.err);
    let d = run_with(
        &s(&["verify", p, "--key-file", wrong.to_str().unwrap()]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(d.code, 1);
    assert!(d.err.contains("wrong password"), "{}", d.err);
    let v = json(&crate::disk::run_with(
        &s(&["files", p, "--key-file", key.to_str().unwrap(), "--json"]),
        &|| false,
        &mut io::sink(),
    ));
    let entries = v["volumes"][0]["file_system"]["entries"]
        .as_array()
        .unwrap();
    assert!(entries
        .iter()
        .any(|x| x["path"] == "/DCIM/IMG_0002.JPG" && x["status"] == "intact"));
}

#[test]
fn unpack_reads_tib_file_backups() {
    let t = TempDir::new("acronis-tib");
    let mut tb = Tb::default();
    let p1 = tb.slice(
        t.path(),
        "Files",
        1,
        &[
            testkit::folder("N:", 0x83),
            testkit::folder("N:/docs", 0x80),
            testkit::file("N:/docs/a.txt", b"first".to_vec()),
            testkit::file("N:/big.bin", noise(9, 20_000)),
        ],
        &[],
    );
    tb.slice(
        t.path(),
        "Files",
        2,
        &[testkit::file("N:/docs/a.txt", b"second".to_vec())],
        &[],
    );
    let p = p1.to_str().unwrap();
    let d = run_with(&s(&["info", p]), &|| false, &mut io::sink());
    assert!(d.out.contains("version 2"), "{}{}", d.out, d.err);
    let v = json(&crate::unpack::run_with(
        &s(&["list", p, "--json"]),
        &|| false,
        &mut io::sink(),
    ));
    let ms = v["report"]["members"].as_array().unwrap();
    assert!(
        ms.iter()
            .any(|m| m["path"] == "N/docs/a.txt" && m["size"] == 6),
        "{ms:?}"
    );
    let out = t.path().join("v1");
    let d = crate::unpack::run_with(
        &s(&[
            "extract",
            p,
            "-o",
            out.to_str().unwrap(),
            "--backup-version",
            "1",
            "--progress",
            "none",
        ]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    assert_eq!(fs::read(out.join("N/docs/a.txt")).unwrap(), b"first");
    assert_eq!(fs::read(out.join("N/big.bin")).unwrap(), noise(9, 20_000));
}
