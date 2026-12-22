// SPDX-License-Identifier: GPL-3.0-or-later
//! UDF directory tree: File Set Descriptor, directories of File Identifier
//! Descriptors, and each file's entry.
//!
//! # Provenance
//!
//! Written from ECMA-167 3rd edition and OSTA UDF 2.60:
//! - 4/14.1 File Set Descriptor (root directory ICB long_ad at byte 400, file set
//!   identifier at 304);
//! - 4/14.4 File Identifier Descriptor: file characteristics (bit 0 hidden,
//!   1 directory, 2 deleted, 3 parent, 4 metadata), L_FI, ICB long_ad, L_IU,
//!   identifier, padding to a multiple of 4 bytes (4/14.4.9); 4/8.6 a directory
//!   is a byte stream of FIDs that may cross block boundaries;
//! - UDF 2.3.4 (FID), 2.3.6 (file entry), 2.3.10 (allocation descriptors).
//!
//! No UDF implementation's source code was read.
//!
//! A directory sector that was not rescued loses the FIDs recorded in it; the walk
//! reports a lost area and resynchronises on the next valid FID tag (tag
//! identifier 257 with a correct checksum and CRC at a 4-byte boundary).

use std::collections::HashSet;
use std::io::{Read, Seek};

use crate::bytes::{le16, le32, round_up, slice, u8_at};
use crate::image::DiscImage;
use crate::image::{BadRanges, ByteRange, SECTOR};
use crate::report::{join_path, Entry, EntryKind, ExtentKind, Issue, Severity, Source};

use super::desc::{check_tag, check_tag_header, cs0, TAG_FID};
use super::icb::{file_map, parse_icb, Icb, FT_DIR, FT_FILE, FT_REALTIME, FT_SYMLINK};
use super::part::Partitions;

const AREA: &str = "udf";
const MAX_DEPTH: usize = 256;
const MAX_DIR_BYTES: u64 = 64 << 20;

const FID_HIDDEN: u8 = 0x01;
const FID_DIR: u8 = 0x02;
const FID_DELETED: u8 = 0x04;
const FID_PARENT: u8 = 0x08;
const FID_METADATA: u8 = 0x10;

pub(crate) struct Walk<'a, R> {
    pub img: &'a mut DiscImage<R>,
    pub parts: &'a Partitions,
    pub entries: Vec<Entry>,
    pub issues: Vec<Issue>,
    /// Directories already listed.
    pub visited: HashSet<(u16, u32)>,
    /// Path of the directory [`Walk::run`] starts from (empty: the root).
    pub base: Vec<String>,
}

/// A directory to list.
struct Dir {
    icb: Icb,
    pref: u16,
    abs: u64,
    comps: Vec<String>,
    depth: usize,
}

impl<'a, R: Read + Seek> Walk<'a, R> {
    pub fn new(img: &'a mut DiscImage<R>, parts: &'a Partitions) -> Self {
        Walk {
            img,
            parts,
            entries: Vec::new(),
            issues: Vec::new(),
            visited: HashSet::new(),
            base: Vec::new(),
        }
    }

    /// Read and parse the ICB at `(pref, lbn)`. Returns it with the disc position
    /// it was read from.
    fn load(&mut self, pref: u16, lbn: u32, path: &str) -> Result<(Icb, u64), String> {
        let (b, abs) = self
            .parts
            .read(self.img, pref, lbn, self.parts.bs)
            .map_err(|e| format!("file entry unreadable: {e}"))?;
        let icb = parse_icb(&b).map_err(|e| format!("{e} (sector {})", abs / SECTOR))?;
        if icb.tag_location != lbn {
            self.issues.push(Issue::new(
                Severity::Warning,
                AREA,
                Some(abs / SECTOR),
                format!(
                    "{path}: file entry tag location {} differs from its address {lbn}",
                    icb.tag_location
                ),
            ));
        }
        Ok((icb, abs))
    }

