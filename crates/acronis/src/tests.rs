// SPDX-License-Identifier: GPL-3.0-or-later
//! Whole-archive tests on synthetic backups (written by `testkit`), damage
//! and hostile-input loops, and checks against real backups when
//! `DS_ACRONIS_SAMPLES` names a folder of them (skipped otherwise).

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::testkit::{self, Enc, Layout, Tb, Tx};
use crate::tibx::{Archive, OpenOptions, Target};
use crate::{tib, ErrorKind, Key};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-acronis-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn opts() -> OpenOptions<'static> {
    OpenOptions::default()
}

fn read_all(v: &mut crate::tibx::View) -> std::io::Result<Vec<u8>> {
    v.seek(SeekFrom::Start(0))?;
    let mut out = vec![0u8; v.size() as usize];
    v.read_exact(&mut out)?;
    Ok(out)
}

/// An MBR with one partition at sector 2048 of type 7.
fn mbr(sectors: u64) -> Vec<u8> {
    let mut h = vec![0u8; 512];
    h[446 + 4] = 7;
    h[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
    h[446 + 12..446 + 16].copy_from_slice(&((sectors - 2048) as u32).to_le_bytes());
    h[510] = 0x55;
    h[511] = 0xAA;
    h
}

const PART: usize = 256 * 1024;

/// Version 1 full, version 2 incremental (bytes 8192..24576 changed, a
/// zeroed range at 65536..69632), version 3 incremental (no change).
fn build(enc: Option<Enc>) -> (Tx, Vec<u8>, Vec<u8>) {
    let mut t = Tx::new(enc);
    let v1 = testkit::pattern(PART, 1);
    t.version(1, 0x01, 1_798_150_000_000);
    let streams = t.disk(1, 4096, &mbr(4096), &[(1, 2048, &v1, 7)], 32 * 1024);
    let mut v2 = v1.clone();
    let new = testkit::pattern(16384, 2);
    v2[8192..24576].copy_from_slice(&new);
    v2[65536..69632].fill(0);
    t.version(2, 0x06, 1_798_160_000_000);
    t.carry_names(1, 2);
    t.put(streams[0], 2, 8192, &new, 8192);
    t.extent(streams[0], 65536, 4096, 2, 0, 0xFFFF);
    t.version(3, 0x06, 1_798_170_000_000);
    t.carry_names(2, 3);
    (t, v1, v2)
}

#[test]
fn tibx_versions_partitions_and_disk() {
    let d = tmp("versions");
    let (t, v1, v2) = build(None);
    let paths = t.write(&d, "Synth", &Layout::default());
    let a = Archive::open(&paths[0], &opts()).unwrap();
    let info = a.info();
    assert_eq!(info.versions.len(), 3);
    assert_eq!(info.computer.as_deref(), Some("SYNTH"));
    assert_eq!(info.encryption, "none");
    let p = &info.versions[0].disks[0].partitions[0];
    assert_eq!(p.offset, Some(2048 * 512));
    assert_eq!(p.bytes, PART as u64);
    let mut w1 = a.view(Some(1), Target::Partition(1, 1)).unwrap();
    assert_eq!(read_all(&mut w1).unwrap(), v1);
    let mut w2 = a.view(Some(2), Target::Partition(1, 1)).unwrap();
    assert_eq!(read_all(&mut w2).unwrap(), v2);
    let mut w3 = a.view(None, Target::Partition(1, 1)).unwrap();
    assert_eq!(w3.label, "version 3, disk1/part1");
    assert_eq!(read_all(&mut w3).unwrap(), v2);
    // The whole disk: the MBR stored, the partition in place.
    let mut disk = a.view(Some(2), Target::Auto).unwrap();
    assert_eq!(disk.size(), 4096 * 512);
    let all = read_all(&mut disk).unwrap();
    assert_eq!(&all[..512], &mbr(4096)[..]);
    assert_eq!(&all[2048 * 512..2048 * 512 + PART], &v2[..]);
    let rep = disk.check(true, &mut |_, _| true);
    assert!(rep.failed.is_empty(), "{rep:?}");
    assert_eq!(a.version(Some(9)).unwrap_err().kind, ErrorKind::Usage);
    let rep = a.verify(&mut |_, _| true).unwrap();
    assert!(rep.ok, "{rep:?}");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn tibx_stored_chunks_and_chunk_index() {
    let d = tmp("index");
    let mut t = Tx::new(None);
    t.zstd = false;
    t.version(1, 1, 1_798_150_000_000);
    let data: Vec<u8> = (0..256u32).map(|i| i as u8).collect();
    let c = t.chunk(&data);
    let s = t.stream();
    // Two extents into one chunk: bytes 32..96 and 160..256 of it.
    t.extent(s, 0, 64, 1, c, 2);
    t.extent(s, 64, 96, 1, c, 10);
    t.name(1, 1, "disk1", &[]);
    t.name(1, 3, "disk1/part1", &[(0, s, 160)]);
    let paths = t.write(&d, "Idx", &Layout::default());
    let a = Archive::open(&paths[0], &opts()).unwrap();
    let mut v = a.view(None, Target::Partition(1, 1)).unwrap();
    let got = read_all(&mut v).unwrap();
    assert_eq!(&got[..64], &data[32..96]);
    assert_eq!(&got[64..], &data[160..256]);
    std::fs::remove_dir_all(&d).unwrap();
}

/// Flip one byte of a page without fixing its checksum.
fn flip(path: &Path, at: u64) {
    let mut b = std::fs::read(path).unwrap();
    b[at as usize] ^= 0x5A;
    std::fs::write(path, b).unwrap();
}

#[test]
fn tibx_damaged_chunk_is_a_hole_not_fake_data() {
    let d = tmp("damage");
    let (t, _v1, v2) = build(None);
    let paths = t.write(&d, "Dmg", &Layout::default());
    // The fourth chunk of the partition's first version: the 32 KiB at
    // 96 KiB (chunk ids: 1-2 descriptor + disk start, 3.. partition data).
    let page = t.chunk_page(10);
    flip(&paths[0], page * 4096 + 100);
    let a = Archive::open(&paths[0], &opts()).unwrap();
    let mut v = a.view(Some(2), Target::Partition(1, 1)).unwrap();
    let rep = v.check(false, &mut |_, _| true);
    assert_eq!(rep.failed.len(), 1, "{rep:?}");
    let bad: Vec<(u64, u64)> = v.bad().ranges().iter().map(|r| (r.start, r.end)).collect();
    assert_eq!(bad.len(), 1);
    let (s, e) = bad[0];
    assert!(e > s && e - s <= 32 * 1024, "{bad:?}");
    // Reading the bad range fails; around it the bytes are right.
    v.seek(SeekFrom::Start(s)).unwrap();
    let mut one = [0u8; 1];
    assert!(v.read_exact(&mut one).is_err());
    v.seek(SeekFrom::Start(0)).unwrap();
    let mut head = vec![0u8; s as usize];
    v.read_exact(&mut head).unwrap();
    assert_eq!(head, v2[..s as usize]);
    // A copy writes zeros there and reports exactly that range.
    let mut out = Vec::new();
    let (done, badr) = v.copy_to(&mut out, &mut |_, _| true).unwrap();
    assert_eq!(done, PART as u64);
    assert_eq!(badr.total_below(u64::MAX), e - s);
    assert!(out[s as usize..e as usize].iter().all(|&b| b == 0));
    assert_eq!(out[e as usize..], v2[e as usize..]);
    // For readers that skip bad ranges themselves, known bad bytes read as
    // zeros.
    v.zeros_for_known_bad();
    v.seek(SeekFrom::Start(s)).unwrap();
    v.read_exact(&mut one).unwrap();
    assert_eq!(one[0], 0);
    let rep = a.verify(&mut |_, _| true).unwrap();
    assert!(
        !rep.ok && rep.bad_pages == 1 && rep.bad_chunks == 1,
        "{rep:?}"
    );
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn tibx_damaged_map_falls_back_to_scanning_for_leaves() {
    let d = tmp("mapscan");
    let (mut t, v1, v2) = build(None);
    t.disk_maps = true;
    let (dm, sm) = t.map_roots();
    // Intact on-disk maps read like header ones.
    let paths = t.write(&d, "Map", &Layout::default());
    let a = Archive::open(&paths[0], &opts()).unwrap();
    let mut v = a.view(Some(2), Target::Partition(1, 1)).unwrap();
    assert_eq!(read_all(&mut v).unwrap(), v2);
    assert!(a.verify(&mut |_, _| true).unwrap().ok);
    // The chunk map's directory page is damaged: every chunk is found
    // again in its leaves (and still checked against its SHA-1).
    flip(&paths[0], sm * 4096 + 200);
    let a = Archive::open(&paths[0], &opts()).unwrap();
    let mut v = a.view(Some(2), Target::Partition(1, 1)).unwrap();
    assert_eq!(read_all(&mut v).unwrap(), v2);
    let rep = a.verify(&mut |_, _| true).unwrap();
    assert!(
        !rep.ok && rep.map_recovered > 0 && rep.missing_chunk_refs == 0,
        "{rep:?}"
    );
    flip(&paths[0], sm * 4096 + 200);
    // The data map's directory page is damaged: the scan finds every
    // leaf, so every version reads whole again.
    flip(&paths[0], dm * 4096 + 200);
    let a = Archive::open(&paths[0], &opts()).unwrap();
    for (ver, want) in [(1, &v1), (2, &v2)] {
        let mut v = a.view(Some(ver), Target::Partition(1, 1)).unwrap();
        assert!(v.bad().ranges().is_empty(), "version {ver}");
        assert_eq!(&read_all(&mut v).unwrap(), want, "version {ver}");
    }
    let rep = a.verify(&mut |_, _| true).unwrap();
    assert!(
        !rep.ok && !rep.map_damage.is_empty() && rep.map_recovered > 0,
        "{rep:?}"
    );
    // A leaf is damaged too: the scan may have missed a newer extent, so a
    // version uses only its own found extents; what it inherits from older
    // versions in the lost range is unreadable, never stale.
    flip(&paths[0], (dm - 1) * 4096 + 300);
    let a = Archive::open(&paths[0], &opts()).unwrap();
    let mut holes = 0;
    for (ver, want) in [(1, &v1), (2, &v2)] {
        let Ok(mut v) = a.view(Some(ver), Target::Partition(1, 1)) else {
            assert_eq!(ver, 2, "version 1 needs only its own extents");
            continue;
        };
        let bad: Vec<(u64, u64)> = v.bad().ranges().iter().map(|r| (r.start, r.end)).collect();
        holes += bad.len();
        let mut out = Vec::new();
        v.copy_to(&mut out, &mut |_, _| true).unwrap();
        let mut p = 0usize;
        for &(s, e) in bad.iter().chain([(PART as u64, PART as u64)].iter()) {
            assert_eq!(out[p..s as usize], want[p..s as usize], "version {ver}");
            p = e as usize;
        }
    }
    assert!(holes > 0);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn tibx_bad_chunk_content_caught_by_full_check() {
    let d = tmp("sha");
    let (t, _v1, _v2) = build(None);
    let paths = t.write(&d, "Sha", &Layout::default());
    // Corrupt chunk 5's payload and fix the page checksum: only decoding
    // (or its SHA-1) can tell.
    let at = (t.chunk_page(5) * 4096) as usize;
    let mut b = std::fs::read(&paths[0]).unwrap();
    b[at + 8 + 0x30] ^= 0x01;
    testkit::reseal(&mut b[at..at + 4096]);
    std::fs::write(&paths[0], &b).unwrap();
    let a = Archive::open(&paths[0], &opts()).unwrap();
    let mut v = a.view(Some(1), Target::Partition(1, 1)).unwrap();
    assert!(v.check(false, &mut |_, _| true).failed.is_empty());
    let rep = v.check(true, &mut |_, _| true);
    assert_eq!(rep.failed.len(), 1, "{rep:?}");
    assert!(v.bad().total_below(u64::MAX) > 0);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn tibx_header_copies_and_truncation() {
    let d = tmp("header");
    let (t, _v1, v2) = build(None);
    let paths = t.write(&d, "Hdr", &Layout::default());
    // Newest header copy (page 0) damaged: the older copy at the end serves.
    let mut b = std::fs::read(&paths[0]).unwrap();
    b[12] = 0xFF;
    testkit::reseal(&mut b[..4096]);
    std::fs::write(&paths[0], &b).unwrap();
    let a = Archive::open(&paths[0], &opts()).unwrap();
    assert!(
        a.info()
            .notes
            .iter()
            .any(|n| n.contains("newest header copy")),
        "{:?}",
        a.info().notes
    );
    let mut v = a.view(Some(2), Target::Partition(1, 1)).unwrap();
    assert_eq!(read_all(&mut v).unwrap(), v2);
    drop(a);
    // Both copies gone: one clear error.
    flip(&paths[0], 200);
    let len = std::fs::metadata(&paths[0]).unwrap().len();
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&paths[0])
        .unwrap();
    f.set_len(len - 4096 * 4).unwrap();
    let e = Archive::open(&paths[0], &opts()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Damaged, "{e}");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn tibx_split_files_and_a_missing_one() {
    let d = tmp("split");
    let (t, v1, _v2) = build(None);
    let total = t.pages(&Layout::default()).len() as u64;
    let layout = Layout {
        cuts: vec![total / 3, 2 * total / 3],
        declare_first: true,
    };
    let paths = t.write(&d, "Split", &layout);
    assert_eq!(paths.len(), 3);
    let a = Archive::open(&paths[0], &opts()).unwrap();
    assert_eq!(a.info().files.len(), 3);
    let mut v = a.view(Some(1), Target::Partition(1, 1)).unwrap();
    assert_eq!(read_all(&mut v).unwrap(), v1);
    drop(a);
    // The middle file missing: the archive opens (the header copy in the last
    // file names its place), the middle's chunks are holes.
    std::fs::remove_file(&paths[1]).unwrap();
    let a = Archive::open(&paths[0], &opts()).unwrap();
    assert!(a.info().files.iter().any(|f| !f.present));
    let mut v = a.view(Some(1), Target::Partition(1, 1)).unwrap();
    v.check(false, &mut |_, _| true);
    let bad = v.bad().total_below(u64::MAX);
    assert!(bad > 0 && bad < PART as u64, "{bad}");
    let mut out = Vec::new();
    let (_, badr) = v.copy_to(&mut out, &mut |_, _| true).unwrap();
    for r in badr.ranges() {
        assert!(out[r.start as usize..r.end as usize]
            .iter()
            .all(|&b| b == 0));
    }
    // Every byte outside the holes is the real one.
    let holes = badr.ranges().to_vec();
    for (i, (&g, &w)) in out.iter().zip(v1.iter()).enumerate() {
        let i = i as u64;
        if !holes.iter().any(|r| r.start <= i && i < r.end) {
            assert_eq!(g, w, "byte {i}");
        }
    }
    let rep = a.verify(&mut |_, _| true).unwrap();
    assert_eq!(rep.missing_files.len(), 1);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn tibx_encrypted_aes_128_192_256() {
    for alg in [1u8, 2, 3] {
        let d = tmp(&format!("enc{alg}"));
        let (t, _v1, v2) = build(Some(Enc {
            alg,
            password: b"correct horse".to_vec(),
        }));
        let paths = t.write(&d, "Enc", &Layout::default());
        // No password: listed as locked; reading asks for it.
        let a = Archive::open(&paths[0], &opts()).unwrap();
        assert!(a.info().locked);
        assert_eq!(a.info().versions.len(), 3);
        assert_eq!(
            a.view(None, Target::Auto).unwrap_err().kind,
            ErrorKind::NeedPassword
        );
        // Wrong password: one clear error.
        let wrong = Key::password(b"wrong horse".to_vec());
        let o = OpenOptions {
            key: Some(&wrong),
            extra: Vec::new(),
        };
        let e = Archive::open(&paths[0], &o).unwrap_err();
        assert_eq!(e.kind, ErrorKind::WrongPassword, "{e}");
        // Right password.
        let right = Key::password(b"correct horse".to_vec());
        let o = OpenOptions {
            key: Some(&right),
            extra: Vec::new(),
        };
        let a = Archive::open(&paths[0], &o).unwrap();
        assert!(!a.info().locked);
        let mut v = a.view(Some(2), Target::Partition(1, 1)).unwrap();
        assert_eq!(read_all(&mut v).unwrap(), v2, "alg {alg}");
        assert!(v.check(true, &mut |_, _| true).failed.is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }
}

/// Deterministic hostile inputs: flipped bytes, truncation, garbage
/// headers. Nothing may panic or hang; reads either succeed or fail.
#[test]
fn tibx_hostile_inputs_do_not_panic() {
    let d = tmp("fuzz");
    let (t, _v1, _v2) = build(None);
    let paths = t.write(&d, "Fz", &Layout::default());
    let orig = std::fs::read(&paths[0]).unwrap();
    let mut x = 0x1234_5678u32;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    for round in 0..300 {
        let mut b = orig.clone();
        let flips = 1 + rnd() % 8;
        // Mostly into the header pages (where the trees live).
        for _ in 0..flips {
            let at = if round % 3 == 0 {
                rnd() as usize % b.len()
            } else {
                rnd() as usize % (8 * 4096)
            };
            b[at] = rnd() as u8;
        }
        // Half the time, keep page checksums right so the parsers see the
        // garbage.
        if round % 2 == 0 {
            for p in b.chunks_mut(4096) {
                if p.len() == 4096 && p[0] == 0x41 {
                    testkit::reseal(p);
                }
            }
        }
        if round % 10 == 9 {
            let cut = rnd() as usize % b.len();
            b.truncate(cut);
        }
        std::fs::write(&paths[0], &b).unwrap();
        if let Ok(a) = Archive::open(&paths[0], &opts()) {
            let _ = a.verify(&mut |_, _| true);
            for ver in [None, Some(1), Some(2)] {
                for tg in [Target::Auto, Target::Partition(1, 1)] {
                    if let Ok(mut v) = a.view(ver, tg) {
                        let _ = v.check(true, &mut |_, _| true);
                        let mut sink = std::io::sink();
                        let _ = v.copy_to(&mut sink, &mut |_, _| true);
                    }
                }
            }
        }
    }
    std::fs::remove_dir_all(&d).unwrap();
}

// ---------------------------------------------------------------- .tib

fn tib_chain(d: &Path) -> (Vec<PathBuf>, Tb) {
    let mut tb = Tb::default();
    let big = testkit::pattern(20_000, 7);
    let s1 = tb.slice(
        d,
        "Files",
        1,
        &[
            testkit::folder("N:", 0x83),
            testkit::folder("N:/docs", 0x80),
            testkit::file("N:/docs/a.txt", b"hello acronis".to_vec()),
            testkit::file("N:/docs/big.bin", big),
            testkit::file("N:/empty", Vec::new()),
            testkit::file("N:/gone.txt", b"to be removed".to_vec()),
            testkit::TibEntry {
                link: Some("N:\\docs".into()),
                ..testkit::folder("N:/link", 0x96)
            },
        ],
        &[],
    );
    let s2 = tb.slice(
        d,
        "Files",
        2,
        &[
            testkit::file("N:/docs/a.txt", b"hello again, acronis".to_vec()),
            testkit::file("N:/new.txt", b"new in version 2".to_vec()),
        ],
        &["N:/gone.txt"],
    );
    (vec![s1, s2], tb)
}

fn content(a: &tib::Archive, v: Option<u32>, path: &str) -> Option<Vec<u8>> {
    let (es, _) = a.entries(v).unwrap();
    let e = es.iter().find(|e| e.path == path)?;
    let (data, r) = a.read_to_vec(e).unwrap();
    assert!(r.damaged.is_empty() && r.verified, "{path}: {r:?}");
    Some(data)
}

#[test]
fn tib_full_and_incremental() {
    let d = tmp("tib");
    let (paths, _) = tib_chain(&d);
    // Opening either file finds the whole chain.
    let a = tib::Archive::open(&paths[1]).unwrap();
    assert_eq!(a.slices.len(), 2);
    assert_eq!(a.slices[0].encryption.as_deref(), Some("none"));
    assert_eq!(a.slices[0].product.as_deref(), Some("Synthetic 1.0.7"));
    assert!(
        a.slices.iter().all(|s| s.problem.is_none()),
        "{:?}",
        a.slices
    );
    let (v1, _) = a.entries(Some(1)).unwrap();
    assert_eq!(v1.len(), 7);
    let link = v1.iter().find(|e| e.path == "N:/link").unwrap();
    assert_eq!(link.kind, tib::EntryKind::Junction);
    assert_eq!(link.link.as_deref(), Some("N:\\docs"));
    assert_eq!(
        content(&a, Some(1), "N:/docs/a.txt").unwrap(),
        b"hello acronis"
    );
    assert_eq!(
        content(&a, Some(1), "N:/docs/big.bin").unwrap(),
        testkit::pattern(20_000, 7)
    );
    assert_eq!(content(&a, Some(1), "N:/empty").unwrap(), b"");
    assert_eq!(
        content(&a, None, "N:/docs/a.txt").unwrap(),
        b"hello again, acronis"
    );
    assert_eq!(
        content(&a, Some(2), "N:/new.txt").unwrap(),
        b"new in version 2"
    );
    // Unchanged in version 2: read from the first slice.
    assert_eq!(
        content(&a, Some(2), "N:/docs/big.bin").unwrap(),
        testkit::pattern(20_000, 7)
    );
    assert!(content(&a, Some(2), "N:/gone.txt").is_none());
    let (v2, _) = a.entries(Some(2)).unwrap();
    assert!(v2.iter().find(|e| e.path == "N:/new.txt").unwrap().changed);
    assert!(
        !v2.iter()
            .find(|e| e.path == "N:/docs/big.bin")
            .unwrap()
            .changed
    );
    assert_eq!(a.entries(Some(5)).unwrap_err().kind, ErrorKind::Usage);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn tib_damage_is_reported_per_block() {
    let d = tmp("tibdmg");
    let (paths, tb) = tib_chain(&d);
    // big.bin is blocks 2..=6 of slice 1 (a.txt is block 1); damage its
    // third block.
    let off = tb.blocks[3];
    flip(&paths[0], 32 + off + 6);
    let a = tib::Archive::open(&paths[0]).unwrap();
    let (es, _) = a.entries(Some(2)).unwrap();
    let e = es.iter().find(|e| e.path == "N:/docs/big.bin").unwrap();
    let (data, r) = a.read_to_vec(e).unwrap();
    assert!(!r.verified);
    assert_eq!(r.damaged, vec![(8192, 12288)]);
    let want = testkit::pattern(20_000, 7);
    assert_eq!(data[..8192], want[..8192]);
    assert!(data[8192..12288].iter().all(|&b| b == 0));
    assert_eq!(data[12288..], want[12288..]);
    // Other files are fine.
    assert_eq!(
        content(&a, Some(1), "N:/docs/a.txt").unwrap(),
        b"hello acronis"
    );
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn tib_damaged_listing_falls_back_to_scanning() {
    let d = tmp("tibscan");
    let mut tb = Tb::default();
    let p = tb.slice(
        &d,
        "Scan",
        1,
        &[
            testkit::folder("N:", 0x83),
            testkit::file("N:/x.bin", testkit::pattern(9000, 3)),
            testkit::file("N:/y.txt", b"why".to_vec()),
        ],
        &[],
    );
    // Damage the listing record (just before the trailer: record 103 then
    // the end record 104 and 20 trailer bytes).
    let len = std::fs::metadata(&p).unwrap().len();
    flip(&p, len - 48 - 20 - 1 - 30);
    let a = tib::Archive::open(&p).unwrap();
    let (es, notes) = a.entries(None).unwrap();
    assert!(notes.iter().any(|n| n.contains("scanning")), "{notes:?}");
    let mut got: Vec<Vec<u8>> = es
        .iter()
        .map(|e| {
            assert!(e.path.starts_with("_unnamed/"));
            a.read_to_vec(e).unwrap().0
        })
        .collect();
    got.sort();
    let mut want = vec![b"why".to_vec(), testkit::pattern(9000, 3)];
    want.sort();
    assert_eq!(got, want);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn tib_missing_slice_and_encrypted_are_explained() {
    let d = tmp("tibmiss");
    let (paths, _) = tib_chain(&d);
    std::fs::remove_file(&paths[0]).unwrap();
    let a = tib::Archive::open(&paths[1]).unwrap();
    assert!(
        a.notes.iter().any(|n| n.contains("slice 1 is missing")),
        "{:?}",
        a.notes
    );
    assert!(a.entries(Some(2)).is_err());
    std::fs::remove_dir_all(&d).unwrap();
    let d = tmp("tibenc");
    let mut tb = Tb {
        encryption: "aes256".into(),
        ..Tb::default()
    };
    let p = tb.slice(&d, "Enc", 1, &[testkit::file("N:/a", b"a".to_vec())], &[]);
    let e = tib::Archive::open(&p).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unsupported, "{e}");
    assert!(e.msg.contains("encrypted"));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn tib_hostile_inputs_do_not_panic() {
    let d = tmp("tibfuzz");
    let (paths, _) = tib_chain(&d);
    let origs: Vec<Vec<u8>> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
    let mut x = 0x0BAD_F00Du32;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    for round in 0..300 {
        let k = round % 2;
        let mut b = origs[k].clone();
        for _ in 0..1 + rnd() % 6 {
            let at = rnd() as usize % b.len();
            b[at] = rnd() as u8;
        }
        if round % 7 == 6 {
            let cut = rnd() as usize % b.len();
            b.truncate(cut);
        }
        std::fs::write(&paths[k], &b).unwrap();
        if let Ok(a) = tib::Archive::open(&paths[0]) {
            for v in [None, Some(1), Some(2)] {
                if let Ok((es, _)) = a.entries(v) {
                    for e in es.iter().take(20) {
                        let _ = a.read_file(e, &mut |_, _| Ok(()));
                    }
                }
            }
        }
        std::fs::write(&paths[k], &origs[k]).unwrap();
    }
    std::fs::remove_dir_all(&d).unwrap();
}

// ------------------------------------------------- real backups (optional)

/// The sample folder, or `None` (and a "skipped" note) when unset.
fn samples(test: &str) -> Option<PathBuf> {
    match std::env::var_os("DS_ACRONIS_SAMPLES") {
        Some(p) if Path::new(&p).is_dir() => Some(PathBuf::from(p)),
        _ => {
            eprintln!("{test}: skipped (set DS_ACRONIS_SAMPLES to a folder of real backups)");
            None
        }
    }
}

pub(crate) fn find(root: &Path, name: &str) -> Option<PathBuf> {
    let rd = std::fs::read_dir(root).ok()?;
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find(&p, name) {
                return Some(f);
            }
        } else if p.file_name().and_then(|n| n.to_str()) == Some(name) {
            return Some(p);
        }
    }
    None
}

/// `(volume, path with '/', size, sha256 hex)` of a manifest.
fn manifest(root: &Path, name: &str) -> Vec<(String, String, u64, String)> {
    let p = find(root, name).unwrap_or_else(|| panic!("{name} not in the samples"));
    let text = std::fs::read_to_string(p).unwrap();
    let mut lines = text.lines();
    let head: Vec<&str> = lines.next().unwrap().split('\t').collect();
    let col = |n: &str| head.iter().position(|h| *h == n).unwrap();
    let (cv, cp, cs, ch, ck) = (
        col("volume"),
        col("path"),
        col("size"),
        col("sha256"),
        col("kind"),
    );
    lines
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            (f.get(ck) == Some(&"file")).then(|| {
                (
                    f[cv].to_string(),
                    f[cp].replace('\\', "/").trim_start_matches('/').to_string(),
                    f[cs].parse().unwrap(),
                    f[ch].to_ascii_lowercase(),
                )
            })
        })
        .collect()
}

fn sha256(b: &[u8]) -> String {
    use sha2::Digest;
    crate::util::hex(&sha2::Sha256::digest(b))
}

#[test]
fn sample_tib_files_match_the_manifest() {
    let Some(root) = samples("sample_tib_files_match_the_manifest") else {
        return;
    };
    let Some(p) = find(&root, "run03-files-folder_full_b1_s1_v1.tib") else {
        eprintln!("sample_tib_files_match_the_manifest: skipped (run03 not in the samples)");
        return;
    };
    let m = manifest(&root, "manifest-initial.tsv");
    let a = tib::Archive::open(&p).unwrap();
    let (es, notes) = a.entries(None).unwrap();
    assert!(notes.is_empty(), "{notes:?}");
    let mut checked = 0;
    for e in es.iter().filter(|e| e.kind == tib::EntryKind::File) {
        let rel = e.path.split_once(":/").map(|x| x.1).unwrap_or(&e.path);
        let Some(want) = m.iter().find(|x| x.0 == "ntfs" && x.1 == rel) else {
            continue;
        };
        let (data, r) = a.read_to_vec(e).unwrap();
        assert!(r.verified && r.damaged.is_empty(), "{}: {r:?}", e.path);
        assert_eq!(data.len() as u64, want.2, "{}", e.path);
        assert_eq!(sha256(&data), want.3, "{}", e.path);
        checked += 1;
    }
    assert!(checked > 100, "only {checked} files matched the manifest");
    eprintln!("sample_tib_files_match_the_manifest: {checked} files hash-matched");
}

/// Manifest volume of a partition by its offset on the sample disk.
fn volume_at(offset: Option<u64>) -> Option<&'static str> {
    match offset? {
        16_777_216 => Some("ntfs"),
        4_311_744_512 => Some("fat32"),
        6_459_228_160 => Some("exfat"),
        _ => None,
    }
}

fn sample_password(root: &Path, file: &Path) -> Option<Vec<u8>> {
    let j = std::fs::read(file.parent()?.join("run.json")).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&j).ok()?;
    let _ = root;
    v.get("password")
        .or_else(|| v.get("settings")?.get("password"))
        .and_then(|p| p.as_str())
        .map(|p| p.as_bytes().to_vec())
}

/// Every manifest file of the volume must be found intact in the
/// partition view and hash-match; returns the count.
fn check_partition(
    v: crate::tibx::View,
    want: &[(String, String, u64, String)],
    vol: &str,
    what: &str,
) -> usize {
    use drivesalvage_discfs::{read_entry_data, DiscImage, EntryKind, Status};
    use drivesalvage_diskfs::{analyze_volume, prepare_entry, FsOptions};
    let bad = v.bad().clone();
    let mut di = DiscImage::new(v, 0, bad).unwrap();
    let r = analyze_volume(&mut di, FsOptions::default())
        .unwrap_or_else(|| panic!("{what}: no file system"));
    let mut n = 0;
    for (_, path, size, sha) in want.iter().filter(|w| w.0 == vol) {
        let e = r
            .entries
            .iter()
            .find(|e| e.kind == EntryKind::File && e.path.trim_start_matches('/') == path)
            .unwrap_or_else(|| panic!("{what}: {path} not found"));
        assert!(
            matches!(e.status, Status::Intact),
            "{what}: {path} {:?}",
            e.status
        );
        let mut e = e.clone();
        prepare_entry(&mut di, &mut e).unwrap();
        let data = read_entry_data(&mut di, &e, u64::MAX).unwrap();
        assert_eq!(data.len() as u64, *size, "{what}: {path}");
        assert_eq!(&sha256(&data), sha, "{what}: {path}");
        n += 1;
    }
    n
}

/// `(file, [(version or None for the newest, N: state)])`. T: and X: are
/// in their initial state in every sample.
type States = &'static [(Option<u32>, &'static str)];

const TIBX_SAMPLES: &[(&str, States)] = &[
    ("run01-disk-default.tibx", &[(None, "initial")]),
    ("run02-partition-ntfs.tibx", &[(None, "initial")]),
    ("run04b-compress-normal.tibx", &[(None, "initial")]),
    ("run04c-compress-high.tibx", &[(None, "initial")]),
    ("run04d-compress-max.tibx", &[(None, "initial")]),
    (
        "run05-incremental-chain.tibx",
        &[
            (Some(2), "initial"),
            (Some(3), "after-mutate-1"),
            (Some(4), "after-mutate-2"),
        ],
    ),
    (
        "run06-differential.tibx",
        &[
            (Some(2), "after-mutate-2"),
            (Some(4), "after-mutate-3"),
            (Some(6), "after-mutate-4"),
        ],
    ),
    ("run07-split-700mb.tibx", &[(None, "initial")]),
    ("run07b-split-30mb.tibx", &[(None, "initial")]),
    ("run08a-encrypt-aes256.tibx", &[(None, "initial")]),
    ("run08b-encrypt-aes128.tibx", &[(None, "initial")]),
    ("run08c-encrypt-aes192.tibx", &[(None, "initial")]),
];

#[test]
fn sample_tibx_partitions_match_the_manifests() {
    let Some(root) = samples("sample_tibx_partitions_match_the_manifests") else {
        return;
    };
    let initial = manifest(&root, "manifest-initial.tsv");
    for (file, versions) in TIBX_SAMPLES {
        let Some(p) = find(&root, file) else {
            eprintln!("{file}: skipped (not in the samples)");
            continue;
        };
        let key = sample_password(&root, &p).map(Key::password);
        let o = OpenOptions {
            key: key.as_ref(),
            extra: Vec::new(),
        };
        let a = Archive::open(&p, &o).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert!(!a.info().locked, "{file}");
        let rep = a.verify(&mut |_, _| true).unwrap();
        assert!(rep.ok, "{file}: {rep:?}");
        for &(ver, state) in versions.iter() {
            let n_state = manifest(&root, &format!("manifest-{state}.tsv"));
            let v = a.version(ver).unwrap();
            let id = v.rec.id;
            let mut total = 0;
            let parts: Vec<_> = v
                .disks
                .iter()
                .flat_map(|d| d.partitions.iter().map(move |p| (d.index, p.clone())))
                .collect();
            for (di, part) in parts {
                let Some(vol) = volume_at(part.offset) else {
                    continue;
                };
                let want = if vol == "ntfs" { &n_state } else { &initial };
                let mut view = a.view(Some(id), Target::Partition(di, part.index)).unwrap();
                let c = view.check(true, &mut |_, _| true);
                assert!(c.failed.is_empty(), "{file} v{id} {vol}: {c:?}");
                let what = format!("{file} v{id} {vol}");
                let n = check_partition(view, want, vol, &what);
                total += n;
            }
            assert!(total > 0, "{file} v{id}: nothing checked");
            eprintln!("{file} version {id}: {total} files hash-match manifest-{state}");
        }
        // A disk with its partition table: the whole-disk view puts each
        // partition at its place.
        let v = a.version(None).unwrap();
        let d = &v.disks[0];
        if d.head_bytes >= 34 * 512 {
            let mut disk = a.view(None, Target::Auto).unwrap();
            assert!(disk.size() >= 8 << 30, "{file}");
            for p in &d.partitions {
                let (Some(off), true) = (p.offset, p.bytes > 0) else {
                    continue;
                };
                let mut pv = a.view(None, Target::Partition(d.index, p.index)).unwrap();
                let mut x = vec![0u8; 1 << 20];
                let mut y = vec![0u8; 1 << 20];
                pv.read_exact(&mut x).unwrap();
                disk.seek(SeekFrom::Start(off)).unwrap();
                disk.read_exact(&mut y).unwrap();
                assert!(x == y, "{file}: {} differs in the disk view", p.name);
            }
            let mut mbr = [0u8; 1024];
            disk.seek(SeekFrom::Start(0)).unwrap();
            disk.read_exact(&mut mbr).unwrap();
            assert_eq!(&mbr[512..520], b"EFI PART", "{file}");
        }
    }
}

#[test]
fn sample_tibx_wrong_password_and_locked() {
    let Some(root) = samples("sample_tibx_wrong_password_and_locked") else {
        return;
    };
    let Some(p) = find(&root, "run08a-encrypt-aes256.tibx") else {
        eprintln!("sample_tibx_wrong_password_and_locked: skipped (run08a not in the samples)");
        return;
    };
    let a = Archive::open(&p, &opts()).unwrap();
    assert!(a.info().locked);
    assert_eq!(a.info().encryption, "AES-256-CBC");
    let k = Key::password(b"not the password".to_vec());
    let o = OpenOptions {
        key: Some(&k),
        extra: Vec::new(),
    };
    assert_eq!(
        Archive::open(&p, &o).unwrap_err().kind,
        ErrorKind::WrongPassword
    );
}

#[test]
fn sample_tib_chain_matches_the_manifests() {
    let Some(root) = samples("sample_tib_chain_matches_the_manifests") else {
        return;
    };
    let Some(p) = find(&root, "run09a-tib-files-chain_full_b1_s1_v1.tib") else {
        eprintln!("sample_tib_chain_matches_the_manifests: skipped (run09a not in the samples)");
        return;
    };
    let initial = manifest(&root, "manifest-initial.tsv");
    let a = tib::Archive::open(&p).unwrap();
    assert_eq!(a.slices.len(), 2, "{:?}", a.notes);
    for (ver, state) in [(1u32, "after-mutate-4"), (2, "after-mutate-5")] {
        let n = manifest(&root, &format!("manifest-{state}.tsv"));
        let (es, notes) = a.entries(Some(ver)).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        let mut checked = 0;
        for (drive, vol, m) in [("N", "ntfs", &n), ("T", "fat32", &initial)] {
            for (_, path, size, sha) in m.iter().filter(|w| w.0 == vol) {
                let full = format!("{drive}:/{path}");
                let e = es
                    .iter()
                    .find(|e| e.path == full)
                    .unwrap_or_else(|| panic!("version {ver}: {full} not listed"));
                let (data, r) = a.read_to_vec(e).unwrap();
                assert!(r.verified && r.damaged.is_empty(), "{full}: {r:?}");
                assert_eq!(data.len() as u64, *size, "{full}");
                assert_eq!(&sha256(&data), sha, "version {ver}: {full}");
                checked += 1;
            }
        }
        eprintln!("run09a version {ver}: {checked} files hash-match");
    }
    if let Some(p) = find(&root, "run09b-tib-files-aes256_full_b1_s1_v1.tib") {
        let e = tib::Archive::open(&p).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Unsupported, "{e}");
    }
}
