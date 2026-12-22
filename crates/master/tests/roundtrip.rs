// SPDX-License-Identifier: GPL-3.0-or-later
//! Every image is read back by `drivesalvage-discfs` and compared file by file:
//! names, kinds, sizes, contents, symbolic link targets, times and modes, for
//! each file system view the options produce.
//!
//! Provenance: our own tests.

mod common;

use common::*;
use drivesalvage_discfs::{EntryKind, Source as View};
use drivesalvage_master::{
    plan, MasterError, Node, Options, Oversize, Source, Special, SpecialKind, Tree, UdfRevision,
};

fn opts(f: impl FnOnce(&mut Options)) -> Options {
    let mut o = Options::new(t(T0 + 1000));
    o.ids.volume = "Test Volume".into();
    f(&mut o);
    o
}

#[test]
fn iso_level1_plain_names_are_8_3_and_contents_match() {
    let tree = sample_tree();
    let o = opts(|o| o.iso_level = 1);
    let p = plan(&tree, &o).unwrap();
    let mut img = open(&p);
    let v = views(&mut img);
    assert_clean(&v);
    let iso = v.iso.as_ref().unwrap();
    assert!(!iso.info.rock_ridge);
    assert_eq!(iso.info.volume_id.as_deref(), Some("TEST_VOLUME"));
    let entries = iso.primary.as_ref().unwrap();
    for e in entries {
        let name = e.path.rsplit('/').next().unwrap();
        let (b, x) = name.split_once('.').unwrap_or((name, ""));
        assert!(b.len() <= 8 && x.len() <= 3, "{name}");
        assert!(name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '.'));
    }
    // Same multiset of (kind, size, content) as the tree, without symlinks.
    let w = wants(&tree);
    let mut want: Vec<(String, u64, Vec<u8>)> = w
        .iter()
        .filter(|w| w.kind == EntryKind::File)
        .map(|w| {
            (
                "f".into(),
                w.size,
                source_range(w.source.as_ref().unwrap(), 0, w.size),
            )
        })
        .collect();
    let mut got: Vec<(String, u64, Vec<u8>)> = entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| {
            (
                "f".into(),
                e.size.unwrap(),
                read_range(&mut img, e, 0, e.size.unwrap()),
            )
        })
        .collect();
    want.sort();
    got.sort();
    assert_eq!(want, got);
    let dirs = |k: EntryKind| entries.iter().filter(|e| e.kind == k).count();
    assert_eq!(
        dirs(EntryKind::Directory),
        w.iter().filter(|w| w.kind == EntryKind::Directory).count()
    );
    assert!(p
        .summary()
        .warnings
        .iter()
        .any(|m| m.contains("symbolic link")));
}

#[test]
fn level2_rock_ridge_and_joliet() {
    let tree = sample_tree();
    let o = opts(|o| {
        o.rock_ridge = true;
        o.joliet = true;
    });
    let p = plan(&tree, &o).unwrap();
    let v = check_all(&p, &tree, &o, &[]);
    assert_eq!(v.report.listing, Some(View::RockRidge));
    let iso = v.iso.unwrap();
    assert_eq!(iso.info.joliet_volume_id.as_deref(), Some("Test Volume"));
    // The hard links share one extent.
    let prim = iso.primary.unwrap();
    let a = prim.iter().find(|e| e.path == "/hard/a").unwrap();
    let b = prim.iter().find(|e| e.path == "/hard/b").unwrap();
    assert_eq!(a.extents, b.extents);
}

#[test]
fn level3_bridge_with_udf_102() {
    let tree = sample_tree();
    let o = opts(|o| {
        o.iso_level = 3;
        o.rock_ridge = true;
        o.joliet = true;
        o.udf = Some(UdfRevision::V102);
    });
    let p = plan(&tree, &o).unwrap();
    let v = check_all(&p, &tree, &o, &[]);
    assert_eq!(v.report.listing, Some(View::Udf));
    assert_eq!(v.report.recognition, ["CD001", "BEA01", "NSR02", "TEA01"]);
    let c = v.report.cross_check.unwrap();
    assert_eq!(c.compared, p.summary().files);
}

