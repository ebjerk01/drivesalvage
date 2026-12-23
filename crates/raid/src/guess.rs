// SPDX-License-Identifier: GPL-3.0-or-later
//! RAID parameters without metadata (hardware RAID, lost or overwritten md
//! superblocks): level, parity rotation, chunk size, member order and data
//! offset, ranked by evidence.
//!
//! 1. **Anchors.** The start of each member is scanned for structures that
//!    say where they belong in the volume: ext2/3/4 superblock copies (their
//!    block group number), NTFS MFT records (their record number), NTFS and
//!    FAT boot sectors (the partition start in "hidden sectors"), GPT headers
//!    (their own LBA), MBRs (volume byte 0) and btrfs superblocks (their own
//!    byte offset). An anchor is (member, member offset, where it belongs
//!    relative to its file system).
//! 2. **Parity facts.** Sampled blocks at the same offset on every member:
//!    all equal suggests mirroring; XOR of all members zero suggests RAID-5
//!    or RAID-4 with every member present.
//! 3. **Enumeration.** Every level, rotation, chunk size, data offset and
//!    member order (with missing members when more slots than members are
//!    asked for) maps each anchor back to a volume offset. Anchors of one file
//!    system must agree on where it starts; absolute anchors (MBR, GPT, boot
//!    sectors) must land exactly. The score counts agreeing anchors, minus
//!    anchors that would sit on parity.
//! 4. **Checks.** The best candidates are assembled and checked: a partition
//!    table and a file system the probes recognise, ext superblock copies at
//!    the places the primary superblock predicts, a run of consecutive NTFS
//!    MFT records, and for RAID-6 the Q syndrome over sampled rows.
//!
//! Candidates that the evidence cannot tell apart get the same score; the
//! report says so instead of picking one silently.
//!
//! Provenance: original method and code. Structure fields from public
//! documentation: the Linux kernel's Documentation/filesystems/ext4 (super
//! block: magic 0xEF53 at 0x38, s_first_data_block, s_log_block_size,
//! s_blocks_per_group, s_block_group_nr at 0x5A, sparse_super backup
//! groups); the Wikipedia article "NTFS" (boot sector: hidden sectors at
//! 0x1C, total sectors at 0x28, MFT cluster at 0x30; "FILE" records with the
//! record number at 0x2C); Microsoft's FAT specification (fatgen103: BPB
//! hidden sectors); the UEFI specification 2.10 chapter 5 (GPT header, MyLBA
//! at offset 24); the btrfs documentation (superblock magic `_BHRfS_M` at
//! 0x40, bytenr at 0x30, copies at 64 KiB, 64 MiB, 256 GiB); H. P. Anvin,
//! "The mathematics of RAID-6" for the Q check.

use std::collections::BTreeMap;
use std::sync::Arc;

use drivesalvage_discfs::DiscImage;
use drivesalvage_diskfs::{analyze_volume, partition, probe_volume, FsOptions};
use serde::Serialize;

use crate::geometry::{data_index, fmt_size, Geometry, LayoutSpec, Level, Parity, R10};
use crate::gf::{mul_xor_into, xor_into, GF};
use crate::source::{Reader, Shared, Source};

/// Kinds of anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorKind {
    /// ext2/3/4 superblock (copy).
    ExtSuperblock,
    /// NTFS MFT record.
    NtfsRecord,
    /// NTFS boot sector.
    NtfsBoot,
    /// FAT boot sector.
    FatBoot,
    /// GPT header.
    Gpt,
    /// MBR.
    Mbr,
    /// btrfs superblock.
    Btrfs,
}

/// A structure found on a member that knows where it belongs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Anchor {
    /// Kind.
    pub kind: AnchorKind,
    /// Member index.
    pub member: usize,
    /// Byte offset on the member.
    pub at: u64,
    /// Anchors with the same group belong to one file system (or the volume,
    /// for `abs`).
    pub group: String,
    /// Where it belongs, relative to the group's start (`abs`: the volume).
    pub rel: u64,
}

/// What the members' content says about mirroring and parity.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ParityFacts {
    /// Blocks sampled that are not all zeros.
    pub sampled: u32,
    /// Of those, blocks equal on every member.
    pub identical: u32,
    /// Of those, blocks whose XOR over every member is zero (and that are
    /// not identical).
    pub xor_zero: u32,
}

/// One candidate layout.
#[derive(Debug, Clone, Serialize)]
pub struct Guess {
    /// The layout, ready for `raid assemble --layout`.
    pub layout: String,
    /// Score (higher is better).
    pub score: i64,
    /// Anchors that agree.
    pub anchors_agree: usize,
    /// Anchors that land on parity or off the array.
    pub anchors_against: usize,
    /// Sampled blocks equal on a few members (zero on the rest) that the
    /// layout explains as one data block and its parity.
    pub copies_agree: usize,
    /// Such blocks it does not explain.
    pub copies_against: usize,
    /// Files and folders the file system reader found in the assembled
    /// volume (within a read budget).
    pub tree_entries: usize,
    /// What the checks of the assembled volume found.
    pub checks: Vec<String>,
    /// Other candidates with the same score (not listed separately).
    #[serde(skip_serializing_if = "is_zero")]
    pub ties: usize,
    #[serde(skip)]
    spec: Option<LayoutSpec>,
}

fn is_zero(x: &usize) -> bool {
    *x == 0
}

impl Guess {
    /// The layout.
    pub fn spec(&self) -> Option<&LayoutSpec> {
        self.spec.as_ref()
    }
}

