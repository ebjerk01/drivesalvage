// SPDX-License-Identifier: GPL-3.0-or-later
//! exFAT: damage-aware listing, deleted files and lost clusters.
//!
//! Provenance: written from the Microsoft "exFAT file system specification"
//! (published 2019 on learn.microsoft.com): main and backup boot regions and
//! the boot checksum (sections 3.1-3.4), the FAT (section 4), the cluster
//! heap (section 5), directory entry sets with their SetChecksum (section
//! 6.3), the Allocation Bitmap (7.1), the Up-case Table and its checksum
//! (7.2), the Volume Label (7.3), File (7.4), Stream Extension (7.6) and File
//! Name (7.7) entries, and the NoFatChain flag (6.3.4.2). No code of any exFAT
//! implementation (Linux exfat, exfatprogs, exfat-fuse, TestDisk, ...) was
//! read; mkfs.exfat and exfat-fuse were used only as black-box oracles to
//! create test volumes.
//!
//! # How it reads a damaged volume
//!
//! - The main boot region is used when its checksum is right; otherwise the
//!   backup boot region (sectors 12-23).
//! - FAT sectors that were not rescued are read from the second FAT when
//!   there is one (TexFAT volumes); allocation comes from the bitmap.
//! - Directory clusters that were not rescued become "lost" entries.
//! - Clusters the bitmap marks as used that no directory reaches are listed
//!   as `/LOST.DIR/FILE0001.CHK`, ... (one per run of consecutive clusters);
//!   a run that starts with a valid directory entry set is read as a
//!   directory (`/LOST.DIR/DIR0001/...`).
//!
//! # Deleted files
//!
//! Deleting clears the InUse bit of every entry of the set and the file's
//! bits in the allocation bitmap; name, size, first cluster and the
//! NoFatChain flag stay. A contiguous (NoFatChain) file is recovered exactly;
//! a fragmented one only when its FAT chain was left in place, otherwise
//! consecutive clusters are assumed (rated `partial`). The rating comes from
//! the bitmap: `good` when every cluster is still free, `partial` when some
//! are in use again, `poor` when the first one is.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek};

use drivesalvage_discfs::{
    DiscImage, Entry, EntryKind, Extent, Issue, Recovery, Severity, Source, Summary,
};

use crate::fat::common::{
    dos_time, extents_of, finish_status, u16le, u32le, u64le, utf16_name, Bits,
};
use crate::fat::table::{FatTable, Next, Width};
use crate::{empty_report, FsKind, FsOptions, FsReport};

/// Most entries listed per volume.
const MAX_ENTRIES: usize = 5_000_000;
/// Largest directory (256 MiB, section 6.2.2... DataLength of a directory).
const MAX_DIR_BYTES: u64 = 256 << 20;
/// Deepest nesting followed.
const MAX_DEPTH: usize = 128;
/// Most lost runs listed.
const MAX_LOST: usize = 10_000;
/// Largest allocation bitmap read (2^31 clusters).
const MAX_BITMAP: u64 = 256 << 20;

/// The main boot sector fields (section 3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot {
    /// log2 of the bytes per sector.
    pub bps_shift: u8,
    /// log2 of the sectors per cluster.
    pub spc_shift: u8,
    /// Volume length in sectors.
    pub volume_length: u64,
    /// First FAT, in sectors.
    pub fat_offset: u64,
    /// Sectors per FAT.
    pub fat_length: u64,
    /// Cluster heap start, in sectors.
    pub heap_offset: u64,
    /// Number of clusters.
    pub cluster_count: u64,
    /// First cluster of the root directory.
    pub root_cluster: u32,
    /// Volume serial number.
    pub serial: u32,
    /// File system revision (major.minor in the high and low byte).
    pub revision: u16,
    /// Volume flags (bit 0 active FAT, bit 1 dirty, bit 2 media failure).
    pub flags: u16,
    /// Number of FATs (2 only with TexFAT).
    pub fats: u8,
    /// Percent in use (0xFF: unknown).
    pub percent: u8,
}

impl Boot {
    /// Parse and validate a main boot sector.
    pub fn parse(b: &[u8]) -> Option<Boot> {
        if b.len() < 512 || &b[3..11] != b"EXFAT   " || b[11..64].iter().any(|&x| x != 0) {
            return None;
        }
        if b[510] != 0x55 || b[511] != 0xAA {
            return None;
        }
        let bps_shift = b[108];
        let spc_shift = b[109];
        let fats = b[110];
        if !(9..=12).contains(&bps_shift) || u32::from(spc_shift) + u32::from(bps_shift) > 25 {
            return None;
        }
        let bt = Boot {
            bps_shift,
            spc_shift,
            volume_length: u64le(b, 72),
            fat_offset: u64::from(u32le(b, 80)),
            fat_length: u64::from(u32le(b, 84)),
            heap_offset: u64::from(u32le(b, 88)),
            cluster_count: u64::from(u32le(b, 92)),
            root_cluster: u32le(b, 96),
            serial: u32le(b, 100),
            revision: u16le(b, 104),
            flags: u16le(b, 106),
            fats,
            percent: b[112],
        };
        let bps = 1u64 << bps_shift;
        if !(1..=2).contains(&fats)
            || bt.fat_offset < 24
            || bt.cluster_count == 0
            || bt.cluster_count > 0xFFFF_FFF5
            || bt.fat_length * bps < (bt.cluster_count + 2) * 4
            || bt.heap_offset < bt.fat_offset + bt.fat_length * u64::from(fats)
            || bt.root_cluster < 2
            || u64::from(bt.root_cluster) > bt.cluster_count + 1
            || bt.volume_length < bt.heap_offset + (bt.cluster_count << spc_shift)
        {
            return None;
        }
        Some(bt)
    }

