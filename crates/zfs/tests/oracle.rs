// SPDX-License-Identifier: GPL-3.0-or-later
//! Real pools written by OpenZFS (`tests/zfs-fixture.sh`) read by this crate
//! and compared file by file with the SHA-256 OpenZFS read back: every
//! compression and checksum, large dnodes, fat ZAPs, a snapshot, a volume,
//! gang blocks, a mirror and RAID-Z1/2/3. Mirror and RAID-Z pools are read again with as
//! many members left out as they have redundancy. Runs when
//! `DS_ZFS_FIXTURE` names the fixture directory; skipped otherwise.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use drivesalvage_discfs::EntryKind;
use drivesalvage_zfs::vdev::{FileSource, Source};
use drivesalvage_zfs::zpl::{self, FileStatus, Fs, ListOptions};
use drivesalvage_zfs::zvol::Volume;
use drivesalvage_zfs::{dsl, OpenOptions, Pool};
use sha2::{Digest, Sha256};

fn fixture() -> Option<PathBuf> {
    match std::env::var_os("DS_ZFS_FIXTURE") {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            eprintln!("skipped: set DS_ZFS_FIXTURE (see tests/zfs-fixture.sh)");
            None
        }
    }
}

fn tsv(dir: &Path, name: &str) -> Vec<Vec<String>> {
    std::fs::read_to_string(dir.join(name))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.split('\t').map(str::to_string).collect())
        .collect()
}

fn open(members: &[PathBuf], leave_out: usize) -> Pool {
    let srcs: Vec<(String, Box<dyn Source>)> = members
        .iter()
        .skip(leave_out)
        .map(|m| {
            let s: Box<dyn Source> = Box::new(FileSource::open_plain(m).unwrap());
            (m.display().to_string(), s)
        })
        .collect();
    let mut p = Pool::open(srcs, &OpenOptions::default()).unwrap();
    p.select(None).unwrap();
    p
}

fn sha(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The object set of dataset or snapshot `name`.
fn objset(p: &mut Pool, pool: &str, name: &str) -> drivesalvage_zfs::dmu::ObjSet {
    let mos = p.mos().unwrap();
    let (sets, _) = dsl::datasets(p, &mos, pool);
    let d = dsl::find(&sets, pool, name).unwrap_or_else(|| panic!("{name} not found"));
    let bp = d.bp.clone().unwrap();
    p.objset(&bp).unwrap()
}

/// Compare every file of `name` with `want` (path to SHA-256).
fn check_dataset(p: &mut Pool, pool: &str, name: &str, want: &BTreeMap<String, String>) {
    let os = objset(p, pool, name);
    let fs = Fs::open(p, os, name).unwrap();
    let listing = zpl::list(p, &fs, &ListOptions::default(), &mut |_, _, _| true).unwrap();
    let files: BTreeMap<&str, _> = listing
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| (e.path.as_str(), e))
        .collect();
    let got: BTreeSet<&str> = files.keys().copied().collect();
    let exp: BTreeSet<&str> = want.keys().map(String::as_str).collect();
    assert_eq!(got, exp, "{name}: file names differ");
    for (path, hash) in want {
        let e = files[path.as_str()];
        let size = e.size.unwrap();
        let mut buf = vec![0u8; size as usize];
        let st = zpl::verify_file(p, &fs, e.object, size, &mut |off, d| {
            buf[off as usize..off as usize + d.len()].copy_from_slice(d);
            Ok(())
        })
        .unwrap();
        assert_eq!(st, FileStatus::Intact, "{name}{path}");
        assert_eq!(&sha(&buf), hash, "{name}{path}: contents differ");
    }
}

#[test]
fn real_pools_match_openzfs() {
    let Some(dir) = fixture() else { return };
    let mut want: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for r in tsv(&dir, "files.tsv") {
        want.entry(r[0].clone())
            .or_default()
            .insert(r[1].clone(), r[2].clone());
    }
    let vols = tsv(&dir, "zvols.tsv");
    let pools = tsv(&dir, "pools.tsv");
    assert!(!pools.is_empty(), "no pools.tsv in {}", dir.display());
    let mut checked = 0;
    for row in &pools {
        let (pool, parity) = (&row[0], row[1].parse::<usize>().unwrap());
        let members: Vec<PathBuf> = row[2].split(',').map(PathBuf::from).collect();
        for leave_out in [0, parity] {
            if leave_out > 0 && leave_out >= members.len() {
                continue;
            }
            let mut p = open(&members, leave_out);
            assert_eq!(&p.name, pool);
            let pfx = format!("{pool}/");
            for (ds, files) in &want {
                if ds == pool || ds.starts_with(&pfx) || ds.starts_with(&format!("{pool}@")) {
                    check_dataset(&mut p, pool, ds, files);
                    checked += files.len();
                }
            }
            for v in vols.iter().filter(|v| v[0].starts_with(&pfx)) {
                let os = objset(&mut p, pool, &v[0]);
                let vol = Volume::open(&mut p, os, &v[0]).unwrap();
                let mut buf = vec![0u8; vol.size as usize];
                let st = vol
                    .read(&mut p, &mut |off, d| {
                        buf[off as usize..off as usize + d.len()].copy_from_slice(d);
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(st, FileStatus::Intact, "{}", v[0]);
                assert_eq!(sha(&buf), v[1], "{}: contents differ", v[0]);
                checked += 1;
            }
            let st = &p.devs.stats;
            assert_eq!(st.failed, 0, "{pool} without {leave_out} members: {st:?}");
            if leave_out > 0 && pool.contains("rz") {
                assert!(st.parity_rebuilds > 0, "{pool}: no parity rebuilds");
            }
        }
    }
    eprintln!("{checked} files and volumes match OpenZFS");
}
