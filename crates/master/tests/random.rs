// SPDX-License-Identifier: GPL-3.0-or-later
//! Random trees (deep nesting, long and Unicode names, names that collide
//! after mangling, empty files, sector-multiple sizes, symbolic links),
//! files of 4 GiB and more from sparse sources, and reproducibility.
//!
//! Provenance: our own tests.

mod common;

use common::*;
use drivesalvage_master::{plan, Options, Source, Sparse, Tree, UdfRevision};

const ALPHABET: &[&str] = &[
    "a", "b", "C", "x", "Z", "0", "9", "_", "-", ".", " ", "æ", "ø", "å", "É", "ß", "Ω", "ж", "中",
    "文", "😀", "~", "+", "(", "#",
];

fn name(r: &mut Rng) -> String {
    let max = if r.below(4) == 0 { 40 } else { 12 };
    let n = 1 + r.below(max) as usize;
    let mut s: String = (0..n)
        .map(|_| ALPHABET[r.below(ALPHABET.len() as u64) as usize])
        .collect();
    // A trailing dot means "no extension" in ISO 9660 and Joliet names, so
    // such names do not survive Joliet unchanged.
    if s.ends_with('.') {
        s.push('x');
    }
    s
}

fn random_tree(seed: u64) -> Tree {
    let mut r = Rng::new(seed);
    let mut tree = Tree::new(file_meta(T0, 0o755));
    let mut dirs: Vec<String> = vec![String::new()];
    let n = 20 + r.below(80);
    for i in 0..n {
        let parent = dirs[r.below(dirs.len() as u64) as usize].clone();
        // Names that collide when mangled: same first characters, case only.
        let base = match r.below(6) {
            0 => format!("collide-{}", r.below(3)),
            1 => format!("COLLIDE-{}", r.below(3)),
            _ => name(&mut r),
        };
        let path = if parent.is_empty() {
            base
        } else {
            format!("{parent}/{base}")
        };
        if tree.get(&path).is_some() {
            continue;
        }
        let mtime = 315_532_800 + r.below(4_000_000_000) as i64;
        let mode = [0o644, 0o600, 0o755, 0o4755, 0o444][r.below(5) as usize];
        match r.below(10) {
            0..=2 => {
                tree.add_dir(
                    &path,
                    file_meta(mtime, [0o755, 0o700, 0o1777][r.below(3) as usize]),
                )
                .unwrap();
                dirs.push(path);
            }
            3 => {
                let target = match r.below(3) {
                    0 => "/abs/target".to_string(),
                    1 => format!("../{}", name(&mut r)),
                    _ => name(&mut r),
                };
                tree.add_symlink(&path, &target, file_meta(mtime, 0o777))
                    .unwrap();
            }
            _ => {
                let size = match r.below(5) {
                    0 => 0,
                    1 => 2048 * (1 + r.below(4)),
                    2 => 1 + r.below(100),
                    _ => r.below(20_000),
                } as usize;
                tree.add_file(
                    &path,
                    Source::bytes(noise(seed ^ i, size)),
                    file_meta(mtime, mode),
                )
                .unwrap();
            }
        }
    }
    // One chain deep enough for Rock Ridge relocation.
    if r.below(2) == 0 {
        let deep: Vec<String> = (0..9 + r.below(6)).map(|_| name(&mut r)).collect();
        let p = deep.join("/");
        if tree.get(&deep[0]).is_none() {
            tree.add_file(
                &format!("{p}/leaf"),
                Source::bytes(noise(seed, 33)),
                file_meta(T0, 0o644),
            )
            .unwrap();
        }
    }
    tree
}

fn random_options(seed: u64) -> Options {
    let mut r = Rng::new(seed ^ 0xABCD);
    let mut o = Options::new(t(T0 + seed as i64));
    o.ids.volume = format!("RANDOM_{seed}");
    let udf = [
        None,
        Some(UdfRevision::V102),
        Some(UdfRevision::V201),
        Some(UdfRevision::V250),
        Some(UdfRevision::V260),
    ][r.below(5) as usize];
    o.udf = udf;
    if udf.is_some() && r.below(4) == 0 {
        o.iso9660 = false;
    } else {
        o.iso_level = 1 + r.below(3) as u8;
        o.rock_ridge = r.below(3) != 0;
        o.joliet = r.below(2) == 0;
    }
    o
}

#[test]
fn random_trees_read_back_identically() {
    let mut seen = [0u32; 4];
    for seed in 1..=60u64 {
        let tree = random_tree(seed);
        let o = random_options(seed);
        let p = plan(&tree, &o).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let v = check_all(&p, &tree, &o, &[]);
        seen[0] += u32::from(p.summary().relocated_dirs > 0 && o.rock_ridge);
        seen[1] += u32::from(p.summary().renamed > 0);
        seen[2] += u32::from(v.udf.is_some() && o.iso9660);
        seen[3] += u32::from(!o.iso9660);
    }
    // The generator covered relocation, renaming, bridges and UDF-only images.
    assert!(seen.iter().all(|&n| n > 0), "{seen:?}");
}

#[test]
fn random_trees_are_reproducible() {
    for seed in [3u64, 17, 42] {
        let o = random_options(seed);
        let a = image(&random_tree(seed), &o);
        let b = image(&random_tree(seed), &o);
        assert!(a == b, "seed {seed}: two runs differ");
    }
}

