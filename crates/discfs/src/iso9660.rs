// SPDX-License-Identifier: GPL-3.0-or-later
//! ISO 9660 with Joliet and Rock Ridge: volume descriptors and directory trees.
//!
//! # Provenance
//!
//! Written from the public standards:
//! - ECMA-119 4th edition (June 2019), "Volume and File Structure of CDROM for
//!   Information Interchange": 6.2.1 (system area, volume descriptors from logical
//!   sector 16), 6.5 (file sections, multi-extent files), 6.6 (interleaving: file
//!   unit size and interleave gap), 7.1-7.3 (numeric formats), 8.1 (volume
//!   descriptor header, type codes 0/1/2/3/255), 8.2 (boot record), 8.4 (primary
//!   volume descriptor field positions), 8.5 (supplementary volume descriptor,
//!   escape sequences), 9.1 (directory record, including 9.1.5 recording date and
//!   9.1.6 file flags), 7.5 / 7.6 (file identifiers, `;` version separator), and
//!   6.8.1.1 (a directory record does not cross a logical sector boundary; a zero
//!   length byte means the rest of the sector is unused).
//! - "Joliet Specification", Microsoft, 22 May 1995: SVD escape sequences
//!   `%/@`, `%/C`, `%/E` for UCS-2 levels 1-3, identifiers in big-endian UCS-2.
//! - El Torito "Bootable CD-ROM Format Specification" 1.0 (Phoenix/IBM, 1995),
//!   section 2.0: boot record volume descriptor identifier.
//! - IEEE P1281 / P1282 (SUSP / Rock Ridge), see [`crate::susp`].
//!
//! No ISO 9660 implementation's source code was read.

use std::collections::HashSet;
use std::io::{Read, Seek};

use serde::Serialize;

use crate::bytes::{both16, both32, both32_consistent, slice, u8_at};
use crate::image::{DiscImage, ReadError, SECTOR};
use crate::report::{Entry, EntryKind, Extent, Issue, Severity, Source};
use crate::susp;

/// First logical sector of the volume descriptor set (ECMA-119 6.2.1, for
/// 2048-byte sectors).
pub const VD_START: u64 = 16;
/// Most volume descriptor sectors examined.
const MAX_VDS: u64 = 64;
/// Deepest directory nesting followed.
const MAX_DEPTH: usize = 128;
/// Largest directory read (64 MiB of records).
const MAX_DIR_BYTES: u64 = 64 << 20;
/// Most extents built for one interleaved file.
const MAX_INTERLEAVE_EXTENTS: u64 = 1 << 16;

/// What the volume descriptors say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct IsoInfo {
    /// Volume identifier from the primary volume descriptor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    /// Volume identifier from the Joliet descriptor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub joliet_volume_id: Option<String>,
    /// Volume space size in logical blocks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_blocks: Option<u32>,
    /// Logical block size.
    pub block_size: u32,
    /// Joliet level (1-3), when a Joliet descriptor was found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub joliet_level: Option<u8>,
    /// Rock Ridge extensions in use on the primary tree.
    pub rock_ridge: bool,
    /// An El Torito boot record is present.
    pub el_torito: bool,
    /// Sector of the primary volume descriptor used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pvd_sector: Option<u64>,
}

/// The ISO 9660 side of a disc.
#[derive(Debug, Clone, Default)]
pub struct IsoVolume {
    /// Descriptor summary.
    pub info: IsoInfo,
    /// The primary tree (names from Rock Ridge when present).
    pub primary: Option<Vec<Entry>>,
    /// The Joliet tree.
    pub joliet: Option<Vec<Entry>>,
    /// Problems found.
    pub issues: Vec<Issue>,
}

impl IsoVolume {
    /// The preferred tree: Rock Ridge, then Joliet, then plain ISO 9660 names.
    /// A tree whose root could not be read is passed over.
    pub fn best(&self) -> Option<(Source, &Vec<Entry>)> {
        let p = self.primary.as_ref().map(|t| {
            let s = if self.info.rock_ridge {
                Source::RockRidge
            } else {
                Source::Iso9660
            };
            (s, t)
        });
        let j = self.joliet.as_ref().map(|t| (Source::Joliet, t));
        match (p, j) {
            (Some(p), _) if self.info.rock_ridge => Some(p),
            (_, Some(j)) => Some(j),
            (p, None) => p,
        }
    }
}

