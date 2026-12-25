// SPDX-License-Identifier: GPL-3.0-or-later
// Tests of `unlock info|test|export` and `disk ... --unlock` over generated
// encrypted disk images (a FAT volume inside LUKS2, inside an MBR
// partition), with damage from a mapfile.

use std::fs;

use drivesalvage_diskfs::fat::testimg::{noise, FatImage};
use drivesalvage_diskfs::FsKind;
use drivesalvage_unlock::testkit::{luks2, Luks2Spec};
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

const PART_LBA: usize = 2048;

struct Enc {
    image: PathBuf,
    photo: Vec<u8>,
    hurt: Vec<u8>,
    key: PathBuf,
}

/// An MBR disk with one LUKS2 partition at 1 MiB holding a FAT16 volume
/// with two photos; the mapfile makes one 512-byte sector of the second
/// photo's ciphertext unreadable.
fn enc_disk(t: &TempDir) -> Enc {
    let mut f = FatImage::new(FsKind::Fat16, 20_000, 1);
    let r = f.root();
    let (dcim, _) = f.mkdir(r, "DCIM");
    let photo = noise(1, 20_000);
    let hurt = noise(2, 9000);
    f.file(dcim, "IMG_0001.JPG", &photo);
    let h = f.file(dcim, "IMG_0002.JPG", &hurt);
    let hurt_at = f.cluster_offset(h.first);
    let fat = f.finish();
    let vol = luks2(&Luks2Spec {
        encryption: "aes-xts-plain64",
        key_bytes: 64,
        kdf: serde_json::json!({"type": "argon2id", "time": 1, "memory": 64, "cpus": 1}),
        passwords: &[b"correct horse"],
        sector_size: 512,
        data: &fat,
    });
    // The LUKS2 test volumes put the data at 1 MiB.
    let data_off = 1 << 20;
    let mut d = vec![0u8; PART_LBA * 512];
    let e = 446;
    d[e + 4] = 0x83;
    d[e + 8..e + 12].copy_from_slice(&(PART_LBA as u32).to_le_bytes());
    d[e + 12..e + 16].copy_from_slice(&((vol.len() / 512) as u32).to_le_bytes());
    d[510] = 0x55;
    d[511] = 0xAA;
    d.extend_from_slice(&vol);
    let image = t.path().join("enc.img");
    fs::write(&image, &d).unwrap();
    let bad = (PART_LBA * 512 + data_off) as u64 + hurt_at + 512;
    let size = d.len() as u64;
    let map = format!(
        "# test\n0x0 + 1\n0x0 0x{bad:X} +\n0x{bad:X} 0x200 -\n0x{:X} 0x{:X} +\n",
        bad + 512,
        size - bad - 512
    );
    fs::write(t.path().join("enc.map"), map).unwrap();
    let key = t.path().join("pw.txt");
    fs::write(&key, b"correct horse").unwrap();
    Enc {
        image,
        photo,
        hurt,
        key,
    }
}

fn run_unlock(args: &[&str], key: Option<&[u8]>) -> Done {
    let a = parse(&s(args)).unwrap().unwrap();
    let k = key.map(|k| Key::password(k.to_vec()));
    execute(&a, k.as_ref(), &|| false, &mut io::sink())
}