/// What to try.
#[derive(Debug, Clone)]
pub struct GuessOptions {
    /// Only these levels (empty: decide from the parity facts).
    pub levels: Vec<Level>,
    /// Member slots (default: the members given; more means missing members).
    pub disks: Option<usize>,
    /// Chunk sizes to try (empty: 4 KiB to 1 MiB).
    pub chunks: Vec<u64>,
    /// Data offsets to try (empty: 0 and those the anchors suggest).
    pub offsets: Vec<u64>,
    /// Bytes scanned at the start of each member.
    pub scan_bytes: u64,
    /// Candidates reported.
    pub top: usize,
}

impl Default for GuessOptions {
    fn default() -> Self {
        GuessOptions {
            levels: Vec::new(),
            disks: None,
            chunks: Vec::new(),
            offsets: Vec::new(),
            scan_bytes: 256 << 20,
            top: 10,
        }
    }
}

/// The result.
#[derive(Debug, Clone, Serialize)]
pub struct GuessReport {
    /// Members, as given.
    pub members: Vec<String>,
    /// Bytes scanned per member.
    pub scanned: u64,
    /// Anchors found, by kind.
    pub anchors: BTreeMap<String, usize>,
    /// Parity facts.
    pub parity: ParityFacts,
    /// Levels tried.
    pub levels_tried: Vec<String>,
    /// Candidates evaluated.
    pub evaluated: u64,
    /// Best candidates, best first.
    pub candidates: Vec<Guess>,
    /// Observations.
    pub notes: Vec<String>,
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn le64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// An ext superblock at the start of `s` (1024 bytes): (where it belongs in
/// its file system, fs UUID).
pub fn ext_superblock(s: &[u8]) -> Option<(u64, String)> {
    if s.len() < 1024 || le16(s, 0x38) != 0xEF53 {
        return None;
    }
    let log = le32(s, 0x18);
    let bpg = u64::from(le32(s, 0x20));
    let first = u64::from(le32(s, 0x14));
    if log > 6 || bpg == 0 || bpg > 8 * (1024u64 << log) || le32(s, 0) == 0 || le32(s, 0x4C) > 1 {
        return None;
    }
    let bs = 1024u64 << log;
    let g = u64::from(le16(s, 0x5A));
    let rel = if g == 0 { 1024 } else { (first + g * bpg) * bs };
    Some((rel, hex(&s[0x68..0x78])))
}

fn plausible_mbr(s: &[u8]) -> bool {
    if s[510] != 0x55 || s[511] != 0xAA {
        return false;
    }
    if &s[3..11] == b"NTFS    " || &s[0x52..0x5A] == b"FAT32   " || &s[0x36..0x3E] == b"FAT16   " {
        return false;
    }
    let mut any = false;
    for e in s[446..510].chunks(16) {
        if e[0] != 0 && e[0] != 0x80 {
            return false;
        }
        if e[4] != 0 {
            if le32(e, 8) == 0 || le32(e, 12) == 0 {
                return false;
            }
            any = true;
        }
    }
    any
}

/// Anchors in one 512-byte-aligned buffer read from `member` at `base`.
fn anchors_in(buf: &[u8], member: usize, base: u64, out: &mut Vec<Anchor>) {
    let mut i = 0;
    while i + 512 <= buf.len() {
        let s = &buf[i..i + 512];
        let at = base + i as u64;
        let push = |out: &mut Vec<Anchor>, kind, group: String, rel| {
            out.push(Anchor {
                kind,
                member,
                at,
                group,
                rel,
            })
        };
        if &s[..4] == b"FILE" && le16(s, 4) == 0x30 && i + 1024 <= buf.len() {
            let rec = u64::from(le32(s, 0x2C));
            push(out, AnchorKind::NtfsRecord, "ntfs-mft".into(), rec * 1024);
        } else if &s[3..11] == b"NTFS    " && s[510] == 0x55 && s[511] == 0xAA {
            let hidden = u64::from(le32(s, 0x1C)) * 512;
            push(out, AnchorKind::NtfsBoot, "abs".into(), hidden);
            let total = le64(s, 0x28);
            if total > 0 && total < 1 << 40 {
                // The backup boot sector, if this is it, sits at the end.
                push(
                    out,
                    AnchorKind::NtfsBoot,
                    "ntfs-backup".into(),
                    hidden + total * 512,
                );
            }
        } else if (&s[0x52..0x57] == b"FAT32" || &s[0x36..0x39] == b"FAT")
            && s[510] == 0x55
            && s[511] == 0xAA
        {
            push(
                out,
                AnchorKind::FatBoot,
                "abs".into(),
                u64::from(le32(s, 0x1C)) * 512,
            );
        } else if &s[..8] == b"EFI PART" {
            let my = le64(s, 24);
            if my < 1 << 40 {
                push(out, AnchorKind::Gpt, "abs".into(), my * 512);
            }
        } else if plausible_mbr(s) {
            push(out, AnchorKind::Mbr, "abs".into(), 0);
        } else if &s[0x40..0x48] == b"_BHRfS_M" {
            let bytenr = le64(s, 0x30);
            if bytenr < 1 << 50 {
                push(
                    out,
                    AnchorKind::Btrfs,
                    format!("btrfs-{}", hex(&s[0x20..0x30])),
                    bytenr,
                );
            }
        }
        if i % 1024 == 0 && i + 1024 <= buf.len() {
            if let Some((rel, uuid)) = ext_superblock(&buf[i..i + 1024]) {
                push(out, AnchorKind::ExtSuperblock, format!("ext-{uuid}"), rel);
            }
        }
        i += 512;
    }
}

/// Where a member offset lands, for a geometry and slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Volume data at this offset.
    Data(u64),
    /// A parity chunk.
    Parity,
    /// Before the data offset or past the array.
    Outside,
}