/// One directory record (ECMA-119 9.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirRecord {
    pub xar_len: u8,
    pub location: u32,
    pub data_len: u32,
    pub date: [u8; 7],
    pub flags: u8,
    pub file_unit: u8,
    pub gap: u8,
    pub name: Vec<u8>,
    pub su: Vec<u8>,
}

const FLAG_HIDDEN: u8 = 0x01;
const FLAG_DIR: u8 = 0x02;
const FLAG_ASSOCIATED: u8 = 0x04;
const FLAG_MULTI_EXTENT: u8 = 0x80;

/// Parse a record from `b`, which starts at the length byte. `None` if the record
/// is malformed or does not fit.
pub(crate) fn parse_record(b: &[u8]) -> Option<DirRecord> {
    let len = usize::from(u8_at(b, 0)?);
    if len < 34 {
        return None;
    }
    let r = slice(b, 0, len)?;
    let len_fi = usize::from(r[32]);
    if len_fi == 0 || 33 + len_fi > len {
        return None;
    }
    let su_start = (33 + len_fi + usize::from(len_fi % 2 == 0)).min(len);
    let mut date = [0u8; 7];
    date.copy_from_slice(&r[18..25]);
    Some(DirRecord {
        xar_len: r[1],
        location: both32(r, 2)?,
        data_len: both32(r, 10)?,
        date,
        flags: r[25],
        file_unit: r[26],
        gap: r[27],
        name: r[33..33 + len_fi].to_vec(),
        su: r[su_start..].to_vec(),
    })
}

/// ECMA-119 9.1.5 seven-byte recording date, as ISO 8601. `None` when unset.
pub(crate) fn iso_date(t: &[u8]) -> Option<String> {
    let t = slice(t, 0, 7)?;
    if t[..6].iter().all(|&b| b == 0) {
        return None;
    }
    let off = i32::from(t[6] as i8) * 15;
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}",
        1900 + u32::from(t[0]),
        t[1],
        t[2],
        t[3],
        t[4],
        t[5],
        susp::tz(off)
    ))
}

/// Decode a file identifier and drop the `;` version (ECMA-119 7.5.1) and a
/// trailing `.` left when there is no extension.
pub(crate) fn decode_name(raw: &[u8], joliet: bool) -> String {
    let mut s: String = if joliet {
        char::decode_utf16(
            raw.as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes([c[0], c[1]])),
        )
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
    } else {
        raw.iter().map(|&b| char::from(b)).collect()
    };
    if let Some(i) = s.rfind(';') {
        if s[i + 1..].chars().all(|c| c.is_ascii_digit()) {
            s.truncate(i);
        }
    }
    if s.len() > 1 && s.ends_with('.') {
        s.pop();
    }
    s
}

/// A volume descriptor's identifier (`CD001`, `BEA01`, `NSR02`, ...), when the
/// sector looks like one (ECMA-119 8.1 / ECMA-167 2/9.1).
pub(crate) fn vd_ident(sector: &[u8]) -> Option<[u8; 5]> {
    let id = slice(sector, 1, 5)?;
    if id
        .iter()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        let mut a = [0u8; 5];
        a.copy_from_slice(id);
        Some(a)
    } else {
        None
    }
}

fn text_field(b: &[u8], off: usize, len: usize) -> Option<String> {
    let s = String::from_utf8_lossy(slice(b, off, len)?)
        .trim_end_matches([' ', '\0'])
        .to_string();
    (!s.is_empty()).then_some(s)
}

fn joliet_field(b: &[u8], off: usize, len: usize) -> Option<String> {
    let s = decode_name(slice(b, off, len)?, true)
        .trim_end_matches([' ', '\0'])
        .to_string();
    (!s.is_empty()).then_some(s)
}

