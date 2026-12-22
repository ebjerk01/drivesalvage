// SPDX-License-Identifier: GPL-3.0-or-later
//! dvdisaster RS02 augmented images (public codec specification v1.01, chapter
//! 3): the layout against the specification's worked examples and against
//! layouts observed black-box from dvdisaster 0.79.10, then create / verify /
//! repair round trips on generated images with every kind of damage. (Images
//! made by dvdisaster itself were compared on the build host; they are
//! third-party output and not kept in the repository.)
//!
//! Provenance: our own tests from the public dvdisaster codec specification
//! v1.01; dvdisaster 0.79.10 was used only as a black-box oracle.

use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage_ecc::check::RepairOutput;
use drivesalvage_ecc::rs02::{self, Part, Plan};
use drivesalvage_ecc::Control;
use drivesalvage_image::Mapfile;

struct Tmp(PathBuf);
impl Tmp {
    fn new(n: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("ds-rs02-{n}-{}", std::process::id()));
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
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

const S: usize = 2048;

/// A random "ISO" of `sectors`, with a primary volume descriptor (so the
/// header is found through the volume size) if `pvd`.
fn iso(sectors: usize, seed: u64, pvd: bool) -> Vec<u8> {
    let mut v = Rng(seed).bytes(sectors * S);
    if pvd {
        let p = &mut v[16 * S..17 * S];
        p[0] = 1;
        p[1..6].copy_from_slice(b"CD001");
        p[80..84].copy_from_slice(&(sectors as u32).to_le_bytes());
    }
    v
}

fn ctl() -> Control<'static> {
    Control {
        threads: 3,
        ..Control::default()
    }
}

fn create(t: &Tmp, img: &[u8], roots: usize) -> (PathBuf, Vec<u8>) {
    let ip = t.path("in.iso");
    fs::write(&ip, img).unwrap();
    let op = t.path("rs02.iso");
    let _ = fs::remove_file(&op);
    let plan = Plan {
        capacity: None,
        roots: Some(roots),
    };
    let r = rs02::create(&ip, &op, plan, false, &ctl()).unwrap();
    let aug = fs::read(&op).unwrap();
    assert_eq!(aug.len() as u64, r.output_sectors * S as u64);
    assert_eq!(&aug[..img.len()], img, "the image part is unchanged");
    (op, aug)
}

fn repair_new(t: &Tmp, dmg: &Path, map: Option<&Mapfile>) -> (rs02_report::Rep, Vec<u8>) {
    let out = t.path("fixed.iso");
    let _ = fs::remove_file(&out);
    let r = rs02::repair(
        dmg,
        map,
        &RepairOutput::NewFile {
            path: out.clone(),
            overwrite: false,
        },
        false,
        &ctl(),
    )
    .unwrap();
    let got = fs::read(&out).unwrap();
    (r, got)
}

mod rs02_report {
    pub type Rep = drivesalvage_ecc::dvd::DvdRepairReport;
}

#[test]
fn layout_matches_the_specification_examples() {
    // Section 3.4: 295,000 sectors on a CD of 359,424 sectors.
    let l = rs02::plan(
        295_000,
        Plan {
            capacity: Some(359_424),
            roots: None,
        },
    )
    .unwrap();
    assert_eq!(
        (
            l.roots,
            l.data_layers,
            l.crc_sectors,
            l.protected_sectors,
            l.layer_size,
            l.ecc_sectors,
            l.header_modulo,
            l.first_copy,
            l.copies,
            l.added_sectors
        ),
        (45, 210, 577, 295_579, 1_408, 63_360, 2048, 296_960, 31, 64_001)
    );
    // Section 3.6: the 17th sector of the 3rd ecc layer.
    assert_eq!(l.parity_sector(3, 17), 299_824);
    // The reverse mapping inverts it, and every sector is accounted for.
    let (mut par, mut hdr) = (0u64, 0u64);
    for s in l.protected_sectors..l.total_sectors() {
        match l.part(s) {
            Part::Parity { layer, row } => {
                assert_eq!(l.parity_sector(layer, row), s);
                par += 1;
            }
            Part::HeaderCopy => hdr += 1,
            p => panic!("sector {s}: {p:?}"),
        }
    }
    assert_eq!((par, hdr), (l.ecc_sectors, 2 * l.copies));
    assert_eq!(l.part(l.total_sectors()), Part::Beyond);
}