fn place(geo: &Geometry, slot: usize, moff: u64) -> Place {
    let off = geo.offsets.first().copied().unwrap_or(0);
    let Some(x) = moff.checked_sub(off) else {
        return Place::Outside;
    };
    let n = geo.slots();
    let v = match geo.level {
        Level::Raid1 => Some(x),
        Level::Linear => {
            let per = geo.sizes.first().copied().unwrap_or(0);
            Some(per * slot as u64 + x)
        }
        Level::Raid10 { copies } => {
            let row = x / geo.chunk;
            geo.r10_chunk_at(copies, slot, row)
                .map(|ch| ch * geo.chunk + x % geo.chunk)
        }
        l => {
            let row = x / geo.chunk;
            if row >= geo.rows() {
                return Place::Outside;
            }
            let Some(k) = data_index(l, n, row, slot) else {
                return Place::Parity;
            };
            let d = (n - l.parity_count()) as u64;
            Some((row * d + k as u64) * geo.chunk + x % geo.chunk)
        }
    };
    v.map_or(Place::Outside, Place::Data)
}

/// Groups anchors that are the same structure at the same offset on several
/// members: mirror copies, or a parity chunk equal to the one non-zero data
/// chunk of its row. Such a cluster counts once.
fn clusters(anchors: &[Anchor]) -> Vec<Vec<Anchor>> {
    let mut map: BTreeMap<(u64, AnchorKind, &str, u64), Vec<Anchor>> = BTreeMap::new();
    for a in anchors {
        map.entry((a.at, a.kind, a.group.as_str(), a.rel))
            .or_default()
            .push(a.clone());
    }
    map.into_values().collect()
}

/// Scores anchor clusters under (geometry, slot of each member): agree,
/// against. `missing`: a member is missing, so an anchor alone on a parity
/// chunk may be the parity copy of a lost data chunk.
fn score(
    geo: &Geometry,
    slot_of: &[Option<usize>],
    clusters: &[Vec<Anchor>],
    missing: bool,
) -> (usize, usize) {
    let mut groups: BTreeMap<&str, BTreeMap<i128, usize>> = BTreeMap::new();
    let mut against = 0;
    let mut abs_ok = 0;
    for c in clusters {
        let mut bases: Vec<i128> = Vec::new();
        let (mut on_data, mut on_parity, mut placed, mut abs_hit) = (false, false, false, false);
        for a in c {
            let Some(slot) = slot_of.get(a.member).copied().flatten() else {
                continue;
            };
            placed = true;
            match place(geo, slot, a.at) {
                Place::Data(v) => {
                    on_data = true;
                    if a.group == "abs" {
                        abs_hit |= v == a.rel;
                    } else {
                        bases.push(i128::from(v) - i128::from(a.rel));
                    }
                }
                Place::Parity => on_parity = true,
                Place::Outside => {}
            }
        }
        if !placed {
            continue;
        }
        if !on_data {
            if !(on_parity && (c.len() > 1 || missing)) {
                against += 1;
            }
            continue;
        }
        if abs_hit {
            abs_ok += 1;
        }
        bases.sort_unstable();
        bases.dedup();
        if let Some(first) = c.first() {
            if first.group != "abs" {
                let g = groups.entry(first.group.as_str()).or_default();
                for b in bases {
                    *g.entry(b).or_default() += 1;
                }
            }
        }
    }
    let mut agree = abs_ok;
    for m in groups.values() {
        // The file system's start: the offset most anchors agree on; a
        // start before the volume is impossible.
        let best = m
            .iter()
            .filter(|(base, _)| **base >= 0)
            .map(|(_, c)| *c)
            .max()
            .unwrap_or(0);
        if best >= 2 {
            agree += best;
        }
    }
    (agree, against)
}

/// Blocks equal on some members and zero on the others: with parity, one of
/// them is the only non-zero data block of its row and the others its
/// parity. (explained, not explained) under a layout.
fn copy_score(
    geo: &Geometry,
    slot_of: &[Option<usize>],
    copies: &[(u64, Vec<usize>)],
) -> (usize, usize) {
    if geo.level.parity_count() == 0 {
        return (0, 0);
    }
    let (mut ok, mut bad) = (0, 0);
    for (at, set) in copies {
        let (mut d, mut p, mut out) = (0, 0, 0);
        for &mm in set {
            match slot_of
                .get(mm)
                .copied()
                .flatten()
                .map(|s| place(geo, s, *at))
            {
                Some(Place::Data(_)) => d += 1,
                Some(Place::Parity) => p += 1,
                _ => out += 1,
            }
        }
        if out > 0 {
            continue;
        }
        if d == 1 && p + 1 == set.len() {
            ok += 1;
        } else {
            bad += 1;
        }
    }
    (ok, bad)
}

/// A source that fails once `budget` bytes have been read through it, so a
/// file system walk of a wrong layout stays short.
struct Budget {
    inner: Shared,
    left: std::sync::atomic::AtomicU64,
}

impl Source for Budget {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> std::io::Result<()> {
        use std::sync::atomic::Ordering;
        let n = buf.len() as u64;
        let left = self.left.load(Ordering::Relaxed);
        if left < n {
            return Err(std::io::Error::other("read budget used up"));
        }
        self.left.store(left - n, Ordering::Relaxed);
        self.inner.read_at(off, buf)
    }
    fn bad(&self) -> &drivesalvage_discfs::BadRanges {
        self.inner.bad()
    }
    fn name(&self) -> String {
        self.inner.name()
    }
}