fn image(tree: &Tree, o: &Options) -> Vec<u8> {
    let p = plan(tree, o).unwrap();
    let mut v = Vec::new();
    p.write_to(&mut v, &mut |_| {}).unwrap();
    v
}

#[test]
fn same_input_same_bytes_and_time_changes_bytes() {
    let o = {
        let mut o = Options::new(t(T0));
        o.rock_ridge = true;
        o.joliet = true;
        o.udf = Some(UdfRevision::V250);
        o
    };
    let a = image(&sample_tree(), &o);
    let b = image(&sample_tree(), &o);
    assert!(a == b);
    // Insertion order does not matter.
    let mut t1 = Tree::new(file_meta(T0, 0o755));
    let mut t2 = Tree::new(file_meta(T0, 0o755));
    for i in 0..30 {
        t1.add_file(
            &format!("d{}/f{i}", i % 4),
            Source::bytes(noise(i, 100)),
            file_meta(T0, 0o644),
        )
        .unwrap();
    }
    for i in (0..30).rev() {
        t2.add_file(
            &format!("d{}/f{i}", i % 4),
            Source::bytes(noise(i, 100)),
            file_meta(T0, 0o644),
        )
        .unwrap();
    }
    assert!(image(&t1, &o) == image(&t2, &o));
    // The volume time is recorded.
    let mut o2 = o.clone();
    o2.volume_time = t(T0 + 1);
    assert!(image(&sample_tree(), &o2) != a);
}

/// A sparse file: a few data runs, including across a 4 GiB section boundary.
fn big(len: u64, seed: u64) -> Sparse {
    let mut runs = vec![
        (0, noise(seed, 3000)),
        (0xFFFF_F800 - 1500, noise(seed + 1, 3000)),
    ];
    if len > (1 << 32) + 4000 {
        runs.push((1 << 32, noise(seed + 2, 777)));
    }
    let s = (len - 1000).max(0xFFFF_F800 + 1500);
    runs.push((s, noise(seed + 3, (len - s) as usize)));
    Sparse::new(len, runs).unwrap()
}

#[test]
fn files_of_4_gib_and_more_multi_extent_and_udf() {
    let mut tree = Tree::new(file_meta(T0, 0o755));
    let len = (9u64 << 30) + 123;
    tree.add_file(
        "video/huge.mkv",
        Source::sparse(big(len, 1)),
        file_meta(T0, 0o644),
    )
    .unwrap();
    let exact = 0xFFFF_F800u64 * 2;
    tree.add_file(
        "video/exact.bin",
        Source::sparse(big(exact, 5)),
        file_meta(T0, 0o644),
    )
    .unwrap();
    tree.add_file(
        "small.txt",
        Source::bytes(noise(9, 10)),
        file_meta(T0, 0o644),
    )
    .unwrap();
    for rev in [UdfRevision::V102, UdfRevision::V260] {
        let mut o = Options::new(t(T0));
        o.iso_level = 3;
        o.rock_ridge = true;
        o.joliet = true;
        o.udf = Some(rev);
        let p = plan(&tree, &o).unwrap();
        assert!(p.size_bytes() > len + exact);
        let v = check_all(&p, &tree, &o, &[]);
        let prim = v.iso.unwrap().primary.unwrap();
        let h = prim.iter().find(|e| e.path == "/video/huge.mkv").unwrap();
        assert!(
            h.notes.iter().any(|n| n == "multi-extent (3 sections)"),
            "{:?}",
            h.notes
        );
        let x = prim.iter().find(|e| e.path == "/video/exact.bin").unwrap();
        assert!(
            x.notes.iter().any(|n| n == "multi-extent (2 sections)"),
            "{:?}",
            x.notes
        );
        let u = v.udf.unwrap().tree.unwrap();
        let h = u.iter().find(|e| e.path == "/video/huge.mkv").unwrap();
        assert!(h.extents.len() >= 9, "{:?}", h.extents.len());
    }
    // UDF only, and levels 1/2 refuse unless the file is UDF-only.
    let mut o = Options::new(t(T0));
    o.iso9660 = false;
    o.udf = Some(UdfRevision::V201);
    check_all(&plan(&tree, &o).unwrap(), &tree, &o, &[]);
    let o = Options::new(t(T0));
    assert!(plan(&tree, &o).is_err());
}

#[test]
fn file_of_exactly_4_gib_minus_one_is_a_single_extent() {
    let mut tree = Tree::new(file_meta(T0, 0o755));
    let len = 0xFFFF_FFFFu64;
    tree.add_file("max.bin", Source::sparse(big(len, 7)), file_meta(T0, 0o644))
        .unwrap();
    let mut o = Options::new(t(T0));
    o.iso_level = 2;
    o.rock_ridge = true;
    let p = plan(&tree, &o).unwrap();
    let v = check_all(&p, &tree, &o, &[]);
    let e = &v.iso.unwrap().primary.unwrap()[0];
    // One directory record; the reader may report it in pieces.
    assert!(e.notes.is_empty(), "{:?}", e.notes);
    for w in e.extents.windows(2) {
        assert_eq!(
            w[0].disc_offset.unwrap() + w[0].length,
            w[1].disc_offset.unwrap()
        );
    }
}
