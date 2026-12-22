// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared test helpers: temp dirs, a seeded PRNG, a mock sector code and a damaged
//! disc simulator. Everything is generated in code; no fixture files.
//!
//! Provenance: our own test helpers.
#![allow(dead_code)]

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use drivesalvage_merge::crc32::crc32;
use drivesalvage_merge::{
    c2_len, c2_set, CheckResult, MemSamples, ReadSample, RepairResult, SectorCheck, SourceId,
};

/// Raw CD sector size.
pub const SS: usize = 2352;

/// A fresh directory under the system temp dir, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "drivesalvage-merge-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("create temp dir");
        TempDir(p)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// SplitMix64 (Steele, Lea, Flood, OOPSLA 2014): deterministic test randomness.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }

    pub fn below(&mut self, n: u64) -> u64 {
        ((u128::from(self.next_u64()) * u128::from(n)) >> 64) as u64
    }

    pub fn byte(&mut self) -> u8 {
        self.next_u64() as u8
    }

    /// A random non-zero byte.
    pub fn nonzero(&mut self) -> u8 {
        1 + self.below(255) as u8
    }
}

/// Mock sector code (tests only), loosely shaped like a CD data sector:
///
/// - bytes 0..8: the LBA, little-endian (a "header" the check compares);
/// - bytes `0..S-4` are split into `groups` interleaved parity groups
///   (`i % groups`); the XOR of each group is zero, using the `groups` bytes just
///   before the CRC as parity;
/// - the last 4 bytes: CRC-32 of bytes `0..S-4`, little-endian.
///
/// `check` is Valid only if the header, every group and the CRC match. `repair`
/// fills each group's single erasure from the others; a group with two or more
/// erasures, or an erased CRC byte, fails. Unflagged errors make the CRC fail.
#[derive(Debug, Clone)]
pub struct MockCheck {
    pub groups: usize,
    pub repair: bool,
}

impl Default for MockCheck {
    fn default() -> Self {
        MockCheck {
            groups: 16,
            repair: true,
        }
    }
}

impl MockCheck {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn without_repair() -> Self {
        MockCheck {
            groups: 16,
            repair: false,
        }
    }

    /// A valid sector for `lba` with random payload.
    pub fn make_sector(&self, rng: &mut Rng, lba: i64, size: usize) -> Vec<u8> {
        let body = size - 4;
        let mut s = vec![0u8; size];
        for b in s.iter_mut().take(body - self.groups) {
            *b = rng.byte();
        }
        s[0..8].copy_from_slice(&lba.to_le_bytes());
        for p in body - self.groups..body {
            let g = p % self.groups;
            let x = (0..body - self.groups)
                .filter(|i| i % self.groups == g)
                .fold(0u8, |a, i| a ^ s[i]);
            s[p] = x;
        }
        let crc = crc32(&s[..body]);
        s[body..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(self.check(lba, &s), CheckResult::Valid);
        s
    }
}

impl SectorCheck for MockCheck {
    fn check(&self, lba: i64, data: &[u8]) -> CheckResult {
        let body = data.len() - 4;
        if data[0..8] != lba.to_le_bytes() {
            return CheckResult::Invalid;
        }
        let mut x = vec![0u8; self.groups];
        for (i, &b) in data[..body].iter().enumerate() {
            x[i % self.groups] ^= b;
        }
        if x.iter().any(|&v| v != 0) {
            return CheckResult::Invalid;
        }
        let stored =
            u32::from_le_bytes([data[body], data[body + 1], data[body + 2], data[body + 3]]);
        if crc32(&data[..body]) == stored {
            CheckResult::Valid
        } else {
            CheckResult::Invalid
        }
    }