fn permutations(n: usize, k_missing: usize, members: usize) -> Vec<Vec<Option<usize>>> {
    // Every assignment of `members` members to `n` slots (k_missing empty).
    let mut out = Vec::new();
    let mut cur: Vec<Option<usize>> = Vec::with_capacity(n);
    let mut used = vec![false; members];
    fn rec(
        n: usize,
        miss_left: usize,
        cur: &mut Vec<Option<usize>>,
        used: &mut Vec<bool>,
        out: &mut Vec<Vec<Option<usize>>>,
    ) {
        if out.len() > 50_000 {
            return;
        }
        if cur.len() == n {
            out.push(cur.clone());
            return;
        }
        if miss_left > 0 {
            cur.push(None);
            rec(n, miss_left - 1, cur, used, out);
            cur.pop();
        }
        for m in 0..used.len() {
            if !used[m] {
                used[m] = true;
                cur.push(Some(m));
                rec(n, miss_left, cur, used, out);
                cur.pop();
                used[m] = false;
            }
        }
    }
    rec(n, k_missing, &mut cur, &mut used, &mut out);
    out
}

fn prior(spec: &LayoutSpec) -> i64 {
    // Common defaults first among equal scores.
    let mut p = 0;
    if let Some(c) = spec.chunk {
        p += match c {
            0x10000 => 3,
            0x80000 => 2,
            0x20000 | 0x40000 => 1,
            _ => 0,
        };
    }
    match spec.level {
        Level::Raid5 {
            parity: Parity::LeftSymmetric,
        }
        | Level::Raid6 {
            parity: Parity::LeftSymmetric,
            q_last: false,
        } => p += 3,
        _ => {}
    }
    if let Some(o) = &spec.order {
        if o.iter().enumerate().all(|(i, x)| x.is_none_or(|m| m == i)) {
            p += 1;
        }
    }
    p
}