/// Read the ISO 9660 side. `None` if there is no `CD001` descriptor and nothing
/// suggests there should be one.
pub fn read<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<IsoVolume> {
    read_at(img, VD_START)
}

/// [`read`] with the volume descriptor set starting at sector `vd_start`. A
/// CD written in several sessions carries a volume descriptor set in each
/// session, 16 sectors after the session's first track starts (ECMA-119
/// 6.2.1 counted from that track), while directory and file locations are
/// absolute disc sectors; the last session's set describes the disc as the
/// writer left it (observed on a Kodak Picture CD: two sessions, the second
/// set at LBA 199083 for a track at 199067).
pub fn read_at<R: Read + Seek>(img: &mut DiscImage<R>, vd_start: u64) -> Option<IsoVolume> {
    let mut v = IsoVolume::default();
    let mut pvd: Option<(u64, Vec<u8>)> = None;
    let mut svd: Option<(u64, Vec<u8>, u8)> = None;
    let mut unreadable = Vec::new();
    let mut found = false;
    for s in vd_start..vd_start.saturating_add(MAX_VDS) {
        let b = match img.read_sectors(s, 1) {
            Ok(b) => b,
            Err(ReadError::Bad(_)) => {
                unreadable.push(s);
                continue;
            }
            Err(_) => break,
        };
        if vd_ident(&b) != Some(*b"CD001") {
            break;
        }
        found = true;
        match b[0] {
            0 => {
                if slice(&b, 7, 23) == Some(b"EL TORITO SPECIFICATION") {
                    v.info.el_torito = true;
                }
            }
            1 if pvd.is_none() => pvd = Some((s, b)),
            2 if svd.is_none() => {
                // Joliet: escape sequence %/@, %/C or %/E (Joliet spec, SVD 88-120).
                let esc = slice(&b, 88, 3).unwrap_or(&[]);
                let level = match esc {
                    [0x25, 0x2F, 0x40] => Some(1),
                    [0x25, 0x2F, 0x43] => Some(2),
                    [0x25, 0x2F, 0x45] => Some(3),
                    _ => None,
                };
                if let Some(l) = level {
                    svd = Some((s, b, l));
                }
            }
            255 => break,
            _ => {}
        }
    }
    for &s in &unreadable {
        v.issues.push(Issue::new(
            if found || pvd.is_none() {
                Severity::Error
            } else {
                Severity::Warning
            },
            "iso9660",
            Some(s),
            "volume descriptor sector unreadable",
        ));
    }
    if !found && unreadable.is_empty() {
        return None;
    }
    if !found {
        v.issues.push(Issue::new(
            Severity::Error,
            "iso9660",
            Some(vd_start),
            "no ISO 9660 volume descriptor could be read",
        ));
        return Some(v);
    }

    let bs_from = |b: &[u8]| -> u32 { u32::from(both16(b, 128).unwrap_or(0)) };
    let mut block_size = 0;
    if let Some((s, b)) = &pvd {
        v.info.pvd_sector = Some(*s);
        v.info.volume_id = text_field(b, 40, 32);
        v.info.volume_blocks = both32(b, 80);
        if !both32_consistent(b, 80) {
            v.issues.push(Issue::new(
                Severity::Warning,
                "iso9660",
                Some(*s),
                "volume space size halves disagree",
            ));
        }
        block_size = bs_from(b);
    }
    if let Some((_, b, l)) = &svd {
        v.info.joliet_level = Some(*l);
        v.info.joliet_volume_id = joliet_field(b, 40, 32);
        if block_size == 0 {
            block_size = bs_from(b);
        }
    }
    if !matches!(block_size, 512 | 1024 | 2048) {
        if pvd.is_some() || svd.is_some() {
            v.issues.push(Issue::new(
                Severity::Warning,
                "iso9660",
                v.info.pvd_sector,
                format!("logical block size {block_size} is invalid; assuming 2048"),
            ));
        }
        block_size = 2048;
    }
    v.info.block_size = block_size;
    let bs = u64::from(block_size);
    if let Some(n) = v.info.volume_blocks {
        let need = u64::from(n) * bs;
        if need > img.size() {
            v.issues.push(Issue::new(
                Severity::Warning,
                "iso9660",
                None,
                format!(
                    "the volume is {need} bytes but the image holds {}; the image may be \
                     truncated",
                    img.size()
                ),
            ));
        }
    }

    if let Some((s, b)) = &pvd {
        match slice(b, 156, 34).and_then(parse_record) {
            Some(root) => {
                let mut w = Walker::new(img, bs, false);
                w.detect_susp(&root);
                w.walk(&root);
                v.info.rock_ridge = w.rr_seen;
                let src = if w.rr_seen {
                    Source::RockRidge
                } else {
                    Source::Iso9660
                };
                for e in &mut w.entries {
                    e.source = src;
                }
                v.issues.append(&mut w.issues);
                v.primary = Some(w.entries);
            }
            None => v.issues.push(Issue::new(
                Severity::Error,
                "iso9660",
                Some(*s),
                "primary volume descriptor has an invalid root directory record",
            )),
        }
    } else {
        v.issues.push(Issue::new(
            Severity::Error,
            "iso9660",
            None,
            "no readable primary volume descriptor",
        ));
    }
    if let Some((s, b, _)) = &svd {
        match slice(b, 156, 34).and_then(parse_record) {
            Some(root) => {
                let mut w = Walker::new(img, bs, true);
                w.walk(&root);
                v.issues.append(&mut w.issues);
                v.joliet = Some(w.entries);
            }
            None => v.issues.push(Issue::new(
                Severity::Error,
                "joliet",
                Some(*s),
                "Joliet descriptor has an invalid root directory record",
            )),
        }
    }
    Some(v)
}