#[test]
fn udf_only_each_revision() {
    for rev in [
        UdfRevision::V102,
        UdfRevision::V201,
        UdfRevision::V250,
        UdfRevision::V260,
    ] {
        let tree = sample_tree();
        let o = opts(|o| {
            o.iso9660 = false;
            o.udf = Some(rev);
        });
        let p = plan(&tree, &o).unwrap();
        let v = check_all(&p, &tree, &o, &[]);
        let u = v.udf.unwrap();
        assert_eq!(u.info.logical_volume_id.as_deref(), Some("Test Volume"));
        assert_eq!(u.info.file_set_id.as_deref(), Some("Test Volume"));
        assert_eq!(u.info.anchor_sector, Some(256));
        let kinds: Vec<&str> = u.info.partitions.iter().map(|x| x.kind.as_str()).collect();
        if matches!(rev, UdfRevision::V250 | UdfRevision::V260) {
            assert_eq!(kinds, ["physical", "metadata (main file ok, mirror ok)"]);
        } else {
            assert_eq!(kinds, ["physical"]);
        }
        // Small files are embedded in their entries.
        assert!(p.summary().udf_embedded > 0);
        let e = u.tree.as_ref().unwrap();
        let r = e.iter().find(|e| e.path == "/readme.txt").unwrap();
        assert!(
            r.notes.iter().any(|n| n.contains("embedded")),
            "{rev:?} {r:?}"
        );
    }
}

#[test]
fn bridge_with_udf_250_and_260_shares_extents() {
    for rev in [UdfRevision::V250, UdfRevision::V260] {
        let tree = sample_tree();
        let o = opts(|o| {
            o.rock_ridge = true;
            o.joliet = true;
            o.udf = Some(rev);
        });
        let p = plan(&tree, &o).unwrap();
        let v = check_all(&p, &tree, &o, &[]);
        assert_eq!(p.summary().udf_embedded, 0);
        let c = v.report.cross_check.unwrap();
        assert_eq!(c.agree, p.summary().files);
    }
}

#[test]
fn metadata_mirror_serves_a_lost_metadata_area() {
    // With the main metadata area unreadable, the reader falls back to the
    // mirror and still lists every file.
    let tree = sample_tree();
    let o = opts(|o| {
        o.iso9660 = false;
        o.udf = Some(UdfRevision::V250);
    });
    let p = plan(&tree, &o).unwrap();
    let area = p
        .summary()
        .areas
        .iter()
        .find(|a| a.name.starts_with("UDF metadata ("))
        .unwrap()
        .clone();
    let bad = drivesalvage_discfs::BadRanges::from_sectors([(area.first_sector, area.sectors)]);
    let mut img = drivesalvage_discfs::DiscImage::new(p.reader(), 0, bad).unwrap();
    let u = drivesalvage_discfs::udf::read(&mut img, Some("NSR03")).unwrap();
    assert!(u.info.mirror_reads > 0);
    let w = wants(&tree);
    compare(
        &mut img,
        u.tree.as_ref().unwrap(),
        &w,
        common::View::Udf,
        &[],
    );
}