    /// Walk from the root directory ICB. `false` if the root is unusable.
    pub fn run(&mut self, root: (u16, u32)) -> bool {
        let (icb, abs) = match self.load(root.0, root.1, "/") {
            Ok(x) => x,
            Err(e) => {
                self.issues.push(Issue::new(
                    Severity::Error,
                    AREA,
                    None,
                    format!("root directory: {e}"),
                ));
                return false;
            }
        };
        if icb.file_type != FT_DIR {
            self.issues.push(Issue::new(
                Severity::Error,
                AREA,
                Some(abs / SECTOR),
                format!("root directory entry has file type {}", icb.file_type),
            ));
            return false;
        }
        self.visited.insert(root);
        let mut stack = vec![Dir {
            icb,
            pref: root.0,
            abs,
            comps: self.base.clone(),
            depth: 0,
        }];
        let mut root_ok = true;
        let mut first = true;
        while let Some(d) = stack.pop() {
            let (subdirs, ok) = self.list(d);
            if first {
                root_ok = ok;
                first = false;
            }
            stack.extend(subdirs.into_iter().rev());
        }
        root_ok
    }

    /// Read a directory's stream: the bytes, and the stream ranges not rescued.
    fn stream(&mut self, extents: &[crate::report::Extent]) -> (Vec<u8>, BadRanges) {
        let mut out = Vec::new();
        let mut bad = Vec::new();
        for x in extents {
            let start = out.len() as u64;
            match (x.kind, x.disc_offset) {
                (ExtentKind::Sparse, _) | (_, None) => out.resize(out.len() + x.length as usize, 0),
                (_, Some(d)) => {
                    // Sector-aligned pieces, so one bad sector loses only itself.
                    let mut p = d;
                    let end = d + x.length;
                    while p < end {
                        let n = (SECTOR - p % SECTOR).min(end - p);
                        match self.parts.read_abs(self.img, p, n) {
                            Ok((b, _)) => out.extend_from_slice(&b),
                            Err(_) => {
                                let s = out.len() as u64;
                                out.resize(out.len() + n as usize, 0);
                                bad.push(ByteRange::new(s, s + n));
                            }
                        }
                        p += n;
                    }
                }
            }
            debug_assert_eq!(out.len() as u64, start + x.length);
        }
        (out, BadRanges::from_ranges(bad))
    }

    /// Next offset at or after `from` (a multiple of 4) where a valid FID starts
    /// in rescued bytes.
    fn resync(s: &[u8], bad: &BadRanges, from: u64) -> Option<usize> {
        let mut o = usize::try_from(round_up(from, 4)).ok()?;
        while o + 38 <= s.len() {
            if !bad.overlaps(o as u64, o as u64 + 38) && check_tag(&s[o..], &[TAG_FID]).is_ok() {
                return Some(o);
            }
            o += 4;
        }
        None
    }

    fn lost(&mut self, comps: &[String], what: String, reason: String, sector: Option<u64>) {
        self.issues.push(Issue::new(
            Severity::Error,
            AREA,
            sector,
            format!("directory {}: {reason}", join_path(comps)),
        ));
        self.entries
            .push(Entry::lost(comps, what, reason, Source::Udf));
    }

    /// Sector of stream offset `o`.
    fn sector_of(extents: &[crate::report::Extent], o: u64) -> Option<u64> {
        extents
            .iter()
            .find(|x| x.file_offset <= o && o < x.file_end())
            .and_then(|x| x.disc_offset.map(|d| (d + (o - x.file_offset)) / SECTOR))
    }

