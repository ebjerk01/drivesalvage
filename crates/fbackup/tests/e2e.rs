// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end tests of the file backup engine on generated trees of files:
//! backup and restore (bytes and metadata), deduplication of incremental
//! runs (measured), verify on flipped bits, parity repair, prune,
//! cancellation, unreadable sources, damaged repositories and hard link
//! groups (full and partial restores, snapshots made before links were
//! recorded).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use drivesalvage_fbackup::backup::{self, Hooks, Options, Parent};
use drivesalvage_fbackup::glob::Filter;
use drivesalvage_fbackup::prune::{self, Policy};
use drivesalvage_fbackup::repo::{InitOptions, Repo};
use drivesalvage_fbackup::source::{Faulty, LocalFs, Source};
use drivesalvage_fbackup::{browse, restore, verify, Error};

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::var_os("DS_FBACKUP_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let p = base.join(format!(
            "ds-fbackup-e2e-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    fn join(&self, s: &str) -> PathBuf {
        self.0.join(s)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        out.extend_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    out.truncate(len);
    out
}

fn text(seed: u64, len: usize) -> Vec<u8> {
    let words = [
        "disc ", "rescue ", "sector ", "backup ", "photo ", "2026 ", "\n",
    ];
    let n = noise(seed, len);
    let mut out = Vec::new();
    let mut i = 0;
    while out.len() < len {
        out.extend_from_slice(words[n[i % n.len()] as usize % words.len()].as_bytes());
        i += 1;
    }
    out.truncate(len);
    out
}

fn set_mtime(p: &Path, secs: u64, nanos: u32) {
    let t = std::time::UNIX_EPOCH + std::time::Duration::new(secs, nanos);
    let f = fs::File::options().write(true).open(p).unwrap();
    f.set_times(fs::FileTimes::new().set_modified(t).set_accessed(t))
        .unwrap();
}

/// A tree of generated files: random and text files, an empty file, a
/// sparse-ish file of zeros, nested folders, a symlink, a name that is not
/// UTF-8, odd permissions, exact times and an extended attribute.
fn make_tree(root: &Path) -> bool {
    fs::create_dir_all(root.join("photos/2025")).unwrap();
    fs::create_dir_all(root.join("docs/deep/er/still")).unwrap();
    fs::create_dir_all(root.join("empty-dir")).unwrap();
    fs::write(root.join("photos/2025/a.jpg"), noise(1, 3_000_000)).unwrap();
    fs::write(root.join("photos/2025/b.jpg"), noise(2, 700_000)).unwrap();
    fs::write(root.join("photos/big.raw"), noise(3, 9_000_000)).unwrap();
    fs::write(root.join("docs/notes.txt"), text(4, 2_500_000)).unwrap();
    fs::write(root.join("docs/deep/er/still/x.txt"), b"deep").unwrap();
    fs::write(root.join("docs/empty"), b"").unwrap();
    fs::write(root.join("zeros.bin"), vec![0u8; 5_000_000]).unwrap();
    fs::write(
        root.join(std::ffi::OsStr::from_bytes(b"caf\xe9-latin1.txt")),
        b"not utf-8",
    )
    .unwrap();
    std::os::unix::fs::symlink("photos/2025/a.jpg", root.join("link-to-a")).unwrap();
    std::os::unix::fs::symlink("/nonexistent/target", root.join("dangling")).unwrap();
    fs::set_permissions(
        root.join("docs/notes.txt"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    fs::set_permissions(
        root.join("photos/2025/b.jpg"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    set_mtime(&root.join("photos/2025/a.jpg"), 1_600_000_000, 123_456_789);
    set_mtime(&root.join("docs/notes.txt"), 1_500_000_000, 1);
    xattr::set(
        root.join("docs/notes.txt"),
        "user.drivesalvage.test",
        b"\x00hello\xff",
    )
    .is_ok()
}

#[derive(Debug, PartialEq)]
struct Meta {
    kind: &'static str,
    mode: u32,
    mtime: (i64, i64),
    size: u64,
    hash: Option<drivesalvage_fbackup::Id>,
    link: Option<Vec<u8>>,
    xattr: Option<Vec<u8>>,
}

/// Every entry below `root` with its content hash and metadata.
fn snapshot_of(root: &Path, with_dir_times: bool) -> BTreeMap<Vec<u8>, Meta> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let m = fs::symlink_metadata(&p).unwrap();
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .as_os_str()
                .as_bytes()
                .to_vec();
            let ft = m.file_type();
            let kind = if ft.is_dir() {
                stack.push(p.clone());
                "dir"
            } else if ft.is_symlink() {
                "link"
            } else {
                "file"
            };
            out.insert(
                rel,
                Meta {
                    kind,
                    mode: m.mode() & 0o7777,
                    mtime: if kind == "link" || (kind == "dir" && !with_dir_times) {
                        (0, 0)
                    } else {
                        (m.mtime(), m.mtime_nsec())
                    },
                    size: if kind == "file" { m.len() } else { 0 },
                    hash: (kind == "file")
                        .then(|| drivesalvage_fbackup::Id::of(&fs::read(&p).unwrap())),
                    link: (kind == "link")
                        .then(|| fs::read_link(&p).unwrap().as_os_str().as_bytes().to_vec()),
                    xattr: if kind == "file" {
                        xattr::get(&p, "user.drivesalvage.test").ok().flatten()
                    } else {
                        None
                    },
                },
            );
        }
    }
    out
}

fn opts(paths: &[&Path]) -> Options {
    Options {
        paths: paths.iter().map(|p| p.to_path_buf()).collect(),
        scan: true,
        ..Options::default()
    }
}

fn run_with(repo: &Repo, o: &Options, src: &dyn Source) -> Result<backup::Report, Error> {
    backup::run(
        repo,
        o,
        &mut Hooks {
            stop: &|| false,
            progress: &mut |_| {},
            source: src,
        },
        false,
    )
}

/// A copy of a folder, in this process. Not `cp -a`: a child spawned while
/// a sibling test holds a repository lock keeps a copy of the lock's
/// descriptor until its exec (flock locks belong to the open file
/// description), and that sibling's next lock is then refused.
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type().unwrap().is_dir() {
            copy_tree(&src, &dst);
        } else {
            fs::copy(&src, &dst).unwrap();
        }
    }
}