#[test]
fn deep_directories_are_relocated_with_rock_ridge() {
    let mut tree = Tree::new(file_meta(T0, 0o755));
    let deep: String = (1..=14).map(|i| format!("level{i:02}/")).collect();
    tree.add_file(
        &format!("{deep}bottom.txt"),
        Source::bytes(noise(5, 3000)),
        file_meta(T0, 0o644),
    )
    .unwrap();
    tree.add_file(
        "level01/level02/side.txt",
        Source::bytes(noise(6, 10)),
        file_meta(T0, 0o644),
    )
    .unwrap();
    let o = opts(|o| {
        o.rock_ridge = true;
        o.joliet = true;
        o.udf = Some(UdfRevision::V201);
    });
    let p = plan(&tree, &o).unwrap();
    assert_eq!(p.summary().relocated_dirs, 2, "{:?}", p.summary());
    let v = check_all(&p, &tree, &o, &[]);
    let prim = v.iso.unwrap().primary.unwrap();
    assert!(prim.iter().any(|e| e.path == "/rr_moved"));
    let deepest = prim
        .iter()
        .find(|e| e.path.ends_with("/bottom.txt"))
        .unwrap();
    assert_eq!(deepest.path, format!("/{deep}bottom.txt"));
    assert!(prim
        .iter()
        .any(|e| e.notes.iter().any(|n| n.contains("relocated directory"))));
    // Without Rock Ridge the hierarchy is kept as it is, with a warning.
    let o = opts(|o| o.joliet = true);
    let p = plan(&tree, &o).unwrap();
    assert!(p
        .summary()
        .warnings
        .iter()
        .any(|w| w.contains("8 directory levels")));
    check_all(&p, &tree, &o, &[]);
}

#[test]
fn long_and_unicode_names() {
    let mut tree = Tree::new(file_meta(T0, 0o755));
    let names = [
        "x".repeat(255),
        format!("{}.txt", "long-name-".repeat(20)),
        "中文文件名.txt".to_string(),
        "emoji 😀 file".to_string(),
        "Ω".repeat(120),
        "spaces and ; semicolons ? and * stars".to_string(),
    ];
    for (i, n) in names.iter().enumerate() {
        tree.add_file(
            &format!("d/{n}"),
            Source::bytes(noise(i as u64, 100 + i)),
            file_meta(T0, 0o644),
        )
        .unwrap();
    }
    tree.add_symlink(
        "d/long-link",
        // Spans several SL entries and a continuation area.
        &format!(
            "{}target",
            (0..60)
                .map(|i| format!("segment{i:02}/"))
                .collect::<String>()
        ),
        file_meta(T0, 0o777),
    )
    .unwrap();
    // Single components over 250 bytes: each is split over SL component
    // records with the component CONTINUE flag (RRIP 4.1.3.1), across SL
    // entries; the second one is split inside a UTF-8 sequence.
    tree.add_symlink(
        "d/long-component-link",
        &format!(
            "/{}/a{}/../{}",
            "y".repeat(300),
            "Ω".repeat(140),
            "z".repeat(251)
        ),
        file_meta(T0, 0o777),
    )
    .unwrap();
    let links = 2;
    let o = opts(|o| {
        o.rock_ridge = true;
        o.joliet = true;
        o.udf = Some(UdfRevision::V260);
    });
    let p = plan(&tree, &o).unwrap();
    // Rock Ridge and UDF keep every name; Joliet shortens and replaces.
    let mut img = open(&p);
    let v = views(&mut img);
    assert_clean(&v);
    let w = wants(&tree);
    let iso = v.iso.as_ref().unwrap();
    compare(
        &mut img,
        iso.primary.as_ref().unwrap(),
        &w,
        common::View::RockRidge,
        &[],
    );
    // UDF cannot record a link target component over 255 bytes: that link is
    // left out of the UDF tree with a warning instead of getting a cut target.
    assert!(
        p.summary()
            .warnings
            .iter()
            .any(|m| m.contains("/d/long-component-link") && m.contains("UDF")),
        "{:?}",
        p.summary().warnings
    );
    let udf_w: Vec<Want> = w
        .iter()
        .filter(|x| !x.path.starts_with("/d/xxxx") && x.path != "/d/long-component-link")
        .cloned()
        .collect();
    let u = v.udf.as_ref().unwrap().tree.as_ref().unwrap();
    assert!(!u.iter().any(|e| e.path == "/d/long-component-link"));
    let x255 = u.iter().find(|e| e.path.starts_with("/d/xxxx")).unwrap();
    assert_eq!(x255.path, format!("/d/{}", "x".repeat(254)));
    let rest: Vec<_> = u
        .iter()
        .filter(|e| !e.path.starts_with("/d/xxxx"))
        .cloned()
        .collect();
    compare(&mut img, &rest, &udf_w, common::View::Udf, &[]);
    let j = iso.joliet.as_ref().unwrap();
    for e in j {
        let name = e.path.rsplit('/').next().unwrap();
        assert!(name.encode_utf16().count() <= 64, "{name}");
        assert!(!name.contains([';', '?', '*']), "{name}");
    }
    assert!(j.iter().any(|e| e.path == "/d/中文文件名.txt"));
    assert!(j.iter().any(|e| e.path == "/d/emoji 😀 file"));
    assert_eq!(j.len(), w.len() - links);
    assert!(p.summary().renamed >= 4);
}