    /// List one directory; returns its subdirectories and whether its stream
    /// could be mapped.
    fn list(&mut self, d: Dir) -> (Vec<Dir>, bool) {
        let path = join_path(&d.comps);
        let fm = match file_map(self.img, self.parts, &d.icb, d.pref, d.abs) {
            Ok(f) => f,
            Err(e) => {
                self.lost(
                    &d.comps,
                    "unmappable directory".into(),
                    format!("cannot locate the directory's contents: {e}"),
                    Some(d.abs / SECTOR),
                );
                return (Vec::new(), false);
            }
        };
        if d.icb.info_len > MAX_DIR_BYTES {
            self.lost(
                &d.comps,
                "oversized directory".into(),
                format!("directory size {} is implausible", d.icb.info_len),
                Some(d.abs / SECTOR),
            );
            return (Vec::new(), false);
        }
        let (s, bad) = self.stream(&fm.extents);
        let mut subdirs = Vec::new();
        let len = s.len();
        let mut o = 0usize;
        while o + 38 <= len {
            let o64 = o as u64;
            if let Some(b) = bad.intersect(o64, o64 + 38).first().copied() {
                self.lost_at(&d.comps, &fm.extents, &bad, b);
                match Self::resync(&s, &bad, b.end) {
                    Some(n) => o = n,
                    None => break,
                }
                continue;
            }
            let fid = &s[o..];
            // Checksum first, then the extent of the FID: a FID that runs into an
            // unrescued sector is lost, not corrupt.
            let header = check_tag_header(fid, &[TAG_FID]);
            if header.is_ok() {
                let l_fi = usize::from(u8_at(fid, 19).unwrap_or(0));
                let l_iu = usize::from(le16(fid, 36).unwrap_or(0));
                let total = round_up((38 + l_iu + l_fi) as u64, 4);
                if let Some(b) = bad.intersect(o64, o64 + total).first().copied() {
                    self.lost_at(&d.comps, &fm.extents, &bad, b);
                    match Self::resync(&s, &bad, b.end) {
                        Some(n) => o = n,
                        None => break,
                    }
                    continue;
                }
            }
            if let Err(e) = header.and_then(|_| check_tag(fid, &[TAG_FID])) {
                let sector = Self::sector_of(&fm.extents, o64);
                let next = Self::resync(&s, &bad, o64 + 4);
                self.lost(
                    &d.comps,
                    format!("unparseable directory data at offset {o}"),
                    format!(
                        "invalid file identifier descriptor at offset {o} ({e}); {}",
                        if next.is_some() {
                            "skipped to the next valid one"
                        } else {
                            "rest of the directory skipped"
                        }
                    ),
                    sector,
                );
                match next {
                    Some(n) => o = n,
                    None => break,
                }
                continue;
            }
            let chars = u8_at(fid, 18).unwrap_or(0);
            let l_fi = usize::from(u8_at(fid, 19).unwrap_or(0));
            let l_iu = usize::from(le16(fid, 36).unwrap_or(0));
            let total = round_up((38 + l_iu + l_fi) as u64, 4) as usize;
            if o + total > len {
                self.lost(
                    &d.comps,
                    format!("truncated directory data at offset {o}"),
                    format!("file identifier descriptor at offset {o} runs past the directory end"),
                    Self::sector_of(&fm.extents, o64),
                );
                break;
            }
            let icb_lbn = le32(fid, 24).unwrap_or(0);
            let icb_pref = le16(fid, 28).unwrap_or(0);
            let name_raw = slice(fid, 38 + l_iu, l_fi).unwrap_or(&[]);
            o += total;
            if chars & (FID_DELETED | FID_PARENT | FID_METADATA) != 0 {
                continue;
            }
            let name = match cs0(name_raw) {
                Ok(n) if !n.is_empty() => n,
                Ok(_) => "<empty name>".to_string(),
                Err(e) => {
                    self.issues.push(Issue::new(
                        Severity::Warning,
                        AREA,
                        Self::sector_of(&fm.extents, o64),
                        format!("{path}: file name not decodable ({e})"),
                    ));
                    format!("<undecodable name at offset {o64}>")
                }
            };
            let mut comps = d.comps.clone();
            comps.push(name);
            if let Some(sub) = self.child(comps, chars, icb_pref, icb_lbn, d.depth) {
                subdirs.push(sub);
            }
        }
        (subdirs, true)
    }