/// A file whose sections (multi-extent) are being collected.
struct Pending {
    entry: Entry,
    name: Vec<u8>,
    sections: usize,
}

struct Walker<'a, R> {
    img: &'a mut DiscImage<R>,
    bs: u64,
    joliet: bool,
    area: &'static str,
    /// `LEN_SKP` when SUSP is in use on this tree.
    susp: Option<u8>,
    rr_seen: bool,
    entries: Vec<Entry>,
    issues: Vec<Issue>,
    visited: HashSet<u64>,
    su_problems: usize,
}

impl<'a, R: Read + Seek> Walker<'a, R> {
    fn new(img: &'a mut DiscImage<R>, bs: u64, joliet: bool) -> Self {
        Walker {
            img,
            bs,
            joliet,
            area: if joliet { "joliet" } else { "iso9660" },
            susp: None,
            rr_seen: false,
            entries: Vec::new(),
            issues: Vec::new(),
            visited: HashSet::new(),
            su_problems: 0,
        }
    }

    fn source(&self) -> Source {
        if self.joliet {
            Source::Joliet
        } else {
            Source::Iso9660
        }
    }

    fn dir_pos(&self, r: &DirRecord) -> u64 {
        (u64::from(r.location) + u64::from(r.xar_len)).saturating_mul(self.bs)
    }

    /// SUSP 5.3: the `SP` entry in the first record (`.`) of the root directory.
    fn detect_susp(&mut self, root: &DirRecord) {
        let pos = self.dir_pos(root);
        let Ok(b) = self.img.read_meta(pos, self.bs) else {
            return;
        };
        let Some(dot) = parse_record(&b) else { return };
        let i = susp::parse(self.img, &dot.su, 0, self.bs);
        if let Some(skip) = i.sp {
            self.susp = Some(skip);
            let rrip = i.er.iter().any(|id| {
                id.starts_with("RRIP")
                    || id.starts_with("IEEE_P1282")
                    || id.starts_with("IEEE_1282")
            });
            self.rr_seen = rrip || i.rock_ridge;
        }
    }

