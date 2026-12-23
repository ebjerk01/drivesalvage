// SPDX-License-Identifier: GPL-3.0-or-later
//! Pool-level tests on a small pool generated here: labels, uberblock, MOS,
//! a dataset with files (direct, indirect, sparse, symlink), ditto copies,
//! damage, missing labels and fuzzed metadata. The real-pool comparisons
//! (RAID-Z, mirrors, every compression and checksum, volumes) are in
//! `tests/oracle.rs`.

use std::collections::BTreeMap;

use drivesalvage_discfs::{BadRanges, ByteRange, EntryKind};

use crate::blkptr::{encode, Dva, LABEL_START};
use crate::checksum::{fletcher4, seal_embedded};
use crate::extract::{extract, ExtractOptions};
use crate::label::{label_offsets, LABEL_SIZE, NVLIST_OFF, RING_OFF};
use crate::nvlist::{pack, NvList, Value};
use crate::vdev::{MemSource, Source};
use crate::zpl::{self, FileStatus, Fs, ListOptions};
use crate::{dsl, OpenOptions, Pool};

const TXG: u64 = 10;
const SIZE: usize = 16 << 20;

struct Builder {
    img: Vec<u8>,
    next: u64,
    /// DVA offset of every data block written, by a name for damage tests.
    marks: BTreeMap<String, u64>,
}

fn zbp() -> [u8; 128] {
    [0; 128]
}

impl Builder {
    fn new() -> Self {
        Builder {
            img: vec![0; SIZE],
            next: 0,
            marks: BTreeMap::new(),
        }
    }

    fn alloc(&mut self, len: u64) -> u64 {
        let at = self.next;
        self.next += len;
        at
    }

    /// Write `data` (padded to 512) uncompressed with fletcher4; `ditto`
    /// writes a second copy.
    fn put(&mut self, data: &[u8], typ: u8, level: u8, ditto: bool) -> [u8; 128] {
        let mut d = data.to_vec();
        d.resize(data.len().div_ceil(512).max(1) * 512, 0);
        let len = d.len() as u64;
        let mut dvas = Vec::new();
        for _ in 0..if ditto { 2 } else { 1 } {
            let at = self.alloc(len);
            let p = (LABEL_START + at) as usize;
            self.img[p..p + d.len()].copy_from_slice(&d);
            dvas.push(Dva {
                vdev: 0,
                gang: false,
                asize: len,
                offset: at,
            });
        }
        encode(
            &dvas,
            len,
            len,
            2,
            7,
            typ,
            level,
            TXG,
            1,
            fletcher4(&d, true),
        )
    }

    fn mark(&mut self, name: &str, bp: &[u8; 128]) {
        let w1 = u64::from_le_bytes(bp[8..16].try_into().unwrap());
        self.marks.insert(name.into(), (w1 << 9) + LABEL_START);
    }
}

#[allow(clippy::too_many_arguments)]
fn dnode(
    typ: u8,
    bonustype: u8,
    bonus: &[u8],
    bps: &[[u8; 128]],
    blksz: u64,
    maxblkid: u64,
    nlevels: u8,
    indshift: u8,
) -> [u8; 512] {
    let mut d = [0u8; 512];
    d[0] = typ;
    d[1] = indshift;
    d[2] = nlevels;
    d[3] = bps.len().max(1) as u8;
    d[4] = bonustype;
    d[8..10].copy_from_slice(&((blksz >> 9) as u16).to_le_bytes());
    d[10..12].copy_from_slice(&(bonus.len() as u16).to_le_bytes());
    d[16..24].copy_from_slice(&maxblkid.to_le_bytes());
    for (i, bp) in bps.iter().enumerate() {
        d[64 + i * 128..64 + (i + 1) * 128].copy_from_slice(bp);
    }
    let b = 64 + 128 * bps.len().max(1);
    d[b..b + bonus.len()].copy_from_slice(bonus);
    d
}