fn run(repo: &Repo, o: &Options) -> backup::Report {
    run_with(repo, o, &LocalFs).unwrap()
}

fn restore_to(repo: &Repo, spec: &str, target: &Path) -> restore::Report {
    let (_, s) = repo.find_snapshot(spec).unwrap();
    restore::restore(
        repo,
        &s,
        target,
        &restore::Options::default(),
        &|| false,
        &mut |_| {},
    )
    .unwrap()
}

fn small_repo(root: &Path, parity: Option<u16>) -> Repo {
    Repo::init(
        root,
        &InitOptions {
            parity_roots: parity,
            chunk_avg: Some(64 << 10),
            pack_size: Some(1 << 20),
            ..InitOptions::default()
        },
    )
    .unwrap()
}

fn verify_full(repo: &Repo, repair: bool) -> verify::Report {
    verify::verify(
        repo,
        verify::Options { full: true, repair },
        &|| false,
        &mut |_| {},
    )
    .unwrap()
}

#[test]
fn backup_restore_identical_with_metadata() {
    let t = Tmp::new("roundtrip");
    let src = t.join("data");
    let has_xattr = make_tree(&src);
    let repo = small_repo(&t.join("repo"), None);
    let r = run(&repo, &opts(&[&src]));
    assert!(r.complete, "{:?}", r.errors);
    assert_eq!(r.stats.files, 8);
    assert_eq!(r.stats.symlinks, 2);
    let out = t.join("out");
    let rr = restore_to(&repo, "latest", &out);
    assert!(rr.ok(), "{:?}", rr.damaged);
    assert_eq!(rr.files, 8);
    assert_eq!(rr.files_intact, 8);
    let a = snapshot_of(&src, true);
    let b = snapshot_of(&out.join("data"), true);
    assert_eq!(a, b);
    if has_xattr {
        let v = xattr::get(out.join("data/docs/notes.txt"), "user.drivesalvage.test").unwrap();
        assert_eq!(v.as_deref(), Some(&b"\x00hello\xff"[..]));
    }
    // The zero file is restored sparse (no data blocks for its zeros).
    let z = fs::metadata(out.join("data/zeros.bin")).unwrap();
    assert_eq!(z.len(), 5_000_000);
    assert!(z.blocks() * 512 < 5_000_000, "{} blocks", z.blocks());
    // Restoring into an existing folder needs --force.
    let (_, s) = repo.find_snapshot("latest").unwrap();
    let e = restore::restore(
        &repo,
        &s,
        &out,
        &restore::Options::default(),
        &|| false,
        &mut |_| {},
    );
    assert!(matches!(e, Err(Error::Exists(_))));
    let o = restore::Options {
        force: true,
        ..restore::Options::default()
    };
    let rr = restore::restore(&repo, &s, &out, &o, &|| false, &mut |_| {}).unwrap();
    assert!(rr.ok());
    // One path only.
    let o = restore::Options {
        paths: vec!["data/photos/2025".into()],
        ..restore::Options::default()
    };
    let one = t.join("one");
    restore::restore(&repo, &s, &one, &o, &|| false, &mut |_| {}).unwrap();
    assert_eq!(
        fs::read(one.join("data/photos/2025/b.jpg")).unwrap(),
        noise(2, 700_000)
    );
    assert!(!one.join("data/docs").exists());
    // ls and cat.
    let mut names = Vec::new();
    browse::ls(&repo, &s, Some("data/docs"), true, &mut |e| {
        names.push(e.path.clone())
    })
    .unwrap();
    assert!(names.contains(&"data/docs/deep/er/still/x.txt".to_owned()));
    let mut buf = Vec::new();
    browse::cat(&repo, &s, "data/docs/notes.txt", &mut buf).unwrap();
    assert_eq!(buf, text(4, 2_500_000));
}

#[test]
fn incremental_runs_dedup_and_skip_unchanged_files() {
    let t = Tmp::new("dedup");
    let src = t.join("data");
    make_tree(&src);
    let repo = small_repo(&t.join("repo"), None);
    let first = run(&repo, &opts(&[&src]));
    let total = first.stats.bytes;
    // Unchanged: nothing read, nothing new stored.
    let second = run(&repo, &opts(&[&src]));
    assert_eq!(second.stats.files_unchanged, 8);
    assert_eq!(second.stats.bytes_read, 0);
    assert_eq!(second.stats.bytes_new, 0, "{:?}", second.stats);
    assert_eq!(second.parent, Some(first.snapshot));
    // Insert 100 bytes into the middle of the 9 MB file.
    let p = src.join("photos/big.raw");
    let mut b = fs::read(&p).unwrap();
    b.splice(4_000_000..4_000_000, std::iter::repeat_n(7u8, 100));
    fs::write(&p, &b).unwrap();
    let third = run(&repo, &opts(&[&src]));
    assert_eq!(third.stats.files_changed, 1);
    assert_eq!(third.stats.bytes_read, b.len() as u64);
    // Only the chunks around the insertion (64 KiB average, at most 256
    // KiB each) are new.
    let new_data = third.stats.bytes_new;
    eprintln!(
        "dedup: first run {} bytes stored of {total}; after a 100-byte insertion into a 9 MB \
         file: {new_data} new bytes ({:.2} % of the file)",
        first.stats.bytes_stored,
        new_data as f64 * 100.0 / b.len() as f64
    );
    assert!(new_data < 800_000, "{new_data}");
    // --no-parent reads everything again but still stores nothing new.
    let mut o = opts(&[&src]);
    o.parent = Parent::None;
    let fourth = run(&repo, &o);
    assert_eq!(fourth.stats.bytes_read, fourth.stats.bytes);
    assert_eq!(fourth.stats.bytes_new, 0);
    // A copy of the folder under another name dedups completely.
    let copy = t.join("copy");
    fs::create_dir_all(&copy).unwrap();
    fs::copy(&p, copy.join("big-copy.raw")).unwrap();
    let fifth = run(&repo, &opts(&[&copy]));
    // Only the two new folder listings are stored; every chunk was known.
    assert_eq!(fifth.stats.blobs_new, 2, "{:?}", fifth.stats);
    // Diff of the first and third snapshot.
    let (_, a) = repo.find_snapshot(&first.snapshot.hex()).unwrap();
    let (_, c) = repo.find_snapshot(&third.snapshot.hex()).unwrap();
    let d = browse::diff(&repo, &a, &c).unwrap();
    assert_eq!(d.modified, 1);
    assert_eq!(d.changes[0].path, "data/photos/big.raw");
    assert_eq!(d.added + d.removed, 0);
    let info = browse::info(&repo).unwrap();
    assert_eq!(info.snapshots, 5);
    assert!(info.ratio > 3.0, "{}", info.ratio);
}