    /// Bytes per sector.
    pub fn bps(&self) -> u64 {
        1 << self.bps_shift
    }

    /// Bytes per cluster.
    pub fn cluster_bytes(&self) -> u64 {
        1 << (self.bps_shift + self.spc_shift)
    }

    /// Highest valid cluster number.
    pub fn max_cluster(&self) -> u64 {
        self.cluster_count + 1
    }

    /// Volume byte offset of cluster `c`.
    pub fn cluster_offset(&self, c: u32) -> u64 {
        (self.heap_offset << self.bps_shift)
            + (u64::from(c.saturating_sub(2)) << (self.bps_shift + self.spc_shift))
    }

    /// Volume size in bytes.
    pub fn volume_bytes(&self) -> u64 {
        self.volume_length << self.bps_shift
    }
}

/// The boot checksum over the first 11 sectors of a boot region (section
/// 3.4), skipping VolumeFlags and PercentInUse.
pub fn boot_checksum(region: &[u8], bps: usize) -> u32 {
    let mut c = 0u32;
    for (i, &b) in region.iter().take(11 * bps).enumerate() {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        c = c.rotate_right(1).wrapping_add(u32::from(b));
    }
    c
}

/// The 16-bit SetChecksum of a directory entry set (section 6.3.3), over
/// the entries with their InUse bit set (so a deleted set checks too).
pub fn set_checksum(entries: &[[u8; 32]]) -> u16 {
    let mut c = 0u16;
    for (k, e) in entries.iter().enumerate() {
        for (i, &b) in e.iter().enumerate() {
            if k == 0 && (i == 2 || i == 3) {
                continue;
            }
            let b = if i == 0 { b | 0x80 } else { b };
            c = c.rotate_right(1).wrapping_add(u16::from(b));
        }
    }
    c
}

/// Where the boot sector came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootFrom {
    /// The main boot region, checksum right.
    Main,
    /// The main boot region, checksum wrong and no good backup.
    MainBadChecksum,
    /// The backup boot region (sector 12).
    Backup,
    /// The backup boot region, checksum wrong.
    BackupBadChecksum,
}

fn region_ok<R: Read + Seek>(img: &mut DiscImage<R>, start: u64, bps: u64) -> bool {
    match img.read_meta(start, 12 * bps) {
        Ok(r) => {
            let c = boot_checksum(&r, bps as usize);
            let s = &r[(11 * bps) as usize..];
            s.as_chunks::<4>()
                .0
                .iter()
                .all(|w| u32::from_le_bytes(*w) == c)
        }
        Err(_) => false,
    }
}

/// The boot sector of the volume at byte 0 of `img`.
pub fn boot<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<(Boot, BootFrom)> {
    let main = img.read_meta(0, 512).ok().and_then(|b| Boot::parse(&b));
    if let Some(b) = &main {
        if region_ok(img, 0, b.bps()) {
            return Some((b.clone(), BootFrom::Main));
        }
    }
    for shift in 9..=12u8 {
        let pos = 12u64 << shift;
        if let Some(b) = img.read_meta(pos, 512).ok().and_then(|b| Boot::parse(&b)) {
            // The FAT must start where this boot sector says (else it is
            // the main boot region of a volume 12 sectors further on).
            if b.bps_shift == shift && fat_start_ok(img, &b) != Some(false) {
                if region_ok(img, pos, b.bps()) {
                    return Some((b, BootFrom::Backup));
                }
                if main.is_none() {
                    return Some((b, BootFrom::BackupBadChecksum));
                }
            }
        }
    }
    main.map(|b| (b, BootFrom::MainBadChecksum))
}

/// Whether the FAT starts where `b` puts it: entry 0 is 0xFFFFFFF8 (media
/// type) and entry 1 0xFFFFFFFF (section 4.1). `None` when unreadable.
pub fn fat_start_ok<R: Read + Seek>(img: &mut DiscImage<R>, b: &Boot) -> Option<bool> {
    let s = img.read_meta(b.fat_offset << b.bps_shift, 8).ok()?;
    Some(u32le(&s, 0) == 0xFFFF_FFF8 && u32le(&s, 4) == 0xFFFF_FFFF)
}

/// Whether byte 0 of `img` starts an exFAT volume (or one whose main boot
/// region is lost but whose backup survives).
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    boot(img).is_some()
}

/// Whether the main boot region is there (not only the backup).
pub(crate) fn probe_primary<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    matches!(
        boot(img),
        Some((_, BootFrom::Main | BootFrom::MainBadChecksum))
    )
}

/// The allocation bitmap, as far as it was rescued.
struct Bitmap {
    data: Vec<u8>,
    /// Per chunk of `chunk` bytes: rescued.
    known: Vec<bool>,
    chunk: u64,
}

impl Bitmap {
    fn none() -> Self {
        Bitmap {
            data: Vec::new(),
            known: Vec::new(),
            chunk: 1,
        }
    }

