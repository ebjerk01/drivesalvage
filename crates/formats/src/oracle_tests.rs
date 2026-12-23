// SPDX-License-Identifier: GPL-3.0-or-later
//! Black-box oracle comparisons for the container readers: `qemu-img` writes VHD
//! and VHDX files from a known raw image, 7-Zip extracts our test DMG, VHD and VHDX
//! files, and the bytes must agree. Each test is skipped (with a message) when its
//! tool is not installed. The tools are only run, never read.
//!
//! Provenance: our own tests; qemu-img and 7-Zip are run as black-box oracles.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::container::open;
use crate::vhd::tests::tmp;

fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("--help")
        .output()
        .is_ok_and(|o| !o.stdout.is_empty() || !o.stderr.is_empty())
}

fn decode(p: &Path) -> Vec<u8> {
    let (_, mut r) = open(p)
        .unwrap()
        .unwrap_or_else(|| panic!("{} not detected", p.display()));
    let mut v = Vec::new();
    r.read_to_end(&mut v).unwrap();
    v
}

/// A 9 MiB raw image with data, zero runs and a sparse tail.
fn raw() -> Vec<u8> {
    let mut v = vec![0u8; 9 << 20];
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    for (i, b) in v.iter_mut().enumerate() {
        if (i >> 20) % 3 == 1 || i > (8 << 20) {
            continue;
        }
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    v
}

fn run(cmd: &mut Command) {
    let o = cmd.output().unwrap();
    assert!(
        o.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

#[test]
fn qemu_img_vhd_and_vhdx() {
    if !have("qemu-img") {
        eprintln!("skipped: qemu-img not installed");
        return;
    }
    let d = tmp("oracle-qemu");
    let data = raw();
    let src = d.join("src.raw");
    std::fs::write(&src, &data).unwrap();
    let cases: [(&str, &str, &[&str]); 6] = [
        ("dyn.vhd", "vpc", &["-o", "subformat=dynamic,force_size=on"]),
        ("fix.vhd", "vpc", &["-o", "subformat=fixed,force_size=on"]),
        ("dyn.vhdx", "vhdx", &[]),
        ("fix.vhdx", "vhdx", &["-o", "subformat=fixed"]),
        ("b32.vhdx", "vhdx", &["-o", "block_size=33554432"]),
        ("b1.vhdx", "vhdx", &["-o", "block_size=1048576"]),
    ];
    for (name, fmt, opts) in cases {
        let out = d.join(name);
        let _ = std::fs::remove_file(&out);
        run(Command::new("qemu-img")
            .args(["convert", "-f", "raw", "-O", fmt])
            .args(opts)
            .arg(&src)
            .arg(&out));
        // qemu-img's own reading of the file is the reference.
        let back = d.join(format!("{name}.raw"));
        let _ = std::fs::remove_file(&back);
        run(Command::new("qemu-img")
            .args(["convert", "-f", fmt, "-O", "raw"])
            .arg(&out)
            .arg(&back));
        let want = std::fs::read(&back).unwrap();
        let got = decode(&out);
        assert_eq!(got.len(), want.len(), "{name}: size");
        assert!(got == want, "{name}: decoded bytes differ from qemu-img's");
        assert_eq!(
            &got[..data.len()],
            &data[..],
            "{name}: differs from the source"
        );
    }
}

fn seven_zip_extract(archive: &Path, ty: &str, dir: &Path) -> Option<Vec<PathBuf>> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let o = Command::new("7z")
        .arg("x")
        .arg("-y")
        .arg(format!("-t{ty}"))
        .arg(format!("-o{}", dir.display()))
        .arg(archive)
        .output()
        .ok()?;
    if !o.status.success() {
        eprintln!(
            "7z failed on {}: {}",
            archive.display(),
            String::from_utf8_lossy(&o.stdout)
        );
        return None;
    }
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    v.sort();
    Some(v)
}

#[test]
fn seven_zip_dmg_every_chunk_type() {
    if !have("7z") {
        eprintln!("skipped: 7z not installed");
        return;
    }
    let d = tmp("oracle-7z-dmg");
    let data = crate::dmg::tests::sample(512 * 512);
    for ty in [
        1u32,
        0x8000_0004,
        0x8000_0005,
        0x8000_0006,
        0x8000_0007,
        0x8000_0008,
    ] {
        let img = crate::dmg::tests::build(&data, 64, &[ty, 0x8000_0005]);
        let p = d.join(format!("t{ty:x}.dmg"));
        std::fs::write(&p, &img).unwrap();
        assert_eq!(decode(&p), data);
        let files = seven_zip_extract(&p, "dmg", &d.join(format!("x{ty:x}")))
            .unwrap_or_else(|| panic!("7z cannot extract our chunk type {ty:#x}"));
        let biggest = files
            .iter()
            .max_by_key(|f| std::fs::metadata(f).map(|m| m.len()).unwrap_or(0))
            .unwrap();
        let x = std::fs::read(biggest).unwrap();
        assert_eq!(x, data, "7z reads chunk type {ty:#x} differently");
    }
}

#[test]
fn seven_zip_differencing_vhd() {
    if !have("7z") {
        eprintln!("skipped: 7z not installed");
        return;
    }
    use crate::vhd::tests::{footer, sparse};
    let d = tmp("oracle-7z-vhd");
    let base: Vec<u8> = (0..65536u32).map(|i| (i * 7 % 251) as u8).collect();
    let mut fixed = base.clone();
    fixed.extend_from_slice(&footer(65536, 2, u64::MAX, [7; 16]));
    std::fs::write(d.join("base.vhd"), &fixed).unwrap();
    let child = sparse(
        65536,
        8192,
        &[(1, vec![0xAB; 8192], vec![0b1100_0001, 0x80])],
        Some(([7; 16], "base.vhd")),
        [8; 16],
    );
    let cp = d.join("child.vhd");
    std::fs::write(&cp, &child).unwrap();
    let ours = decode(&cp);
    match seven_zip_extract(&cp, "vhd", &d.join("x")) {
        Some(files) if !files.is_empty() => {
            let x = std::fs::read(&files[0]).unwrap();
            assert_eq!(x, ours, "7z reads the differencing VHD differently");
        }
        _ => eprintln!("7z does not extract differencing VHDs; compared nothing"),
    }
}

/// Writes ISZ and DMG files of a known 2048-byte-sector image into the directory
/// `DS_ORACLE_DIR`, for loading into CDEmu/libMirage by hand (see
/// docs/FORMATS.md). Ignored by default.
#[test]
#[ignore]
fn write_oracle_fixtures() {
    let Ok(dir) = std::env::var("DS_ORACLE_DIR") else {
        eprintln!("skipped: DS_ORACLE_DIR not set");
        return;
    };
    let dir = PathBuf::from(dir);
    // A real ISO 9660 image when one is given, else generated bytes.
    let data = match std::fs::read(dir.join("plain.iso")) {
        Ok(d) if d.len() % 2048 == 0 && !d.is_empty() => d,
        _ => {
            let d = crate::dmg::tests::sample(2048 * 600);
            std::fs::write(dir.join("plain.iso"), &d).unwrap();
            d
        }
    };
    for (name, kinds) in [
        ("zlib.isz", &[2u64][..]),
        ("mixed.isz", &[1, 2, 3][..]),
        ("bzip2.isz", &[3][..]),
    ] {
        std::fs::write(
            dir.join(name),
            crate::isz::tests::build(&data, 2048 * 32, kinds),
        )
        .unwrap();
    }
    for (name, ty) in [
        ("udzo.dmg", 0x8000_0005u32),
        ("udbz.dmg", 0x8000_0006),
        ("udco.dmg", 0x8000_0004),
        ("ulfo.dmg", 0x8000_0007),
        ("ulmo.dmg", 0x8000_0008),
        ("udro.dmg", 1),
    ] {
        std::fs::write(dir.join(name), crate::dmg::tests::build(&data, 64, &[ty])).unwrap();
    }
    let _ = Path::new("");
}

#[test]
fn seven_zip_differencing_vhdx() {
    if !have("7z") {
        eprintln!("skipped: 7z not installed");
        return;
    }
    use crate::vhdx::tests::build;
    const MIB: usize = 1 << 20;
    let d = tmp("oracle-7z-vhdx");
    let blk: Vec<u8> = (0..MIB).map(|i| (i % 249) as u8).collect();
    let parent_guid = "11111111-2222-3333-4444-555555555555";
    std::fs::write(
        d.join("p.vhdx"),
        build(3 * MIB as u64, &[(1, blk)], None, parent_guid),
    )
    .unwrap();
    // Sectors 2048, 2049 and 2055 (block 1) come from the child.
    let mut bm = vec![0u8; 2048 / 8 + 1];
    bm[2048 / 8] = 0b1000_0011;
    let child = build(
        3 * MIB as u64,
        &[(1, vec![0xEE; MIB])],
        Some((bm, &format!("{{{parent_guid}}}"), ".\\p.vhdx")),
        "99999999-2222-3333-4444-555555555555",
    );
    let cp = d.join("c.vhdx");
    std::fs::write(&cp, &child).unwrap();
    let ours = decode(&cp);
    match seven_zip_extract(&cp, "vhdx", &d.join("x")) {
        Some(files) if !files.is_empty() => {
            let x = std::fs::read(&files[0]).unwrap();
            assert_eq!(x.len(), ours.len());
            assert!(x == ours, "7z reads the differencing VHDX differently");
            eprintln!("7z agrees on the differencing VHDX");
        }
        _ => eprintln!("7z does not extract differencing VHDX files; compared nothing"),
    }
}

/// Converts `src` with `qemu-img` to `fmt` (extra `opts`), then compares our
/// decoding of `out` with qemu-img's own conversion back to raw.
fn qemu_round_trip(d: &Path, src: &Path, name: &str, fmt: &str, opts: &[&str]) -> Vec<u8> {
    let out = d.join(name);
    let _ = std::fs::remove_file(&out);
    run(Command::new("qemu-img")
        .args(["convert", "-f", "raw", "-O", fmt])
        .args(opts)
        .arg(src)
        .arg(&out));
    let back = d.join(format!("{name}.back.raw"));
    let _ = std::fs::remove_file(&back);
    run(Command::new("qemu-img")
        .args(["convert", "-O", "raw"])
        .arg(&out)
        .arg(&back));
    let want = std::fs::read(&back).unwrap();
    let got = decode(&out);
    assert_eq!(got.len(), want.len(), "{name}: size");
    assert!(got == want, "{name}: decoded bytes differ from qemu-img's");
    got
}

#[test]
fn qemu_img_qcow2() {
    if !have("qemu-img") {
        eprintln!("skipped: qemu-img not installed");
        return;
    }
    let d = tmp("oracle-qcow2");
    let data = raw();
    let src = d.join("src.raw");
    std::fs::write(&src, &data).unwrap();
    let cases: [(&str, &[&str]); 7] = [
        ("plain.qcow2", &[]),
        ("v2.qcow2", &["-o", "compat=0.10"]),
        ("zlib.qcow2", &["-c"]),
        ("zstd.qcow2", &["-c", "-o", "compression_type=zstd"]),
        ("c512.qcow2", &["-o", "cluster_size=512"]),
        ("c2m.qcow2", &["-o", "cluster_size=2M"]),
        ("ext.qcow2", &["-o", "extended_l2=on,cluster_size=128k"]),
    ];
    for (name, opts) in cases {
        let got = qemu_round_trip(&d, &src, name, "qcow2", opts);
        assert_eq!(
            &got[..data.len()],
            &data[..],
            "{name}: differs from the source"
        );
    }
    // A chain: top.qcow2 over a raw backing file, with writes in the top.
    if have("qemu-io") {
        let top = d.join("top.qcow2");
        run(Command::new("qemu-img")
            .args(["create", "-f", "qcow2", "-F", "raw", "-b"])
            .arg(&src)
            .arg(&top));
        for (cmd, fmt) in [
            ("write -P 0x5a 1M 64k", "qcow2"),
            ("write -z 3M 8k", "qcow2"),
        ] {
            run(Command::new("qemu-io")
                .args(["-f", fmt, "-c", cmd])
                .arg(&top));
        }
        let back = d.join("top.back.raw");
        let _ = std::fs::remove_file(&back);
        run(Command::new("qemu-img")
            .args(["convert", "-O", "raw"])
            .arg(&top)
            .arg(&back));
        let want = std::fs::read(&back).unwrap();
        let got = decode(&top);
        assert!(got == want, "top.qcow2 over a backing file differs");
        assert!(got[(1 << 20)..(1 << 20) + 65536].iter().all(|&b| b == 0x5a));
    }
}

#[test]
fn qemu_img_vmdk_and_vdi() {
    if !have("qemu-img") {
        eprintln!("skipped: qemu-img not installed");
        return;
    }
    let d = tmp("oracle-vmdk");
    let data = raw();
    let src = d.join("src.raw");
    std::fs::write(&src, &data).unwrap();
    let cases: [(&str, &str, &[&str]); 7] = [
        ("ms.vmdk", "vmdk", &["-o", "subformat=monolithicSparse"]),
        ("mf.vmdk", "vmdk", &["-o", "subformat=monolithicFlat"]),
        ("ts.vmdk", "vmdk", &["-o", "subformat=twoGbMaxExtentSparse"]),
        ("tf.vmdk", "vmdk", &["-o", "subformat=twoGbMaxExtentFlat"]),
        ("so.vmdk", "vmdk", &["-o", "subformat=streamOptimized"]),
        ("dyn.vdi", "vdi", &[]),
        ("fix.vdi", "vdi", &["-o", "static=on"]),
    ];
    for (name, fmt, opts) in cases {
        let got = qemu_round_trip(&d, &src, name, fmt, opts);
        assert_eq!(
            &got[..data.len()],
            &data[..],
            "{name}: differs from the source"
        );
    }
    // A VMDK child over a VMDK parent.
    if have("qemu-io") {
        let child = d.join("child.vmdk");
        run(Command::new("qemu-img")
            .args(["create", "-f", "vmdk", "-F", "vmdk", "-b"])
            .arg(d.join("ms.vmdk"))
            .arg(&child));
        run(Command::new("qemu-io")
            .args(["-f", "vmdk", "-c", "write -P 0x33 2M 128k"])
            .arg(&child));
        let back = d.join("child.back.raw");
        let _ = std::fs::remove_file(&back);
        run(Command::new("qemu-img")
            .args(["convert", "-O", "raw"])
            .arg(&child)
            .arg(&back));
        let want = std::fs::read(&back).unwrap();
        let got = decode(&child);
        assert!(got == want, "child.vmdk over its parent differs");
    }
}

#[test]
fn ewfacquire_e01() {
    if !have("ewfacquire") {
        eprintln!("skipped: ewfacquire not installed");
        return;
    }
    let d = tmp("oracle-ewf");
    let data = raw();
    let src = d.join("src.raw");
    std::fs::write(&src, &data).unwrap();
    for (name, comp, fmt, seg) in [
        ("fast", "deflate:fast", "encase6", "1MiB"),
        ("none", "none", "encase6", "4MiB"),
        ("best5", "deflate:best", "encase5", "100MiB"),
        ("ftk", "deflate:fast", "ftk", "2MiB"),
    ] {
        let target = d.join(name);
        run(Command::new("ewfacquire")
            .args(["-u", "-q", "-c", comp, "-f", fmt, "-S", seg, "-d", "sha1"])
            .args([
                "-C", "DSTEST-7", "-E", "ev1", "-e", "dstest", "-D", "oracle", "-N", "n",
            ])
            .arg("-t")
            .arg(&target)
            .arg(&src));
        let e01 = d.join(format!("{name}.E01"));
        let got = decode(&e01);
        assert_eq!(got.len(), data.len(), "{name}: size");
        assert!(got == data, "{name}: decoded bytes differ from the source");
        let rep = crate::container::check(&e01, &mut |_, _| true).unwrap();
        assert!(rep.ok, "{name}: {rep:?}");
        assert!(!rep.checks.is_empty(), "{name}: no stored hash found");
        let (info, _) = open(&e01).unwrap().unwrap();
        if fmt != "ftk" {
            assert!(
                info.fields
                    .iter()
                    .any(|(k, v)| k == "case number" && v == "DSTEST-7"),
                "{name}: {:?}",
                info.fields
            );
        }
        // ewfexport's raw output must agree too.
        if have("ewfexport") {
            let out = d.join(format!("{name}.export"));
            run(Command::new("ewfexport")
                .args(["-u", "-q", "-f", "raw", "-t"])
                .arg(&out)
                .arg(&e01));
            let exported = std::fs::read(d.join(format!("{name}.export.raw"))).unwrap();
            assert!(exported == got, "{name}: differs from ewfexport");
        }
    }
}
