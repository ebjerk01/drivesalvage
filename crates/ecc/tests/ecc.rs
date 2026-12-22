// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end tests of create / augment / verify / repair with generated data:
//! random and contiguous damage at and beyond capacity, mapfile erasures,
//! truncated images, damaged and hostile ECC files.
//!
//! Provenance: our own tests; generated data only.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use drivesalvage_ecc::{
    augment, create_sidecar, mark_repaired, repair, verify, AugmentOptions, Bitmap, Control,
    CreateOptions, EccSource, Error, ImageSpec, Params, RepairOutput,
};
use drivesalvage_image::Mapfile;

struct Tmp(PathBuf);

impl Tmp {
    fn new(name: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("ds-ecc-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn path(&self, n: &str) -> PathBuf {
        self.0.join(n)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn ctl() -> Control<'static> {
    Control {
        threads: 3,
        ..Control::default()
    }
}

fn opts(roots: u16, bs: u32) -> CreateOptions {
    CreateOptions {
        roots,
        block_size: bs,
        ..CreateOptions::default()
    }
}

fn damage_block(img: &mut [u8], i: u64, b: usize, rng: &mut Rng) {
    let a = i as usize * b;
    let e = (a + b).min(img.len());
    if a < e {
        let at = a + rng.below((e - a) as u64) as usize;
        img[at] ^= 1 + (rng.next() % 255) as u8;
    }
}

/// Repair into a new file; every block reported repaired must equal the
/// original, every other block must be unchanged from the damaged input.
fn check_never_wrong(
    orig: &[u8],
    damaged: &Path,
    out: &Path,
    rep: &drivesalvage_ecc::RepairReport,
    b: usize,
) {
    let got = fs::read(out).unwrap();
    let dmg = fs::read(damaged).unwrap();
    let d = orig.len().div_ceil(b) as u64;
    for i in 0..d {
        let a = i as usize * b;
        let e = (a + b).min(orig.len());
        if rep.repaired.get(i) {
            assert_eq!(
                &got[a..e],
                &orig[a..e],
                "repaired block {i} differs from the original"
            );
        } else if e <= dmg.len() {
            assert_eq!(
                &got[a..e],
                &dmg[a..e],
                "block {i} changed without being repaired"
            );
        }
    }
}

#[test]
fn sidecar_round_trip_and_good_verify() {
    let t = Tmp::new("rt");
    let mut rng = Rng(1);
    for (len, bs, roots) in [
        (300_000usize, 512u32, 16u16),
        (1_000_001, 2048, 32),
        (77_777, 2352, 8),
        (10, 2048, 4),
    ] {
        let img = rng.bytes(len);
        let ip = t.path("img");
        let ep = t.path("img.ecc");
        fs::write(&ip, &img).unwrap();
        let _ = fs::remove_file(&ep);
        let rep = create_sidecar(&ip, &ep, &opts(roots, bs), &ctl()).unwrap();
        assert_eq!(rep.params.data_bytes, len as u64);
        assert_eq!(fs::metadata(&ep).unwrap().len(), rep.ecc_bytes);
        let v = verify(
            &ImageSpec::new(&ip),
            &EccSource::Sidecar(ep.clone()),
            &ctl(),
        )
        .unwrap();
        assert_eq!(v.status, "good", "{len} {bs}");
        assert_eq!(v.digest_actual.as_deref(), Some(v.digest_expected.as_str()));
        assert_eq!(v.data.good, rep.params.data_blocks);
        // The output is never replaced without overwrite.
        let again = create_sidecar(&ip, &ep, &opts(roots, bs), &ctl());
        assert!(matches!(again, Err(Error::Exists(_))));
        // Repairing a good image does nothing.
        let r = repair(
            &ImageSpec::new(&ip),
            &EccSource::Sidecar(ep.clone()),
            &RepairOutput::Collect,
            &ctl(),
        )
        .unwrap();
        assert_eq!(r.status, "nothing-to-do");
    }
}

#[test]
fn partial_last_block_after_full_chunks() {
    // Two scan chunks handled by one worker: the reused buffer must not leak
    // into the last block's padding.
    let t = Tmp::new("partial");
    let mut rng = Rng(3);
    let img = rng.bytes((16 << 20) + 5000);
    let ip = t.path("img");
    let ep = t.path("img.ecc");
    fs::write(&ip, &img).unwrap();
    let one = Control {
        threads: 1,
        ..Control::default()
    };
    create_sidecar(&ip, &ep, &opts(2, 4096), &one).unwrap();
    let v = verify(&ImageSpec::new(&ip), &EccSource::Sidecar(ep), &one).unwrap();
    assert_eq!(v.status, "good");
    assert_eq!(v.data.damaged, 0);
}

#[test]
fn random_damage_within_capacity_is_repaired() {
    let t = Tmp::new("rand");
    let mut rng = Rng(7);
    let b = 512usize;
    let img = rng.bytes(400_000);
    let ip = t.path("img");
    let ep = t.path("img.ecc");
    fs::write(&ip, &img).unwrap();
    let rep = create_sidecar(&ip, &ep, &opts(10, b as u32), &ctl()).unwrap();
    let p = rep.params;
    for trial in 0..6 {
        // Up to m erasures per row, random rows and layers.
        let mut dmg = img.clone();
        let mut per_row = vec![0u16; p.layer_blocks as usize];
        let mut hit = Bitmap::new(p.data_blocks);
        for _ in 0..(p.data_blocks / 3) {
            let i = rng.below(p.data_blocks);
            let r = (i % p.layer_blocks) as usize;
            if hit.get(i) || per_row[r] >= p.parity_layers {
                continue;
            }
            per_row[r] += 1;
            hit.set(i);
            damage_block(&mut dmg, i, b, &mut rng);
        }
        let dp = t.path("dmg");
        fs::write(&dp, &dmg).unwrap();
        let v = verify(
            &ImageSpec::new(&dp),
            &EccSource::Sidecar(ep.clone()),
            &ctl(),
        )
        .unwrap();
        assert_eq!(v.data.damaged, hit.count());
        assert_eq!(v.status, "repairable");
        let out = t.path(&format!("out{trial}"));
        let r = repair(
            &ImageSpec::new(&dp),
            &EccSource::Sidecar(ep.clone()),
            &RepairOutput::NewFile {
                path: out.clone(),
                overwrite: false,
            },
            &ctl(),
        )
        .unwrap();
        assert_eq!(r.status, "repaired");
        assert_eq!(r.digest_ok, Some(true));
        assert_eq!(fs::read(&out).unwrap(), img);
    }
}

#[test]
fn contiguous_scratch_at_and_beyond_capacity() {
    let t = Tmp::new("scratch");
    let mut rng = Rng(11);
    let b = 512usize;
    let img = rng.bytes(600_000);
    let ip = t.path("img");
    let ep = t.path("img.ecc");
    fs::write(&ip, &img).unwrap();
    let p = create_sidecar(&ip, &ep, &opts(12, b as u32), &ctl())
        .unwrap()
        .params;
    let cap = u64::from(p.parity_layers) * p.layer_blocks;
    for (len, ok) in [(cap, true), (cap + p.layer_blocks, false), (cap + 1, false)] {
        let start = rng.below(p.data_blocks - len.min(p.data_blocks - 1));
        let mut dmg = img.clone();
        for i in start..(start + len).min(p.data_blocks) {
            let a = i as usize * b;
            let e = (a + b).min(dmg.len());
            dmg[a..e].fill(0);
        }
        let dp = t.path("dmg");
        fs::write(&dp, &dmg).unwrap();
        let out = t.path("out");
        let _ = fs::remove_file(&out);
        let r = repair(
            &ImageSpec::new(&dp),
            &EccSource::Sidecar(ep.clone()),
            &RepairOutput::NewFile {
                path: out.clone(),
                overwrite: false,
            },
            &ctl(),
        )
        .unwrap();
        if ok {
            assert_eq!(r.status, "repaired", "scratch of {len}");
            assert_eq!(fs::read(&out).unwrap(), img);
        } else {
            assert_ne!(r.status, "repaired", "scratch of {len} cannot be repaired");
            assert!(r.unrepaired_blocks > 0);
            assert!(r.failures.iter().all(|f| f.reason == "too-many-erasures"));
            assert_eq!(r.before.unrepairable_blocks, r.unrepaired_blocks);
            check_never_wrong(&img, &dp, &out, &r, b);
        }
    }
}

#[test]
fn heavy_random_damage_never_yields_wrong_data() {
    let t = Tmp::new("heavy");
    let mut rng = Rng(23);
    let b = 512usize;
    let img = rng.bytes(250_000);
    let ip = t.path("img");
    let ep = t.path("img.ecc");
    fs::write(&ip, &img).unwrap();
    let p = create_sidecar(&ip, &ep, &opts(6, b as u32), &ctl())
        .unwrap()
        .params;
    for (trial, frac) in [5u64, 10, 25, 50].into_iter().enumerate() {
        let mut dmg = img.clone();
        for i in 0..p.data_blocks {
            if rng.below(100) < frac {
                damage_block(&mut dmg, i, b, &mut rng);
            }
        }
        // Also damage some parity blocks in the ECC file copy.
        let mut ecc = fs::read(&ep).unwrap();
        let lay = p.layout();
        for _ in 0..(p.parity_blocks() * frac / 100) {
            let pb = lay.parity + rng.below(p.parity_blocks());
            damage_block(&mut ecc, pb, b, &mut rng);
        }
        let ep2 = t.path("dmg.ecc");
        fs::write(&ep2, &ecc).unwrap();
        let dp = t.path("dmg");
        fs::write(&dp, &dmg).unwrap();
        let out = t.path(&format!("out{trial}"));
        let r = repair(
            &ImageSpec::new(&dp),
            &EccSource::Sidecar(ep2),
            &RepairOutput::NewFile {
                path: out.clone(),
                overwrite: false,
            },
            &ctl(),
        )
        .unwrap();
        check_never_wrong(&img, &dp, &out, &r, b);
        assert_eq!(
            r.repaired_blocks + r.unrepaired_blocks,
            r.before.data.damaged
        );
        if r.unrepaired_blocks == 0 {
            assert_eq!(r.digest_ok, Some(true));
        }
    }
}

fn write_map(path: &Path, blocks: &[(u64, u64, char)]) {
    let mut s = String::from("0x0 + 1\n");
    for (pos, size, st) in blocks {
        s.push_str(&format!("{pos:#x} {size:#x} {st}\n"));
    }
    fs::write(path, s).unwrap();
}

#[test]
fn mapfile_erasures_and_truncated_images() {
    let t = Tmp::new("map");
    let mut rng = Rng(31);
    let b = 2048usize;
    let img = rng.bytes(2048 * 900);
    let ip = t.path("img");
    let ep = t.path("img.ecc");
    fs::write(&ip, &img).unwrap();
    let p = create_sidecar(&ip, &ep, &opts(32, 2048), &ctl())
        .unwrap()
        .params;
    // A read like ddrescue leaves it: unread areas zero-filled, the tail missing.
    let mut dmg = img.clone();
    dmg[100 * b..140 * b].fill(0);
    dmg.truncate(860 * b);
    // Blocks 300..310 hold correct bytes but the map calls them bad: erasures
    // anyway (and harmlessly repaired).
    let dp = t.path("dmg");
    fs::write(&dp, &dmg).unwrap();
    let mp = t.path("dmg.map");
    let bb = b as u64;
    write_map(
        &mp,
        &[
            (0, 100 * bb, '+'),
            (100 * bb, 40 * bb, '-'),
            (140 * bb, 160 * bb, '+'),
            (300 * bb, 10 * bb, '*'),
            (310 * bb, 550 * bb, '+'),
            (860 * bb, 40 * bb, '?'),
        ],
    );
    let map = Mapfile::load(&mp).unwrap();
    let spec = ImageSpec {
        path: dp.clone(),
        first_block: 0,
        map: Some(map.clone()),
    };
    let v = verify(&spec, &EccSource::Sidecar(ep.clone()), &ctl()).unwrap();
    assert_eq!(v.data.unread, 50);
    assert_eq!(v.data.missing, 40);
    assert_eq!(v.data.damaged, 0);
    let out = t.path("out");
    let r = repair(
        &spec,
        &EccSource::Sidecar(ep.clone()),
        &RepairOutput::NewFile {
            path: out.clone(),
            overwrite: false,
        },
        &ctl(),
    )
    .unwrap();
    assert_eq!(r.status, "repaired");
    assert_eq!(r.repaired_blocks, 90);
    assert_eq!(fs::read(&out).unwrap(), img);
    // The updated mapfile marks the repaired blocks finished and covers the
    // whole image.
    let m2 = mark_repaired(&map, &r.repaired, bb, p.data_bytes, 0);
    assert_eq!(m2.blocks.len(), 1);
    assert_eq!(m2.blocks[0].size, p.data_bytes);
    // Collect mode with an image that starts at block 5 (like a .dsr resolved
    // image whose first LBA is 5): blocks 0..5 are missing and get rebuilt.
    let sp = t.path("shifted");
    fs::write(&sp, &img[5 * b..]).unwrap();
    let spec = ImageSpec {
        path: sp,
        first_block: 5,
        map: None,
    };
    let r = repair(
        &spec,
        &EccSource::Sidecar(ep.clone()),
        &RepairOutput::Collect,
        &ctl(),
    )
    .unwrap();
    assert_eq!(r.status, "repaired");
    assert_eq!(r.blocks.len(), 5);
    for (i, d) in &r.blocks {
        assert_eq!(&d[..], &img[*i as usize * b..(*i as usize + 1) * b]);
    }
    // In place.
    let ipl = t.path("inplace");
    let mut d2 = img.clone();
    d2[7 * b] ^= 0x55;
    fs::write(&ipl, &d2).unwrap();
    let r = repair(
        &ImageSpec::new(&ipl),
        &EccSource::Sidecar(ep),
        &RepairOutput::InPlace,
        &ctl(),
    )
    .unwrap();
    assert_eq!((r.status, r.repaired_blocks), ("repaired", 1));
    assert_eq!(fs::read(&ipl).unwrap(), img);
}

#[test]
fn damaged_ecc_file_still_works() {
    let t = Tmp::new("dmgecc");
    let mut rng = Rng(41);
    let b = 512usize;
    let img = rng.bytes(200_000);
    let ip = t.path("img");
    let ep = t.path("img.ecc");
    fs::write(&ip, &img).unwrap();
    let p: Params = create_sidecar(&ip, &ep, &opts(16, b as u32), &ctl())
        .unwrap()
        .params;
    let lay = p.layout();
    let mut ecc = fs::read(&ep).unwrap();
    // First header gone, half of table copy A gone, table block 0 lost in both.
    ecc[..b].fill(0);
    for i in 0..lay.table_blocks / 2 + 1 {
        damage_block(&mut ecc, lay.table_a + i, b, &mut rng);
    }
    damage_block(&mut ecc, lay.table_b, b, &mut rng);
    let ep2 = t.path("d.ecc");
    fs::write(&ep2, &ecc).unwrap();
    let mut dmg = img.clone();
    // Damage in a block with a lost checksum (block 0: table block 0) and in one
    // with a known checksum.
    damage_block(&mut dmg, 0, b, &mut rng);
    damage_block(&mut dmg, 301, b, &mut rng);
    let dp = t.path("dmg");
    fs::write(&dp, &dmg).unwrap();
    let v = verify(
        &ImageSpec::new(&dp),
        &EccSource::Sidecar(ep2.clone()),
        &ctl(),
    )
    .unwrap();
    assert_eq!(v.ecc_health.headers_ok, [false, true]);
    assert_eq!(v.ecc_health.table_lost, 1);
    assert!(v.data.unverified > 0);
    assert_eq!(v.data.damaged, 1);
    let out = t.path("out");
    let r = repair(
        &ImageSpec::new(&dp),
        &EccSource::Sidecar(ep2),
        &RepairOutput::NewFile {
            path: out.clone(),
            overwrite: false,
        },
        &ctl(),
    )
    .unwrap();
    // Block 301 is repaired. Block 0 was not located (its checksum is lost), so
    // it is not counted as damaged and stays as it is.
    assert_eq!(r.repaired_blocks, 1);
    check_never_wrong(&img, &dp, &out, &r, b);
    // With a mapfile that marks block 0 unread, it is repaired too: the row is
    // confirmed by its spare syndromes.
    let mp = t.path("m.map");
    write_map(&mp, &[(0, 512, '-'), (512, img.len() as u64 - 512, '+')]);
    let spec = ImageSpec {
        path: dp.clone(),
        first_block: 0,
        map: Some(Mapfile::load(&mp).unwrap()),
    };
    let ep3 = t.path("d.ecc");
    let r = repair(
        &spec,
        &EccSource::Sidecar(ep3),
        &RepairOutput::Collect,
        &ctl(),
    )
    .unwrap();
    assert_eq!(r.repaired_blocks, 2);
    for (i, d) in &r.blocks {
        assert_eq!(&d[..], &img[*i as usize * b..(*i as usize + 1) * b]);
    }
}

#[test]
fn hostile_ecc_files_never_panic_or_mislead() {
    let t = Tmp::new("hostile");
    let mut rng = Rng(53);
    let b = 512usize;
    let img = rng.bytes(60_000);
    let ip = t.path("img");
    let ep = t.path("img.ecc");
    fs::write(&ip, &img).unwrap();
    create_sidecar(&ip, &ep, &opts(8, b as u32), &ctl()).unwrap();
    let good = fs::read(&ep).unwrap();
    let mut dmg = img.clone();
    damage_block(&mut dmg, 3, b, &mut rng);
    let dp = t.path("dmg");
    fs::write(&dp, &dmg).unwrap();
    let hp = t.path("h.ecc");
    for round in 0..300 {
        let mut e = good.clone();
        match round % 5 {
            0 => e.truncate(rng.below(e.len() as u64) as usize),
            1 => {
                for _ in 0..1 + rng.below(20) {
                    let at = rng.below(e.len() as u64) as usize;
                    e[at] ^= 1 << rng.below(8);
                }
            }
            2 => {
                let at = rng.below(e.len() as u64) as usize;
                let n = (rng.below(4096) as usize).min(e.len() - at);
                let junk = rng.bytes(n);
                e[at..at + n].copy_from_slice(&junk);
            }
            3 => {
                let n = rng.below(70_000) as usize;
                e = rng.bytes(n);
            }
            _ => {
                // Header region scrambled.
                for x in e.iter_mut().take(256) {
                    *x ^= rng.next() as u8 & 0x11;
                }
            }
        }
        fs::write(&hp, &e).unwrap();
        let _ = verify(
            &ImageSpec::new(&dp),
            &EccSource::Sidecar(hp.clone()),
            &ctl(),
        );
        if let Ok(r) = repair(
            &ImageSpec::new(&dp),
            &EccSource::Sidecar(hp.clone()),
            &RepairOutput::Collect,
            &ctl(),
        ) {
            for (i, d) in &r.blocks {
                let a = *i as usize * b;
                let end = (a + b).min(img.len());
                assert_eq!(
                    &d[..end - a],
                    &img[a..end],
                    "round {round}: wrong data handed out"
                );
            }
        }
    }
}

fn fake_iso(rng: &mut Rng, sectors: usize) -> Vec<u8> {
    let mut img = rng.bytes(sectors * 2048);
    let pvd = &mut img[16 * 2048..17 * 2048];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1;
    pvd[80..84].copy_from_slice(&(sectors as u32).to_le_bytes());
    pvd[84..88].copy_from_slice(&(sectors as u32).to_be_bytes());
    img
}

#[test]
fn augmented_image_burn_read_repair() {
    let t = Tmp::new("aug");
    let mut rng = Rng(61);
    let iso = fake_iso(&mut rng, 3000);
    let ip = t.path("in.iso");
    fs::write(&ip, &iso).unwrap();
    let ap = t.path("aug.iso");
    let capacity = 5000;
    let rep = augment(&ip, &ap, &AugmentOptions::new(capacity), &ctl()).unwrap();
    let aug = fs::read(&ap).unwrap();
    assert!(aug.len() as u64 <= capacity * 2048);
    assert_eq!(&aug[..iso.len()], &iso[..]);
    assert!(rep.params.parity_layers >= 8);
    // Augmenting twice is refused.
    assert!(augment(&ap, &t.path("x"), &AugmentOptions::new(9000), &ctl()).is_err());
    // Too small a medium.
    assert!(augment(&ip, &t.path("y"), &AugmentOptions::new(3010), &ctl()).is_err());
    let src = EccSource::Augmented { scan: false };
    let v = verify(&ImageSpec::new(&ap), &src, &ctl()).unwrap();
    assert_eq!(v.status, "good");
    // A disc read back with a scratch over data and ECC area, and the first
    // header copy lost: found through the last copy.
    let p = rep.params;
    let mut dmg = aug.clone();
    let scratch = (u64::from(p.parity_layers) * p.layer_blocks / 2) as usize;
    let s0 = 2600usize;
    dmg[s0 * 2048..(s0 + scratch) * 2048].fill(0);
    let area = iso.len();
    dmg[area..area + 2048].fill(0);
    let dp = t.path("read.iso");
    fs::write(&dp, &dmg).unwrap();
    let v = verify(&ImageSpec::new(&dp), &src, &ctl()).unwrap();
    assert_eq!(v.status, "repairable");
    assert_eq!(v.ecc_health.headers_ok, [false, true]);
    let out = t.path("fixed.iso");
    let r = repair(
        &ImageSpec::new(&dp),
        &src,
        &RepairOutput::NewFile {
            path: out.clone(),
            overwrite: false,
        },
        &ctl(),
    )
    .unwrap();
    assert_eq!(r.status, "repaired");
    assert!(r.repaired_parity_blocks > 0);
    assert_eq!(
        fs::read(&out).unwrap(),
        aug,
        "the augmented image is restored completely"
    );
    // Detection with the ISO descriptor destroyed and the image shorter (the
    // last sectors unread): the full scan finds the area.
    let mut d3 = aug.clone();
    d3[16 * 2048..17 * 2048].fill(0);
    d3.truncate(aug.len() - 4 * 2048);
    let p3 = t.path("noiso.iso");
    fs::write(&p3, &d3).unwrap();
    assert!(matches!(
        verify(&ImageSpec::new(&p3), &src, &ctl()),
        Err(Error::NotFound(_))
    ));
    let v = verify(
        &ImageSpec::new(&p3),
        &EccSource::Augmented { scan: true },
        &ctl(),
    )
    .unwrap();
    assert_eq!(v.data.damaged, 1);
}

#[test]
fn cancellation_leaves_no_output() {
    let t = Tmp::new("cancel");
    let mut rng = Rng(71);
    let ip = t.path("img");
    fs::write(&ip, rng.bytes(500_000)).unwrap();
    let stop = AtomicBool::new(true);
    let c = Control {
        cancel: Some(&stop),
        ..ctl()
    };
    let ep = t.path("img.ecc");
    assert!(matches!(
        create_sidecar(&ip, &ep, &opts(8, 512), &c),
        Err(Error::Cancelled)
    ));
    assert!(!ep.exists());
    assert_eq!(
        fs::read_dir(&t.0).unwrap().count(),
        1,
        "no temporary files left"
    );
}

#[test]
fn wrong_ecc_for_image_is_detected() {
    let t = Tmp::new("wrong");
    let mut rng = Rng(81);
    let a = rng.bytes(100_000);
    let ip = t.path("a");
    fs::write(&ip, &a).unwrap();
    let ep = t.path("a.ecc");
    create_sidecar(&ip, &ep, &opts(8, 512), &ctl()).unwrap();
    let other = t.path("b");
    fs::write(&other, rng.bytes(100_000)).unwrap();
    let v = verify(
        &ImageSpec::new(&other),
        &EccSource::Sidecar(ep.clone()),
        &ctl(),
    )
    .unwrap();
    assert_eq!(v.status, "unrepairable");
    let r = repair(
        &ImageSpec::new(&other),
        &EccSource::Sidecar(ep),
        &RepairOutput::Collect,
        &ctl(),
    )
    .unwrap();
    assert_eq!(r.repaired_blocks, 0);
}