/// Guesses the layout of `members`.
pub fn guess(
    members: &[Shared],
    names: &[String],
    opts: &GuessOptions,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<GuessReport, String> {
    let m = members.len();
    if m == 0 {
        return Err("no members".into());
    }
    let n = opts.disks.unwrap_or(m);
    if n < m {
        return Err(format!("{n} slots for {m} members"));
    }
    if n - m > 2 {
        return Err("at most two members may be missing".into());
    }
    if n > 8 {
        return Err(format!(
            "{n} members: too many orders to try; assemble with --layout and check"
        ));
    }
    let mut notes = Vec::new();
    // 1. Anchors.
    let scan = opts.scan_bytes.max(1 << 20);
    let total = scan * m as u64;
    let mut anchors = Vec::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0u64;
    for (i, s) in members.iter().enumerate() {
        let end = scan.min(s.size());
        let mut pos = 0u64;
        while pos < end {
            let len = (end - pos).min(buf.len() as u64) as usize;
            if s.read_at(pos, &mut buf[..len]).is_ok() {
                anchors_in(&buf[..len], i, pos, &mut anchors);
            }
            pos += len as u64;
            done += len as u64;
            if !progress(done, total) {
                return Err("cancelled".into());
            }
        }
    }
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for a in &anchors {
        *kinds.entry(format!("{:?}", a.kind)).or_default() += 1;
    }
    // Keep the enumeration bounded: at most 400 clusters, spread out.
    let all = clusters(&anchors);
    let used: Vec<Vec<Anchor>> = if all.len() > 400 {
        let step = all.len() as f64 / 400.0;
        (0..400)
            .map(|i| all[(i as f64 * step) as usize].clone())
            .collect()
    } else {
        all
    };
    if anchors.is_empty() {
        notes.push(
            "no self-locating structures (file system superblocks, boot sectors, partition \
             tables, MFT records) in the scanned area: the order and chunk size cannot be \
             told; scan more (--scan) or check the candidates by hand"
                .into(),
        );
    }
    // 2. Parity facts.
    let mut parity = ParityFacts::default();
    let min_size = members.iter().map(|s| s.size()).min().unwrap_or(0);
    let region = min_size.min(scan.max(64 << 20));
    let mut blocks: Vec<Vec<u8>> = vec![vec![0u8; 4096]; m];
    let mut copies: Vec<(u64, Vec<usize>)> = Vec::new();
    let samples = 4096u64;
    for k in 0..samples {
        let at = (region / samples * k) & !4095;
        if at + 4096 > min_size {
            break;
        }
        for (i, s) in members.iter().enumerate() {
            if s.read_at(at, &mut blocks[i]).is_err() {
                blocks[i].fill(0);
            }
        }
        let nz: Vec<usize> = (0..m)
            .filter(|&i| blocks[i].iter().any(|&x| x != 0))
            .collect();
        if nz.is_empty() {
            continue;
        }
        if nz.len() >= 2
            && nz.len() < m
            && nz.iter().all(|&i| blocks[i] == blocks[nz[0]])
            && copies.len() < 2000
        {
            copies.push((at, nz));
        }
        parity.sampled += 1;
        if blocks.iter().all(|b| *b == blocks[0]) {
            parity.identical += 1;
            continue;
        }
        let mut x = vec![0u8; 4096];
        for b in &blocks {
            xor_into(&mut x, b);
        }
        if x.iter().all(|&v| v == 0) {
            parity.xor_zero += 1;
        }
    }
    // 3. Levels.
    let mut levels = opts.levels.clone();
    if levels.is_empty() {
        let s = parity.sampled.max(1);
        if m == n && parity.identical * 10 >= s * 9 && parity.sampled >= 8 {
            levels.push(Level::Raid1);
            notes.push(format!(
                "{} of {} sampled blocks are the same on every member: mirrored",
                parity.identical, parity.sampled
            ));
        } else if m == n && parity.xor_zero * 10 >= s * 9 && parity.sampled >= 8 {
            notes.push(format!(
                "the XOR over all members is zero in {} of {} sampled blocks: single parity \
                 (RAID-5 or RAID-4) with every member present",
                parity.xor_zero, parity.sampled
            ));
            levels.push(Level::Raid4);
            for p in Parity::ALL {
                levels.push(Level::Raid5 { parity: p });
            }
        } else {
            levels.push(Level::Raid0);
            for p in Parity::ALL {
                levels.push(Level::Raid5 { parity: p });
            }
            if n >= 4 {
                for p in [
                    Parity::LeftSymmetric,
                    Parity::RightSymmetric,
                    Parity::LeftAsymmetric,
                    Parity::RightAsymmetric,
                ] {
                    levels.push(Level::Raid6 {
                        parity: p,
                        q_last: false,
                    });
                }
                for (near, far, offset) in [(2, 1, false), (1, 2, false), (1, 2, true)] {
                    levels.push(Level::Raid10 {
                        copies: R10 { near, far, offset },
                    });
                }
            }
            if m == n && parity.sampled >= 8 {
                notes.push(format!(
                    "the XOR over all members is zero in only {} of {} sampled blocks: not \
                     RAID-5 with every member present (RAID-0, RAID-6, RAID-10, or a \
                     member is missing or stale)",
                    parity.xor_zero, parity.sampled
                ));
            }
        }
    }
    levels.retain(|l| n >= l.min_disks() + usize::from(l.parity_count() > 0));
    if n > m {
        levels.retain(|l| !matches!(l, Level::Raid0 | Level::Linear));
    }
    let chunks: Vec<u64> = if opts.chunks.is_empty() {
        (12..=20).map(|b| 1u64 << b).collect()
    } else {
        opts.chunks.clone()
    };
    let mut offsets: Vec<u64> = opts.offsets.clone();
    if offsets.is_empty() {
        // Anchors whose place is absolute (boot sectors, partition tables,
        // the primary ext superblock) and sit in the first chunk suggest
        // the data offset; md's usual offsets follow.
        let mut count: BTreeMap<u64, usize> = BTreeMap::new();
        count.insert(0, 1_000_000);
        for a in &anchors {
            let absolute =
                a.group == "abs" || (a.kind == AnchorKind::ExtSuperblock && a.rel == 1024);
            if absolute && a.rel < (1 << 20) && a.at >= a.rel && (a.at - a.rel) % 512 == 0 {
                *count.entry(a.at - a.rel).or_default() += 1;
            }
        }
        let mut v: Vec<(u64, usize)> = count.into_iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1));
        offsets = v.into_iter().take(4).map(|(o, _)| o).collect();
        for o in [1u64 << 20, 2 << 20, 128 << 20] {
            if offsets.len() < 6 && !offsets.contains(&o) && o * 8 < min_size {
                offsets.push(o);
            }
        }
    }
    // 4. Enumerate.
    let orders = permutations(n, n - m, m);
    if !copies.is_empty() {
        notes.push(format!(
            "{} sampled blocks are equal on some members and zero on the others (a data \
             block and its parity, with parity): they tell where parity sits",
            copies.len()
        ));
    }
    #[allow(clippy::type_complexity)]
    let mut scored: Vec<(i64, i64, [usize; 4], LayoutSpec)> = Vec::new();
    let mut evaluated = 0u64;
    for &level in &levels {
        let chunk_list: Vec<u64> = if level.chunked() {
            chunks.clone()
        } else {
            vec![0]
        };
        for &chunk in &chunk_list {
            for &off in &offsets {
                let per = min_size.saturating_sub(off);
                let geo = Geometry {
                    level,
                    chunk,
                    offsets: vec![off; n],
                    sizes: vec![per.checked_div(chunk).map_or(per, |r| r * chunk); n],
                };
                if geo.validate().is_err() {
                    continue;
                }
                // RAID-1 and linear: order matters only for linear.
                let order_list: Vec<Vec<Option<usize>>> = if matches!(level, Level::Raid1) {
                    vec![orders[0].clone()]
                } else {
                    orders.clone()
                };
                for order in order_list {
                    evaluated += 1;
                    let mut slot_of = vec![None; m];
                    for (slot, mem) in order.iter().enumerate() {
                        if let Some(mm) = mem {
                            slot_of[*mm] = Some(slot);
                        }
                    }
                    let (agree, against) = score(&geo, &slot_of, &used, n > m);
                    let spec = LayoutSpec {
                        level,
                        chunk: level.chunked().then_some(chunk),
                        offset: (off > 0).then_some(off),
                        size: None,
                        order: Some(order),
                    };
                    let (cok, cbad) = copy_score(&geo, &slot_of, &copies);
                    let s =
                        agree as i64 * 10 - against as i64 * 3 + 2 * cok as i64 - 2 * cbad as i64;
                    scored.push((s, prior(&spec), [agree, against, cok, cbad], spec));
                }
            }
        }
        if !progress(done, total) {
            return Err("cancelled".into());
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    // 5. Check the best ones on the assembled volume.
    let mut checked: Vec<Guess> = Vec::new();
    let mut i = 0;
    let limit = (opts.top.max(1) * 3).max(48);
    while i < scored.len() && checked.len() < limit {
        let s0 = scored[i].0;
        let tie_end = scored[i..].iter().take_while(|x| x.0 == s0).count() + i;
        // Check up to 32 of a tie group (most likely first); the rest count
        // as ties.
        let take = (tie_end - i).min(32);
        for (s, _, [agree, against, cok, cbad], spec) in &scored[i..i + take] {
            let (bonus, checks, entries) = check(members, spec);
            checked.push(Guess {
                layout: spec.to_string(),
                score: s + bonus,
                anchors_agree: *agree,
                anchors_against: *against,
                copies_agree: *cok,
                copies_against: *cbad,
                tree_entries: entries,
                checks,
                ties: 0,
                spec: Some(spec.clone()),
            });
            if !progress(done, total) {
                return Err("cancelled".into());
            }
        }
        if let Some(last) = checked.last_mut() {
            last.ties += tie_end - i - take;
        }
        i = tie_end;
    }
    // The file tree: a wrong order breaks directories and MFT records, so
    // the candidates whose volume shows the most files and folders gain.
    let most = checked.iter().map(|g| g.tree_entries).max().unwrap_or(0);
    for g in &mut checked {
        g.score += (60 * g.tree_entries).checked_div(most).unwrap_or(0) as i64;
    }
    checked.sort_by(|a, b| {
        b.score.cmp(&a.score).then(
            prior(b.spec.as_ref().unwrap_or(&dummy()))
                .cmp(&prior(a.spec.as_ref().unwrap_or(&dummy()))),
        )
    });
    // Fold equal results into ties.
    let mut out: Vec<Guess> = Vec::new();
    for g in checked {
        match out.last_mut() {
            Some(last) if last.score == g.score && last.checks == g.checks => {
                last.ties += 1 + g.ties
            }
            _ => out.push(g),
        }
    }
    out.truncate(opts.top.max(1));
    if out.first().is_some_and(|g| g.ties > 0) {
        notes.push(format!(
            "the best score is shared by {} other candidates: the evidence cannot tell them \
             apart (try each with raid assemble --volume and disk files)",
            out[0].ties
        ));
    }
    Ok(GuessReport {
        members: names.to_vec(),
        scanned: scan,
        anchors: kinds,
        parity,
        levels_tried: levels.iter().map(|l| l.describe()).collect(),
        evaluated,
        candidates: out,
        notes,
    })
}

fn dummy() -> LayoutSpec {
    LayoutSpec {
        level: Level::Raid0,
        chunk: None,
        offset: None,
        size: None,
        order: None,
    }
}

/// Assembles `spec` and checks the volume: (score bonus, findings, file
/// system entries found).
fn check(members: &[Shared], spec: &LayoutSpec) -> (i64, Vec<String>, usize) {
    let Ok(a) = crate::scan::assemble_spec(members, spec) else {
        return (-1000, vec!["cannot be assembled".into()], 0);
    };
    let a: Shared = Arc::new(a);
    let mut bonus = 0i64;
    let mut found = Vec::new();
    let mut entries = 0usize;
    let Ok(mut img) = DiscImage::new(Reader::new(a.clone()), 0, a.bad().clone()) else {
        return (0, found, 0);
    };
    let t = partition::read(&mut img);
    let mut starts: Vec<u64> = Vec::new();
    match t.scheme.as_str() {
        "gpt" | "mbr" => {
            let clean = t.issues.is_empty();
            bonus += if clean { 20 } else { 5 };
            found.push(format!(
                "{} partition table, {} partition(s){}",
                t.scheme.to_uppercase(),
                t.partitions.len(),
                if clean { "" } else { " (with problems)" }
            ));
            starts.extend(t.partitions.iter().map(|p| p.offset));
        }
        _ => starts.push(0),
    }
    for &st in starts.iter().take(8) {
        let len = a.size().saturating_sub(st);
        let w: Shared = Arc::new(crate::source::Window::new(
            a.clone(),
            st,
            len,
            String::new(),
        ));
        let Ok(mut v) = DiscImage::new(Reader::new(w.clone()), 0, w.bad().clone()) else {
            continue;
        };
        if let Some(k) = probe_volume(&mut v) {
            bonus += 10;
            found.push(format!("{} at byte {st}", k.name()));
            let b: Shared = Arc::new(Budget {
                inner: w.clone(),
                left: std::sync::atomic::AtomicU64::new(48 << 20),
            });
            if let Ok(mut bi) = DiscImage::new(Reader::new(b.clone()), 0, b.bad().clone()) {
                if let Some(rep) = analyze_volume(&mut bi, FsOptions::default()) {
                    // Wrong chunks show as checksum mismatches (ext4
                    // metadata checksums are seeded with the inode number),
                    // unreadable records (NTFS fixups) and lost directory
                    // areas; a wrong layout can still list many names.
                    let s = &rep.summary;
                    let mismatches: u64 = rep
                        .issues
                        .iter()
                        .filter(|i| i.message.contains("checksum mismatch"))
                        .filter_map(|i| i.message.split(' ').next()?.parse::<u64>().ok())
                        .sum();
                    let problems =
                        mismatches + s.unknown_files + s.unreadable_directories + s.lost_areas;
                    entries += (rep.entries.len() as u64).saturating_sub(10 * problems) as usize;
                    found.push(format!(
                        "{} files and folders, {problems} broken",
                        rep.entries.len()
                    ));
                }
            }
        }
        if let Some((ok, of)) = ext_backups(w.as_ref()) {
            bonus += 15 * ok as i64 - 15 * (of - ok) as i64;
            found.push(format!(
                "ext superblock copies: {ok} of {of} where expected"
            ));
        }
        if let Some((ok, of)) = ntfs_run(w.as_ref()) {
            bonus += (ok as i64) - 2 * (of - ok) as i64;
            found.push(format!("NTFS MFT records: {ok} of {of} in sequence"));
        }
    }
    if let Level::Raid6 { .. } = spec.level {
        if let Some((ok, of)) = q_check(members, spec) {
            bonus += if of > 0 {
                40 * ok as i64 / of as i64 - 20
            } else {
                0
            };
            found.push(format!(
                "RAID-6 Q syndrome: {ok} of {of} sampled rows match"
            ));
        }
    }
    (bonus, found, entries)
}

/// ext: the primary superblock predicts where its copies are; how many are
/// there (up to 8 checked).
fn ext_backups(v: &dyn Source) -> Option<(usize, usize)> {
    let mut sb = vec![0u8; 1024];
    v.read_at(1024, &mut sb).ok()?;
    let (rel, _) = ext_superblock(&sb)?;
    if rel != 1024 {
        return None;
    }
    let bs = 1024u64 << le32(&sb, 0x18);
    let bpg = u64::from(le32(&sb, 0x20));
    let first = u64::from(le32(&sb, 0x14));
    let blocks = u64::from(le32(&sb, 4)) | (u64::from(le32(&sb, 0x150)) << 32);
    let groups = blocks.saturating_sub(first).div_ceil(bpg.max(1));
    let sparse = le32(&sb, 0x64) & 1 != 0;
    let mut want = Vec::new();
    let mut g = 1u64;
    while g < groups && want.len() < 8 {
        let is_backup = !sparse
            || g == 1
            || [3u64, 5, 7].iter().any(|&b| {
                let mut x = g;
                while x.is_multiple_of(b) {
                    x /= b;
                }
                x == 1
            });
        if is_backup {
            want.push(g);
        }
        g += 1;
    }
    if want.is_empty() {
        return None;
    }
    let mut ok = 0;
    for &g in &want {
        let at = (first + g * bpg) * bs;
        let mut b = vec![0u8; 1024];
        if v.read_at(at, &mut b).is_ok() && ext_superblock(&b).is_some_and(|(r, _)| r == at) {
            ok += 1;
        }
    }
    Some((ok, want.len()))
}

/// NTFS: records 0..64 of the MFT where the boot sector says it is.
fn ntfs_run(v: &dyn Source) -> Option<(usize, usize)> {
    let mut b = [0u8; 512];
    v.read_at(0, &mut b).ok()?;
    if &b[3..11] != b"NTFS    " {
        return None;
    }
    let bps = u64::from(le16(&b, 0x0B));
    let spc = u64::from(b[0x0D]);
    let mft = le64(&b, 0x30);
    if bps == 0 || spc == 0 || mft == 0 {
        return None;
    }
    let start = mft.checked_mul(bps * spc)?;
    let mut ok = 0;
    let of = 64;
    let mut r = vec![0u8; 1024];
    for i in 0..of as u64 {
        if v.read_at(start + i * 1024, &mut r).is_ok()
            && &r[..4] == b"FILE"
            && u64::from(le32(&r, 0x2C)) == i
        {
            ok += 1;
        }
    }
    Some((ok, of))
}

/// RAID-6: Q over sampled non-zero rows.
fn q_check(members: &[Shared], spec: &LayoutSpec) -> Option<(usize, usize)> {
    let order = spec.order.clone()?;
    if order.iter().any(Option::is_none) {
        return None;
    }
    let n = order.len();
    let chunk = spec.chunk?;
    let off = spec.offset.unwrap_or(0);
    let min = members.iter().map(|s| s.size()).min()?.saturating_sub(off);
    let geo = Geometry {
        level: spec.level,
        chunk,
        offsets: vec![off; n],
        sizes: vec![min / chunk * chunk; n],
    };
    let rows = geo.rows();
    if rows == 0 {
        return None;
    }
    let (mut ok, mut of) = (0, 0);
    let len = 512usize;
    for k in 0..64u64 {
        let row = rows * k / 64;
        let layout = geo.row(row);
        let at = off + row * chunk;
        let mut q = vec![0u8; len];
        let mut any = false;
        let qe = layout.q_exponents(n);
        for (j, &s) in layout.data.iter().enumerate() {
            let mut d = vec![0u8; len];
            members[order[s]?].read_at(at, &mut d).ok()?;
            any |= d.iter().any(|&x| x != 0);
            mul_xor_into(&mut q, &d, GF.pow2(qe[j]));
        }
        if !any {
            continue;
        }
        let mut stored = vec![0u8; len];
        members[order[layout.q?]?].read_at(at, &mut stored).ok()?;
        of += 1;
        if stored == q {
            ok += 1;
        }
    }
    Some((ok, of))
}

/// Short text of a size for reports.
pub fn size_text(b: u64) -> String {
    fmt_size(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::MemSource;
    use drivesalvage_discfs::BadRanges;

    /// A tiny fake volume: an ext-like superblock with copies every 64 KiB
    /// (block size 1 KiB, 64 blocks per group), group numbers stamped, and
    /// a run of MFT-like records.
    fn volume(size: usize) -> Vec<u8> {
        volume_with(crate::tests::pattern(size, 77))
    }

    /// The same structures on an otherwise empty volume, so that many parity
    /// chunks equal the one non-zero data chunk of their row (as on a fresh
    /// file system).
    fn volume_with(mut v: Vec<u8>) -> Vec<u8> {
        let size = v.len();
        let groups = (size - 1024) / 65536;
        for g in 0..groups {
            let at = if g == 0 { 1024 } else { 1024 + g * 65536 };
            let s = &mut v[at..at + 1024];
            s.fill(0);
            s[0..4].copy_from_slice(&1000u32.to_le_bytes());
            s[4..8].copy_from_slice(&((size / 1024) as u32).to_le_bytes());
            s[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
            s[0x18..0x1C].copy_from_slice(&0u32.to_le_bytes());
            s[0x20..0x24].copy_from_slice(&64u32.to_le_bytes());
            s[0x38..0x3A].copy_from_slice(&0xEF53u16.to_le_bytes());
            s[0x4C..0x50].copy_from_slice(&1u32.to_le_bytes());
            s[0x5A..0x5C].copy_from_slice(&(g as u16).to_le_bytes());
            s[0x68..0x78].copy_from_slice(&[0x42; 16]);
        }
        // An NTFS-like MFT run: 1 KiB records with their numbers, across many
        // chunks (as a real MFT is).
        for r in 0..300usize {
            let at = 200 * 1024 + r * 1024;
            let rec = &mut v[at..at + 1024];
            rec[..4].copy_from_slice(b"FILE");
            rec[4..6].copy_from_slice(&0x30u16.to_le_bytes());
            rec[0x2C..0x30].copy_from_slice(&(r as u32).to_le_bytes());
        }
        v
    }

    #[test]
    fn parity_copies_of_anchors_on_a_sparse_volume() {
        let geo = Geometry {
            level: Level::Raid5 {
                parity: Parity::LeftSymmetric,
            },
            chunk: 32768,
            offsets: vec![0; 4],
            sizes: vec![32768 * 64; 4],
        };
        let data = volume_with(vec![0u8; geo.size() as usize]);
        let ms = crate::tests::encode(&geo, &data);
        let given = [2usize, 0, 3, 1];
        let members: Vec<Shared> = given
            .iter()
            .map(|&s| Arc::new(MemSource::new("m", ms[s].clone(), BadRanges::new())) as Shared)
            .collect();
        let names: Vec<String> = (0..4).map(|i| format!("m{i}")).collect();
        let r = guess(&members, &names, &GuessOptions::default(), &mut |_, _| true).unwrap();
        let spec = r.candidates[0].spec().unwrap();
        assert_eq!(spec.chunk, Some(32768), "{r:#?}");
        assert_eq!(spec.level, geo.level, "{r:#?}");
        assert_eq!(
            spec.order.as_ref().unwrap(),
            &vec![Some(1), Some(3), Some(0), Some(2)],
            "{r:#?}"
        );
        let o = GuessOptions {
            disks: Some(4),
            ..GuessOptions::default()
        };
        let r = guess(&members[..3], &names[..3], &o, &mut |_, _| true).unwrap();
        let spec = r.candidates[0].spec().unwrap();
        assert_eq!(spec.chunk, Some(32768), "{r:#?}");
        assert_eq!(
            spec.order.as_ref().unwrap(),
            &vec![Some(1), None, Some(0), Some(2)],
            "{r:#?}"
        );
    }

    #[test]
    fn finds_order_chunk_and_rotation() {
        let geo = Geometry {
            level: Level::Raid5 {
                parity: Parity::LeftAsymmetric,
            },
            chunk: 16384,
            offsets: vec![0; 4],
            sizes: vec![16384 * 64; 4],
        };
        let data = volume(geo.size() as usize);
        let ms = crate::tests::encode(&geo, &data);
        // Shuffled: members given as slots 2, 0, 3, 1.
        let given = [2usize, 0, 3, 1];
        let members: Vec<Shared> = given
            .iter()
            .map(|&s| Arc::new(MemSource::new("m", ms[s].clone(), BadRanges::new())) as Shared)
            .collect();
        let names: Vec<String> = (0..4).map(|i| format!("m{i}")).collect();
        let r = guess(&members, &names, &GuessOptions::default(), &mut |_, _| true).unwrap();
        let best = &r.candidates[0];
        let spec = best.spec().unwrap();
        assert_eq!(spec.chunk, Some(16384), "{r:#?}");
        assert_eq!(
            spec.level,
            Level::Raid5 {
                parity: Parity::LeftAsymmetric
            },
            "{r:#?}"
        );
        assert_eq!(
            spec.order.as_ref().unwrap(),
            &vec![Some(1), Some(3), Some(0), Some(2)]
        );
        // And with one member gone, as a degraded guess with 4 slots.
        let three: Vec<Shared> = members[..3].to_vec();
        let o = GuessOptions {
            disks: Some(4),
            ..GuessOptions::default()
        };
        let r = guess(&three, &names[..3], &o, &mut |_, _| true).unwrap();
        let spec = r.candidates[0].spec().unwrap();
        assert_eq!(spec.chunk, Some(16384), "{r:#?}");
        assert_eq!(
            spec.order.as_ref().unwrap(),
            &vec![Some(1), None, Some(0), Some(2)],
            "{r:#?}"
        );
    }

    #[test]
    fn hostile_members_do_not_panic() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..20 {
            let mut v = vec![0u8; 256 << 10];
            for _ in 0..200 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let at = (x as usize % (v.len() / 512)) * 512;
                let pick = x >> 60;
                let s = &mut v[at..at + 512];
                match pick % 4 {
                    0 => s[..4].copy_from_slice(b"FILE"),
                    1 => s[..8].copy_from_slice(b"EFI PART"),
                    2 => s[0x38..0x3A].copy_from_slice(&0xEF53u16.to_le_bytes()),
                    _ => s[510..].copy_from_slice(&[0x55, 0xAA]),
                }
                s[4] = x as u8;
                s[24..32].copy_from_slice(&x.to_le_bytes());
            }
            let ms: Vec<Shared> = (0..3)
                .map(|_| Arc::new(MemSource::new("m", v.clone(), BadRanges::new())) as Shared)
                .collect();
            let names = vec![String::new(); 3];
            let o = GuessOptions {
                scan_bytes: 256 << 10,
                top: 3,
                ..GuessOptions::default()
            };
            let _ = guess(&ms, &names, &o, &mut |_, _| true);
        }
    }
}
