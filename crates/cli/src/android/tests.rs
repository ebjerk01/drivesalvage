// SPDX-License-Identifier: GPL-3.0-or-later
// Tests of `android ...` over generated device dumps and images.

use std::fs;

use drivesalvage_android::testimg;
use drivesalvage_diskfs::fat::testimg::{noise, FatImage};
use drivesalvage_diskfs::FsKind;
use serde_json::Value;

use super::*;
use crate::testutil::TempDir;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn run_ok(args: &[&str]) -> Done {
    let d = run_with(&s(args), &|| false, &mut io::sink());
    assert_eq!(d.code, 0, "{args:?}: {}{}", d.out, d.err);
    d
}

fn json(args: &[&str]) -> Value {
    let mut a = args.to_vec();
    a.push("--json");
    serde_json::from_str(&run_ok(&a).out).unwrap()
}

struct Dump {
    path: PathBuf,
    photo: Vec<u8>,
    fat: Vec<u8>,
    boot: Vec<u8>,
}

/// A GPT "eMMC dump": boot_a / boot_b (boot v2), vbmeta_a, super (LP with
/// system_a = FAT16 holding a photo, vendor_a), userdata (random bytes).
fn dump(t: &TempDir) -> Dump {
    let mut f = FatImage::new(FsKind::Fat16, 20_000, 1);
    let r = f.root();
    let (dcim, _) = f.mkdir(r, "DCIM");
    let photo = noise(9, 30_000);
    f.file(dcim, "IMG_0001.JPG", &photo);
    let fat = f.finish();
    let secs = (fat.len() as u64).div_ceil(512);
    let (mut sup, offs) =
        drivesalvage_android::lp::testimg::build(&[("system_a", secs), ("vendor_a", 64)], 2);
    sup[offs[0] as usize..offs[0] as usize + fat.len()].copy_from_slice(&fat);
    let mut k = vec![0u8; 5000];
    k[56..60].copy_from_slice(b"ARM\x64");
    let banner = b"Linux version 6.6.0-gen (gen@host) #1 \n";
    k[1000..1000 + banner.len()].copy_from_slice(banner);
    let rd = testimg::gzip(&drivesalvage_android::cpio::build(&[
        ("init", 0o100755, b"#!/init\n"),
        ("system", 0o040755, b""),
    ]));
    let dtb = drivesalvage_android::boot::testimg::fdt("Gen Board", &["gen,board"]);
    let boot = drivesalvage_android::boot::testimg::boot(2, &k, &rd, &dtb);
    let vb = drivesalvage_android::vbmeta::testimg::build("boot", &boot, b"salt", true);
    let mut rnd = noise(5, 200 * 512);
    rnd.truncate(200 * 512);
    // Layout in sectors.
    let sup_secs = (sup.len() as u64).div_ceil(512);
    let boot_secs = (boot.len() as u64).div_ceil(512);
    let mut parts = Vec::new();
    let mut at = 2048u64;
    for (name, n) in [
        ("boot_a", boot_secs),
        ("boot_b", boot_secs),
        ("vbmeta_a", 16),
        ("super", sup_secs),
        ("userdata", 200),
    ] {
        parts.push((at, at + n - 1, name));
        at += n + 8;
    }
    let total = at + 64;
    let mut d = testimg::gpt_disk(total, &parts);
    let put = |d: &mut Vec<u8>, lba: u64, data: &[u8]| {
        let o = lba as usize * 512;
        d[o..o + data.len()].copy_from_slice(data);
    };
    put(&mut d, parts[0].0, &boot);
    put(&mut d, parts[1].0, &boot);
    put(&mut d, parts[2].0, &vb);
    put(&mut d, parts[3].0, &sup);
    put(&mut d, parts[4].0, &rnd);
    let path = t.path().join("emmc.img");
    fs::write(&path, &d).unwrap();
    Dump {
        path,
        photo,
        fat,
        boot,
    }
}

#[test]
fn info_shows_android_layout_and_contents() {
    let t = TempDir::new("android-info");
    let d = dump(&t);
    let p = d.path.to_str().unwrap();
    let v = json(&["info", p]);
    assert_eq!(v["content"], "partition_table");
    assert_eq!(v["layout"]["ab"], true);
    assert_eq!(v["layout"]["pairs"][0], "boot");
    let parts = v["partitions"].as_array().unwrap();
    let find = |n: &str| parts.iter().find(|x| x["name"] == n).unwrap().clone();
    assert_eq!(find("boot_a")["content"], "boot image v2");
    assert_eq!(find("vbmeta_a")["content"], "AVB vbmeta");
    assert_eq!(find("super")["content"], "super (dynamic partitions)");
    assert_eq!(find("system_a")["content"], "FAT16");
    assert_eq!(find("system_a")["logical"], true);
    assert_eq!(v["encryption"]["scheme"], "metadata-or-unknown");
    let text = run_ok(&["info", p]).out;
    assert!(text.contains("A/B slots: boot"), "{text}");
    // One partition, by name.
    let b = json(&["info", p, "--partition", "boot_b"]);
    assert_eq!(
        b["boot"]["kernel_version"],
        "Linux version 6.6.0-gen (gen@host) #1"
    );
    assert_eq!(b["boot"]["ramdisk"]["compression"], "gzip");
    assert_eq!(b["boot"]["dtbs"][0]["model"], "Gen Board");
}

