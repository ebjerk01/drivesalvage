// SPDX-License-Identifier: GPL-3.0-or-later
//! Interoperability with independent readers, run on request:
//! `cargo test -p drivesalvage-master --test interop -- --ignored --nocapture`.
//!
//! Each tool that is installed lists (and where it can, extracts) the images;
//! the listings must name every node of the tree and extracted files must hold
//! the same bytes. Missing tools are reported and skipped. Only the tools'
//! command-line output is used.
//!
//! Provenance: our own tests; isoinfo, xorriso, 7z, udfinfo, fdisk, sfdisk and
//! file are run as black-box oracles.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use common::*;
use drivesalvage_discfs::EntryKind;
use drivesalvage_master::{
    plan, BootEntry, Hybrid, Options, PartitionScheme, Plan, Source, Sparse, Tree, UdfRevision,
};

fn have(tool: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {tool}"))
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Run a tool; (exit ok, stdout + stderr).
fn run(tool: &str, args: &[&str]) -> (bool, String) {
    let o = Command::new(tool).args(args).output().unwrap();
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&o.stderr));
    (o.status.success(), s)
}

fn tree() -> Tree {
    let mut tr = sample_tree();
    tr.add_file(
        "boot/bios.img",
        Source::bytes(noise(1, 4096)),
        file_meta(T0, 0o644),
    )
    .unwrap();
    tr.add_file(
        "boot/efi.img",
        Source::bytes(noise(2, 1 << 20)),
        file_meta(T0, 0o644),
    )
    .unwrap();
    tr
}

struct Case {
    name: &'static str,
    opts: Options,
}

fn cases() -> Vec<Case> {
    let base = |f: &dyn Fn(&mut Options)| {
        let mut o = Options::new(t(T0));
        o.ids.volume = "INTEROP".into();
        f(&mut o);
        o
    };
    let boot = |o: &mut Options| {
        let mut b = BootEntry::bios("boot/bios.img");
        b.boot_info_table = true;
        o.boot = vec![b, BootEntry::efi("boot/efi.img")];
    };
    vec![
        Case {
            name: "iso-level1",
            opts: base(&|o| o.iso_level = 1),
        },
        Case {
            name: "rr-joliet-udf102-mbr",
            opts: base(&|o| {
                o.rock_ridge = true;
                o.joliet = true;
                o.udf = Some(UdfRevision::V102);
                boot(o);
                o.hybrid = Some(Hybrid {
                    scheme: PartitionScheme::Mbr,
                    mbr_code: None,
                });
            }),
        },
        Case {
            name: "level3-rr-joliet-udf260-gpt",
            opts: base(&|o| {
                o.iso_level = 3;
                o.rock_ridge = true;
                o.joliet = true;
                o.udf = Some(UdfRevision::V260);
                boot(o);
                o.hybrid = Some(Hybrid {
                    scheme: PartitionScheme::Gpt,
                    mbr_code: None,
                });
            }),
        },
        Case {
            name: "udf102-only",
            opts: base(&|o| {
                o.iso9660 = false;
                o.udf = Some(UdfRevision::V102);
            }),
        },
        Case {
            name: "udf201-only",
            opts: base(&|o| {
                o.iso9660 = false;
                o.udf = Some(UdfRevision::V201);
            }),
        },
        Case {
            name: "udf250-only",
            opts: base(&|o| {
                o.iso9660 = false;
                o.udf = Some(UdfRevision::V250);
            }),
        },
    ]
}

/// Paths of the tree a view lists: files and directories, plus symbolic links
/// when `links`.
fn expected(tr: &Tree, links: bool) -> BTreeSet<String> {
    wants(tr)
        .into_iter()
        .filter(|w| match w.kind {
            EntryKind::File | EntryKind::Directory => true,
            EntryKind::Symlink => links,
            _ => false,
        })
        .map(|w| w.path)
        .collect()
}