#[test]
fn special_files_in_rock_ridge_and_udf() {
    let mut tree = Tree::new(file_meta(T0, 0o755));
    tree.insert(
        "dev/null",
        Node::Special(Special {
            meta: file_meta(T0, 0o666),
            kind: SpecialKind::Char { major: 1, minor: 3 },
        }),
    )
    .unwrap();
    tree.insert(
        "dev/fifo",
        Node::Special(Special {
            meta: file_meta(T0, 0o600),
            kind: SpecialKind::Fifo,
        }),
    )
    .unwrap();
    tree.add_file("a.txt", Source::bytes(b"a".to_vec()), file_meta(T0, 0o644))
        .unwrap();
    let o = opts(|o| {
        o.rock_ridge = true;
        o.udf = Some(UdfRevision::V201);
    });
    let p = plan(&tree, &o).unwrap();
    check_all(&p, &tree, &o, &[]);
    assert_eq!(p.summary().special, 2);
}

#[test]
fn oversize_policies_and_option_errors() {
    let mut tree = Tree::new(file_meta(T0, 0o755));
    let big = drivesalvage_master::Sparse::new(5 << 30, vec![(0, vec![1])]).unwrap();
    tree.add_file("big.bin", Source::sparse(big), file_meta(T0, 0o644))
        .unwrap();
    tree.add_file("small", Source::bytes(vec![2; 10]), file_meta(T0, 0o644))
        .unwrap();
    let o = opts(|_| {});
    assert!(matches!(plan(&tree, &o), Err(MasterError::TooLarge(_))));
    let o = opts(|o| o.oversize = Oversize::Skip);
    let p = plan(&tree, &o).unwrap();
    assert_eq!(p.summary().files, 1);
    assert!(p.summary().warnings[0].contains("left out"));
    let o = opts(|o| o.oversize = Oversize::UdfOnly);
    assert!(plan(&tree, &o).is_err());
    let o = opts(|o| {
        o.oversize = Oversize::UdfOnly;
        o.udf = Some(UdfRevision::V250);
        o.joliet = true;
    });
    let p = plan(&tree, &o).unwrap();
    let mut img = open(&p);
    let v = views(&mut img);
    let iso = v.iso.unwrap();
    assert_eq!(iso.primary.unwrap().len(), 1);
    assert_eq!(iso.joliet.unwrap().len(), 1);
    assert_eq!(v.udf.unwrap().tree.unwrap().len(), 2);

    for bad in [
        opts(|o| o.iso_level = 4),
        opts(|o| {
            o.iso9660 = false;
        }),
        opts(|o| {
            o.iso9660 = false;
            o.udf = Some(UdfRevision::V102);
            o.joliet = true;
        }),
        opts(|o| o.ids.volume = String::new()),
    ] {
        assert!(matches!(plan(&tree, &bad), Err(MasterError::Invalid(_))));
    }
}

#[test]
fn empty_tree_and_size_estimate() {
    let tree = Tree::new(file_meta(T0, 0o755));
    for o in [
        opts(|_| {}),
        opts(|o| {
            o.rock_ridge = true;
            o.joliet = true;
            o.udf = Some(UdfRevision::V250);
        }),
    ] {
        let p = plan(&tree, &o).unwrap();
        let mut buf = Vec::new();
        let n = p.write_to(&mut buf, &mut |_| {}).unwrap();
        assert_eq!(n, p.size_bytes());
        assert_eq!(buf.len() as u64, p.summary().bytes);
        check_all(&p, &tree, &o, &[]);
    }
}