#[test]
fn filters_and_multiple_sources() {
    let t = Tmp::new("filters");
    let src = t.join("data");
    make_tree(&src);
    let other = t.join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("keep.txt"), b"x").unwrap();
    fs::write(other.join("skip.tmp"), b"y").unwrap();
    let repo = small_repo(&t.join("repo"), None);
    let mut o = opts(&[&src, &other]);
    o.filter = Filter::new(&[], &["*.tmp".into(), "photos".into()]).unwrap();
    run(&repo, &o);
    let (_, s) = repo.find_snapshot("latest").unwrap();
    let mut names = Vec::new();
    browse::ls(&repo, &s, None, true, &mut |e| names.push(e.path.clone())).unwrap();
    assert!(names.contains(&"other/keep.txt".to_owned()));
    assert!(!names
        .iter()
        .any(|n| n.ends_with(".tmp") || n.contains("photos")));
    // Include: only text files (folders without any are left out).
    let mut o = opts(&[&src]);
    o.filter = Filter::new(&["*.txt".into()], &[]).unwrap();
    run(&repo, &o);
    let (_, s) = repo.find_snapshot("latest").unwrap();
    let mut names = Vec::new();
    browse::ls(&repo, &s, None, true, &mut |e| names.push(e.path.clone())).unwrap();
    assert!(names.contains(&"data/docs/notes.txt".to_owned()));
    assert!(!names
        .iter()
        .any(|n| n.contains("photos") || n.contains("zeros")));
    // Two sources with the same name are refused.
    let dup = t.join("x/data");
    fs::create_dir_all(&dup).unwrap();
    assert!(matches!(
        backup::run(
            &repo,
            &opts(&[&src, &dup]),
            &mut Hooks {
                stop: &|| false,
                progress: &mut |_| {},
                source: &LocalFs
            },
            false
        ),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn verify_finds_flipped_bits_and_restore_reports_them() {
    let t = Tmp::new("flip");
    let src = t.join("data");
    make_tree(&src);
    let repo = small_repo(&t.join("repo"), None);
    run(&repo, &opts(&[&src]));
    assert!(verify_full(&repo, false).ok());
    // Flip one bit in the middle of the largest pack.
    let mut packs = repo.pack_files().unwrap();
    packs.sort_by_key(|p| p.2);
    let (_, path, len) = packs.last().unwrap().clone();
    let mut b = fs::read(&path).unwrap();
    b[(len / 2) as usize] ^= 0x04;
    fs::write(&path, &b).unwrap();
    let v = verify_full(&repo, false);
    assert!(!v.ok());
    assert!(v.problems.iter().any(|p| p.what == "pack"));
    assert!(v.problems.iter().any(|p| p.what == "chunk"));
    assert_eq!(v.affected_total, 1, "{:?}", v.affected);
    // Without parity it cannot be repaired.
    assert!(!verify_full(&repo, true).ok());
    // The restore goes on and reports the damaged range of that one file.
    let rr = restore_to(&repo, "latest", &t.join("out"));
    assert_eq!(rr.damaged.len(), 1, "{:?}", rr.damaged);
    assert_eq!(rr.damaged[0].cause, "repository");
    assert_eq!(rr.files_intact, rr.files - 1);
    let d = &rr.damaged[0];
    let orig = snapshot_of(&src, false);
    let rel = Path::new(&d.path).strip_prefix(t.join("out/data")).unwrap();
    let meta = &orig[rel.as_os_str().as_bytes()];
    assert_eq!(fs::metadata(&d.path).unwrap().len(), meta.size);
}

/// Damage in a folder that two snapshots share (the same tree) is reported
/// in both: verify walked each tree once for the whole repository, so on a
/// real backup disk (docs/HWTEST.md) only the oldest snapshot was named and
/// the latest looked intact although restoring it hit the damage.
#[test]
fn damage_is_reported_in_every_snapshot_that_holds_it() {
    let t = Tmp::new("shared");
    let src = t.join("data");
    make_tree(&src);
    let repo = small_repo(&t.join("repo"), None);
    run(&repo, &opts(&[&src]));
    fs::write(src.join("added.txt"), b"second run").unwrap();
    run(&repo, &opts(&[&src]));
    let mut packs = repo.pack_files().unwrap();
    packs.sort_by_key(|p| p.2);
    let (_, path, len) = packs.last().unwrap().clone();
    let mut b = fs::read(&path).unwrap();
    b[(len / 2) as usize] ^= 0x04;
    fs::write(&path, &b).unwrap();
    let v = verify_full(&repo, false);
    assert_eq!(v.affected_total, 2, "{:?}", v.affected);
    assert_ne!(v.affected[0].snapshot, v.affected[1].snapshot);
    assert_eq!(v.affected[0].path, v.affected[1].path);
}

/// A backup disk mounted read-only: list, verify and restore work (they took
/// a lock by creating the lock file). Simulated with permissions; skipped
/// as root.
#[test]
fn read_only_repository_can_be_restored() {
    let t = Tmp::new("rorestore");
    let src = t.join("data");
    make_tree(&src);
    let root = t.join("repo");
    let repo = small_repo(&root, None);
    run(&repo, &opts(&[&src]));
    fn walk(p: &Path, f: &dyn Fn(&Path)) {
        if p.is_dir() {
            for e in fs::read_dir(p).unwrap() {
                walk(&e.unwrap().path(), f);
            }
        }
        f(p);
    }
    let set = |m: u32, d: u32| {
        walk(&root, &|p| {
            let mode = if p.is_dir() { d } else { m };
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
        })
    };
    set(0o444, 0o555);
    if fs::File::create(root.join("probe")).is_ok() {
        eprintln!("skipped: permissions are not enforced here (root?)");
        set(0o644, 0o755);
        return;
    }
    let ro = Repo::open(&root).unwrap();
    assert!(verify_full(&ro, false).ok());
    let rr = restore_to(&ro, "latest", &t.join("out"));
    assert_eq!(rr.files_intact, rr.files);
    set(0o644, 0o755);
}

#[test]
fn parity_repairs_bit_rot() {
    let t = Tmp::new("parity");
    let src = t.join("data");
    make_tree(&src);
    let repo = small_repo(&t.join("repo"), Some(32));
    run(&repo, &opts(&[&src]));
    let mut packs = repo.pack_files().unwrap();
    packs.sort_by_key(|p| std::cmp::Reverse(p.2));
    assert!(packs.len() > 3 && packs[3].2 > 100_000);
    // Rot: a few bytes in several packs, and a 3 KiB run in one.
    for (i, (_, path, len)) in packs.iter().enumerate().take(4) {
        let mut b = fs::read(path).unwrap();
        let at = (*len as usize / 3) + i * 977;
        b[at] ^= 0xff;
        if i == 0 {
            for x in &mut b[100..3172] {
                *x = 0x55;
            }
        }
        fs::write(path, &b).unwrap();
    }
    let v = verify_full(&repo, false);
    assert!(!v.ok());
    assert!(
        v.problems.iter().any(|p| p.detail.contains("parity")),
        "{:?}",
        v.problems
    );
    let v = verify_full(&repo, true);
    assert!(v.ok(), "{:?}", v.problems);
    assert_eq!(v.repaired_packs, 4);
    let v = verify_full(&repo, false);
    assert!(v.ok() && v.problems.is_empty(), "{:?}", v.problems);
    let out = t.join("out");
    let rr = restore_to(&repo, "latest", &out);
    assert!(rr.ok());
    assert_eq!(
        snapshot_of(&src, false),
        snapshot_of(&out.join("data"), false)
    );
    // A pack whose parity was deleted gets new parity from --repair.
    let (id, _, _) = &packs[0];
    fs::remove_file(drivesalvage_fbackup::pack::parity_path(&repo.root, id)).unwrap();
    let v = verify_full(&repo, true);
    assert_eq!(v.packs_without_parity, 1);
    assert_eq!(v.parity_created, 1);
}

fn age_snapshots(repo: &Repo, days_apart: i64) {
    // Rewrite snapshot times to one per `days_apart` days back from now.
    let (list, _) = repo.snapshots().unwrap();
    let now = drivesalvage_fbackup::format::now_ns();
    let n = list.len() as i64;
    for (i, (id, mut s)) in list.into_iter().enumerate() {
        s.time_ns = now - (n - 1 - i as i64) * days_apart * 86_400_000_000_000;
        s.time = drivesalvage_fbackup::format::rfc3339(s.time_ns);
        repo.write_snapshot(&s).unwrap();
        fs::remove_file(repo.snapshot_path(&id)).unwrap();
    }
}

#[test]
fn prune_keeps_the_right_snapshots_and_frees_space() {
    let t = Tmp::new("prune");
    let src = t.join("data");
    fs::create_dir_all(&src).unwrap();
    let repo = small_repo(&t.join("repo"), Some(16));
    for i in 0..6u64 {
        // Each run replaces a 2 MB file and keeps a stable one.
        fs::write(src.join("stable"), noise(99, 1_000_000)).unwrap();
        fs::write(src.join("changing"), noise(100 + i, 2_000_000)).unwrap();
        run(&repo, &opts(&[&src]));
    }
    age_snapshots(&repo, 1);
    let before = browse::info(&repo).unwrap();
    let o = prune::Options {
        policy: Policy {
            last: 2,
            ..Policy::default()
        },
        dry_run: true,
        ..prune::Options::default()
    };
    let dry = prune::prune(&repo, &o, false, &|| false, &mut |_| {}).unwrap();
    assert_eq!(dry.snapshots_removed, 4);
    assert_eq!(
        repo.snapshots().unwrap().0.len(),
        6,
        "dry run changes nothing"
    );
    let o = prune::Options {
        dry_run: false,
        ..o
    };
    let r = prune::prune(&repo, &o, false, &|| false, &mut |_| {}).unwrap();
    assert_eq!(r.snapshots_removed, 4);
    assert_eq!(r.snapshots_kept, 2);
    assert!(r.bytes_freed > 6_000_000, "{}", r.bytes_freed);
    let after = browse::info(&repo).unwrap();
    assert!(after.pack_bytes < before.pack_bytes / 2);
    // The two newest remain, complete and verifiable.
    let (list, _) = repo.snapshots().unwrap();
    assert_eq!(list.len(), 2);
    let v = verify_full(&repo, false);
    assert!(v.ok() && v.packs_without_parity == 0, "{:?}", v.problems);
    let rr = restore_to(&repo, "latest", &t.join("out"));
    assert!(rr.ok());
    assert_eq!(
        fs::read(t.join("out/data/changing")).unwrap(),
        noise(105, 2_000_000)
    );
    // Daily: one per day.
    for i in 0..3u64 {
        fs::write(src.join("changing"), noise(200 + i, 100_000)).unwrap();
        run(&repo, &opts(&[&src]));
    }
    let o = prune::Options {
        policy: Policy {
            daily: 1,
            ..Policy::default()
        },
        ..prune::Options::default()
    };
    let r = prune::prune(&repo, &o, false, &|| false, &mut |_| {}).unwrap();
    assert_eq!(r.snapshots_kept, 1);
    assert!(prune::prune(
        &repo,
        &prune::Options::default(),
        false,
        &|| false,
        &mut |_| {}
    )
    .is_err());
}

#[test]
fn cancelled_run_keeps_earlier_snapshots_and_reuses_data() {
    let t = Tmp::new("cancel");
    let src = t.join("data");
    make_tree(&src);
    let repo = small_repo(&t.join("repo"), None);
    run(&repo, &opts(&[&src]));
    let big = t.join("big");
    fs::create_dir_all(&big).unwrap();
    for i in 0..8 {
        fs::write(big.join(format!("f{i}")), noise(500 + i, 4_000_000)).unwrap();
    }
    let calls = AtomicU64::new(0);
    let stop = || calls.fetch_add(1, Ordering::Relaxed) > 30;
    let r = backup::run(
        &repo,
        &opts(&[&big]),
        &mut Hooks {
            stop: &stop,
            progress: &mut |_| {},
            source: &LocalFs,
        },
        false,
    );
    assert!(matches!(r, Err(Error::Cancelled)));
    assert_eq!(repo.snapshots().unwrap().0.len(), 1);
    assert!(verify_full(&repo, false).ok());
    // What was stored before the stop is indexed and reused.
    let again = run(&repo, &opts(&[&big]));
    assert!(again.stats.blobs_known > 10, "{:?}", again.stats);
    assert!(again.stats.bytes_new < 32_000_000);
    let rr = restore_to(&repo, "latest", &t.join("out"));
    assert!(rr.ok());
    assert_eq!(
        fs::read(t.join("out/big/f7")).unwrap(),
        noise(507, 4_000_000)
    );
}

#[test]
fn unreadable_source_areas_are_recorded() {
    let t = Tmp::new("eio");
    let src = t.join("data");
    make_tree(&src);
    let repo = small_repo(&t.join("repo"), None);
    let faulty = Faulty {
        bad: vec![("big.raw".into(), 1_000_000, 1_010_000)],
        unopenable: vec!["b.jpg".into()],
    };
    // Without --skip-unreadable the run stops with a clear error.
    match run_with(&repo, &opts(&[&src]), &faulty) {
        Err(Error::Io(m)) => assert!(m.contains("--skip-unreadable"), "{m}"),
        other => panic!("{other:?}"),
    }
    let mut o = opts(&[&src]);
    o.skip_unreadable = true;
    let r = run_with(&repo, &o, &faulty).unwrap();
    assert!(!r.complete);
    assert_eq!(r.errors_total, 2);
    // 4 KiB sectors around the 10 000 bad bytes.
    assert_eq!(r.stats.bytes_unreadable, 12_288, "{:?}", r.errors);
    let (_, s) = repo.find_snapshot("latest").unwrap();
    assert!(!s.complete);
    let out = t.join("out");
    let rr = restore_to(&repo, "latest", &out);
    let d: Vec<_> = rr.damaged.iter().filter(|d| d.cause == "source").collect();
    assert_eq!(d.len(), 2, "{d:?}");
    let d: Vec<_> = d
        .into_iter()
        .filter(|d| d.path.ends_with("big.raw"))
        .collect();
    assert_eq!(d[0].ranges, vec![[999_424, 12_288]]);
    let got = fs::read(out.join("data/photos/big.raw")).unwrap();
    let want = noise(3, 9_000_000);
    assert_eq!(got.len(), want.len());
    assert_eq!(got[..999_424], want[..999_424]);
    assert!(got[999_424..1_011_712].iter().all(|x| *x == 0));
    assert_eq!(got[1_011_712..], want[1_011_712..]);
    // The unopenable file is listed with its error, without content.
    let mut errs = Vec::new();
    browse::ls(&repo, &s, Some("data/photos/2025"), false, &mut |e| {
        if e.error.is_some() {
            errs.push(e.path.clone());
        }
    })
    .unwrap();
    assert_eq!(errs, vec!["data/photos/2025/b.jpg".to_owned()]);
    // The next good run reads the files again (no reuse of damaged data).
    let r = run(&repo, &opts(&[&src]));
    assert!(r.complete);
    assert_eq!(r.stats.files_unchanged, 6);
}

#[test]
fn damaged_index_and_snapshots_are_handled() {
    let t = Tmp::new("damage");
    let src = t.join("data");
    make_tree(&src);
    let repo = small_repo(&t.join("repo"), None);
    run(&repo, &opts(&[&src]));
    run(&repo, &opts(&[&src.join("docs")]));
    // Damage every index file: verify sees it, --repair rebuilds the index
    // from the packs.
    for (_, p, _) in repo.index_files().unwrap() {
        let mut b = fs::read(&p).unwrap();
        b[40] ^= 1;
        fs::write(&p, b).unwrap();
    }
    let v = verify::verify(&repo, verify::Options::default(), &|| false, &mut |_| {}).unwrap();
    assert!(!v.ok());
    let v = verify::verify(
        &repo,
        verify::Options {
            full: false,
            repair: true,
        },
        &|| false,
        &mut |_| {},
    )
    .unwrap();
    assert!(v.ok() && v.index_rebuilt, "{:?}", v.problems);
    assert!(verify_full(&repo, false).ok());
    let rr = restore_to(&repo, "latest", &t.join("out"));
    assert!(rr.ok());
    // A damaged snapshot file is reported and skipped; the rest works.
    let (list, _) = repo.snapshots().unwrap();
    let p = repo.snapshot_path(&list[0].0);
    let mut b = fs::read(&p).unwrap();
    b[20] ^= 1;
    fs::write(&p, b).unwrap();
    let (l, problems) = browse::list(&repo).unwrap();
    assert_eq!((l.len(), problems.len()), (1, 1));
    assert!(!verify_full(&repo, false).ok());
}

#[test]
fn hostile_repository_never_panics() {
    let t = Tmp::new("hostile");
    let src = t.join("data");
    fs::create_dir_all(src.join("d")).unwrap();
    fs::write(src.join("a"), text(1, 300_000)).unwrap();
    fs::write(src.join("d/b"), noise(2, 200_000)).unwrap();
    let good = t.join("good");
    let repo = small_repo(&good, Some(8));
    run(&repo, &opts(&[&src]));
    let mut files = Vec::new();
    let mut stack = vec![good.clone()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                files.push(p.strip_prefix(&good).unwrap().to_path_buf());
            }
        }
    }
    let mut seed = 77u64;
    for round in 0..40 {
        let bad = t.join(&format!("bad{round}"));
        let _ = fs::remove_dir_all(&bad);
        copy_tree(&good, &bad);
        for f in &files {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            if f.ends_with("lock") || !seed.is_multiple_of(3) {
                continue;
            }
            let p = bad.join(f);
            let mut b = fs::read(&p).unwrap();
            if b.is_empty() {
                continue;
            }
            match seed % 4 {
                0 => b.truncate((seed >> 20) as usize % b.len()),
                1 => {
                    for _ in 0..8 {
                        let i = (seed >> 13) as usize % b.len();
                        b[i] ^= (seed >> 40) as u8 | 1;
                        seed = seed.rotate_left(7);
                    }
                }
                2 => b = noise(seed, b.len()),
                _ => b.clear(),
            }
            fs::write(&p, b).unwrap();
        }
        let Ok(r) = Repo::open(&bad) else { continue };
        let _ = browse::list(&r);
        let _ = browse::info(&r);
        let _ = verify::verify(
            &r,
            verify::Options {
                full: true,
                repair: false,
            },
            &|| false,
            &mut |_| {},
        );
        if let Ok((_, s)) = r.find_snapshot("latest") {
            let _ = browse::ls(&r, &s, None, true, &mut |_| {});
            let _ = restore::restore(
                &r,
                &s,
                &bad.join("out"),
                &restore::Options::default(),
                &|| false,
                &mut |_| {},
            );
        }
        let _ = verify::verify(
            &r,
            verify::Options {
                full: true,
                repair: true,
            },
            &|| false,
            &mut |_| {},
        );
        let _ = run_with(&r, &opts(&[&src]), &LocalFs);
        let _ = fs::remove_dir_all(&bad);
    }
}