    fn walk(&mut self, root: &DirRecord) {
        let mut stack: Vec<(u64, u64, Vec<String>, usize)> =
            vec![(self.dir_pos(root), u64::from(root.data_len), Vec::new(), 0)];
        while let Some((pos, size, comps, depth)) = stack.pop() {
            if !self.visited.insert(pos) {
                self.issues.push(Issue::new(
                    Severity::Warning,
                    self.area,
                    Some(pos / SECTOR),
                    format!(
                        "directory {} is listed twice (loop?); skipped",
                        crate::report::join_path(&comps)
                    ),
                ));
                continue;
            }
            let subdirs = self.read_dir(pos, size, &comps, depth);
            // Depth-first in listing order.
            for d in subdirs.into_iter().rev() {
                stack.push(d);
            }
        }
    }

    /// Read one directory; returns its subdirectories to visit.
    fn read_dir(
        &mut self,
        pos: u64,
        size: u64,
        comps: &[String],
        depth: usize,
    ) -> Vec<(u64, u64, Vec<String>, usize)> {
        let mut subdirs = Vec::new();
        let path = crate::report::join_path(comps);
        if size > MAX_DIR_BYTES {
            self.entries.push(Entry::lost(
                comps,
                format!("directory at sector {}", pos / SECTOR),
                format!("directory size {size} is implausible (corrupt record)"),
                self.source(),
            ));
            return subdirs;
        }
        let blocks = size.div_ceil(self.bs);
        let mut pending: Option<Pending> = None;
        for i in 0..blocks {
            let bpos = pos + i * self.bs;
            let b = match self.img.read_meta(bpos, self.bs) {
                Ok(b) => b,
                Err(e) => {
                    self.finish_pending(&mut pending, Some("its directory sector is unreadable"));
                    self.entries.push(Entry::lost(
                        comps,
                        format!("unreadable directory sector {}", bpos / SECTOR),
                        format!("directory {path}: {e}; entries recorded there are lost"),
                        self.source(),
                    ));
                    self.issues.push(Issue::new(
                        Severity::Error,
                        self.area,
                        Some(bpos / SECTOR),
                        format!("directory {path}: sector {e}"),
                    ));
                    continue;
                }
            };
            let mut o = 0usize;
            while o < b.len() {
                let len = usize::from(b[o]);
                if len == 0 {
                    break;
                }
                let Some(r) = parse_record(&b[o..]) else {
                    self.issues.push(Issue::new(
                        Severity::Error,
                        self.area,
                        Some(bpos / SECTOR),
                        format!(
                            "directory {path}: malformed record at byte {o} of sector {}; rest \
                             of the sector skipped",
                            bpos / SECTOR
                        ),
                    ));
                    self.finish_pending(&mut pending, Some("its directory record is malformed"));
                    self.entries.push(Entry::lost(
                        comps,
                        format!("malformed directory sector {}", bpos / SECTOR),
                        format!("directory {path}: records after byte {o} are unparseable"),
                        self.source(),
                    ));
                    break;
                };
                o += len;
                if r.name == [0] || r.name == [1] {
                    continue;
                }
                if let Some(d) = self.record(r, comps, depth, &mut pending) {
                    subdirs.push(d);
                }
            }
        }
        self.finish_pending(&mut pending, None);
        subdirs
    }

    fn finish_pending(&mut self, pending: &mut Option<Pending>, broken: Option<&str>) {
        if let Some(mut p) = pending.take() {
            let reason = broken.unwrap_or("the final section's record is missing");
            p.entry.set_unknown(format!(
                "multi-extent file incomplete after {} section(s): {reason}",
                p.sections
            ));
            self.entries.push(p.entry);
        }
    }