fn mzap(entries: &[(&str, u64)]) -> Vec<u8> {
    let mut b = vec![0u8; 512.max((entries.len() + 1) * 64).next_power_of_two()];
    b[..8].copy_from_slice(&((1u64 << 63) + 3).to_le_bytes());
    for (i, (n, v)) in entries.iter().enumerate() {
        let e = (i + 1) * 64;
        b[e..e + 8].copy_from_slice(&v.to_le_bytes());
        b[e + 14..e + 14 + n.len()].copy_from_slice(n.as_bytes());
    }
    b
}

fn znode(mode: u64, size: u64, tail: &[u8]) -> Vec<u8> {
    let mut z = vec![0u8; 264];
    z[16..24].copy_from_slice(&1_234_567_890u64.to_le_bytes());
    z[72..80].copy_from_slice(&mode.to_le_bytes());
    z[80..88].copy_from_slice(&size.to_le_bytes());
    z[96..104].copy_from_slice(&1u64.to_le_bytes());
    z.extend_from_slice(tail);
    z
}

fn objset(meta: [u8; 512], os_type: u64) -> Vec<u8> {
    let mut o = vec![0u8; 1024];
    o[..512].copy_from_slice(&meta);
    o[704..712].copy_from_slice(&os_type.to_le_bytes());
    o
}

fn dnode_block(objs: &[(u64, [u8; 512])]) -> Vec<u8> {
    let mut blk = vec![0u8; 16384];
    for (n, d) in objs {
        let at = *n as usize * 512;
        blk[at..at + 512].copy_from_slice(d);
    }
    blk
}

/// The file contents the pool holds.
fn big_data() -> Vec<u8> {
    (0..3 * 4096 - 100).map(|i| (i * 7 % 251) as u8).collect()
}

fn deep_data() -> Vec<u8> {
    let mut v = vec![0u8; 1536];
    for (i, x) in v[512..1024].iter_mut().enumerate() {
        *x = b'a' + (i % 26) as u8;
    }
    v
}

