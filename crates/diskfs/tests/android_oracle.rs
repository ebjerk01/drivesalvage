// SPDX-License-Identifier: GPL-3.0-or-later
//! EROFS and F2FS against images the real tools made (black-box oracles):
//! every file of the generated source tree must be listed with its size
//! and read back byte for byte. Runs when `DS_ANDROID_ORACLE` names a
//! folder filled by `tests/android-oracle.sh`; skipped otherwise.

use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};

use drivesalvage_discfs::{read_entry_data, BadRanges, DiscImage, EntryKind, Status};
use drivesalvage_diskfs::{analyze_volume, prepare_entry, FsOptions};

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf, bool)>) {
    for e in fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        let rel = format!("/{}", p.strip_prefix(root).unwrap().display());
        let m = fs::symlink_metadata(&p).unwrap();
        if m.is_dir() {
            out.push((rel, p.clone(), true));
            walk(root, &p, out);
        } else if m.is_file() {
            out.push((rel, p, false));
        }
    }
}

#[test]
fn images_match_their_source_tree() {
    let Ok(dir) = std::env::var("DS_ANDROID_ORACLE") else {
        eprintln!("DS_ANDROID_ORACLE not set; skipped");
        return;
    };
    let dir = PathBuf::from(dir);
    let mut src = Vec::new();
    walk(&dir.join("src"), &dir.join("src"), &mut src);
    let mut imgs: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "img"))
        .collect();
    imgs.sort();
    assert!(!imgs.is_empty(), "no images in {}", dir.display());
    let mut failures = Vec::new();
    for img_path in &imgs {
        let f = BufReader::new(File::open(img_path).unwrap());
        let mut img = DiscImage::new(f, 0, BadRanges::new()).unwrap();
        let Some(rep) = analyze_volume(&mut img, FsOptions::default()) else {
            failures.push(format!("{}: not recognised", img_path.display()));
            continue;
        };
        let name = img_path.file_name().unwrap().to_string_lossy().to_string();
        let mut ok = 0;
        for (rel, p, is_dir) in &src {
            let Some(e) = rep.entries.iter().find(|e| &e.path == rel) else {
                failures.push(format!("{name}: {rel} not listed"));
                continue;
            };
            if *is_dir {
                if e.kind != EntryKind::Directory {
                    failures.push(format!("{name}: {rel} is not a directory"));
                }
                continue;
            }
            let want = fs::read(p).unwrap();
            if e.size != Some(want.len() as u64) {
                failures.push(format!(
                    "{name}: {rel} size {:?}, want {}",
                    e.size,
                    want.len()
                ));
                continue;
            }
            if e.status != Status::Intact {
                failures.push(format!("{name}: {rel} status {:?} {:?}", e.status, e.notes));
                continue;
            }
            let mut e = e.clone();
            if let Err(err) = prepare_entry(&mut img, &mut e) {
                failures.push(format!("{name}: {rel}: {err}"));
                continue;
            }
            match read_entry_data(&mut img, &e, 1 << 30) {
                Ok(got) if got == want => ok += 1,
                Ok(got) => {
                    let at = got.iter().zip(&want).position(|(a, b)| a != b);
                    failures.push(format!(
                        "{name}: {rel} differs (first at {at:?}, {} vs {} bytes) {:?}",
                        got.len(),
                        want.len(),
                        e.notes
                    ));
                }
                Err(err) => failures.push(format!("{name}: {rel}: {err}")),
            }
        }
        for (link, target) in [
            ("/link-to-small", "small.txt"),
            ("/link-to-dir", "dir/sub/deeper"),
        ] {
            let l = rep.entries.iter().find(|e| e.path == link);
            if !l.is_some_and(|e| {
                e.kind == EntryKind::Symlink && e.notes.iter().any(|n| n.ends_with(target))
            }) {
                failures.push(format!(
                    "{name}: symlink {link} wrong: {:?}",
                    l.map(|e| &e.notes)
                ));
            }
        }
        let extra = rep.entries.len() as i64 - src.len() as i64;
        eprintln!(
            "{name}: {:?}, {ok} files match, {} entries ({extra:+} vs source), {} issues {:?}",
            rep.kind,
            rep.entries.len(),
            rep.issues.len(),
            rep.issues
                .iter()
                .take(3)
                .map(|i| &i.message)
                .collect::<Vec<_>>()
        );
    }
    for f in failures.iter().take(60) {
        eprintln!("FAIL {f}");
    }
    assert!(failures.is_empty(), "{} failures", failures.len());
}
