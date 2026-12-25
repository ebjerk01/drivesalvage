// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs;

use drivesalvage::disk::diskfs::fat::testimg::{noise, FatImage};
use drivesalvage::disk::diskfs::FsKind;
use drivesalvage_unlock::testkit::{bitlocker, BdeSpec};

use super::*;

const RP: &str = "352517-084139-264407-061710-480458-366311-128876-018216";

struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tmp(tag: &str) -> Tmp {
    let p = std::env::temp_dir().join(format!("ds-ui-enc-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    Tmp(p)
}

/// A whole-disk BitLocker volume (no partition table) holding FAT16.
fn disk(d: &Path) -> (PathBuf, Vec<u8>) {
    let mut f = FatImage::new(FsKind::Fat16, 20_000, 1);
    let r = f.root();
    let (dcim, _) = f.mkdir(r, "DCIM");
    let photo = noise(5, 40_000);
    f.file(dcim, "IMG_0001.JPG", &photo);
    let fat = f.finish();
    let b = bitlocker(&BdeSpec {
        method: 0x8000,
        bps: 512,
        size: fat.len().div_ceil(0x10000) * 0x10000,
        togo: false,
        password: Some("hunter2"),
        recovery: Some(RP),
        startup: None,
        clear: false,
        data: Some(&fat),
    });
    let img = d.join("card.img");
    fs::write(&img, &b.img).unwrap();
    (img, photo)
}

#[test]
fn find_open_scan_and_export() {
    let d = tmp("bde");
    let (img, photo) = disk(&d.0);
    let found = find(&img, None).unwrap();
    assert_eq!(found.len(), 1);
    let e = &found[0];
    assert!(e.title.starts_with("BitLocker, at byte 0"), "{}", e.title);
    assert!(e.ask.contains("recovery password"));
    assert!(
        e.lines.iter().any(|l| l.contains("(password): active")),
        "{:?}",
        e.lines
    );
    assert!(
        e.lines.iter().any(|l| l == "metadata 2: readable"),
        "{:?}",
        e.lines
    );

    // A wrong password: a clear error, nothing of the password in it.
    let err = open(
        &img,
        None,
        e.select(),
        &password(b"letmein".to_vec()),
        &Options::default(),
    )
    .map(|_| ())
    .unwrap_err();
    assert!(err.contains("does not unlock"), "{err}");
    assert!(!err.contains("letmein"));

    let mut u = open(
        &img,
        None,
        e.select(),
        &password(b"hunter2".to_vec()),
        &Options::default(),
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let s = scan(&mut u, &img, &stop, &mut |_| {}).unwrap();
    assert!(!s.empty);
    assert!(
        s.notes[0].starts_with("unlocked BitLocker volume"),
        "{:?}",
        s.notes
    );
    let n = (0..s.tree.nodes.len())
        .find(|&i| s.tree.nodes[i].path == "/DCIM/IMG_0001.JPG")
        .expect("the photo is listed");
    assert_eq!(s.tree.nodes[n].state, diskfiles::State::Intact);
    // Nothing of the key in the job's work log.
    let logs =
        fs::read_dir(std::env::temp_dir().join(format!("ds-ui-test-jobs-{}", std::process::id())))
            .map(|r| {
                r.flatten()
                    .flat_map(|j| fs::read_dir(j.path()).into_iter().flatten().flatten())
                    .filter_map(|f| fs::read_to_string(f.path()).ok())
                    .collect::<String>()
            })
            .unwrap_or_default();
    assert!(!logs.contains("hunter2"));

    // Export: a plain image any page can open without the key.
    let out = default_export(&img);
    let x = export(&mut u, &out, &stop).unwrap();
    assert!(!x.cancelled);
    assert_eq!(x.unreadable_bytes, 0);
    let s = diskfiles::scan(&out, None, false, &stop, &mut |_| {}).unwrap();
    assert!(s.map.is_some() && !s.empty);
    let n = (0..s.tree.nodes.len())
        .find(|&i| s.tree.nodes[i].path == "/DCIM/IMG_0001.JPG")
        .unwrap();
    assert_eq!(s.tree.nodes[n].state, diskfiles::State::Intact);
    assert_eq!(
        s.volumes[0]
            .file_system
            .as_ref()
            .map(|f| !f.entries.is_empty()),
        Some(true)
    );
    let _ = photo;
    // Not overwritten without asking.
    assert!(export(&mut u, &out, &stop).is_err());

    // Key files: a recovery key text file.
    let rk = d.0.join("recovery.txt");
    fs::write(&rk, format!("Recovery key: {RP}\n")).unwrap();
    let k = key_file(&rk).unwrap();
    assert!(open(&img, None, e.select(), &k, &Options::default()).is_ok());
}