#[test]
fn files_extract_dump_from_logical_partition() {
    let t = TempDir::new("android-files");
    let d = dump(&t);
    let p = d.path.to_str().unwrap();
    let v = json(&["files", p]);
    let vols = v["volumes"].as_array().unwrap();
    assert_eq!(vols.len(), 1);
    assert_eq!(vols[0]["partition"], "system_a");
    let out = t.path().join("out");
    run_ok(&[
        "extract",
        p,
        "-o",
        out.to_str().unwrap(),
        "--progress",
        "none",
    ]);
    assert_eq!(fs::read(out.join("DCIM/IMG_0001.JPG")).unwrap(), d.photo);
    // Again without --force: nothing overwritten, reported as errors.
    let again = run_with(
        &s(&[
            "extract",
            p,
            "-o",
            out.to_str().unwrap(),
            "--progress",
            "none",
        ]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(again.code, 1);
    let raw = t.path().join("system_a.img");
    run_ok(&[
        "dump",
        p,
        "--partition",
        "system_a",
        "-o",
        raw.to_str().unwrap(),
        "--progress",
        "none",
    ]);
    let got = fs::read(&raw).unwrap();
    assert_eq!(&got[..d.fat.len()], &d.fat[..]);
    let e = run_with(
        &s(&[
            "dump",
            p,
            "--partition",
            "system_a",
            "-o",
            raw.to_str().unwrap(),
        ]),
        &|| false,
        &mut io::sink(),
    );
    assert_ne!(e.code, 0, "refuses to overwrite");
}

#[test]
fn sparse_dump_unsparse_and_read_in_place() {
    let t = TempDir::new("android-sparse");
    let d = dump(&t);
    let raw = fs::read(&d.path).unwrap();
    let sp = t.path().join("emmc.simg");
    fs::write(&sp, testimg::sparse(&raw)).unwrap();
    let spp = sp.to_str().unwrap();
    let v = json(&["info", spp]);
    assert_eq!(v["sparse"]["block_size"], 4096);
    assert_eq!(v["content"], "partition_table");
    let v = json(&["files", spp, "--partition", "system_a"]);
    assert_eq!(v["volumes"][0]["path"][0], "sparse");
    let out = t.path().join("emmc.raw");
    run_ok(&[
        "unsparse",
        spp,
        "-o",
        out.to_str().unwrap(),
        "--progress",
        "none",
    ]);
    let back = fs::read(&out).unwrap();
    assert_eq!(&back[..raw.len()], &raw[..]);
    assert!(back[raw.len()..].iter().all(|&b| b == 0));
}

#[test]
fn boot_unpack_and_vbmeta_check() {
    let t = TempDir::new("android-boot");
    let d = dump(&t);
    let p = d.path.to_str().unwrap();
    let out = t.path().join("boot");
    let b = json(&[
        "boot",
        p,
        "--partition",
        "boot_a",
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_eq!(b["boot"]["header_version"], 2);
    assert_eq!(
        fs::read(out.join("ramdisk-files/init")).unwrap(),
        b"#!/init\n"
    );
    assert!(out.join("kernel").is_file() && out.join("dtb").is_file());
    // vbmeta: hash descriptor over boot, checked against boot.img in a folder.
    let chk = t.path().join("parts");
    fs::create_dir(&chk).unwrap();
    fs::write(chk.join("boot.img"), &d.boot).unwrap();
    let v = json(&[
        "vbmeta",
        p,
        "--partition",
        "vbmeta_a",
        "--check",
        chk.to_str().unwrap(),
    ]);
    assert_eq!(v["vbmeta"]["hash_ok"], true);
    assert_eq!(v["checks"][0]["result"], "match");
    let mut bad = d.boot.clone();
    bad[100] ^= 1;
    fs::write(chk.join("boot.img"), &bad).unwrap();
    let r = run_with(
        &s(&[
            "vbmeta",
            p,
            "--partition",
            "vbmeta_a",
            "--check",
            chk.to_str().unwrap(),
        ]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(r.code, 1);
    assert!(r.out.contains("MISMATCH"), "{}", r.out);
}

#[test]
fn backup_list_extract_and_refusals() {
    let t = TempDir::new("android-ab");
    let tar = drivesalvage_android::tar::build(&[
        ("apps/org.example/_manifest", b'0', b"m"),
        ("apps/org.example/db/notes.db", b'0', b"SQLite format 3\0"),
    ]);
    let ab = t.path().join("b.ab");
    fs::write(&ab, testimg::backup(&tar, true)).unwrap();
    let v = json(&["backup", ab.to_str().unwrap()]);
    assert_eq!(v["listing"]["apps"][0][0], "org.example");
    let out = t.path().join("x");
    run_ok(&["backup", ab.to_str().unwrap(), "-o", out.to_str().unwrap()]);
    assert_eq!(
        fs::read(out.join("apps/org.example/db/notes.db")).unwrap(),
        b"SQLite format 3\0"
    );
    let enc = t.path().join("e.ab");
    fs::write(
        &enc,
        b"ANDROID BACKUP\n5\n1\nAES-256\nAA\nBB\n10000\nCC\nDD\nxx",
    )
    .unwrap();
    let r = run_with(
        &s(&["backup", enc.to_str().unwrap()]),
        &|| false,
        &mut io::sink(),
    );
    assert_eq!(r.code, 1);
    assert!(r.err.contains("encrypted"), "{}", r.err);
    // Usage errors.
    assert_eq!(
        run_with(&s(&["extract", "x"]), &|| false, &mut io::sink()).code,
        2
    );
    assert_eq!(run_with(&s(&["bogus"]), &|| false, &mut io::sink()).code, 2);
    assert!(
        parse(&s(&["dump", "x", "-o", "y"])).is_err(),
        "dump needs --partition"
    );
}