    /// Whether cluster `c` is allocated (`None`: unknown).
    fn get(&self, c: u64) -> Option<bool> {
        let i = c.checked_sub(2)?;
        let byte = i / 8;
        if !*self.known.get((byte / self.chunk) as usize)? {
            return None;
        }
        Some(self.data.get(byte as usize)? & (1 << (i % 8)) != 0)
    }
}

/// One file entry set.
#[derive(Debug, Clone)]
struct Item {
    name: String,
    attr: u16,
    first: u32,
    size: u64,
    valid: u64,
    contiguous: bool,
    mtime: Option<String>,
    deleted: bool,
    notes: Vec<String>,
}

/// Where a directory's bytes are.
#[derive(Debug, Clone, Copy)]
enum DirLoc {
    /// A FAT chain (the root directory), until its end.
    Chain(u32),
    /// A FAT chain of at most this many bytes.
    ChainLen(u32, u64),
    /// Consecutive clusters.
    Contig(u32, u64),
}

fn ex_time(ts: u32, ms10: u8, utc: u8) -> Option<String> {
    let mut s = dos_time((ts >> 16) as u16, ts as u16, ms10)?;
    if utc & 0x80 != 0 {
        // 7-bit two's complement, 15-minute steps.
        let v = i32::from(((utc & 0x7F) << 1) as i8 >> 1) * 15;
        let (sign, v) = if v < 0 { ('-', -v) } else { ('+', v) };
        s.push_str(&format!("{sign}{:02}:{:02}", v / 60, v % 60));
    }
    Some(s)
}

/// Read the volume.
pub fn analyze<R: Read + Seek>(img: &mut DiscImage<R>, opts: FsOptions) -> FsReport {
    analyze_with(img, opts, &|| false)
}

/// [`analyze`], stopping early when `cancel` returns true.
pub fn analyze_with<R: Read + Seek>(
    img: &mut DiscImage<R>,
    opts: FsOptions,
    cancel: &dyn Fn() -> bool,
) -> FsReport {
    let Some((bt, from)) = boot(img) else {
        return empty_report(
            FsKind::ExFat,
            vec![Issue::new(
                Severity::Error,
                "exfat",
                Some(0),
                "no readable exFAT boot sector (main nor backup boot region)",
            )],
        );
    };
    let mut issues = Vec::new();
    let mut details = BTreeMap::new();
    match from {
        BootFrom::Main => {}
        BootFrom::MainBadChecksum => issues.push(Issue::new(
            Severity::Warning,
            "exfat",
            Some(0),
            "the main boot region's checksum is wrong and the backup is not usable",
        )),
        BootFrom::Backup => {
            issues.push(Issue::new(
                Severity::Error,
                "exfat",
                Some(0),
                "the main boot region is unreadable or damaged; using the backup boot region",
            ));
            details.insert("boot_region".into(), "backup".into());
        }
        BootFrom::BackupBadChecksum => {
            issues.push(Issue::new(
                Severity::Error,
                "exfat",
                Some(0),
                "the main boot region is unreadable; the backup boot region's checksum is wrong",
            ));
            details.insert("boot_region".into(), "backup".into());
        }
    }
    details.insert("bytes_per_sector".into(), bt.bps().to_string());
    details.insert("clusters".into(), bt.cluster_count.to_string());
    details.insert(
        "revision".into(),
        format!("{}.{:02}", bt.revision >> 8, bt.revision & 0xFF),
    );
    if bt.percent <= 100 {
        details.insert("percent_in_use".into(), bt.percent.to_string());
    }
    if bt.flags & 2 != 0 {
        issues.push(Issue::new(
            Severity::Info,
            "exfat",
            None,
            "the volume is marked dirty (it was not unmounted cleanly)",
        ));
    }
    if bt.flags & 4 != 0 {
        issues.push(Issue::new(
            Severity::Warning,
            "exfat",
            None,
            "the volume is marked as having had media failures",
        ));
    }
    let bps = bt.bps();
    let mut copies: Vec<u64> = (0..u64::from(bt.fats))
        .map(|i| (bt.fat_offset + i * bt.fat_length) * bps)
        .collect();
    let active = usize::from(bt.flags & 1);
    if active == 1 && copies.len() == 2 {
        copies.swap(0, 1);
    }
    let fat = FatTable::new(
        Width::ExFat,
        copies,
        bt.fat_length * bps,
        bps,
        bt.max_cluster() + 1,
    );
    let mut w = Walker {
        img,
        used: Bits::new(bt.max_cluster() + 1),
        bt: bt.clone(),
        fat,
        bitmap: Bitmap::none(),
        issues,
        entries: Vec::new(),
        deleted: Vec::new(),
        opts,
        dirs_seen: HashSet::new(),
        cancel,
        label: None,
        truncated: false,
        active_bitmap: active as u8,
        upcase: None,
    };
    w.dirs_seen.insert(bt.root_cluster);
    w.dir(DirLoc::Chain(bt.root_cluster), &[], 0, false, false);
    if w.bitmap.data.is_empty() {
        w.issues.push(Issue::new(
            Severity::Error,
            "exfat",
            None,
            "the allocation bitmap could not be read: deleted-file ratings and the lost \
             cluster scan are unavailable",
        ));
    }
    if let Some((ok, len)) = w.upcase {
        details.insert("upcase_table_bytes".into(), len.to_string());
        if !ok {
            w.issues.push(Issue::new(
                Severity::Warning,
                "exfat",
                None,
                "the up-case table's checksum is wrong",
            ));
        }
    }
    if !cancel() && !w.bitmap.data.is_empty() {
        w.lost_clusters();
    }
    if w.fat.fallback_sectors > 0 {
        w.issues.push(Issue::new(
            Severity::Warning,
            "exfat",
            None,
            format!(
                "{} sector(s) of the active FAT were not rescued and were read from the other \
                 FAT",
                w.fat.fallback_sectors
            ),
        ));
    }
    if w.fat.unknown_sectors > 0 {
        w.issues.push(Issue::new(
            Severity::Error,
            "exfat",
            None,
            format!(
                "{} FAT sector(s) were not rescued; fragmented files through them are guessed \
                 as contiguous",
                w.fat.unknown_sectors
            ),
        ));
    }
    if w.truncated {
        w.issues.push(Issue::new(
            Severity::Warning,
            "exfat",
            None,
            format!("listing stopped at {MAX_ENTRIES} entries"),
        ));
    }
    if opts.deleted {
        w.issues.push(Issue::new(
            Severity::Info,
            "exfat",
            None,
            "deleted fragmented files whose FAT chain was cleared are recovered on the \
             assumption that their clusters were consecutive",
        ));
    }
    if cancel() {
        w.issues.push(Issue::new(
            Severity::Warning,
            "exfat",
            None,
            "cancelled: the listing is incomplete",
        ));
    }
    let mut issues = std::mem::take(&mut w.issues);
    issues.sort_by_key(|i| std::cmp::Reverse(i.severity));
    let entries = std::mem::take(&mut w.entries);
    let deleted = std::mem::take(&mut w.deleted);
    FsReport {
        kind: FsKind::ExFat,
        label: w.label.take(),
        id: Some(format!(
            "{:04X}-{:04X}",
            bt.serial >> 16,
            bt.serial & 0xFFFF
        )),
        size_bytes: bt.volume_bytes(),
        cluster_bytes: bt.cluster_bytes(),
        details,
        summary: Summary::of(&entries),
        entries,
        deleted,
        issues,
    }
}