/// Build the pool image.
fn build() -> Builder {
    let mut b = Builder::new();
    // ZPL data.
    let hello = b.put(b"hello, world\n", 19, 0, false);
    b.mark("hello", &hello);
    let bd = big_data();
    let l0: Vec<[u8; 128]> = bd
        .chunks(4096)
        .map(|c| {
            let mut c = c.to_vec();
            c.resize(4096, 0);
            c
        })
        .enumerate()
        .map(|(i, c)| {
            let bp = b.put(&c, 19, 0, false);
            b.mark(&format!("big{i}"), &bp);
            bp
        })
        .collect();
    let mut ind = vec![0u8; 4096];
    for (i, bp) in l0.iter().enumerate() {
        ind[i * 128..(i + 1) * 128].copy_from_slice(bp);
    }
    let ind_bp = b.put(&ind, 19, 1, true);
    let deep_mid = b.put(&deep_data()[512..1024], 19, 0, false);
    // A sparse file: hole, data, hole under a 1 KiB indirect block.
    let mut ind2 = vec![0u8; 1024];
    ind2[128..256].copy_from_slice(&deep_mid);
    let deep_ind = b.put(&ind2, 19, 1, false);
    let root_zap = b.put(
        &mzap(&[
            ("hello.txt", 8 << 60 | 5),
            ("big.bin", 8 << 60 | 6),
            ("sub", 4 << 60 | 7),
            ("link", 10 << 60 | 9),
        ]),
        20,
        0,
        true,
    );
    let sub_zap = b.put(&mzap(&[("deep.txt", 8 << 60 | 8)]), 20, 0, true);
    let master = b.put(&mzap(&[("ROOT", 4), ("VERSION", 4)]), 21, 0, true);
    let zdn = dnode_block(&[
        (1, dnode(21, 0, &[], &[master], 512, 0, 1, 14)),
        (
            4,
            dnode(20, 17, &znode(0o40755, 4, &[]), &[root_zap], 512, 0, 1, 14),
        ),
        (
            5,
            dnode(19, 17, &znode(0o100644, 13, &[]), &[hello], 512, 0, 1, 14),
        ),
        (
            6,
            dnode(
                19,
                17,
                &znode(0o100600, bd.len() as u64, &[]),
                &[ind_bp],
                4096,
                2,
                2,
                12,
            ),
        ),
        (
            7,
            dnode(20, 17, &znode(0o40700, 1, &[]), &[sub_zap], 512, 0, 1, 14),
        ),
        (
            8,
            dnode(
                19,
                17,
                &znode(0o100644, 1536, &[]),
                &[deep_ind],
                512,
                2,
                2,
                10,
            ),
        ),
        (
            9,
            dnode(
                19,
                17,
                &znode(0o120777, 6, b"target"),
                &[zbp()],
                512,
                0,
                1,
                14,
            ),
        ),
    ]);
    let zdn_bp = b.put(&zdn, 10, 0, true);
    let zpl_os = b.put(
        &objset(
            dnode(10, 0, &[], &[zdn_bp, zbp(), zbp()], 16384, 0, 1, 14),
            2,
        ),
        11,
        0,
        true,
    );
    // MOS.
    let objdir = b.put(&mzap(&[("root_dataset", 2)]), 1, 0, true);
    let mut dir = vec![0u8; 256];
    dir[8..16].copy_from_slice(&3u64.to_le_bytes());
    let mut ds = vec![0u8; 320];
    ds[48..56].copy_from_slice(&1_700_000_000u64.to_le_bytes());
    ds[56..64].copy_from_slice(&5u64.to_le_bytes());
    ds[128..256].copy_from_slice(&zpl_os);
    let mdn = dnode_block(&[
        (1, dnode(1, 0, &[], &[objdir], 512, 0, 1, 14)),
        (2, dnode(12, 12, &dir, &[zbp()], 512, 0, 1, 14)),
        (3, dnode(16, 16, &ds, &[zbp()], 512, 0, 1, 14)),
    ]);
    let mdn_bp = b.put(&mdn, 10, 0, true);
    let mos = b.put(
        &objset(
            dnode(10, 0, &[], &[mdn_bp, zbp(), zbp()], 16384, 0, 1, 14),
            1,
        ),
        11,
        0,
        true,
    );
    // Labels.
    let tree = NvList {
        pairs: vec![
            ("type".into(), Value::Str("disk".into())),
            ("id".into(), Value::U64(0)),
            ("guid".into(), Value::U64(222)),
            ("ashift".into(), Value::U64(9)),
            (
                "asize".into(),
                Value::U64(SIZE as u64 - LABEL_START - 2 * LABEL_SIZE),
            ),
        ],
    };
    let cfg = NvList {
        pairs: vec![
            ("version".into(), Value::U64(5000)),
            ("name".into(), Value::Str("synth".into())),
            ("state".into(), Value::U64(1)),
            ("txg".into(), Value::U64(TXG)),
            ("pool_guid".into(), Value::U64(111)),
            ("top_guid".into(), Value::U64(222)),
            ("guid".into(), Value::U64(222)),
            ("vdev_children".into(), Value::U64(1)),
            ("vdev_tree".into(), Value::List(tree)),
        ],
    };
    let packed = pack(&cfg);
    for off in label_offsets(SIZE as u64) {
        let nv = (off + NVLIST_OFF) as usize;
        let mut area = vec![0u8; 112 << 10];
        area[..packed.len()].copy_from_slice(&packed);
        seal_embedded(&mut area, [off + NVLIST_OFF, 0, 0, 0]);
        b.img[nv..nv + area.len()].copy_from_slice(&area);
        let slot = (TXG % 128) as usize;
        let at = off + RING_OFF + slot as u64 * 1024;
        let mut ub = vec![0u8; 1024];
        ub[..8].copy_from_slice(&0x00ba_b10cu64.to_le_bytes());
        ub[8..16].copy_from_slice(&5000u64.to_le_bytes());
        ub[16..24].copy_from_slice(&TXG.to_le_bytes());
        ub[24..32].copy_from_slice(&333u64.to_le_bytes());
        ub[32..40].copy_from_slice(&1_700_000_100u64.to_le_bytes());
        ub[40..168].copy_from_slice(&mos);
        seal_embedded(&mut ub, [at, 0, 0, 0]);
        b.img[at as usize..at as usize + 1024].copy_from_slice(&ub);
    }
    b
}

