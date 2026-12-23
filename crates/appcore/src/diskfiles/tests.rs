// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tmp(tag: &str) -> Tmp {
    let p = std::env::temp_dir().join(format!("ds-ui-files-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    Tmp(p)
}

fn find(t: &Tree, path: &str, deleted: bool) -> usize {
    (0..t.nodes.len())
        .find(|&i| t.nodes[i].path == path && t.nodes[i].deleted == deleted)
        .unwrap_or_else(|| panic!("{path} not in the tree"))
}

#[test]
fn the_demo_card_as_a_tree() {
    let d = tmp("tree");
    let img = demo::card(&d.0).unwrap();
    let stop = AtomicBool::new(false);
    let s = scan(&img, None, false, &stop, &mut |_| {}).unwrap();
    assert!(s.map.is_some(), "the map next to the image is used");
    assert_eq!(s.table, "mbr");
    assert!(!s.empty);
    assert_eq!(s.tree.roots.len(), 1);
    let root = &s.tree.nodes[s.tree.roots[0]];
    assert_eq!(root.name, "Partition 1 “CANON_SD”");
    assert!(root.detail.starts_with("FAT16 · "), "{}", root.detail);
    assert!(
        s.summary.starts_with("8 photos intact") || s.summary.starts_with("7 photos intact"),
        "{}",
        s.summary
    );
    assert!(s.summary.contains("1 damaged"), "{}", s.summary);
    assert!(
        s.summary
            .contains("1 deleted file can probably be recovered"),
        "{}",
        s.summary
    );
    // Folders first, by name; deleted rows only when asked.
    let t = &s.tree;
    let top: Vec<&str> = t
        .children(t.roots[0], false)
        .iter()
        .map(|&i| t.nodes[i].name.as_str())
        .collect();
    assert_eq!(top, ["DCIM", "Documents"]);
    let cam = find(t, "/DCIM/100CANON", false);
    let live = t.children(cam, false).len();
    let all = t.children(cam, true).len();
    assert_eq!((live, all), (9, 10));
    assert_eq!(
        t.nodes[find(t, "/DCIM/100CANON/IMG_0003.JPG", false)].state,
        State::Damaged
    );
    assert_eq!(
        t.nodes[find(t, "/DCIM/100CANON/IMG_0001.JPG", false)].state,
        State::Intact
    );
    // The deleted photo kept its first letter (8.3 names lose it; it is `_`).
    let gone = (0..t.nodes.len())
        .find(|&i| t.nodes[i].deleted && t.nodes[i].path.starts_with("/DCIM/100CANON/"))
        .unwrap();
    assert_eq!(t.nodes[gone].state, State::Good);
    let old = (0..t.nodes.len())
        .find(|&i| t.nodes[i].deleted && t.nodes[i].path.starts_with("/Documents/"))
        .unwrap();
    assert_eq!(t.nodes[old].state, State::Poor, "{:?}", t.nodes[old]);
    // Search, any case, deleted ones only when shown.
    assert_eq!(t.search("img_00", false, 100).len(), 8);
    assert_eq!(t.search("MG_00", true, 100).len(), 9);
    assert_eq!(t.search("img", false, 3).len(), 3);
    assert!(t.search("  ", true, 10).is_empty());
}

#[test]
fn copying_a_selection_out() {
    let d = tmp("copy");
    let img = demo::card(&d.0).unwrap();
    let stop = AtomicBool::new(false);
    let s = scan(&img, None, false, &stop, &mut |_| {}).unwrap();
    let t = &s.tree;
    let cam = find(t, "/DCIM/100CANON", false);
    let pdf = find(t, "/Documents/Tax return 2023.pdf", false);
    let out = d.0.join("out");
    let c = Copy {
        image: img.clone(),
        map: s.map.clone(),
        volumes: s.volumes.clone(),
        picks: vec![Pick::of(&t.nodes[cam]), Pick::of(&t.nodes[pdf])],
        deleted: true,
        out: out.clone(),
    };
    let mut steps = 0;
    let r = copy(&c, &stop, &mut |_| steps += 1).unwrap();
    assert!(steps > 0);
    // 8 photos + the video + the deleted photo + the PDF.
    assert_eq!((r.files, r.damaged, r.deleted), (11, 1, 1), "{r:?}");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(
        r.verdict,
        "Copied 11 files (1 with unreadable parts filled with zeros, 1 deleted, in _deleted)"
    );
    let photo1 = fs::read(out.join("DCIM/100CANON/IMG_0001.JPG")).unwrap();
    assert_eq!(&photo1[..2], &[0xFF, 0xD8]);
    assert!(out.join("DCIM/100CANON/IMG_0003.JPG.damage.json").is_file());
    assert!(out.join("Documents/Tax return 2023.pdf").is_file());
    assert!(!out.join("Documents/Packing list.txt").exists());
    let del: Vec<_> = fs::read_dir(out.join("_deleted/DCIM/100CANON"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(del.len(), 2, "{del:?}"); // the photo and its .recovery.json
                                         // Never into a folder that holds files.
    let again = copy(&c, &stop, &mut |_| {}).unwrap();
    assert_eq!(again.files, 0);
    assert!(again.skipped > 0 || !again.errors.is_empty(), "{again:?}");
    // A preview of an intact photo is the photo.
    let e1 = entry(
        &s.volumes,
        t.nodes[find(t, "/DCIM/100CANON/IMG_0001.JPG", false)]
            .entry
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        preview(&img, s.map.as_deref(), &s.volumes[0], e1).unwrap(),
        photo1
    );
}

#[test]
fn picks_choose_what_their_rows_show() {
    let d = tmp("pick");
    let img = demo::card(&d.0).unwrap();
    let stop = AtomicBool::new(false);
    let s = scan(&img, None, false, &stop, &mut |_| {}).unwrap();
    let r = s.volumes[0].file_system.as_ref().unwrap();
    let folder = vec![Pick {
        volume: 0,
        path: "/DCIM".into(),
        deleted: false,
        folder: true,
    }];
    let live = r
        .entries
        .iter()
        .filter(|e| picked(&folder, 0, e, false))
        .count();
    let dels = r
        .deleted
        .iter()
        .filter(|e| picked(&folder, 0, e, true))
        .count();
    let hidden = r
        .deleted
        .iter()
        .filter(|e| picked(&folder, 0, e, false))
        .count();
    assert_eq!((live, dels, hidden), (11, 1, 0)); // DCIM, 100CANON, 9 files
    assert!(!r.entries.iter().any(|e| picked(&folder, 1, e, true)));
    assert!(made_up_folder("/LOST.DIR") && made_up_folder("/LOST.DIR.2"));
    assert!(!made_up_folder("/LOST.DIRT") && !made_up_folder("/DCIM"));
    assert!(made_up_folder(drivesalvage::disk::diskfs::ext::LOST_DIR));
    assert!(made_up_folder("/lost+found-recovered") && made_up_folder("/deleted-unnamed"));
    assert!(made_up_folder("/subvolumes-unlinked") && !made_up_folder("/lost+found"));
}

#[test]
fn a_disk_without_file_systems_is_searched() {
    let d = tmp("empty");
    let img = d.0.join("blank.img");
    fs::write(&img, vec![0u8; 3 << 20]).unwrap();
    let stop = AtomicBool::new(false);
    let s = scan(&img, None, false, &stop, &mut |_| {}).unwrap();
    assert!(s.empty && s.searched);
    assert!(s.summary.contains("not even by searching"), "{}", s.summary);
    assert!(s.tree.nodes.is_empty());
    assert_eq!(default_out(&img), d.0.join("blank-files"));
    fs::create_dir(d.0.join("blank-files")).unwrap();
    fs::write(d.0.join("blank-files/x"), b"x").unwrap();
    assert_eq!(default_out(&img), d.0.join("blank-files-2"));
}
