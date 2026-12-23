// SPDX-License-Identifier: GPL-3.0-or-later
//! Archives made by real tools (`tests/oracle.sh`: GNU tar, bsdtar, GNU
//! cpio, Info-ZIP zip, gzip, bzip2, xz, zstd), intact and damaged with a
//! mapfile, extracted by this crate and compared file by file by SHA-256
//! with the originals. Runs when `DS_UNPACK_FIXTURE` names the fixture
//! directory; skipped otherwise.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use drivesalvage_unpack::extract::{ExtractOptions, Extractor};
use drivesalvage_unpack::{read_path, Kind, Options, Status};
use sha2::{Digest, Sha256};

fn fixture() -> Option<PathBuf> {
    match std::env::var_os("DS_UNPACK_FIXTURE") {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            eprintln!("skipped: set DS_UNPACK_FIXTURE (see tests/oracle.sh)");
            None
        }
    }
}

fn sums(p: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .filter_map(|l| {
            let (a, b) = l.split_once('\t')?;
            Some((a.to_string(), b.to_string()))
        })
        .collect()
}

fn sha(p: &Path) -> String {
    let b = std::fs::read(p).unwrap();
    format!("{:x}", Sha256::digest(&b))
}

fn norm(p: &str) -> String {
    p.trim_start_matches("./").to_string()
}

#[test]
fn oracle_archives() {
    let Some(dir) = fixture() else {
        return;
    };
    let cases = std::fs::read_to_string(dir.join("cases.tsv")).unwrap();
    let tmp = std::env::temp_dir().join(format!("ds-unpack-oracle-{}", std::process::id()));
    let mut failures = Vec::new();
    for line in cases.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let (name, sumfile, kind, map) = (f[0], f[1], f[2], f[3]);
        let want = sums(&dir.join(sumfile));
        let img = dir.join("a").join(name);
        let map = (map != "-").then(|| dir.join("a").join(map));
        let out = tmp.join(name);
        let _ = std::fs::remove_dir_all(&out);
        let opts = ExtractOptions {
            include_damaged: true,
            ..ExtractOptions::default()
        };
        let mut x = Extractor::new(&out, opts).unwrap();
        let orig = dir.join(if sumfile == "sums-small.tsv" {
            "small"
        } else {
            "src"
        });
        let r = match read_path(&img, map.as_deref(), &Options::default(), &mut x) {
            Ok(r) => r,
            Err(e) => {
                failures.push(format!("{name}: {e}"));
                continue;
            }
        };
        let xr = x.finish();
        // Every file the reader calls intact must match the original.
        let mut verified = std::collections::BTreeSet::new();
        let mut bad = 0;
        // Damaged files: the bytes outside the damaged ranges must match.
        let mut partial = 0u64;
        for m in &r.members {
            if m.kind != Kind::File || m.status != Status::Damaged {
                continue;
            }
            let p = norm(&m.path);
            let (Ok(got), Ok(want)) = (std::fs::read(out.join(&p)), std::fs::read(orig.join(&p)))
            else {
                continue;
            };
            for (i, (a, b)) in got.iter().zip(&want).enumerate() {
                let i = i as u64;
                if m.damaged.iter().any(|d| d.start <= i && i < d.end) {
                    continue;
                }
                if a != b {
                    bad += 1;
                    failures.push(format!(
                        "{name}: {p} differs at byte {i} outside its damage"
                    ));
                    break;
                }
                partial += 1;
            }
        }
        for m in &r.members {
            if !matches!(m.kind, Kind::File | Kind::Hardlink) || m.status != Status::Intact {
                continue;
            }
            let p = norm(&m.path);
            let Some(w) = want.get(&p) else {
                continue;
            };
            let got = out.join(&p);
            if !got.is_file() {
                // A later copy of the same path, or skipped: not a mismatch.
                continue;
            }
            if &sha(&got) == w {
                verified.insert(p);
            } else {
                bad += 1;
                failures.push(format!("{name}: {p} is called intact but differs"));
            }
        }
        let intact = verified.len();
        let total = want.len();
        eprintln!(
            "{name:<22} {kind:<8} {:<26} members {:>4}: intact {:>3} damaged {:>3} lost {:>3}; \
             files verified {intact}/{total}, good bytes of damaged files {partial}, lost regions {}, written {}",
            r.detail,
            r.summary.members,
            r.summary.intact,
            r.summary.damaged,
            r.summary.lost,
            r.lost_regions.len(),
            xr.written.len()
        );
        match kind {
            "intact" => {
                if intact != total {
                    let missing: Vec<&String> = want
                        .keys()
                        .filter(|k| !verified.contains(*k))
                        .take(5)
                        .collect();
                    failures.push(format!(
                        "{name}: {intact} of {total} files verified, missing {missing:?} ({:?})",
                        r.notes
                    ));
                }
                if r.summary.damaged + r.summary.lost > 0 {
                    failures.push(format!("{name}: damage reported on an intact archive"));
                }
            }
            _ => {
                // Damaged: something must be recovered and something reported.
                // The xz decoder gives output in dictionary-sized pieces
                // (8 MiB) and the zstd one keeps back a window (2 MiB or
                // more): damage inside the first one recovers nothing.
                let first_piece = (name.ends_with(".xz") || name.ends_with(".zst"))
                    && r.layer.as_ref().is_some_and(|l| l.damaged_members > 0);
                // A later volume of a multi-volume set may hold only the
                // continuation of one file (reported damaged).
                let volume = kind == "volume";
                if (intact == 0 && partial == 0 && !first_piece && !volume) || bad > 0 {
                    failures.push(format!("{name}: {intact} files recovered, {bad} wrong"));
                }
                if kind == "damaged"
                    && r.summary.damaged + r.summary.lost == 0
                    && r.lost_regions.is_empty()
                    && r.layer.as_ref().is_none_or(|l| l.damaged_members == 0)
                {
                    failures.push(format!("{name}: the damage was not reported"));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&out);
    }
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(failures.is_empty(), "{failures:#?}");
}