    /// Handle one record; returns a subdirectory to visit.
    fn record(
        &mut self,
        r: DirRecord,
        comps: &[String],
        depth: usize,
        pending: &mut Option<Pending>,
    ) -> Option<(u64, u64, Vec<String>, usize)> {
        // Multi-extent continuation (ECMA-119 6.5.1 / 9.1.6 bit 7).
        if let Some(p) = pending.as_mut() {
            if p.name == r.name && r.flags & FLAG_DIR == 0 {
                let off = p.entry.size.unwrap_or(0);
                self.add_data(&mut p.entry, &r, off);
                p.sections += 1;
                if r.flags & FLAG_MULTI_EXTENT == 0 {
                    let mut done = pending.take()?;
                    done.entry
                        .notes
                        .push(format!("multi-extent ({} sections)", done.sections));
                    self.entries.push(done.entry);
                }
                return None;
            }
            self.finish_pending(pending, None);
        }
        if r.flags & FLAG_ASSOCIATED != 0 {
            self.issues.push(Issue::new(
                Severity::Info,
                self.area,
                Some(u64::from(r.location) * self.bs / SECTOR),
                format!(
                    "associated file {} in {} not listed",
                    decode_name(&r.name, self.joliet),
                    crate::report::join_path(comps)
                ),
            ));
            return None;
        }
        let su = match self.susp {
            Some(skip) => {
                let i = susp::parse(self.img, &r.su, skip, self.bs);
                for (sector, msg) in &i.problems {
                    self.su_problems += 1;
                    if self.su_problems <= 100 {
                        self.issues.push(Issue::new(
                            Severity::Warning,
                            "rock_ridge",
                            *sector,
                            format!("{}: {msg}", crate::report::join_path(comps)),
                        ));
                    }
                }
                self.rr_seen |= i.rock_ridge;
                Some(i)
            }
            None => None,
        };
        if su.as_ref().is_some_and(|i| i.relocated) {
            // RRIP 4.1.5.3: shown through the CL entry of its original parent.
            return None;
        }
        let iso_name = decode_name(&r.name, self.joliet);
        let name = su.as_ref().and_then(|i| i.nm.clone()).unwrap_or(iso_name);
        let mut c = comps.to_vec();
        c.push(name);
        let child_link = su.as_ref().and_then(|i| i.child_link);
        let is_dir = r.flags & FLAG_DIR != 0 || child_link.is_some();
        let mode = su.as_ref().and_then(|i| i.mode);
        let kind = if is_dir {
            EntryKind::Directory
        } else if su
            .as_ref()
            .is_some_and(|i| i.symlink.is_some() || i.symlink_lost)
            || mode.is_some_and(|m| m & 0o170000 == 0o120000)
        {
            EntryKind::Symlink
        } else if mode.is_some_and(|m| m & 0o170000 != 0o100000 && m & 0o170000 != 0) {
            EntryKind::Other
        } else {
            EntryKind::File
        };
        let mut e = Entry::new(c.clone(), kind, self.source());
        e.mode = mode;
        e.mtime = su
            .as_ref()
            .and_then(|i| i.mtime.clone())
            .or_else(|| iso_date(&r.date));
        if r.flags & FLAG_HIDDEN != 0 {
            e.notes.push("hidden".into());
        }
        match kind {
            EntryKind::Directory => {
                let (pos, size) = match child_link {
                    Some(cl) => match self.relocated_dir(cl) {
                        Ok(x) => {
                            e.notes.push("relocated directory (Rock Ridge CL)".into());
                            x
                        }
                        Err(msg) => {
                            e.set_unknown(msg);
                            self.entries.push(e);
                            return None;
                        }
                    },
                    None => (self.dir_pos(&r), u64::from(r.data_len)),
                };
                e.size = Some(size);
                e.extents.push(Extent::data(0, pos, size));
                self.entries.push(e);
                if depth + 1 > MAX_DEPTH {
                    self.issues.push(Issue::new(
                        Severity::Error,
                        self.area,
                        Some(pos / SECTOR),
                        format!("{}: nested too deeply; not followed", join(&c)),
                    ));
                    return None;
                }
                Some((pos, size, c, depth + 1))
            }
            EntryKind::Symlink => {
                match su {
                    Some(susp::SuInfo {
                        symlink: Some(t), ..
                    }) => e.notes.push(format!("symlink -> {t}")),
                    Some(susp::SuInfo {
                        symlink_lost: true, ..
                    }) => e.notes.push(
                        "symlink target unreadable (Rock Ridge SL incomplete or in a damaged \
                         area)"
                            .into(),
                    ),
                    _ => {}
                }
                e.size = Some(0);
                self.entries.push(e);
                None
            }
            _ => {
                e.size = Some(0);
                self.add_data(&mut e, &r, 0);
                if r.flags & FLAG_MULTI_EXTENT != 0 {
                    *pending = Some(Pending {
                        entry: e,
                        name: r.name,
                        sections: 1,
                    });
                } else {
                    self.entries.push(e);
                }
                None
            }
        }
    }