/// A source with two hard link groups, a name whose other link is outside
/// the source, and a plain file.
fn make_linked_tree(base: &Path) -> PathBuf {
    let src = base.join("data");
    fs::create_dir_all(src.join("sub/deep")).unwrap();
    fs::write(src.join("a.bin"), noise(11, 300_000)).unwrap();
    fs::hard_link(src.join("a.bin"), src.join("sub/a2.bin")).unwrap();
    fs::hard_link(src.join("a.bin"), src.join("sub/deep/a3")).unwrap();
    fs::write(src.join("b.txt"), text(12, 50_000)).unwrap();
    fs::hard_link(src.join("b.txt"), src.join("b-link")).unwrap();
    fs::write(base.join("outside"), b"half in, half out").unwrap();
    fs::hard_link(base.join("outside"), src.join("half")).unwrap();
    fs::write(src.join("single.txt"), b"alone").unwrap();
    src
}

fn ino(p: &Path) -> (u64, u64) {
    let m = fs::symlink_metadata(p).unwrap();
    (m.ino(), m.nlink())
}

#[test]
fn hard_links_are_recorded_and_restored() {
    let t = Tmp::new("hardlinks");
    let src = make_linked_tree(&t.0);
    let repo = small_repo(&t.join("repo"), None);
    let r = run(&repo, &opts(&[&src]));
    assert!(r.complete, "{:?}", r.errors);
    assert_eq!(r.stats.files, 7);
    // b-link sorts before b.txt, so b.txt, sub/a2.bin and sub/deep/a3 are
    // recorded as further names and not read again.
    assert_eq!(r.stats.files_linked, 3);
    let (_, s) = repo.find_snapshot("latest").unwrap();
    assert_ne!(
        s.flags & drivesalvage_fbackup::format::SNAPSHOT_HARDLINKS,
        0
    );

    let out = t.join("out");
    let rr = restore_to(&repo, "latest", &out);
    assert!(rr.ok(), "{:?}", rr.damaged);
    assert!(rr.warnings.is_empty(), "{:?}", rr.warnings);
    assert_eq!((rr.files, rr.files_intact, rr.hard_links), (7, 7, 3));
    let o = out.join("data");
    let a = ino(&o.join("a.bin"));
    assert_eq!(a.1, 3);
    assert_eq!(ino(&o.join("sub/a2.bin")), a);
    assert_eq!(ino(&o.join("sub/deep/a3")), a);
    let b = ino(&o.join("b.txt"));
    assert_eq!(b.1, 2);
    assert_eq!(ino(&o.join("b-link")), b);
    assert_ne!(a.0, b.0);
    // The other name of `half` was not backed up: a plain file.
    assert_eq!(ino(&o.join("half")).1, 1);
    assert_eq!(ino(&o.join("single.txt")).1, 1);
    assert_eq!(fs::read(o.join("sub/deep/a3")).unwrap(), noise(11, 300_000));
    assert_eq!(fs::read(o.join("half")).unwrap(), b"half in, half out");
    assert_eq!(snapshot_of(&src, false), snapshot_of(&o, false));

    // ls reports the groups.
    let mut groups = BTreeMap::new();
    browse::ls(&repo, &s, None, true, &mut |e| {
        groups.insert(e.path.clone(), (e.link_group.clone(), e.nlink));
    })
    .unwrap();
    let ga = &groups["data/a.bin"];
    assert!(ga.0.is_some());
    assert_eq!(ga.1, Some(3));
    assert_eq!(&groups["data/sub/a2.bin"], ga);
    assert_eq!(&groups["data/sub/deep/a3"], ga);
    assert_ne!(groups["data/b.txt"].0, ga.0);
    assert_eq!(groups["data/half"].1, Some(2));
    assert_eq!(groups["data/single.txt"], (None, None));
    assert_eq!(groups["data/sub"], (None, None));
    let mut json = Vec::new();
    browse::ls(&repo, &s, Some("data/sub"), false, &mut |e| {
        json.push(serde_json::to_value(e).unwrap())
    })
    .unwrap();
    let a2 = json
        .iter()
        .find(|v| v["path"] == "data/sub/a2.bin")
        .unwrap();
    assert_eq!(a2["link_group"], serde_json::json!(ga.0));
    assert_eq!(a2["nlink"], 3);
    let deep = json.iter().find(|v| v["path"] == "data/sub/deep").unwrap();
    assert!(deep.get("link_group").is_none());

    // An unchanged second run gives the same listings (dedup intact).
    let r2 = run(&repo, &opts(&[&src]));
    assert_eq!(r2.stats.files_linked, 3);
    assert_eq!(r2.stats.files_unchanged, 4);
    let (_, s2) = repo.find_snapshot(&r2.snapshot.hex()).unwrap();
    assert_eq!(s2.tree, s.tree);
    assert!(verify_full(&repo, false).ok());
}

