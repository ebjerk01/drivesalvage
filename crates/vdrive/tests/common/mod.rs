// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared test helpers: images are generated in a temporary directory (the
//! repository holds no image fixtures), and commands run straight on the drive.
//!
//! Provenance: our own test helpers.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use drivesalvage_cdsector::synth::{random_sector, Rng};
use drivesalvage_cdsector::Mode;
use drivesalvage_vdrive::{Completion, DriveConfig, MediaKind, Medium, VirtualDrive};

pub const S: usize = 2352;

pub struct Tmp(PathBuf);

impl Tmp {
    pub fn new(tag: &str) -> Tmp {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "ds-vdrive-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    pub fn p(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn raw_track(rng: &mut Rng, mode: Mode, first: i32, n: i32) -> Vec<u8> {
    (first..first + n)
        .flat_map(|lba| random_sector(rng, mode, lba))
        .collect()
}

pub fn noise(rng: &mut Rng, n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    rng.fill(&mut v);
    v
}

/// An ISO image of `sectors` random 2048-byte blocks.
pub fn iso(tmp: &Tmp, name: &str, sectors: usize, seed: u64) -> (PathBuf, Vec<u8>) {
    let data = noise(&mut Rng::new(seed), sectors * 2048);
    let p = tmp.p(name);
    fs::write(&p, &data).unwrap();
    (p, data)
}

/// A one-track Mode 1 CUE/BIN of `sectors` raw sectors.
pub fn data_cue(tmp: &Tmp, sectors: i32, seed: u64) -> (PathBuf, Vec<u8>) {
    let bin = raw_track(&mut Rng::new(seed), Mode::Mode1, 0, sectors);
    fs::write(tmp.p("d.bin"), &bin).unwrap();
    let cue = tmp.p("d.cue");
    fs::write(
        &cue,
        "FILE \"d.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    (cue, bin)
}

pub const MIXED_CUE: &str = "CATALOG 1234567890123\r\nTITLE \"Mixed\"\r\n\
    FILE \"mixed (Track 01).bin\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\n\
    FILE \"mixed (Track 02).bin\" BINARY\r\n  TRACK 02 AUDIO\r\n    FLAGS DCP\r\n\
    \x20   ISRC USABC9912345\r\n    INDEX 00 00:00:00\r\n    INDEX 01 00:02:00\r\n\
    FILE \"mixed (Track 03).bin\" BINARY\r\n  TRACK 03 AUDIO\r\n    TITLE \"Three\"\r\n\
    \x20   PREGAP 00:01:00\r\n    INDEX 01 00:00:00\r\n";

/// A mixed-mode disc: Mode 1 data (LBA 0..300), audio with a stored 2 s pregap
/// (300..650, index 01 at 450), audio with a 1 s unstored pregap (650..825, index
/// 01 at 725). Returns the cue path and the three track files' contents.
pub fn mixed(tmp: &Tmp) -> (PathBuf, Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut rng = Rng::new(7);
    let t1 = raw_track(&mut rng, Mode::Mode1, 0, 300);
    let t2 = noise(&mut rng, 350 * S);
    let t3 = noise(&mut rng, 100 * S);
    fs::write(tmp.p("mixed (Track 01).bin"), &t1).unwrap();
    fs::write(tmp.p("mixed (Track 02).bin"), &t2).unwrap();
    fs::write(tmp.p("mixed (Track 03).bin"), &t3).unwrap();
    let cue = tmp.p("mixed.cue");
    fs::write(&cue, MIXED_CUE).unwrap();
    (cue, t1, t2, t3)
}

pub fn open(p: &Path, kind: Option<MediaKind>) -> Medium {
    Medium::open(p, kind).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

pub fn drive(m: Medium) -> VirtualDrive {
    VirtualDrive::with_medium(DriveConfig::default(), m)
}

/// Runs `cdb` with a `len`-byte buffer; returns the completion and the bytes
/// transferred.
pub fn cmd(d: &mut VirtualDrive, cdb: &[u8], len: usize) -> (Completion, Vec<u8>) {
    let mut buf = vec![0u8; len];
    let c = d.command(cdb, &mut buf);
    buf.truncate(c.transferred);
    (c, buf)
}

/// Runs `cdb`, which must complete with GOOD; returns the data.
pub fn ok(d: &mut VirtualDrive, cdb: &[u8], len: usize) -> Vec<u8> {
    let (c, data) = cmd(d, cdb, len);
    assert!(c.is_good(), "{cdb:02x?}: {:?}", c.sense());
    data
}

/// Runs `cdb`, which must fail; returns key, ASC and ASCQ.
pub fn fails(d: &mut VirtualDrive, cdb: &[u8], len: usize) -> (u8, u8, u8) {
    let (c, _) = cmd(d, cdb, len);
    let s = c
        .sense()
        .unwrap_or_else(|| panic!("{cdb:02x?} did not fail"));
    (s.key, s.asc, s.ascq)
}

/// A READ CD CDB.
pub fn read_cd(lba: i32, n: u32, expected: u8, byte9: u8, byte10: u8) -> [u8; 12] {
    let mut c = [0u8; 12];
    c[0] = 0xBE;
    c[1] = expected << 2;
    c[2..6].copy_from_slice(&lba.to_be_bytes());
    c[6..9].copy_from_slice(&n.to_be_bytes()[1..]);
    c[9] = byte9;
    c[10] = byte10;
    c
}

/// A READ CD MSF CDB from `start` to `end` (LBAs, end exclusive).
pub fn read_cd_msf(start: i32, end: i32, expected: u8, byte9: u8, byte10: u8) -> [u8; 12] {
    let msf = |lba: i32| {
        let t = lba + 150;
        [(t / 4500) as u8, (t / 75 % 60) as u8, (t % 75) as u8]
    };
    let mut c = [0u8; 12];
    c[0] = 0xB9;
    c[1] = expected << 2;
    c[3..6].copy_from_slice(&msf(start));
    c[6..9].copy_from_slice(&msf(end));
    c[9] = byte9;
    c[10] = byte10;
    c
}

/// A READ (10) CDB.
pub fn read10(lba: u32, n: u16) -> [u8; 10] {
    let mut c = [0u8; 10];
    c[0] = 0x28;
    c[2..6].copy_from_slice(&lba.to_be_bytes());
    c[7..9].copy_from_slice(&n.to_be_bytes());
    c
}

/// A READ TOC CDB.
pub fn read_toc(format: u8, msf: bool, num: u8, alloc: u16) -> [u8; 10] {
    let mut c = [0u8; 10];
    c[0] = 0x43;
    c[1] = if msf { 0x02 } else { 0 };
    c[2] = format;
    c[6] = num;
    c[7..9].copy_from_slice(&alloc.to_be_bytes());
    c
}

/// A GET EVENT STATUS NOTIFICATION CDB (polled).
pub fn gesn(mask: u8, alloc: u16) -> [u8; 10] {
    let mut c = [0u8; 10];
    c[0] = 0x4A;
    c[1] = 0x01;
    c[4] = mask;
    c[7..9].copy_from_slice(&alloc.to_be_bytes());
    c
}

pub const TUR: [u8; 6] = [0; 6];