fn check_listing(tool: &str, case: &str, got: &BTreeSet<String>, want: &BTreeSet<String>) {
    let missing: Vec<_> = want.difference(got).collect();
    let extra: Vec<_> = got.difference(want).collect();
    eprintln!(
        "  {tool}: {} entries, {} missing, {} extra",
        got.len(),
        missing.len(),
        extra.len()
    );
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{case} {tool}: missing {missing:?} extra {extra:?}"
    );
}

/// Every regular file extracted under `dir` holds the tree's bytes.
fn check_extracted(tool: &str, case: &str, dir: &Path, tr: &Tree) {
    let mut n = 0;
    for w in wants(tr).iter().filter(|w| w.kind == EntryKind::File) {
        let p = dir.join(w.path.trim_start_matches('/'));
        let got = fs::read(&p).unwrap_or_else(|e| panic!("{case} {tool}: {}: {e}", p.display()));
        assert!(
            got == source_range(w.source.as_ref().unwrap(), 0, w.size)
                || (w.path == "/boot/bios.img" && got.len() as u64 == w.size),
            "{case} {tool}: {} differs",
            w.path
        );
        n += 1;
    }
    eprintln!("  {tool}: {n} extracted files identical");
}

fn without_links(tr: &Tree) -> Tree {
    fn strip(d: &mut drivesalvage_master::Dir) {
        d.entries
            .retain(|_, n| !matches!(n, drivesalvage_master::Node::Symlink(_)));
        for n in d.entries.values_mut() {
            if let drivesalvage_master::Node::Dir(c) = n {
                strip(c);
            }
        }
    }
    let mut t = tr.clone();
    strip(&mut t.root);
    t
}

fn write(p: &Plan, path: &Path) {
    p.write_iso(path, true, &mut |_| {}).unwrap();
}