#[test]
fn layouts_as_observed_from_dvdisaster() {
    // (image sectors, capacity given with -n) -> (roots, sectorsAddedByEcc),
    // read from the headers of images dvdisaster 0.79.10 augmented.
    for (iso, cap, roots, added) in [
        (9136u64, 300_000u64, 170usize, 18_452u64),
        (5000, 6000, 38, 986),
        (60, 200, 127, 140),
        (20, 40, 15, 20),
    ] {
        let l = rs02::plan(
            iso,
            Plan {
                capacity: Some(cap),
                roots: None,
            },
        )
        .unwrap();
        assert_eq!((l.roots, l.added_sectors), (roots, added), "{iso} in {cap}");
    }
    // dvdisaster refuses these as well.
    for (iso, cap) in [(20u64, 30u64), (33, 50)] {
        assert!(rs02::plan(
            iso,
            Plan {
                capacity: Some(cap),
                roots: None
            }
        )
        .is_err());
    }
}

#[test]
fn create_verify_and_repair_every_kind_of_damage() {
    let t = Tmp::new("rt");
    let img = iso(700, 11, true);
    let roots = 24;
    let (op, aug) = create(&t, &img, roots);
    let v = rs02::verify(&op, None, false, &ctl()).unwrap();
    assert_eq!(v.status, "good");
    assert_eq!(
        (v.md5_ok, v.ecc_md5_ok, v.crc_md5_ok),
        (Some(true), Some(true), Some(true))
    );
    let l = v.rs02_layout.unwrap();
    assert_eq!(l.roots, roots);
    let ls = l.layer_size as usize;
    let iso_s = l.image_sectors as usize;
    let dp = t.path("dmg.iso");
    let mut rng = Rng(5);
    type Damage = Box<dyn Fn(&mut Vec<u8>, &mut Rng)>;
    let cases: Vec<(&str, Damage)> = vec![
        (
            "longest scratch in the image",
            Box::new(move |d, _| d[100 * S..(100 + roots * ls) * S].fill(0)),
        ),
        (
            "garbled image, CRC, parity and header sectors",
            Box::new(move |d, r| {
                for s in [3usize, 17, 200, 201, 202, 650, iso_s + 2, iso_s + 1] {
                    let g = r.bytes(S);
                    d[s * S..(s + 1) * S].copy_from_slice(&g);
                }
                for q in [0usize, 5, 23] {
                    let s = l.parity_sector(q, 1) as usize;
                    let g = r.bytes(S);
                    d[s * S..(s + 1) * S].copy_from_slice(&g);
                }
                let c = l.first_copy as usize;
                d[c * S..(c + 2) * S].fill(0);
            }),
        ),
        (
            "all CRC sectors lost and image sectors garbled",
            Box::new(move |d, r| {
                let a = (iso_s + 2) * S;
                d[a..a + l.crc_sectors as usize * S].fill(0);
                for s in [40usize, 41, 300] {
                    let g = r.bytes(S);
                    d[s * S..(s + 1) * S].copy_from_slice(&g);
                }
            }),
        ),
        (
            "truncated in the parity",
            Box::new(move |d, _| d.truncate((l.protected_sectors as usize + 30) * S)),
        ),
        (
            "first header and the PVD lost",
            Box::new(move |d, _| {
                d[16 * S..17 * S].fill(0);
                d[iso_s * S..(iso_s + 2) * S].fill(0);
            }),
        ),
    ];
    for (name, damage) in &cases {
        let mut d = aug.clone();
        damage(&mut d, &mut rng);
        fs::write(&dp, &d).unwrap();
        let v = rs02::verify(&dp, None, false, &ctl()).unwrap();
        assert_eq!(v.status, "repairable", "{name}");
        let (r, got) = repair_new(&t, &dp, None);
        assert_eq!(r.status, "repaired", "{name}: {r:?}");
        assert!(got == aug, "{name}: not restored exactly");
        // In place, the same.
        let r = rs02::repair(&dp, None, &RepairOutput::InPlace, false, &ctl()).unwrap();
        assert_eq!(r.status, "repaired", "{name}");
        assert!(fs::read(&dp).unwrap() == aug, "{name}: in place");
        let v = rs02::verify(&dp, None, false, &ctl()).unwrap();
        assert_eq!(v.status, "good", "{name}: after");
    }
}