    fn repair(&self, lba: i64, data: &mut [u8], erasures: &[bool]) -> RepairResult {
        if !self.repair {
            return RepairResult::Unsupported;
        }
        let body = data.len() - 4;
        if erasures[body..].iter().any(|&e| e) {
            return RepairResult::Failed;
        }
        let mut erased: Vec<Vec<usize>> = vec![Vec::new(); self.groups];
        for (i, &e) in erasures[..body].iter().enumerate() {
            if e {
                erased[i % self.groups].push(i);
            }
        }
        if erased.iter().any(|g| g.len() > 1) {
            return RepairResult::Failed;
        }
        for g in erased.iter().filter(|g| g.len() == 1) {
            let pos = g[0];
            let x = (0..body)
                .filter(|&i| i % self.groups == pos % self.groups && i != pos)
                .fold(0u8, |a, i| a ^ data[i]);
            data[pos] = x;
        }
        if self.check(lba, data) == CheckResult::Valid {
            RepairResult::Repaired
        } else {
            RepairResult::Failed
        }
    }
}

/// How a drive misreads a damaged sector.
#[derive(Debug, Clone)]
pub struct ReadModel {
    /// Probability that a garbled byte has its C2 bit set.
    pub c2_detect: f64,
    /// Probability that a good byte has its C2 bit set anyway.
    pub c2_false_positive: f64,
    /// Probability that a read of a damaged sector fails outright.
    pub fail: f64,
    /// Whether reads carry C2 pointers.
    pub with_c2: bool,
}

impl Default for ReadModel {
    fn default() -> Self {
        ReadModel {
            c2_detect: 0.9,
            c2_false_positive: 0.002,
            fail: 0.1,
            with_c2: true,
        }
    }
}

/// Damage of one sector.
#[derive(Debug, Clone)]
pub struct Damage {
    /// Bytes that may be garbled.
    pub region: Range<usize>,
    /// Per-read probability that a byte in the region is garbled.
    pub garble: f64,
    /// Bytes garbled on every read (unrecoverable by voting).
    pub persistent: Vec<usize>,
}

/// A synthetic disc: valid sectors plus per-sector damage.
#[derive(Debug, Clone)]
pub struct Disc {
    pub first_lba: i64,
    pub sectors: Vec<Vec<u8>>,
    pub damage: Vec<Option<Damage>>,
}

impl Disc {
    /// `n` sectors from `first_lba`; `damaged(i)` gives each sector's damage.
    pub fn new(
        seed: u64,
        first_lba: i64,
        n: usize,
        mut damaged: impl FnMut(usize, &mut Rng) -> Option<Damage>,
    ) -> Self {
        let mut rng = Rng::new(seed);
        let code = MockCheck::new();
        let sectors = (0..n)
            .map(|i| code.make_sector(&mut rng, first_lba + i as i64, SS))
            .collect();
        let damage = (0..n).map(|i| damaged(i, &mut rng)).collect();
        Disc {
            first_lba,
            sectors,
            damage,
        }
    }

    pub fn lba(&self, i: usize) -> i64 {
        self.first_lba + i as i64
    }

    pub fn original(&self, lba: i64) -> &[u8] {
        &self.sectors[(lba - self.first_lba) as usize]
    }

    /// One read of sector `i`.
    pub fn read(
        &self,
        i: usize,
        pass: u32,
        source: &SourceId,
        model: &ReadModel,
        rng: &mut Rng,
    ) -> ReadSample {
        let lba = self.lba(i);
        let mut bytes = self.sectors[i].clone();
        let mut c2 = vec![0u8; c2_len(SS)];
        if let Some(d) = &self.damage[i] {
            if rng.chance(model.fail) {
                return ReadSample::failed(lba, pass, source.clone(), Some((0x03, 0x11, 0x05)));
            }
            for pos in d.region.clone() {
                let persistent = d.persistent.contains(&pos);
                if persistent || rng.chance(d.garble) {
                    bytes[pos] ^= rng.nonzero();
                    if rng.chance(model.c2_detect) {
                        c2_set(&mut c2, pos, true);
                    }
                }
            }
        }
        for (pos, (&b, &o)) in bytes.iter().zip(&self.sectors[i]).enumerate() {
            if b == o && rng.chance(model.c2_false_positive) {
                c2_set(&mut c2, pos, true);
            }
        }
        ReadSample::data(
            lba,
            pass,
            source.clone(),
            bytes,
            model.with_c2.then_some(c2),
        )
    }

    /// `passes` full passes (pass numbers `first_pass..`) by one source.
    pub fn read_passes(
        &self,
        out: &mut MemSamples,
        first_pass: u32,
        passes: u32,
        source: &SourceId,
        model: &ReadModel,
        rng: &mut Rng,
    ) {
        for p in first_pass..first_pass + passes {
            for i in 0..self.sectors.len() {
                out.push(self.read(i, p, source, model, rng));
            }
        }
    }
}

/// Heavy damage: a region of `len` bytes at a random offset in the user-data
/// part, each byte garbled with probability `garble` per read.
pub fn heavy(rng: &mut Rng, len: usize, garble: f64) -> Damage {
    let start = 16 + rng.below((SS - 64 - len) as u64) as usize;
    Damage {
        region: start..start + len,
        garble,
        persistent: Vec::new(),
    }
}

pub fn drive(name: &str) -> SourceId {
    SourceId::new(name, 1764, "read-cd-raw-c2")
}
