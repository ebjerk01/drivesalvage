// SPDX-License-Identifier: GPL-3.0-or-later
//! dvdisaster RS01 ecc files, written here from the public codec specification
//! v1.01 (section 4, appendices A and C) with generated images, then verified
//! and repaired by `drivesalvage_ecc::dvd`. (Files made by dvdisaster itself
//! were compared on the build host; they are third-party output and not kept
//! in the repository.)
//!
//! Provenance: our own tests from the public dvdisaster codec specification
//! v1.01; dvdisaster itself was used only as a black-box oracle.

use std::fs;
use std::path::PathBuf;

use drivesalvage_ecc::check::RepairOutput;
use drivesalvage_ecc::crc::crc32_dvdisaster;
use drivesalvage_ecc::dvd;
use drivesalvage_ecc::rs::Code;
use drivesalvage_ecc::{Control, Error};
use md5::{Digest, Md5};

struct Tmp(PathBuf);
impl Tmp {
    fn new(n: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("ds-dvd-{n}-{}", std::process::id()));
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

fn rand(n: usize, mut s: u64) -> Vec<u8> {
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s as u8
        })
        .collect()
}

/// An RS01 ecc file for `img` (whole 2048-byte sectors) with `m` roots.
fn rs01(img: &[u8], m: usize) -> Vec<u8> {
    let s = img.len() / 2048;
    let k = 255 - m;
    let ls = s.div_ceil(k);
    let code = Code::new(k, m).unwrap();
    let mut body = Vec::new();
    for i in 0..s {
        body.extend_from_slice(&crc32_dvdisaster(&img[i * 2048..(i + 1) * 2048]).to_le_bytes());
    }
    let mut data = vec![0u8; k];
    for i in 0..ls * 2048 {
        for (j, d) in data.iter_mut().enumerate() {
            *d = img.get(j * ls * 2048 + i).copied().unwrap_or(0);
        }
        body.extend_from_slice(&code.encode_bytes(&data));
    }
    let mut h = vec![0u8; 4096];
    h[..12].copy_from_slice(b"*dvdisaster*");
    h[12..16].copy_from_slice(b"RS01");
    h[16] = 1;
    h[20..36].copy_from_slice(&Md5::digest(&img[16 * 2048..17 * 2048]));
    h[36..52].copy_from_slice(&Md5::digest(img));
    h[52..68].copy_from_slice(&Md5::digest(&body));
    h[68..76].copy_from_slice(&(s as u64).to_le_bytes());
    h[76..80].copy_from_slice(&(k as u32).to_le_bytes());
    h[80..84].copy_from_slice(&(m as u32).to_le_bytes());
    h[84..88].copy_from_slice(&7910u32.to_le_bytes());
    h[88..92].copy_from_slice(&5500u32.to_le_bytes());
    h[92..96].copy_from_slice(&16u32.to_le_bytes());
    h[116..120].copy_from_slice(&2048u32.to_le_bytes());
    h.extend_from_slice(&body);
    h
}

fn ctl() -> Control<'static> {
    Control {
        threads: 2,
        ..Control::default()
    }
}

#[test]
fn rs01_verify_and_repair() {
    let t = Tmp::new("rs01");
    let img = rand(2048 * 600, 3);
    let ip = t.path("a.iso");
    let ep = t.path("a.ecc");
    fs::write(&ip, &img).unwrap();
    let m = 16;
    fs::write(&ep, rs01(&img, m)).unwrap();
    let v = dvd::verify(&ip, Some(&ep), None, &ctl()).unwrap();
    assert_eq!(v.status, "good");
    assert_eq!((v.md5_ok, v.ecc_md5_ok), (Some(true), Some(true)));
    // ls = ceil(600 / 239) = 3: a scratch of 16 * 3 sectors is the limit.
    for (len, ok) in [(48usize, true), (49, false)] {
        let mut d = img.clone();
        d[2048 * 100..2048 * (100 + len)].fill(0);
        let dp = t.path("d.iso");
        fs::write(&dp, &d).unwrap();
        let out = t.path("fixed.iso");
        let _ = fs::remove_file(&out);
        let r = dvd::repair(
            &dp,
            Some(&ep),
            None,
            &RepairOutput::NewFile {
                path: out.clone(),
                overwrite: false,
            },
            &ctl(),
        )
        .unwrap();
        let got = fs::read(&out).unwrap();
        if ok {
            assert_eq!(r.status, "repaired");
            assert_eq!(r.md5_ok, Some(true));
            assert_eq!(got, img);
        } else {
            assert_ne!(r.status, "repaired");
            // Whatever was written is either the original or untouched.
            for i in 0..600 {
                let a = i * 2048;
                let blk = &got[a..a + 2048];
                assert!(
                    blk == &img[a..a + 2048] || blk == &d[a..a + 2048],
                    "sector {i}"
                );
            }
        }
    }
}

#[test]
fn hostile_dvdisaster_files() {
    let t = Tmp::new("hostile");
    let img = rand(2048 * 300, 5);
    let ip = t.path("a.iso");
    fs::write(&ip, &img).unwrap();
    let good = rs01(&img, 8);
    let mut dmg = img.clone();
    dmg[2048 * 7] ^= 1;
    let dp = t.path("d.iso");
    fs::write(&dp, &dmg).unwrap();
    let hp = t.path("h.ecc");
    let mut seed = 77u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..200 {
        let mut e = good.clone();
        match round % 4 {
            0 => e.truncate((next() % e.len() as u64) as usize),
            1 => {
                // Header fields (counts, sizes) scrambled.
                for _ in 0..4 {
                    let at = 68 + (next() % 60) as usize;
                    e[at] = next() as u8;
                }
            }
            2 => {
                for _ in 0..30 {
                    let at = (next() % e.len() as u64) as usize;
                    e[at] ^= next() as u8 | 1;
                }
            }
            _ => {
                e[12..16].copy_from_slice(if round % 8 == 3 { b"RS02" } else { b"RS03" });
            }
        }
        fs::write(&hp, &e).unwrap();
        let _ = dvd::verify(&dp, Some(&hp), None, &ctl());
        let out = t.path("o.iso");
        let _ = fs::remove_file(&out);
        let r = dvd::repair(
            &dp,
            Some(&hp),
            None,
            &RepairOutput::NewFile {
                path: out.clone(),
                overwrite: false,
            },
            &ctl(),
        );
        if let Ok(r) = r {
            if r.repaired > 0 {
                let got = fs::read(&out).unwrap();
                assert_eq!(
                    &got[2048 * 7..2048 * 8],
                    &img[2048 * 7..2048 * 8],
                    "round {round}"
                );
            }
        }
    }
    // RS02 is recognised and refused clearly.
    let mut e = good.clone();
    e[12..16].copy_from_slice(b"RS02");
    // RS02/RS03 headers carry a self CRC (seeded field, appendix of the spec).
    e[96..100].copy_from_slice(&0x004c_5047u32.to_le_bytes());
    let c = crc32_dvdisaster(&e[..4096]);
    e[96..100].copy_from_slice(&c.to_le_bytes());
    fs::write(&hp, &e).unwrap();
    assert!(matches!(
        dvd::verify(&dp, Some(&hp), None, &ctl()),
        Err(Error::Unsupported(_))
    ));
}