#[test]
fn too_much_damage_is_never_guessed() {
    let t = Tmp::new("lost");
    let img = iso(500, 12, true);
    let (_, aug) = create(&t, &img, 8);
    let ip = t.path("in.iso");
    let l = rs02::detect(&t.path("rs02.iso"), false).unwrap().layout;
    let ls = l.layer_size as usize;
    let mut d = aug.clone();
    // One sector more than the longest repairable scratch.
    d[50 * S..(50 + 8 * ls + 1) * S].fill(0);
    fs::write(&ip, &d).unwrap();
    let v = rs02::verify(&ip, None, false, &ctl()).unwrap();
    assert_eq!(v.status, "partly-repairable");
    let (r, got) = repair_new(&t, &ip, None);
    assert_eq!(r.status, "partly-repaired");
    assert!(r.unrepaired > 0 && r.repaired > 0);
    for s in 0..500 {
        let a = &got[s * S..(s + 1) * S];
        assert!(
            a == &aug[s * S..(s + 1) * S] || a == &d[s * S..(s + 1) * S],
            "sector {s}"
        );
    }
}

#[test]
fn mapfile_erasures_and_collect_mode() {
    let t = Tmp::new("map");
    let img = iso(600, 13, false);
    let (op, aug) = create(&t, &img, 16);
    // Garbage the mapfile says was not read, in the image and the parity.
    let mut d = aug.clone();
    let l = rs02::detect(&op, false).unwrap().layout;
    let ps = l.parity_sector(2, 0) as usize;
    d[200 * S..230 * S].fill(0x5a);
    d[ps * S..(ps + 1) * S].fill(0x5a);
    let dp = t.path("dmg.iso");
    fs::write(&dp, &d).unwrap();
    let mp = t.path("dmg.map");
    let b = S as u64;
    let total = d.len() as u64;
    let pb = ps as u64 * b;
    fs::write(
        &mp,
        format!(
            "0x0 + 1\n0x0 {:#x} +\n{:#x} {:#x} -\n{:#x} {:#x} +\n{pb:#x} {b:#x} -\n{:#x} {:#x} +\n",
            200 * b,
            200 * b,
            30 * b,
            230 * b,
            pb - 230 * b,
            pb + b,
            total - pb - b
        ),
    )
    .unwrap();
    let map = Mapfile::load(&mp).unwrap();
    let v = rs02::verify(&dp, Some(&map), false, &ctl()).unwrap();
    assert_eq!((v.unread, v.status), (30, "repairable"));
    assert_eq!(v.parity_sectors_damaged, Some(1));
    let r = rs02::repair(&dp, Some(&map), &RepairOutput::Collect, false, &ctl()).unwrap();
    assert_eq!(r.status, "repaired");
    assert_eq!(r.blocks.len(), 30);
    for (s, data) in &r.blocks {
        let s = *s as usize;
        assert_eq!(&data[..], &aug[s * S..(s + 1) * S]);
    }
    let (r, got) = repair_new(&t, &dp, Some(&map));
    assert_eq!(r.status, "repaired");
    assert!(got == aug);
}