#[test]
#[ignore = "needs isoinfo / xorriso / 7z / udfinfo / fdisk / sfdisk / file"]
fn external_readers_agree() {
    let dir = TempDir::new("interop");
    let tr = tree();
    for case in cases() {
        let o = &case.opts;
        let p = plan(&tr, o).unwrap();
        let img = dir.path().join(format!("{}.iso", case.name));
        write(&p, &img);
        let imgs = img.to_str().unwrap();
        eprintln!(
            "== {} ({:?}, {} bytes)",
            case.name,
            o.describe(),
            p.size_bytes()
        );

        if have("file") {
            let (_, out) = run("file", &["-b", imgs]);
            eprintln!("  file: {}", out.trim());
            if o.iso9660 {
                assert!(out.contains("ISO 9660"), "{out}");
                assert!(out.contains("'INTEROP'"), "{out}");
            } else {
                assert!(out.contains("UDF"), "{out}");
            }
            if !o.boot.is_empty() {
                assert!(out.contains("bootable"), "{out}");
            }
        }

        if o.iso9660 && have("isoinfo") {
            let (ok, d) = run("isoinfo", &["-d", "-i", imgs]);
            assert!(ok, "{d}");
            assert!(d.contains("Volume id: INTEROP"), "{d}");
            assert!(
                d.contains(&format!("Volume size is: {}", p.sectors())),
                "{d}"
            );
            assert_eq!(
                d.contains("Rock Ridge signatures version 1 found"),
                o.rock_ridge,
                "{d}"
            );
            assert_eq!(d.contains("Joliet with UCS level 3 found"), o.joliet, "{d}");
            assert_eq!(
                d.contains("El Torito VD version 1 found"),
                !o.boot.is_empty(),
                "{d}"
            );
            eprintln!("  isoinfo -d: ok");
            let views: Vec<(&str, bool)> = [("-R", o.rock_ridge), ("-J", o.joliet)]
                .into_iter()
                .filter(|v| v.1)
                .collect();
            for (flag, _) in views {
                // isoinfo shows Joliet names with their ";1" version, in a
                // single-byte character set (no UTF-8): ask for Latin-1, which
                // covers the tree's non-ASCII names.
                let o = Command::new("isoinfo")
                    .args(["-f", flag, "-j", "iso8859-1", "-i", imgs])
                    .output()
                    .unwrap();
                assert!(o.status.success());
                let l: String = if flag == "-J" {
                    o.stdout.iter().map(|&b| char::from(b)).collect()
                } else {
                    String::from_utf8_lossy(&o.stdout).into_owned()
                };
                let got: BTreeSet<String> = l
                    .lines()
                    .map(|x| x.strip_suffix(";1").unwrap_or(x).to_string())
                    .collect();
                check_listing(
                    &format!("isoinfo -f {flag}"),
                    case.name,
                    &got,
                    &expected(&tr, flag == "-R"),
                );
                let (ok, l) = run("isoinfo", &["-l", flag, "-i", imgs]);
                assert!(ok && l.contains("readme.txt"), "{l}");
            }
            if !o.rock_ridge && !o.joliet {
                let (ok, l) = run("isoinfo", &["-f", "-i", imgs]);
                assert!(ok, "{l}");
                assert_eq!(l.lines().count(), expected(&tr, false).len(), "{l}");
                eprintln!("  isoinfo -f: {} entries", l.lines().count());
            }
        }

        if o.iso9660 && have("xorriso") {
            let (ok, l) = run(
                "xorriso",
                &["-abort_on", "FAILURE", "-indev", imgs, "-find", "/"],
            );
            assert!(ok, "{l}");
            assert!(!l.contains("FAILURE") && !l.contains("SORRY"), "{l}");
            if o.rock_ridge {
                let got: BTreeSet<String> = l
                    .lines()
                    .filter(|x| x.starts_with('\''))
                    .map(|x| x.trim_matches('\'').to_string())
                    .filter(|x| x != "/")
                    .collect();
                check_listing("xorriso -find", case.name, &got, &expected(&tr, true));
                // xorriso's extraction (osirrox) of the Rock Ridge tree.
                let out = dir.path().join(format!("{}-xorriso", case.name));
                let (ok, l) = run(
                    "xorriso",
                    &[
                        "-abort_on",
                        "FAILURE",
                        "-osirrox",
                        "on",
                        "-indev",
                        imgs,
                        "-extract",
                        "/",
                        out.to_str().unwrap(),
                    ],
                );
                assert!(ok, "{l}");
                check_extracted("xorriso -extract", case.name, &out, &tr);
                let link = fs::read_link(out.join("Docs/up")).unwrap();
                assert_eq!(link.to_str(), Some("../readme.txt"));
                let _ = fs::remove_dir_all(&out);
            }
            if !o.boot.is_empty() {
                let (ok, l) = run(
                    "xorriso",
                    &[
                        "-indev",
                        imgs,
                        "-report_el_torito",
                        "plain",
                        "-report_system_area",
                        "plain",
                    ],
                );
                assert!(ok, "{l}");
                let sq: String = l
                    .lines()
                    .map(|x| x.split_whitespace().collect::<Vec<_>>().join(" "))
                    .collect::<Vec<_>>()
                    .join("\n");
                let b = &p.summary().boot;
                let lbas = p.size_bytes() / 512;
                let efi_blocks = (1u64 << 20) / 512;
                let mut want = vec![
                    format!(
                        "El Torito boot img : 1 BIOS y none 0x0000 0x00 4 {}",
                        b[0].sector
                    ),
                    format!(
                        "El Torito boot img : 2 UEFI y none 0x0000 0x00 {efi_blocks} {}",
                        b[1].sector
                    ),
                    "El Torito img path : 1 /boot/bios.img".into(),
                    "El Torito img opts : 1 boot-info-table".into(),
                    "El Torito img path : 2 /boot/efi.img".into(),
                ];
                match o.hybrid.as_ref().map(|h| h.scheme) {
                    Some(PartitionScheme::Mbr) => {
                        want.push(format!("MBR partition : 1 0x80 0x17 0 {lbas}"));
                        want.push(format!(
                            "MBR partition : 2 0x00 0xef {} {efi_blocks}",
                            b[1].sector * 4
                        ));
                        want.push("MBR partition path : 2 /boot/efi.img".into());
                    }
                    Some(PartitionScheme::Gpt) => {
                        want.push(format!("MBR partition : 1 0x00 0xee 1 {}", lbas - 1));
                        want.push("GPT partition path : 1 /boot/efi.img".into());
                    }
                    None => {}
                }
                for w in &want {
                    assert!(sq.contains(w.as_str()), "xorriso report lacks '{w}':\n{sq}");
                }
                if o.hybrid.is_some() {
                    eprintln!("{sq}");
                }
                eprintln!("  xorriso -report_el_torito / -report_system_area: ok");
            }
            let (ok, l) = run(
                "xorriso",
                &["-abort_on", "FAILURE", "-indev", imgs, "-check_media", "--"],
            );
            assert!(ok, "{l}");
            assert!(!l.contains("SORRY") && !l.contains("FAILURE"), "{l}");
            eprintln!("  xorriso -find / -check_media: ok");
        }

        if have("7z") {
            // 7-Zip's UDF reader refuses a volume holding a UDF symbolic link
            // (file type 12, ECMA-167 4/14.6.6): report that, then check UDF
            // volumes with a tree that has none.
            let (img7, tr7) = if o.iso9660 {
                (img.clone(), tree())
            } else {
                let (ok, l) = run("7z", &["l", imgs]);
                eprintln!(
                    "  7z l with UDF symbolic links: {}",
                    if ok {
                        "opened".to_string()
                    } else {
                        l.lines()
                            .filter(|x| x.contains("ERROR"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    }
                );
                let t2 = without_links(&tr);
                let i2 = dir.path().join(format!("{}-nolinks.iso", case.name));
                write(&plan(&t2, o).unwrap(), &i2);
                (i2, t2)
            };
            let imgs7 = img7.to_str().unwrap();
            let (ok, l) = run("7z", &["l", "-slt", imgs7]);
            // 7-Zip 26.00 flags UDF 2.50/2.60 volumes (metadata partition)
            // with "Headers Error" yet lists and extracts them completely.
            assert!(
                ok || (matches!(o.udf, Some(UdfRevision::V250 | UdfRevision::V260))
                    && l.contains("Headers Error")),
                "{l}"
            );
            if l.contains("Headers Error") {
                eprintln!("  7z l: reports 'Headers Error' (UDF {:?})", o.udf);
            }
            let got: BTreeSet<String> = l
                .lines()
                .filter_map(|x| x.strip_prefix("Path = "))
                .filter(|x| *x != imgs7)
                .map(|x| format!("/{x}"))
                // 7-Zip shows El Torito images as virtual "[BOOT]" files.
                .filter(|x| !x.starts_with("/[BOOT]/"))
                .collect();
            // 7-Zip reads ISO 9660 (Joliet when present) before UDF.
            if !o.iso9660 || o.joliet {
                let want = expected(&tr7, !o.iso9660);
                check_listing("7z l", case.name, &got, &want);
                let out = dir.path().join(format!("{}-7z", case.name));
                let (_, l) = run("7z", &["x", "-y", &format!("-o{}", out.display()), imgs7]);
                assert!(
                    l.contains("Everything is Ok") || l.contains("Headers Error"),
                    "{l}"
                );
                check_extracted("7z x", case.name, &out, &tr7);
                let _ = fs::remove_dir_all(&out);
            } else {
                eprintln!("  7z l: {} entries (8.3 names)", got.len());
                assert_eq!(got.len(), expected(&tr, false).len());
            }
        }

        if let (Some(udf), true) = (o.udf, have("udfinfo")) {
            let (ok, l) = run("udfinfo", &[imgs]);
            assert!(ok, "{l}");
            let rev = udf.name().trim_start_matches("UDF ").to_string();
            for want in [
                "label=INTEROP".to_string(),
                "blocksize=2048".to_string(),
                // Minimum read revision (2.50 for 2.60 media, UDF 2.60
                // 2.2.6.4) and minimum write revision.
                format!("udfrev={}", if rev == "2.60" { "2.50" } else { &rev }),
                format!("udfwriterev={rev}"),
                "integrity=closed".to_string(),
                format!("blocks={}", p.sectors()),
            ] {
                assert!(
                    l.lines().any(|x| x.trim() == want),
                    "udfinfo: no {want}: {l}"
                );
            }
            eprintln!(
                "  udfinfo: ok ({})",
                l.lines()
                    .filter(|x| x.starts_with("udfrev") || x.starts_with("label"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if o.udf.is_some() && have("udffsck") {
            let (ok, l) = run("udffsck", &[imgs]);
            assert!(ok, "{l}");
            eprintln!("  udffsck: ok");
        }

        if let Some(hybrid) = &o.hybrid {
            if have("fdisk") {
                let (ok, l) = run("fdisk", &["-l", imgs]);
                assert!(ok, "{l}");
                match hybrid.scheme {
                    PartitionScheme::Mbr => {
                        assert!(l.contains("Disklabel type: dos"), "{l}");
                        assert!(l.contains("EFI (FAT-12/16/32)"), "{l}");
                    }
                    PartitionScheme::Gpt => {
                        assert!(l.contains("Disklabel type: gpt"), "{l}");
                        assert!(l.contains("EFI System"), "{l}");
                    }
                }
                assert!(!l.to_lowercase().contains("corrupt"), "{l}");
                eprintln!("  fdisk -l: ok");
            }
            if have("sfdisk") {
                let (ok, l) = run("sfdisk", &["--verify", imgs]);
                eprintln!(
                    "  sfdisk --verify: {} ({})",
                    ok,
                    l.trim().replace('\n', " | ")
                );
                let (ok, l) = run("sfdisk", &["-d", imgs]);
                assert!(ok, "{l}");
                let efi = &p.summary().boot[1];
                assert!(
                    l.contains(&format!("start={:>12}", efi.sector * 4))
                        || l.contains(&format!("start= {}", efi.sector * 4))
                        || l.contains(&format!("start={}", efi.sector * 4)),
                    "{l}"
                );
                eprintln!("  sfdisk -d: ok");
            }
        }
        fs::remove_file(&img).unwrap();
    }
}

#[test]
#[ignore = "writes a 4.5 GiB file; needs xorriso / isoinfo / 7z"]
fn external_readers_large_file() {
    let dir = TempDir::new("interop-large");
    let mut tr = Tree::new(file_meta(T0, 0o755));
    let len = (9u64 << 29) + 77;
    let runs = vec![
        (0, noise(1, 4096)),
        (0xFFFF_F800 - 100, noise(2, 300)),
        (len - 50, noise(3, 50)),
    ];
    tr.add_file(
        "big.bin",
        Source::sparse(Sparse::new(len, runs).unwrap()),
        file_meta(T0, 0o644),
    )
    .unwrap();
    let mut o = Options::new(t(T0));
    o.iso_level = 3;
    o.rock_ridge = true;
    o.joliet = true;
    o.udf = Some(UdfRevision::V250);
    let p = plan(&tr, &o).unwrap();
    let img = dir.path().join("large.iso");
    write(&p, &img);
    let imgs = img.to_str().unwrap();
    let size = len.to_string();
    if have("isoinfo") {
        let (ok, l) = run("isoinfo", &["-l", "-R", "-i", imgs]);
        assert!(ok, "{l}");
        eprintln!("isoinfo -l -R:\n{l}");
    }
    if have("xorriso") {
        let (ok, l) = run(
            "xorriso",
            &["-indev", imgs, "-lsl", "/big.bin", "-check_media", "--"],
        );
        assert!(ok, "{l}");
        assert!(l.contains(&size), "{l}");
        eprintln!(
            "xorriso -lsl: {}",
            l.lines().find(|x| x.contains("big.bin")).unwrap_or("")
        );
    }
    if have("7z") {
        let (ok, l) = run("7z", &["l", "-slt", imgs]);
        assert!(ok || l.contains("Headers Error"), "{l}");
        assert!(l.contains(&format!("Size = {size}")), "{l}");
        eprintln!("7z l: Size = {size} ok");
    }
    if have("udfinfo") {
        let (ok, l) = run("udfinfo", &[imgs]);
        assert!(ok, "{l}");
        eprintln!("udfinfo: ok");
    }
}