    fn lost_at(
        &mut self,
        comps: &[String],
        extents: &[crate::report::Extent],
        bad: &BadRanges,
        b: ByteRange,
    ) {
        // Report the whole bad range once.
        let whole = bad
            .intersect(b.start, b.end.max(b.start + 1))
            .first()
            .copied()
            .unwrap_or(b);
        let first = Self::sector_of(extents, whole.start);
        let n = whole.len().div_ceil(SECTOR);
        self.lost(
            comps,
            format!(
                "unreadable directory data at sector {}",
                first.map_or("?".to_string(), |s| s.to_string())
            ),
            format!(
                "{n} sector(s) of directory data not rescued (offset {}); entries recorded there \
                 are lost",
                whole.start
            ),
            first,
        );
    }

    /// Handle one FID's target.
    fn child(
        &mut self,
        comps: Vec<String>,
        chars: u8,
        pref: u16,
        lbn: u32,
        depth: usize,
    ) -> Option<Dir> {
        let fid_dir = chars & FID_DIR != 0;
        let path = join_path(&comps);
        let mut e = Entry::new(
            comps.clone(),
            if fid_dir {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            Source::Udf,
        );
        if chars & FID_HIDDEN != 0 {
            e.notes.push("hidden".into());
        }
        let (icb, abs) = match self.load(pref, lbn, &path) {
            Ok(x) => x,
            Err(msg) => {
                let sector = self
                    .parts
                    .locate(pref, lbn, 1)
                    .ok()
                    .and_then(|r| r.first().map(|x| x.0 / SECTOR));
                self.issues.push(Issue::new(
                    Severity::Error,
                    AREA,
                    sector,
                    format!("{path}: {msg}"),
                ));
                e.set_unknown(msg);
                self.entries.push(e);
                return None;
            }
        };
        e.kind = match icb.file_type {
            FT_DIR => EntryKind::Directory,
            FT_FILE | FT_REALTIME | 0 => EntryKind::File,
            FT_SYMLINK => EntryKind::Symlink,
            _ => EntryKind::Other,
        };
        if (e.kind == EntryKind::Directory) != fid_dir {
            self.issues.push(Issue::new(
                Severity::Warning,
                AREA,
                Some(abs / SECTOR),
                format!(
                    "{path}: directory flag in the FID disagrees with file type {}",
                    icb.file_type
                ),
            ));
        }
        e.size = Some(icb.info_len);
        e.mtime = icb.mtime.clone();
        e.mode = Some(icb.posix_mode());
        if icb.file_type == FT_REALTIME {
            e.notes.push("real-time file".into());
        }
        if e.kind == EntryKind::Symlink {
            e.notes.push("symlink".into());
        }
        match file_map(self.img, self.parts, &icb, pref, abs) {
            Ok(fm) => {
                e.extents = fm.extents;
                e.notes.extend(fm.notes);
            }
            Err(msg) => {
                self.issues.push(Issue::new(
                    Severity::Error,
                    AREA,
                    Some(abs / SECTOR),
                    format!("{path}: {msg}"),
                ));
                e.set_unknown(msg);
                self.entries.push(e);
                return None;
            }
        }
        let is_dir = e.kind == EntryKind::Directory;
        self.entries.push(e);
        if !is_dir {
            return None;
        }
        if !self.visited.insert((pref, lbn)) {
            self.issues.push(Issue::new(
                Severity::Warning,
                AREA,
                Some(abs / SECTOR),
                format!("{path}: directory already listed (loop?); not followed"),
            ));
            return None;
        }
        if depth + 1 > MAX_DEPTH {
            self.issues.push(Issue::new(
                Severity::Error,
                AREA,
                Some(abs / SECTOR),
                format!("{path}: nested too deeply; not followed"),
            ));
            return None;
        }
        Some(Dir {
            icb,
            pref,
            abs,
            comps,
            depth: depth + 1,
        })
    }
}