#[test]
fn header_search_without_volume_size() {
    let t = Tmp::new("find");
    // No PVD: the power-of-two search of section 3.5 must find a copy.
    let img = iso(3000, 14, false);
    let (op, aug) = create(&t, &img, 40);
    let r = rs02::detect(&op, false).unwrap();
    assert!(r.layout.is_header_sector(r.found_at));
    // Only the last copy left intact.
    let l = r.layout;
    let mut d = aug.clone();
    let last = l.header_sectors().last().unwrap();
    for h in l.header_sectors().filter(|&h| h != last) {
        d[h as usize * S..(h as usize + 2) * S].fill(0);
    }
    let dp = t.path("d.iso");
    fs::write(&dp, &d).unwrap();
    let r = rs02::detect(&dp, false).unwrap();
    assert_eq!(r.found_at, last);
    let (rep, got) = repair_new(&t, &dp, None);
    assert_eq!(rep.status, "repaired");
    assert!(got == aug);
    // Only a copy in the middle, and garbage at the power-of-two positions
    // above it: the quick search gives up, --scan finds it.
    let mid = l.first_copy + l.header_modulo * (l.copies / 2);
    let mut d = aug.clone();
    for h in l.header_sectors().filter(|&h| h != mid) {
        d[h as usize * S..(h as usize + 2) * S].fill(0x33);
    }
    fs::write(&dp, &d).unwrap();
    assert_eq!(rs02::detect(&dp, true).unwrap().found_at, mid);
    // Our own creation refuses an image that already carries RS02 data.
    let o2 = t.path("again.iso");
    assert!(rs02::create(
        &op,
        &o2,
        Plan {
            capacity: None,
            roots: Some(8)
        },
        false,
        &ctl()
    )
    .is_err());
    assert!(!o2.exists());
}

#[test]
fn capacity_is_respected() {
    let t = Tmp::new("cap");
    let img = iso(1000, 15, true);
    let ip = t.path("in.iso");
    fs::write(&ip, &img).unwrap();
    let op = t.path("o.iso");
    let r = rs02::create(
        &ip,
        &op,
        Plan {
            capacity: Some(1600),
            roots: None,
        },
        false,
        &ctl(),
    )
    .unwrap();
    assert!(r.output_sectors <= 1600 && r.layout.roots >= 8);
    assert!(rs02::plan(
        1000,
        Plan {
            capacity: Some(1600),
            roots: Some(r.layout.roots + 1)
        }
    )
    .is_err());
    // Existing outputs are not replaced.
    assert!(rs02::create(
        &ip,
        &op,
        Plan {
            capacity: None,
            roots: Some(8)
        },
        false,
        &ctl()
    )
    .is_err());
}

#[test]
fn hostile_images_do_not_panic() {
    let t = Tmp::new("hostile");
    let img = iso(400, 16, true);
    let (_, aug) = create(&t, &img, 12);
    let l = rs02::Layout::new(400, 12).unwrap();
    let dp = t.path("h.iso");
    let mut rng = Rng(99);
    for round in 0..120 {
        let mut d = aug.clone();
        match round % 4 {
            0 => d.truncate((rng.next() % d.len() as u64) as usize),
            1 => {
                for _ in 0..200 {
                    let at = (rng.next() % d.len() as u64) as usize;
                    d[at] ^= rng.next() as u8 | 1;
                }
            }
            2 => {
                // Header fields scrambled in every copy, self CRC fixed up.
                let mut h = d[400 * S..400 * S + 4096].to_vec();
                for _ in 0..3 {
                    let at = 68 + (rng.next() % 68) as usize;
                    h[at] = rng.next() as u8;
                }
                h[96..100].copy_from_slice(&0x004c_5047u32.to_le_bytes());
                let c = drivesalvage_ecc::crc::crc32_dvdisaster(&h);
                h[96..100].copy_from_slice(&c.to_le_bytes());
                for s in l.header_sectors() {
                    let s = s as usize * S;
                    d[s..s + 4096].copy_from_slice(&h);
                }
            }
            _ => {
                let a = (rng.next() % (d.len() / S) as u64) as usize;
                let n = (rng.next() % 300) as usize;
                let e = (a + n).min(d.len() / S);
                d[a * S..e * S].fill(0);
            }
        }
        fs::write(&dp, &d).unwrap();
        let _ = rs02::verify(&dp, None, true, &ctl());
        let out = t.path("o.iso");
        let _ = fs::remove_file(&out);
        if let Ok(r) = rs02::repair(
            &dp,
            None,
            &RepairOutput::NewFile {
                path: out.clone(),
                overwrite: false,
            },
            false,
            &ctl(),
        ) {
            if r.status == "repaired" {
                let got = fs::read(&out).unwrap();
                assert!(got[..400 * S] == aug[..400 * S], "round {round}");
            }
        }
    }
}