fn open(img: Vec<u8>, bad: BadRanges) -> Pool {
    let src: Box<dyn Source> = Box::new(MemSource { data: img, bad });
    let mut p = Pool::open(vec![("synth.img".into(), src)], &OpenOptions::default()).unwrap();
    p.select(None).unwrap();
    p
}

fn open_fs(p: &mut Pool) -> Fs {
    let mos = p.mos().unwrap();
    let (sets, issues) = dsl::datasets(p, &mos, "synth");
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0].name, "synth");
    assert_eq!(sets[0].kind, "filesystem");
    let os = p.objset(sets[0].bp.as_ref().unwrap()).unwrap();
    Fs::open(p, os, "synth").unwrap()
}

fn listing(p: &mut Pool, fs: &Fs) -> zpl::Listing {
    zpl::list(
        p,
        fs,
        &ListOptions {
            verify: true,
            ..Default::default()
        },
        &mut |_, _, _| true,
    )
    .unwrap()
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ds-zfs-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn volume_reads_with_holes_and_reports_damage() {
    let mut b = build();
    let d0 = vec![0x11u8; 1024];
    let d2 = vec![0x22u8; 1024];
    let bp0 = b.put(&d0, 23, 0, false);
    let bp2 = b.put(&d2, 23, 0, false);
    b.mark("vol2", &bp2);
    let props = b.put(&mzap(&[("size", 4096)]), 24, 0, true);
    let vdn = dnode_block(&[
        (1, dnode(23, 0, &[], &[bp0, zbp(), bp2], 1024, 2, 1, 14)),
        (2, dnode(24, 0, &[], &[props], 512, 0, 1, 14)),
    ]);
    let vdn_bp = b.put(&vdn, 10, 0, true);
    let os_bp = b.put(
        &objset(
            dnode(10, 0, &[], &[vdn_bp, zbp(), zbp()], 16384, 0, 1, 14),
            3,
        ),
        11,
        0,
        true,
    );
    let os_bp = crate::blkptr::BlkPtr::parse(&os_bp, true);
    let mut want = d0.clone();
    want.extend_from_slice(&[0; 1024]);
    want.extend_from_slice(&d2);
    want.extend_from_slice(&[0; 1024]);
    let read = |p: &mut Pool| {
        let os = p.objset(&os_bp).unwrap();
        let vol = crate::zvol::Volume::open(p, os, "synth/vol").unwrap();
        assert_eq!((vol.size, vol.block_size), (4096, 1024));
        let mut buf = vec![0u8; 4096];
        let st = vol
            .read(p, &mut |off, d| {
                buf[off as usize..off as usize + d.len()].copy_from_slice(d);
                Ok(())
            })
            .unwrap();
        (st, buf)
    };
    let mut p = open(b.img.clone(), BadRanges::new());
    let (st, buf) = read(&mut p);
    assert_eq!(st, FileStatus::Intact);
    assert_eq!(buf, want);
    // A file system is not a volume.
    let mos = p.mos().unwrap();
    assert!(crate::zvol::Volume::open(&mut p, mos, "synth").is_err());
    // The second data block unrescued: reported, the rest still read.
    let at = b.marks["vol2"];
    let mut p = open(
        b.img.clone(),
        BadRanges::from_ranges(vec![ByteRange::new(at, at + 512)]),
    );
    let (st, buf) = read(&mut p);
    let FileStatus::Damaged {
        bad_byte_ranges, ..
    } = st
    else {
        panic!("{st:?}");
    };
    assert_eq!(bad_byte_ranges, vec![ByteRange::new(2048, 3072)]);
    assert_eq!(buf[..1024], want[..1024]);
    assert!(buf[2048..3072].iter().all(|&x| x == 0));
}

#[test]
fn whole_pool_reads_and_extracts() {
    let b = build();
    let mut p = open(b.img, BadRanges::new());
    assert_eq!(p.name, "synth");
    assert_eq!(p.active.as_ref().unwrap().txg, TXG);
    assert_eq!(p.members[0].labels.len(), 4);
    assert!(p.members[0].labels.iter().all(|l| l.config_checksum_ok));
    let fs = open_fs(&mut p);
    let l = listing(&mut p, &fs);
    let paths: Vec<&str> = l.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        paths,
        ["/big.bin", "/hello.txt", "/link", "/sub", "/sub/deep.txt"]
    );
    assert_eq!(l.totals.files, 3);
    assert_eq!(l.totals.intact_files, 3);
    let link = l.entries.iter().find(|e| e.path == "/link").unwrap();
    assert_eq!(link.kind, EntryKind::Symlink);
    assert_eq!(link.target.as_deref(), Some("target"));
    let hello = l.entries.iter().find(|e| e.path == "/hello.txt").unwrap();
    assert_eq!(hello.mtime.as_deref(), Some("2009-02-13T23:31:30Z"));
    let out = tmpdir("extract");
    let r = extract(
        &mut p,
        &fs,
        &l.entries,
        &out,
        &ExtractOptions::default(),
        &mut |_, _, _| true,
    )
    .unwrap();
    assert_eq!(r.written.len(), 3);
    assert_eq!(
        std::fs::read(out.join("hello.txt")).unwrap(),
        b"hello, world\n"
    );
    assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), big_data());
    assert_eq!(
        std::fs::read(out.join("sub/deep.txt")).unwrap(),
        deep_data()
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_link(out.join("link")).unwrap().to_str(),
        Some("target")
    );
    // Never overwrites.
    let again = extract(
        &mut p,
        &fs,
        &l.entries,
        &out,
        &ExtractOptions::default(),
        &mut |_, _, _| true,
    )
    .unwrap();
    assert!(again.written.is_empty());
    assert!(again
        .skipped
        .iter()
        .any(|s| s.reason.contains("already exists")));
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn damaged_block_is_reported_and_zero_filled() {
    let b = build();
    let mut img = b.img.clone();
    let at = b.marks["big1"] as usize;
    img[at + 10] ^= 0xff;
    let mut p = open(img, BadRanges::new());
    let fs = open_fs(&mut p);
    let l = listing(&mut p, &fs);
    let big = l.entries.iter().find(|e| e.path == "/big.bin").unwrap();
    match &big.status {
        FileStatus::Damaged {
            bad_byte_ranges,
            bad_bytes,
            ..
        } => {
            assert_eq!(bad_byte_ranges, &[ByteRange::new(4096, 8192)]);
            assert_eq!(*bad_bytes, 4096);
        }
        s => panic!("{s:?}"),
    }
    assert_eq!(l.totals.damaged_files, 1);
    let out = tmpdir("damaged");
    let r = extract(
        &mut p,
        &fs,
        &l.entries,
        &out,
        &ExtractOptions::default(),
        &mut |_, _, _| true,
    )
    .unwrap();
    assert!(r.skipped.iter().any(|s| s.path == "/big.bin"));
    assert!(!out.join("big.bin").exists());
    let r = extract(
        &mut p,
        &fs,
        &l.entries,
        &out,
        &ExtractOptions {
            include_damaged: true,
            force: true,
        },
        &mut |_, _, _| true,
    )
    .unwrap();
    assert_eq!(r.damaged_written, 1);
    let got = std::fs::read(out.join("big.bin")).unwrap();
    let mut want = big_data();
    want[4096..8192].fill(0);
    assert_eq!(got, want);
    assert!(out.join("big.bin.damage.json").exists());
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn unrescued_bytes_are_never_data_and_ditto_copies_help() {
    let b = build();
    // hello.txt's only copy is unrescued: damaged; metadata has two copies.
    let at = b.marks["hello"];
    let mut bad = BadRanges::new();
    bad.add(ByteRange::new(at, at + 512));
    let mut p = open(b.img.clone(), bad);
    let fs = open_fs(&mut p);
    let l = listing(&mut p, &fs);
    let hello = l.entries.iter().find(|e| e.path == "/hello.txt").unwrap();
    assert!(
        matches!(hello.status, FileStatus::Damaged { bad_bytes: 13, .. }),
        "{:?}",
        hello.status
    );
    // Smash the first copy of every ditto block: the second copy serves.
    let mut img = b.img.clone();
    let q = open(b.img.clone(), BadRanges::new());
    let mos_bp = q.active.as_ref().unwrap().rootbp.clone();
    let first = (mos_bp.dva[0].offset + LABEL_START) as usize;
    img[first..first + 512].fill(0x55);
    let mut p = open(img, BadRanges::new());
    let fs = open_fs(&mut p);
    let l = listing(&mut p, &fs);
    assert_eq!(l.totals.intact_files, 3);
    assert!(p.devs.stats.repaired >= 1);
}

#[test]
fn labels_zero_and_one_lost() {
    let mut img = build().img;
    img[..2 * LABEL_SIZE as usize].fill(0);
    let mut p = open(img, BadRanges::new());
    assert!(p.members[0].labels[0].config.is_none());
    let fs = open_fs(&mut p);
    assert_eq!(listing(&mut p, &fs).totals.intact_files, 3);
}

#[test]
fn fuzzed_metadata_never_panics() {
    let b = build();
    let meta_end = (LABEL_START + b.next) as usize;
    let mut seed = 0x5eed_u64;
    for round in 0..150 {
        let mut img = b.img.clone();
        for _ in 0..1 + round % 16 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            // Mostly the block area, sometimes the labels.
            let pos = if seed >> 60 == 0 {
                (seed >> 20) as usize % (4 * LABEL_SIZE as usize)
            } else {
                LABEL_START as usize + (seed >> 20) as usize % (meta_end - LABEL_START as usize)
            };
            img[pos] = (seed >> 8) as u8;
        }
        let src: Box<dyn Source> = Box::new(MemSource::new(img));
        let Ok(mut p) = Pool::open(vec![("f".into(), src)], &OpenOptions::default()) else {
            continue;
        };
        if p.select(None).is_err() {
            continue;
        }
        let Ok(mos) = p.mos() else { continue };
        let (sets, _) = dsl::datasets(&mut p, &mos, "synth");
        for d in sets {
            let Some(bp) = d.bp else { continue };
            let Ok(os) = p.objset(&bp) else { continue };
            let Ok(fs) = Fs::open(&mut p, os, "x") else {
                continue;
            };
            let _ = zpl::list(
                &mut p,
                &fs,
                &ListOptions {
                    verify: true,
                    deleted: true,
                    ..Default::default()
                },
                &mut |_, _, _| true,
            );
        }
    }
}

#[test]
fn carving_finds_the_object_sets() {
    let b = build();
    let src: Box<dyn Source> = Box::new(MemSource::new(b.img));
    let mut p = Pool::open(vec![("f".into(), src)], &OpenOptions::default()).unwrap();
    let found = crate::scan::scan(&mut p, 512, &mut |_, _| true).unwrap();
    let kinds: Vec<&str> = found.iter().map(|f| f.kind.as_str()).collect();
    assert!(
        kinds.contains(&"meta") && kinds.contains(&"filesystem"),
        "{kinds:?}"
    );
    assert!(found.iter().all(|f| f.readable));
    let fsf = found.iter().find(|f| f.kind == "filesystem").unwrap();
    let os = crate::scan::objset_at(&mut p, fsf.member, fsf.offset).unwrap();
    let fs = Fs::open(&mut p, os, "carved").unwrap();
    assert_eq!(listing(&mut p, &fs).totals.intact_files, 3);
}