#[test]
fn partial_restore_links_only_what_it_restores() {
    let t = Tmp::new("hardlinks-part");
    let src = make_linked_tree(&t.0);
    let repo = small_repo(&t.join("repo"), None);
    run(&repo, &opts(&[&src]));
    let (_, s) = repo.find_snapshot("latest").unwrap();
    let part = |name: &str, paths: &[&str]| {
        let dest = t.join(name);
        let o = restore::Options {
            paths: paths.iter().map(|p| p.to_string()).collect(),
            ..restore::Options::default()
        };
        let r = restore::restore(&repo, &s, &dest, &o, &|| false, &mut |_| {}).unwrap();
        assert!(r.ok() && r.warnings.is_empty(), "{:?}", r.warnings);
        (dest.join("data"), r)
    };
    // Two of the three names of a.bin: linked to each other.
    let (o, r) = part("p1", &["data/sub"]);
    assert_eq!(r.hard_links, 1);
    let a2 = ino(&o.join("sub/a2.bin"));
    assert_eq!(a2.1, 2);
    assert_eq!(ino(&o.join("sub/deep/a3")), a2);
    assert!(!o.join("a.bin").exists());
    // One name of a group alone: a plain file.
    let (o, r) = part("p2", &["data/b.txt"]);
    assert_eq!((r.files, r.hard_links), (1, 0));
    assert_eq!(ino(&o.join("b.txt")).1, 1);
    assert_eq!(fs::read(o.join("b.txt")).unwrap(), text(12, 50_000));
    // Names from separate --path arguments of one source link too.
    let (o, r) = part("p3", &["data/sub/deep", "data/a.bin", "data/b-link"]);
    assert_eq!((r.files, r.hard_links), (3, 1));
    let a = ino(&o.join("a.bin"));
    assert_eq!(a.1, 2);
    assert_eq!(ino(&o.join("sub/deep/a3")), a);
    assert_eq!(ino(&o.join("b-link")).1, 1);
}