    /// Size and position of a relocated directory from its `.` record.
    fn relocated_dir(&mut self, block: u32) -> Result<(u64, u64), String> {
        let pos = u64::from(block).saturating_mul(self.bs);
        let b = self
            .img
            .read_meta(pos, self.bs)
            .map_err(|e| format!("relocated directory at sector {}: {e}", pos / SECTOR))?;
        let dot = parse_record(&b)
            .ok_or_else(|| format!("relocated directory at sector {} is invalid", pos / SECTOR))?;
        Ok((pos, u64::from(dot.data_len)))
    }

    /// Append the record's file section to `e` at file offset `off`.
    fn add_data(&mut self, e: &mut Entry, r: &DirRecord, off: u64) {
        let len = u64::from(r.data_len);
        let start = self.dir_pos(r);
        e.size = Some(off + len);
        if len == 0 {
            return;
        }
        if r.file_unit == 0 {
            if r.gap != 0 {
                self.issues.push(Issue::new(
                    Severity::Warning,
                    self.area,
                    Some(start / SECTOR),
                    format!("{}: interleave gap without file unit size; ignored", e.path),
                ));
            }
            e.extents.push(Extent::data(off, start, len));
            return;
        }
        // ECMA-119 6.6: units of `file_unit` blocks separated by `gap` blocks.
        let unit = u64::from(r.file_unit) * self.bs;
        let stride = (u64::from(r.file_unit) + u64::from(r.gap)) * self.bs;
        if len.div_ceil(unit) > MAX_INTERLEAVE_EXTENTS {
            e.set_unknown("interleaved file with too many units to map");
            return;
        }
        let mut done = 0;
        let mut p = start;
        while done < len {
            let n = unit.min(len - done);
            e.extents.push(Extent::data(off + done, p, n));
            done += n;
            p = p.saturating_add(stride);
        }
        let note = format!("interleaved (file unit {}, gap {})", r.file_unit, r.gap);
        if !e.notes.contains(&note) {
            e.notes.push(note);
        }
    }
}

fn join(c: &[String]) -> String {
    crate::report::join_path(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(decode_name(b"README.TXT;1", false), "README.TXT");
        assert_eq!(decode_name(b"NOEXT.;1", false), "NOEXT");
        assert_eq!(decode_name(b"DIR", false), "DIR");
        assert_eq!(decode_name(b"A;B", false), "A;B");
        assert_eq!(decode_name(b".", false), ".");
        let j: Vec<u8> = "Ünïcode name.txt;1"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        assert_eq!(decode_name(&j, true), "Ünïcode name.txt");
        // Odd byte count and lone surrogates do not panic.
        assert_eq!(decode_name(&[0xD8, 0x00, 0x41], true), "\u{FFFD}");
    }

    #[test]
    fn dates() {
        assert_eq!(
            iso_date(&[124, 2, 29, 23, 59, 58, (-20i8) as u8]).as_deref(),
            Some("2024-02-29T23:59:58-05:00")
        );
        assert_eq!(iso_date(&[0; 7]), None);
        assert_eq!(iso_date(&[1, 2]), None);
    }

    #[test]
    fn records_reject_garbage() {
        assert_eq!(parse_record(&[]), None);
        assert_eq!(parse_record(&[33; 40]), None);
        let mut r = vec![0u8; 40];
        r[0] = 40;
        r[32] = 10; // 33 + 10 > 40
        assert_eq!(parse_record(&r), None);
        r[32] = 7;
        assert!(parse_record(&r).is_some());
        assert_eq!(parse_record(&r[..39]), None);
    }
}