#[test]
fn parses_and_refuses_passwords_on_the_command_line() {
    let a = parse(&s(&[
        "test",
        "x.img",
        "--key-file",
        "k",
        "--partition",
        "2",
        "--pim",
        "7",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(a.select, Select::Partition(2));
    assert_eq!(a.key.pim, Some(7));
    assert!(a.key.wanted());
    for bad in ["--password", "--passphrase", "--key", "--recovery-password"] {
        let e = parse(&s(&["test", "x.img", bad, "hunter2"])).unwrap_err();
        assert!(e.contains("never accepted on the command line"), "{e}");
        assert!(!e.contains("hunter2"));
        let e = crate::disk::parse(&s(&["files", "x.img", bad, "hunter2"])).unwrap_err();
        assert!(e.contains("never accepted"), "{e}");
    }
    assert!(parse(&s(&["test", "x", "--key-file", "a", "--password-stdin"])).is_err());
    assert!(parse(&s(&["info", "x", "--key-file", "a"])).is_err());
    assert!(parse(&s(&["export", "x"])).unwrap_err().contains("-o"));
    let d = crate::disk::parse(&s(&["files", "x", "--unlock", "--partition", "1"]))
        .unwrap()
        .unwrap();
    assert!(d.unlock.wanted());
    assert!(crate::disk::parse(&s(&["parts", "x", "--partition", "1"])).is_err());
    assert!(crate::disk::parse(&s(&["parts", "x", "--unlock", "--partition", "1"])).is_ok());
}

#[test]
fn passwords_from_stdin() {
    let k = read_password_from(&mut &b"secret pass\r\nmore"[..]).unwrap();
    assert_eq!(k.kind(), drivesalvage_unlock::KeyKind::Password);
    assert!(read_password_from(&mut &b"\n"[..]).is_err());
    assert!(read_password_from(&mut &b""[..]).is_err());
}

#[test]
fn info_test_and_wrong_key() {
    let t = TempDir::new("unlock-info");
    let e = enc_disk(&t);
    let img = e.image.to_str().unwrap();
    let v = json(&run_unlock(&["info", img, "--json"], None));
    let found = &v["result"][0];
    assert_eq!(found["offset"], (PART_LBA * 512) as u64);
    assert_eq!(found["partition"], 1);
    assert_eq!(found["info"]["scheme"], "luks2");
    assert_eq!(found["info"]["headers"][0]["state"], "ok");
    assert_eq!(found["info"]["headers"][1]["state"], "ok");
    let human = run_unlock(&["info", img], None);
    assert!(
        human
            .out
            .contains("LUKS2 volume at byte 1048576 (partition 1)"),
        "{}",
        human.out
    );

    let ok = run_unlock(&["test", img, "--json"], Some(b"correct horse"));
    let v = json(&ok);
    assert_eq!(v["result"]["file_system"], "FAT16");
    assert_eq!(v["result"]["unlocked"]["keyslot"], "0");
    assert_eq!(v["result"]["unreadable_bytes"], 512);
    assert!(!ok.out.contains("correct horse"));

    let bad = run_unlock(&["test", img], Some(b"wrong horse"));
    assert_eq!(bad.code, 1);
    assert!(bad.err.contains("does not unlock"), "{}", bad.err);
    assert!(bad.err.contains("once each"), "{}", bad.err);
    assert!(!bad.err.contains("wrong horse"));
}

#[test]
fn disk_files_and_extract_through_the_unlock_layer() {
    let t = TempDir::new("unlock-disk");
    let e = enc_disk(&t);
    let img = e.image.to_str().unwrap();
    let keyf = e.key.to_str().unwrap();
    // `disk files --unlock --key-file` (the app's path: run_with).
    let d = crate::disk::run_with(
        &s(&["files", img, "--unlock", "--key-file", keyf, "--json"]),
        &|| false,
        &mut io::sink(),
    );
    let v = json(&d);
    assert_eq!(v["container"], "LUKS2");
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

    // A wrong key file: one try, a clear error.
    let wrong = t.path().join("wrong.txt");
    fs::write(&wrong, b"nope").unwrap();
    let d = crate::disk::run_with(
        &s(&["files", img, "--key-file", wrong.to_str().unwrap()]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(d.code, 1);
    assert!(d.err.contains("does not unlock"), "{}", d.err);

    // Extract: the intact photo comes out byte for byte; the damaged one
    // with --include-damaged has a zero-filled hole.
    let out = t.path().join("out");
    let d = crate::disk::run_with(
        &s(&[
            "extract",
            img,
            "--partition",
            "1",
            "--key-file",
            keyf,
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
    assert_eq!(fs::read(out.join("DCIM/IMG_0001.JPG")).unwrap(), e.photo);
    let h = fs::read(out.join("DCIM/IMG_0002.JPG")).unwrap();
    assert_eq!(h.len(), e.hurt.len());
    assert_eq!(&h[..512], &e.hurt[..512]);
    assert!(h[512..1024].iter().all(|&b| b == 0));
    assert_eq!(&h[1024..], &e.hurt[1024..]);
}

#[test]
fn export_writes_the_plaintext_and_a_mapfile() {
    let t = TempDir::new("unlock-export");
    let e = enc_disk(&t);
    let img = e.image.to_str().unwrap();
    let out = t.path().join("plain.img");
    let o = out.to_str().unwrap();
    let d = run_unlock(
        &["export", img, "-o", o, "--progress", "none"],
        Some(b"correct horse"),
    );
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    assert!(d.out.contains("UNENCRYPTED"));
    let map = fs::read_to_string(t.path().join("plain.img.map")).unwrap();
    let m = Mapfile::parse(&map).unwrap();
    let bad: Vec<_> = m
        .blocks
        .iter()
        .filter(|b| b.status != BlockStatus::Finished)
        .collect();
    assert_eq!(bad.len(), 1);
    assert_eq!(bad[0].size, 512);
    // The exported image reads like any other: disk files on it.
    let d = crate::disk::run_with(&s(&["files", o, "--json"]), &|| false, &mut io::sink());
    let v = json(&d);
    assert_eq!(v["volumes"][0]["file_system"]["kind"], "fat16");
    // Never overwritten without --force.
    let again = run_unlock(&["export", img, "-o", o], Some(b"correct horse"));
    assert_eq!(again.code, 1);
    assert!(again.err.contains("--force"), "{}", again.err);
    let forced = run_unlock(
        &[
            "export",
            img,
            "-o",
            o,
            "--force",
            "--json",
            "--progress",
            "none",
        ],
        Some(b"correct horse"),
    );
    let v = json(&forced);
    assert_eq!(v["result"]["unreadable_bytes"], 512);
}

#[test]
fn mapfile_for_marks_bad_and_unwritten() {
    let bad = BadRanges::from_ranges([drivesalvage_discfs::ByteRange::new(512, 1024)]);
    let m = Mapfile::parse(&mapfile_for(&bad, 4096, 8192)).unwrap();
    let st: Vec<(u64, u64, BlockStatus)> =
        m.blocks.iter().map(|b| (b.pos, b.size, b.status)).collect();
    assert_eq!(
        st,
        vec![
            (0, 512, BlockStatus::Finished),
            (512, 512, BlockStatus::BadSector),
            (1024, 3072, BlockStatus::Finished),
            (4096, 4096, BlockStatus::NonTried),
        ]
    );
}

const RP: &str = "352517-084139-264407-061710-480458-366311-128876-018216";

/// An MBR disk with one BitLocker partition (written by the unlock crate's
/// test kit) holding a FAT16 volume with two photos, recovery password and
/// startup key protectors; one 512-byte sector of the second photo is
/// unreadable.
fn bitlocker_disk(t: &TempDir) -> (Enc, PathBuf) {
    let mut f = FatImage::new(FsKind::Fat16, 20_000, 1);
    let r = f.root();
    let (dcim, _) = f.mkdir(r, "DCIM");
    let photo = noise(3, 30_000);
    let hurt = noise(4, 9000);
    f.file(dcim, "IMG_0001.JPG", &photo);
    let h = f.file(dcim, "IMG_0002.JPG", &hurt);
    let hurt_at = f.cluster_offset(h.first);
    let fat = f.finish();
    let b = drivesalvage_unlock::testkit::bitlocker(&drivesalvage_unlock::testkit::BdeSpec {
        method: 0x8004,
        bps: 512,
        size: fat.len().div_ceil(0x10000) * 0x10000,
        togo: false,
        password: None,
        recovery: Some(RP),
        startup: Some([0x42; 16]),
        clear: false,
        data: Some(&fat),
    });
    assert!(
        b.plain[..fat.len()] == fat[..],
        "FAT data clear of the metadata"
    );
    let mut d = vec![0u8; PART_LBA * 512];
    let e = 446;
    d[e + 4] = 0x07;
    d[e + 8..e + 12].copy_from_slice(&(PART_LBA as u32).to_le_bytes());
    d[e + 12..e + 16].copy_from_slice(&((b.img.len() / 512) as u32).to_le_bytes());
    d[510] = 0x55;
    d[511] = 0xAA;
    d.extend_from_slice(&b.img);
    let image = t.path().join("bde.img");
    fs::write(&image, &d).unwrap();
    let bad = (PART_LBA * 512) as u64 + hurt_at + 512;
    let size = d.len() as u64;
    let map = format!(
        "# test\n0x0 + 1\n0x0 0x{bad:X} +\n0x{bad:X} 0x200 -\n0x{:X} 0x{:X} +\n",
        bad + 512,
        size - bad - 512
    );
    fs::write(t.path().join("bde.map"), map).unwrap();
    let key = t.path().join("4242.BEK");
    fs::write(&key, b.bek.unwrap()).unwrap();
    let rk = t.path().join("BitLocker Recovery Key.TXT");
    let text = format!("\u{feff}Recovery key:\r\n\r\n{RP}\r\n");
    let w: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    fs::write(&rk, w).unwrap();
    (
        Enc {
            image,
            photo,
            hurt,
            key,
        },
        rk,
    )
}

#[test]
fn bitlocker_partition_info_test_files_and_extract() {
    let t = TempDir::new("unlock-bde");
    let (e, rk) = bitlocker_disk(&t);
    let img = e.image.to_str().unwrap();
    let v = json(&run_unlock(&["info", img, "--json"], None));
    let found = &v["result"][0];
    assert_eq!(found["partition"], 1);
    assert_eq!(found["info"]["scheme"], "bitlocker");
    assert_eq!(found["info"]["keyslots"].as_array().unwrap().len(), 2);
    let human = run_unlock(&["info", img], None);
    assert!(human.out.contains("BitLocker volume"), "{}", human.out);
    assert!(human.out.contains("recovery password"), "{}", human.out);

    let ok = run_unlock(&["test", img, "--json"], Some(RP.as_bytes()));
    let v = json(&ok);
    assert_eq!(v["result"]["file_system"], "FAT16");
    assert_eq!(v["result"]["unreadable_bytes"], 512);
    assert!(!ok.out.contains("352517"));
    let typo = RP.replace("084139", "084138");
    let bad = run_unlock(&["test", img], Some(typo.as_bytes()));
    assert_eq!(bad.code, 1);
    assert!(bad.err.contains("group 2"), "{}", bad.err);
    assert!(!bad.err.contains("084138"));

    // The .BEK startup key as --key-file.
    let d = crate::disk::run_with(
        &s(&[
            "files",
            img,
            "--key-file",
            e.key.to_str().unwrap(),
            "--json",
        ]),
        &|| false,
        &mut io::sink(),
    );
    let v = json(&d);
    assert_eq!(v["container"], "BitLocker");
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

    // The recovery key text file Windows saves, as --key-file.
    let out = t.path().join("out");
    let d = crate::disk::run_with(
        &s(&[
            "extract",
            img,
            "--key-file",
            rk.to_str().unwrap(),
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
    assert_eq!(fs::read(out.join("DCIM/IMG_0001.JPG")).unwrap(), e.photo);
    let h = fs::read(out.join("DCIM/IMG_0002.JPG")).unwrap();
    assert_eq!(&h[..512], &e.hurt[..512]);
    assert!(h[512..1024].iter().all(|&b| b == 0));
    assert_eq!(&h[1024..], &e.hurt[1024..]);
}