type Chunk = (u64, Result<Vec<u8>, String>);

struct Walker<'a, R> {
    img: &'a mut DiscImage<R>,
    bt: Boot,
    fat: FatTable,
    bitmap: Bitmap,
    used: Bits,
    issues: Vec<Issue>,
    entries: Vec<Entry>,
    deleted: Vec<Entry>,
    opts: FsOptions,
    dirs_seen: HashSet<u32>,
    cancel: &'a dyn Fn() -> bool,
    label: Option<String>,
    truncated: bool,
    active_bitmap: u8,
    /// Up-case table: (checksum right, bytes).
    upcase: Option<(bool, u64)>,
}

struct Chain {
    clusters: Vec<u32>,
    problem: Option<String>,
    guessed: u64,
    cross_linked: bool,
}

impl<R: Read + Seek> Walker<'_, R> {
    fn full(&mut self) -> bool {
        if self.entries.len() + self.deleted.len() >= MAX_ENTRIES {
            self.truncated = true;
            true
        } else {
            false
        }
    }

    fn mark(&mut self, c: u32, ch: &mut Chain) -> bool {
        if self.used.set(u64::from(c)) {
            if ch.clusters.len() < 200_000 && ch.clusters.contains(&c) {
                ch.problem = Some(format!("the chain loops back to cluster {c}"));
                return false;
            }
            ch.cross_linked = true;
        }
        true
    }

    /// The clusters of a run: contiguous, or a FAT chain of at most `limit`.
    fn clusters(&mut self, first: u32, limit: u64, contiguous: bool, mark: bool) -> Chain {
        let max = self.bt.max_cluster();
        let mut ch = Chain {
            clusters: Vec::new(),
            problem: None,
            guessed: 0,
            cross_linked: false,
        };
        let mut c = u64::from(first);
        if contiguous {
            for i in 0..limit {
                let c = u64::from(first) + i;
                if c < 2 || c > max {
                    ch.problem = Some(format!("the file runs past the last cluster ({c})"));
                    break;
                }
                if mark && !self.mark(c as u32, &mut ch) {
                    break;
                }
                ch.clusters.push(c as u32);
            }
            return ch;
        }
        loop {
            if c < 2 || c > max {
                ch.problem = Some(format!("the chain points outside the volume (cluster {c})"));
                break;
            }
            if mark && !self.mark(c as u32, &mut ch) {
                break;
            }
            ch.clusters.push(c as u32);
            if ch.clusters.len() as u64 >= limit || (self.cancel)() {
                break;
            }
            match self.fat.next(self.img, c, max) {
                Next::End => break,
                Next::Cluster(n) => c = u64::from(n),
                Next::Unknown => {
                    ch.guessed += 1;
                    c += 1;
                }
                Next::Free => {
                    ch.problem = Some(format!("the chain ends in an empty FAT entry ({c})"));
                    break;
                }
                Next::Bad => {
                    ch.problem = Some(format!("the chain runs into a cluster marked bad ({c})"));
                    break;
                }
                Next::Invalid(v) => {
                    ch.problem = Some(format!("invalid FAT entry 0x{v:X} at cluster {c}"));
                    break;
                }
            }
        }
        ch
    }

    fn dir_chunks(&mut self, loc: DirLoc, path: &[String], mark: bool) -> Vec<Chunk> {
        let cb = self.bt.cluster_bytes();
        let ch = match loc {
            DirLoc::Chain(f) => self.clusters(f, MAX_DIR_BYTES / cb, false, mark),
            DirLoc::ChainLen(f, len) => {
                self.clusters(f, len.min(MAX_DIR_BYTES).div_ceil(cb), false, mark)
            }
            DirLoc::Contig(f, len) => {
                self.clusters(f, len.min(MAX_DIR_BYTES).div_ceil(cb), true, mark)
            }
        };
        if let Some(p) = &ch.problem {
            self.issues.push(Issue::new(
                Severity::Warning,
                "exfat",
                None,
                format!(
                    "directory {}: {p}",
                    drivesalvage_discfs::report::join_path(path)
                ),
            ));
        }
        ch.clusters
            .iter()
            .map(|&c| {
                let pos = self.bt.cluster_offset(c);
                (pos, self.img.read_meta(pos, cb).map_err(|e| e.to_string()))
            })
            .collect()
    }

    /// Read the allocation bitmap and the up-case table named in the root.
    fn system_entry(&mut self, e: &[u8]) {
        let first = u32le(e, 20);
        let len = u64le(e, 24);
        let cb = self.bt.cluster_bytes();
        match e[0] {
            0x81 => {
                // With two FATs there are two bitmaps; take the active one.
                if self.bt.fats == 2 && e[1] & 1 != self.active_bitmap {
                    return;
                }
                let need = self.bt.cluster_count.div_ceil(8);
                if len < need || need > MAX_BITMAP {
                    self.issues.push(Issue::new(
                        Severity::Error,
                        "exfat",
                        None,
                        format!("the allocation bitmap's length ({len} bytes) is invalid"),
                    ));
                    return;
                }
                let ch = self.clusters(first, need.div_ceil(cb), false, true);
                let ch = if (ch.clusters.len() as u64) < need.div_ceil(cb) {
                    self.clusters(first, need.div_ceil(cb), true, true)
                } else {
                    ch
                };
                let mut data = vec![0u8; need as usize];
                let mut known = vec![false; need.div_ceil(cb) as usize];
                for (i, &c) in ch.clusters.iter().enumerate() {
                    let start = i as u64 * cb;
                    if start >= need {
                        break;
                    }
                    let n = cb.min(need - start);
                    if let Ok(d) = self.img.read_meta(self.bt.cluster_offset(c), n) {
                        data[start as usize..(start + n) as usize].copy_from_slice(&d);
                        known[i] = true;
                    }
                }
                let lost = known.iter().filter(|k| !**k).count();
                if lost > 0 {
                    self.issues.push(Issue::new(
                        Severity::Error,
                        "exfat",
                        None,
                        format!(
                            "{lost} cluster(s) of the allocation bitmap were not rescued: \
                             allocation there is unknown"
                        ),
                    ));
                }
                self.bitmap = Bitmap {
                    data,
                    known,
                    chunk: cb,
                };
            }
            0x82 => {
                let want = u32le(e, 4);
                if len == 0 || len > 1 << 20 {
                    return;
                }
                let ch = self.clusters(first, len.div_ceil(cb), false, true);
                let mut buf = Vec::new();
                for &c in &ch.clusters {
                    match self.img.read_meta(self.bt.cluster_offset(c), cb) {
                        Ok(d) => buf.extend_from_slice(&d),
                        Err(_) => return,
                    }
                }
                buf.truncate(len as usize);
                let sum = buf
                    .iter()
                    .fold(0u32, |c, &b| c.rotate_right(1).wrapping_add(u32::from(b)));
                self.upcase = Some((sum == want && buf.len() as u64 == len, len));
            }
            _ => {}
        }
    }

    /// Parse a directory's entry sets.
    fn parse(
        &mut self,
        chunks: &[Chunk],
        root: bool,
        path: &[String],
    ) -> (Vec<Item>, Vec<(u64, String)>) {
        let per = (self.bt.cluster_bytes() / 32) as usize;
        let total = chunks.len() * per;
        let get = |i: usize| -> Option<[u8; 32]> {
            let (_, c) = chunks.get(i / per)?;
            let d = c.as_ref().ok()?;
            let o = (i % per) * 32;
            let mut a = [0u8; 32];
            a.copy_from_slice(d.get(o..o + 32)?);
            Some(a)
        };
        let mut items = Vec::new();
        let lost: Vec<(u64, String)> = chunks
            .iter()
            .filter_map(|(p, c)| c.as_ref().err().map(|e| (*p, e.clone())))
            .collect();
        let mut i = 0;
        while i < total {
            let Some(e) = get(i) else {
                i += 1;
                continue;
            };
            let t = e[0];
            if t == 0 {
                break;
            }
            match t {
                0x81 | 0x82 if root => self.system_entry(&e),
                0x83 if root => {
                    let n = usize::from(e[1]).min(11);
                    let u: Vec<u16> = (0..n).map(|k| u16le(&e, 2 + 2 * k)).collect();
                    self.label = Some(utf16_name(&u)).filter(|s| !s.is_empty());
                }
                0x85 | 0x05 => {
                    let deleted = t == 0x05;
                    if deleted && !self.opts.deleted {
                        i += 1;
                        continue;
                    }
                    let sc = usize::from(e[1]);
                    let mut set = vec![e];
                    let mut ok = (2..=18).contains(&sc);
                    if ok {
                        for k in 1..=sc {
                            match get(i + k) {
                                Some(s) if (s[0] & 0x80 != 0) != deleted && s[0] & 0x40 != 0 => {
                                    set.push(s)
                                }
                                _ => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                    }
                    if ok && set[1][0] & 0x7F != 0x40 {
                        ok = false;
                    }
                    if !ok {
                        i += 1;
                        continue;
                    }
                    let sum_ok = set_checksum(&set) == u16le(&e, 2);
                    if !sum_ok && deleted {
                        // Probably partly overwritten by a newer set.
                        i += 1;
                        continue;
                    }
                    let st = &set[1];
                    let name_len = usize::from(st[3]);
                    let mut units = Vec::new();
                    for s in &set[2..] {
                        if s[0] & 0x7F == 0x41 {
                            for k in 0..15 {
                                units.push(u16le(s, 2 + 2 * k));
                            }
                        }
                    }
                    units.truncate(name_len);
                    let mut name = utf16_name(&units);
                    let mut notes = Vec::new();
                    if name.is_empty() {
                        name = format!("_unnamed_{i}");
                        notes.push("the name entries are empty".into());
                    }
                    if !sum_ok {
                        notes.push("the entry set's checksum is wrong".into());
                        self.issues.push(Issue::new(
                            Severity::Warning,
                            "exfat",
                            None,
                            format!(
                                "{}/{name}: the directory entry set's checksum is wrong",
                                drivesalvage_discfs::report::join_path(path).trim_end_matches('/')
                            ),
                        ));
                    }
                    let attr = u16le(&e, 4);
                    if attr & 0x02 != 0 {
                        notes.push("hidden".into());
                    }
                    if attr & 0x04 != 0 {
                        notes.push("system".into());
                    }
                    if attr & 0x01 != 0 {
                        notes.push("read-only".into());
                    }
                    items.push(Item {
                        name,
                        attr,
                        first: u32le(st, 20),
                        size: u64le(st, 24),
                        valid: u64le(st, 8),
                        contiguous: st[1] & 2 != 0,
                        mtime: ex_time(u32le(&e, 12), e[21], e[23]),
                        deleted,
                        notes,
                    });
                    i += sc + 1;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        (items, lost)
    }

    fn dir(&mut self, loc: DirLoc, path: &[String], depth: usize, in_deleted: bool, lost: bool) {
        if depth > MAX_DEPTH || (self.cancel)() || self.full() {
            return;
        }
        let chunks = self.dir_chunks(loc, path, !in_deleted);
        let root = depth == 0 && !lost && !in_deleted;
        let (items, lost_areas) = self.parse(&chunks, root, path);
        for (pos, why) in lost_areas {
            let mut e = Entry::lost(
                path,
                format!("unreadable directory area at byte {pos}"),
                why,
                Source::ExFat,
            );
            e.reconstructed = lost;
            e.deleted = in_deleted;
            if in_deleted {
                self.deleted.push(e);
            } else {
                self.entries.push(e);
            }
        }
        let mut names: HashSet<String> = HashSet::new();
        for it in items {
            if (self.cancel)() || self.full() {
                return;
            }
            let mut name = it.name.clone();
            let mut n = 1;
            while !names.insert(name.clone()) {
                name = format!("{}~{n}", it.name);
                n += 1;
            }
            let mut comps = path.to_vec();
            comps.push(name);
            if it.deleted || in_deleted {
                self.deleted_item(&it, comps, depth);
            } else {
                self.live_item(&it, comps, depth, lost);
            }
        }
    }

    fn located(&mut self, it: &Item, ch: &Chain, e: &mut Entry) -> u64 {
        let cb = self.bt.cluster_bytes();
        let valid = it.valid.min(it.size);
        let (mut x, covered) = extents_of(&ch.clusters, cb, valid, |c| self.bt.cluster_offset(c));
        if valid < it.size && covered >= valid {
            x.push(Extent::sparse(valid, it.size - valid));
            e.notes.push(format!(
                "bytes {valid}..{} were never written (beyond the valid data length) and read \
                 as zeros",
                it.size
            ));
        }
        e.extents = x;
        if covered >= valid {
            it.size
        } else {
            covered
        }
    }

    fn live_item(&mut self, it: &Item, comps: Vec<String>, depth: usize, lost: bool) {
        let cb = self.bt.cluster_bytes();
        let is_dir = it.attr & 0x10 != 0;
        let mut e = Entry::new(
            comps.clone(),
            if is_dir {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            Source::ExFat,
        );
        e.mtime = it.mtime.clone();
        e.notes = it.notes.clone();
        e.reconstructed = lost;
        e.size = Some(it.size);
        if it.size == 0 {
            if is_dir {
                e.notes.push("empty directory with no clusters".into());
            }
            self.entries.push(e);
            return;
        }
        if it.first < 2 || u64::from(it.first) > self.bt.max_cluster() {
            e.set_unknown(format!("invalid first cluster {}", it.first));
            self.entries.push(e);
            return;
        }
        if is_dir {
            if !self.dirs_seen.insert(it.first) {
                e.set_unknown(format!(
                    "directory loop: cluster {} is already listed",
                    it.first
                ));
                self.entries.push(e);
                return;
            }
            let idx = self.entries.len();
            self.entries.push(e);
            let loc = if it.contiguous {
                DirLoc::Contig(it.first, it.size)
            } else {
                DirLoc::ChainLen(it.first, it.size)
            };
            self.dir(loc, &comps, depth + 1, false, lost);
            let ch = self.clusters(
                it.first,
                it.size.div_ceil(cb).min(MAX_DIR_BYTES / cb),
                it.contiguous,
                false,
            );
            let (x, covered) = extents_of(&ch.clusters, cb, it.size, |c| self.bt.cluster_offset(c));
            let d = &mut self.entries[idx];
            d.extents = x;
            finish_status(d, self.img, covered);
            if !d.is_unknown()
                && self
                    .img
                    .read_meta(self.bt.cluster_offset(it.first), cb.min(it.size))
                    .is_err()
            {
                d.set_unknown("the directory's first cluster was not rescued");
            }
            return;
        }
        let need = it.size.div_ceil(cb);
        let ch = self.clusters(it.first, need, it.contiguous, true);
        let located = self.located(it, &ch, &mut e);
        if let Some(p) = &ch.problem {
            e.notes.push(p.clone());
            self.issues.push(Issue::new(
                Severity::Warning,
                "exfat",
                None,
                format!("{}: {p}", e.path),
            ));
        }
        if ch.cross_linked {
            e.notes
                .push("cross-linked: shares clusters with another file".into());
            self.issues.push(Issue::new(
                Severity::Warning,
                "exfat",
                None,
                format!("{}: cross-linked with another file", e.path),
            ));
        }
        if ch.guessed > 0 {
            e.notes.push(format!(
                "{} cluster(s) placed by assumption (their FAT entries were not rescued)",
                ch.guessed
            ));
            e.reconstructed = true;
        }
        if !it.contiguous {
            e.notes.push("fragmented (stored through the FAT)".into());
        }
        finish_status(&mut e, self.img, located);
        self.entries.push(e);
    }

    /// (free clusters, clusters in range, first free, unknown) of `clusters`.
    fn free_state(&self, clusters: &[u32]) -> (u64, u64, bool, u64) {
        let mut free = 0;
        let mut unknown = 0;
        let mut first_free = false;
        for (i, &c) in clusters.iter().enumerate() {
            let f = match self.bitmap.get(u64::from(c)) {
                Some(a) => !a,
                None => {
                    unknown += 1;
                    false
                }
            };
            if f {
                free += 1;
            }
            if i == 0 {
                first_free = f || self.bitmap.get(u64::from(c)).is_none();
            }
        }
        (free, clusters.len() as u64, first_free, unknown)
    }

    fn deleted_item(&mut self, it: &Item, comps: Vec<String>, depth: usize) {
        let cb = self.bt.cluster_bytes();
        let max = self.bt.max_cluster();
        let is_dir = it.attr & 0x10 != 0;
        let mut e = Entry::new(
            comps.clone(),
            if is_dir {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            Source::ExFat,
        );
        e.deleted = true;
        e.mtime = it.mtime.clone();
        e.notes = it.notes.clone();
        e.size = Some(it.size);
        if it.size == 0 {
            e.recovery = Some(Recovery::Good);
            self.deleted.push(e);
            return;
        }
        if it.first < 2 || u64::from(it.first) > max {
            e.recovery = Some(Recovery::Poor);
            e.notes.push(format!(
                "its first cluster ({}) is outside the volume",
                it.first
            ));
            self.deleted.push(e);
            return;
        }
        let need = it
            .size
            .div_ceil(cb)
            .min(if is_dir { MAX_DIR_BYTES / cb } else { u64::MAX });
        // The clusters: exact for a contiguous file; for a fragmented one the
        // FAT chain if it is still there and consistent, else a guess.
        let mut exact = it.contiguous;
        let mut ch = self.clusters(it.first, need, true, false);
        if !it.contiguous {
            let f = self.clusters(it.first, need, false, false);
            if f.clusters.len() as u64 == need && f.problem.is_none() && f.guessed == 0 && need > 1
            {
                let distinct: HashSet<u32> = f.clusters.iter().copied().collect();
                if distinct.len() == f.clusters.len() {
                    ch = f;
                    exact = true;
                    e.notes
                        .push("its cluster chain was still in the FAT".into());
                }
            } else if need == 1 {
                exact = true;
            }
        }
        let (free, n, first_free, unknown) = self.free_state(&ch.clusters);
        let rating = if !first_free {
            e.notes.push(
                "its first cluster is in use by another file: the data is most likely gone".into(),
            );
            Recovery::Poor
        } else if free == need && n == need && exact {
            Recovery::Good
        } else {
            if unknown > 0 {
                e.notes.push(format!(
                    "the allocation of {unknown} cluster(s) is unknown (bitmap not rescued)"
                ));
            }
            if n - free - unknown > 0 {
                e.notes.push(format!(
                    "{} of its {need} cluster(s) are in use again",
                    n - free - unknown
                ));
            }
            if !exact {
                e.notes.push(
                    "it was fragmented and its chain is gone: consecutive clusters are assumed"
                        .into(),
                );
            }
            Recovery::Partial
        };
        e.recovery = Some(rating);
        if is_dir {
            let ok = rating != Recovery::Poor
                && self.dirs_seen.insert(it.first)
                && self
                    .img
                    .read_meta(self.bt.cluster_offset(it.first), 32)
                    .is_ok_and(|b| matches!(b[0], 0x85 | 0x05 | 0x00 | 0xC0 | 0x40 | 0xC1 | 0x41));
            let (x, _) = extents_of(&ch.clusters, cb, it.size, |c| self.bt.cluster_offset(c));
            e.extents = x;
            drivesalvage_discfs::report::assess(&mut e, self.img);
            self.deleted.push(e);
            if ok {
                let loc = DirLoc::Contig(it.first, it.size);
                let loc = if exact && !it.contiguous {
                    DirLoc::ChainLen(it.first, it.size)
                } else {
                    loc
                };
                self.dir(loc, &comps, depth + 1, true, false);
            }
            return;
        }
        let located = self.located(it, &ch, &mut e);
        finish_status(&mut e, self.img, located);
        self.deleted.push(e);
    }

    /// Runs of clusters the bitmap marks as used that nothing reached.
    fn lost_clusters(&mut self) {
        let cb = self.bt.cluster_bytes();
        let in_image = (self.img.size().saturating_sub(self.bt.cluster_offset(2)) / cb) + 1;
        let max = self.bt.max_cluster().min(in_image);
        let mut runs: Vec<(u32, u64)> = Vec::new();
        let mut c = 2u64;
        while c <= max {
            if c.is_multiple_of(65536) && (self.cancel)() {
                return;
            }
            if self.bitmap.get(c) == Some(true) && !self.used.get(c) {
                match runs.last_mut() {
                    Some((s, n)) if u64::from(*s) + *n == c => *n += 1,
                    _ => runs.push((c as u32, 1)),
                }
            }
            c += 1;
        }
        if runs.is_empty() {
            return;
        }
        let base =
            if self.entries.iter().any(|e| {
                e.components.len() == 1 && e.components[0].eq_ignore_ascii_case("LOST.DIR")
            }) {
                "LOST.DIR.1".to_string()
            } else {
                "LOST.DIR".to_string()
            };
        let mut e = Entry::new(vec![base.clone()], EntryKind::Directory, Source::ExFat);
        e.reconstructed = true;
        e.notes
            .push("not on the volume: holds what the lost cluster scan found".into());
        self.entries.push(e);
        let (mut n_dir, mut n_file, mut skipped) = (0, 0, 0);
        let mut queue: std::collections::VecDeque<(u32, u64)> = runs.into();
        while let Some((first, n)) = queue.pop_front() {
            // Part of the run may have been taken by a directory found in
            // it: the rest splits into runs of what is still unreached.
            let mut subs: Vec<(u32, u64)> = Vec::new();
            for c in u64::from(first)..u64::from(first) + n {
                if self.used.get(c) {
                    continue;
                }
                match subs.last_mut() {
                    Some((s, k)) if u64::from(*s) + *k == c => *k += 1,
                    _ => subs.push((c as u32, 1)),
                }
            }
            if subs.len() != 1 || subs[0] != (first, n) {
                for s in subs.into_iter().rev() {
                    queue.push_front(s);
                }
                continue;
            }
            if n_dir + n_file >= MAX_LOST || self.full() || (self.cancel)() {
                skipped += 1;
                continue;
            }
            // A run that starts with a valid file entry set is a directory.
            let is_dir = self
                .img
                .read_meta(self.bt.cluster_offset(first), cb)
                .ok()
                .is_some_and(|b| {
                    let sc = usize::from(b[1]);
                    b[0] == 0x85 && (2..=18).contains(&sc) && b.len() >= 32 * (sc + 1) && {
                        let set: Vec<[u8; 32]> = (0..=sc)
                            .map(|k| {
                                let mut a = [0u8; 32];
                                a.copy_from_slice(&b[32 * k..32 * k + 32]);
                                a
                            })
                            .collect();
                        set_checksum(&set) == u16le(&b, 2)
                    }
                });
            if is_dir {
                n_dir += 1;
                let comps = vec![base.clone(), format!("DIR{n_dir:04}")];
                let mut d = Entry::new(comps.clone(), EntryKind::Directory, Source::ExFat);
                d.reconstructed = true;
                d.notes.push(
                    "a directory found in clusters no other directory refers to (its parent \
                     was lost); its own name is unknown"
                        .into(),
                );
                self.entries.push(d);
                self.dirs_seen.insert(first);
                // Its length is unknown: read its first cluster; the rest of
                // the run is examined again.
                self.dir(DirLoc::Contig(first, cb), &comps, 1, false, true);
                if n > 1 {
                    queue.push_front((first + 1, n - 1));
                }
                continue;
            }
            n_file += 1;
            let clusters: Vec<u32> = (0..n).map(|i| first + i as u32).collect();
            for &c in &clusters {
                self.used.set(u64::from(c));
            }
            let size = n * cb;
            let mut f = Entry::new(
                vec![base.clone(), format!("FILE{n_file:04}.CHK")],
                EntryKind::File,
                Source::ExFat,
            );
            f.reconstructed = true;
            f.size = Some(size);
            f.extents = extents_of(&clusters, cb, size, |c| self.bt.cluster_offset(c)).0;
            f.notes.push(format!(
                "lost clusters {first}..{}: the bitmap marks them as used but no directory \
                 refers to them (name and exact size unknown)",
                u64::from(first) + n - 1
            ));
            finish_status(&mut f, self.img, size);
            self.entries.push(f);
        }
        self.issues.push(Issue::new(
            Severity::Warning,
            "exfat",
            None,
            format!(
                "{n_file} run(s) of lost clusters and {n_dir} lost director(y/ies) listed under \
                 /{base}{}",
                if skipped > 0 {
                    format!(" ({skipped} more not listed)")
                } else {
                    String::new()
                }
            ),
        ));
    }
}

/// Test volumes (for this crate's and its users' tests).
#[doc(hidden)]
pub mod testimg;
#[cfg(test)]
mod tests;