type Fix<'a> = &'a dyn Fn(&str, &mut drivesalvage_fbackup::tree::Node);

/// Rewrites every listing below `id` with `fix` applied to each node (its
/// path) into `w`; returns the new id.
fn rewrite_trees(
    repo: &Repo,
    idx: &drivesalvage_fbackup::index::Index,
    id: &drivesalvage_fbackup::Id,
    base: &str,
    fix: Fix,
    w: &mut drivesalvage_fbackup::pack::PackWriter,
    added: &mut std::collections::HashSet<drivesalvage_fbackup::Id>,
) -> drivesalvage_fbackup::Id {
    use drivesalvage_fbackup::pack::{Compression, Kind};
    let mut tree = repo.tree(idx, id).unwrap();
    for n in &mut tree.nodes {
        let path = format!("{base}/{}", n.name);
        fix(&path, n);
        if let Some(sub) = n.subtree {
            n.subtree = Some(rewrite_trees(repo, idx, &sub, &path, fix, w, added));
        }
    }
    let b = tree.encode();
    let new = drivesalvage_fbackup::Id::of(&b);
    if added.insert(new) && !idx.contains(&new) {
        w.add(new, Kind::Tree, Compression::None, b.len() as u32, &b)
            .unwrap();
    }
    new
}

/// A copy of snapshot `s` with its listings rewritten by `fix` (new
/// listings in a new pack and index); returns its root listing.
fn rewritten(
    repo: &Repo,
    s: &drivesalvage_fbackup::snapshot::Snapshot,
    fix: Fix,
) -> drivesalvage_fbackup::Id {
    let (idx, _) = repo.load_index().unwrap();
    let tmp = repo.tmp_path("pack");
    let mut w = drivesalvage_fbackup::pack::PackWriter::create(tmp.clone()).unwrap();
    let root = rewrite_trees(
        repo,
        &idx,
        &s.tree,
        "",
        fix,
        &mut w,
        &mut Default::default(),
    );
    let (pack_id, entries, _) = w.finish().unwrap();
    repo.move_into_place(
        &tmp,
        &drivesalvage_fbackup::pack::pack_path(&repo.root, &pack_id),
    )
    .unwrap();
    let locs: Vec<_> = entries
        .into_iter()
        .map(|entry| drivesalvage_fbackup::index::Loc {
            pack: pack_id,
            entry,
        })
        .collect();
    repo.write_index(&locs).unwrap();
    root
}

#[test]
fn snapshot_without_link_groups_still_restores() {
    let t = Tmp::new("hardlinks-old");
    let src = make_linked_tree(&t.0);
    let repo = small_repo(&t.join("repo"), None);
    run(&repo, &opts(&[&src]));
    let (_, s) = repo.find_snapshot("latest").unwrap();
    // The same snapshot as an older version wrote it: no `link` in the
    // listings, flags 0.
    let root = rewritten(&repo, &s, &|_, n| n.link = None);
    let (idx, _) = repo.load_index().unwrap();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let raw = repo.blob(&idx, &id).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("\"link\""));
        let tree = repo.tree(&idx, &id).unwrap();
        stack.extend(tree.nodes.iter().filter_map(|n| n.subtree));
    }
    let mut old = s.clone();
    old.tree = root;
    old.flags = 0;
    old.time_ns += 1;
    old.stats.files_linked = 0;
    // An old snapshot file has no `files_linked` either.
    let mut v: serde_json::Value = serde_json::from_slice(&old.encode()).unwrap();
    v["stats"].as_object_mut().unwrap().remove("files_linked");
    let mut bytes = serde_json::to_vec_pretty(&v).unwrap();
    bytes.push(b'\n');
    let id = drivesalvage_fbackup::Id::of(&bytes);
    repo.write_atomic(&repo.snapshot_path(&id), &bytes).unwrap();
    let (_, back) = repo.find_snapshot(&id.hex()).unwrap();
    assert_eq!((back.flags, back.tree), (0, root));

    let out = t.join("out");
    let rr = restore_to(&repo, &id.hex(), &out);
    assert!(rr.ok() && rr.warnings.is_empty(), "{:?}", rr.warnings);
    assert_eq!((rr.files, rr.files_intact, rr.hard_links), (7, 7, 0));
    let o = out.join("data");
    // Restored as separate files, as before, with the right content.
    assert_eq!(ino(&o.join("a.bin")).1, 1);
    assert_eq!(ino(&o.join("sub/a2.bin")).1, 1);
    assert_eq!(snapshot_of(&src, false), snapshot_of(&o, false));
    let mut groups = 0;
    browse::ls(&repo, &back, None, true, &mut |e| {
        groups += usize::from(e.link_group.is_some())
    })
    .unwrap();
    assert_eq!(groups, 0);
    assert!(verify_full(&repo, false).ok());
    // A new run with the old snapshot as parent records the groups again.
    let o2 = Options {
        parent: Parent::Id(id),
        ..opts(&[&src])
    };
    let r = run(&repo, &o2);
    assert_eq!(r.parent, Some(id));
    assert_eq!(r.stats.files_linked, 3);
}

#[test]
fn hostile_link_groups_are_not_trusted() {
    let t = Tmp::new("hardlinks-hostile");
    let src = make_linked_tree(&t.0);
    let repo = small_repo(&t.join("repo"), None);
    run(&repo, &opts(&[&src]));
    let (_, s) = repo.find_snapshot("latest").unwrap();
    let ga = {
        let (idx, _) = repo.load_index().unwrap();
        restore::lookup(&repo, &idx, &s.tree, "data/a.bin")
            .unwrap()
            .link
            .unwrap()
    };
    // single.txt claims a.bin's group (other content), a folder and a
    // symlink claim it too: none of them is linked.
    let root = rewritten(&repo, &s, &move |p, n| {
        if matches!(p, "/data/single.txt" | "/data/sub/deep") {
            n.link = Some(ga);
        }
    });
    let mut bad = s.clone();
    bad.tree = root;
    bad.time_ns += 1;
    let id = repo.write_snapshot(&bad).unwrap();
    let out = t.join("out");
    let rr = restore_to(&repo, &id.hex(), &out);
    assert!(rr.ok(), "{:?}", rr.damaged);
    assert_eq!(rr.hard_links, 3);
    assert_eq!(rr.warnings.len(), 1, "{:?}", rr.warnings);
    assert!(
        rr.warnings[0].contains("other content"),
        "{:?}",
        rr.warnings
    );
    let o = out.join("data");
    assert_eq!(ino(&o.join("a.bin")).1, 3);
    assert_eq!(ino(&o.join("single.txt")).1, 1);
    assert_eq!(fs::read(o.join("single.txt")).unwrap(), b"alone");
    assert!(o.join("sub/deep").is_dir());
    // Separate sources never share a group, even with the same key and
    // the same content.
    let src2 = t.join("data2");
    fs::create_dir_all(&src2).unwrap();
    fs::write(src2.join("x"), noise(11, 300_000)).unwrap();
    fs::hard_link(src2.join("x"), src2.join("y")).unwrap();
    let r = run(&repo, &opts(&[&src, &src2]));
    assert_eq!(r.stats.files_linked, 4);
    let (_, two) = repo.find_snapshot(&r.snapshot.hex()).unwrap();
    let mut same = two.clone();
    same.tree = rewritten(&repo, &two, &move |p, n| {
        if p.starts_with("/data2/") {
            n.link = Some(ga);
        }
    });
    same.time_ns += 1;
    let id = repo.write_snapshot(&same).unwrap();
    let out2 = t.join("out2");
    let rr = restore_to(&repo, &id.hex(), &out2);
    assert!(rr.ok() && rr.warnings.is_empty(), "{:?}", rr.warnings);
    assert_eq!(rr.hard_links, 4);
    let x = ino(&out2.join("data2/x"));
    assert_eq!(x.1, 2);
    assert_eq!(ino(&out2.join("data2/y")), x);
    let a = ino(&out2.join("data/a.bin"));
    assert_eq!(a.1, 3);
    assert_ne!(x.0, a.0);
}
