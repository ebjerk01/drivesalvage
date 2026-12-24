// SPDX-License-Identifier: GPL-3.0-or-later
//! Microsoft Tape Format (MTF) 1.00a: the format of NTBackup (Windows NT 4
//! to Windows Server 2003, tapes and `.bkf` files) and of Backup Exec
//! (tapes and backup-to-disk `.bkf` files).
//!
//! An MTF medium is a linear sequence of descriptor blocks (DBLKs), each
//! with a 52-byte common header (XOR checksummed) followed by data streams
//! (22-byte stream headers, also checksummed): a TAPE header, then for every
//! data set an SSET, VOLB/DIRB/FILE blocks with their streams, a filemark,
//! an ESET and a filemark. A `.bkf` file emulates the filemarks with soft
//! filemark blocks (SFMB). The reader walks the blocks in order; after
//! damage (a hole, a bad checksum) it resyncs at the next block whose
//! header checksum is valid, like the tar and cpio readers.
//!
//! What it does with each part:
//!
//! - files (`FILE`, standard data `STAN`, plain or variable-length,
//!   sparse `SPAR` frames, long names in `FNAM`/`PNAM`): members with size,
//!   modification time and attributes; holes in the data become damaged
//!   byte ranges; a `CSUM` checksum stream is verified;
//! - NTFS alternate data streams (`ADAT`): separate members named
//!   `FILE:STREAM`; security descriptors (`NACL`), extended attributes,
//!   object IDs, reparse data and other metadata streams are listed in the
//!   member's notes, not extracted;
//! - corrupt objects (`CFIL`, `CRPT`): the backup program could not read
//!   the source; the member is marked damaged from the stated offset;
//! - encrypted sets and streams, EFS raw data (`NTED`) and password
//!   protected sets are listed and never decrypted or unlocked;
//! - software compression: frames stored uncompressed (the frame's
//!   compressed size equals its uncompressed size, 6.4.1) are read; frames
//!   compressed with Stac LZS221 (Appendix C names the algorithm but does
//!   not document it) are reported as unsupported;
//! - spanning: a set continued on the next medium (EOTM, continuation
//!   blocks with `MTF_CONTINUATION`, a continued stream with
//!   `STREAM_CONTINUE`) joins up when the next media are given;
//! - unknown blocks and streams (vendor extensions such as Backup Exec's)
//!   are skipped by their headers and reported, never interpreted.
//!
//! Media based catalogs (TSMP/TFDD/MAP2/FDD2 streams after the ESET) are
//! noted but not used: the blocks themselves are authoritative.
//!
//! Provenance: written from the Microsoft Tape Format Specification
//! Version 1.00a, document revision 1.8 (Seagate Software, 1997-2000):
//! 3.2-3.5 (layout, data sets, end of media, addressing, alignment), 4
//! (UINT64, MTF_TAPE_ADDRESS, MTF_DATE_TIME), 5.1 (common block header,
//! attribute bits, string types, header checksum), 5.2.1-5.2.10 (TAPE,
//! SSET, VOLB, DIRB, FILE, CFIL, ESPB, ESET, EOTM, SFMB), 6.1-6.5 (stream
//! header, stream IDs, CSUM, SPAR, ADAT, variable streams, compression and
//! encryption frame headers), 8 (end of media processing), Appendix A (OS
//! specific data, OS IDs) and Appendix D (implementation issues: early
//! drafts without SPAD). No source code of any MTF reader or writer
//! (mtftar, libmtf, NTBackup or Backup Exec tools, 7-Zip, libarchive) was
//! read.

use std::collections::HashSet;
use std::path::Path;

use drivesalvage_discfs::BadRanges;
use serde::Serialize;

use crate::input::{Input, Run};
use crate::{tape, Error, Kind, LostRegion, Member, Options, Progress, Report, Sink, Status};

/// Common block header size (5.1).
pub const DB_HDR: usize = 52;
/// Stream header size (6.1).
pub const STREAM_HDR: usize = 22;
/// Compression/encryption frame header size (6.4.1, 6.5.1).
pub const FRAME_HDR: usize = 24;

/// The DBLK types defined by 5.1 Table 2.
pub const KNOWN_DBLKS: [&[u8; 4]; 10] = [
    b"TAPE", b"SSET", b"VOLB", b"DIRB", b"FILE", b"CFIL", b"ESPB", b"ESET", b"EOTM", b"SFMB",
];

// Block attributes (5.1 Table 3).
const MTF_CONTINUATION: u32 = 1;
const MTF_COMPRESSION: u32 = 1 << 2;
const MTF_EOS_AT_EOM: u32 = 1 << 3;
const SSET_MTF_ENCRYPTION: u32 = 1 << 17;
const ESET_MTF_ABORTED_SET: u32 = 1 << 18;
const EOTM_NO_ESET_PBA: u32 = 1 << 16;
// TAPE attributes (5.2.1 Table 5).
const TAPE_SOFT_FILEMARK: u32 = 1;
const TAPE_MEDIA_LABEL: u32 = 1 << 1;
// DIRB/FILE attributes (Tables 13, 14).
const ATTR_READ_ONLY: u32 = 1 << 8;
const ATTR_HIDDEN: u32 = 1 << 9;
const ATTR_SYSTEM: u32 = 1 << 10;
const FILE_IN_USE: u32 = 1 << 16;
const NAME_IN_STREAM: u32 = 1 << 17;
const OBJ_CORRUPT: u32 = 1 << 18;
// Stream file system attributes (6.1 Table 17).
const STREAM_IS_SPARSE: u16 = 1 << 3;
// Stream media format attributes (6.1 Table 18).
const STREAM_CONTINUE: u16 = 1;
const STREAM_VARIABLE: u16 = 1 << 1;
const STREAM_VAR_END: u16 = 1 << 2;
const STREAM_ENCRYPTED: u16 = 1 << 3;
const STREAM_COMPRESSED: u16 = 1 << 4;
const STREAM_CHECKSUMED: u16 = 1 << 5;

/// Longest name read from an FNAM/PNAM stream.
const MAX_NAME_STREAM: u64 = 64 << 10;
/// Most notes kept on one member.
const MAX_NOTES: usize = 32;
/// Most report-level notes.
const MAX_REPORT_NOTES: usize = 500;

/// The 16-bit word-wise XOR of `b` (5.1 Header Checksum, 6.1 Checksum).
pub fn xor16(b: &[u8]) -> u16 {
    b.chunks(2).fold(0u16, |a, w| {
        a ^ u16::from_le_bytes([w[0], *w.get(1).unwrap_or(&0)])
    })
}

fn u16le(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2)
        .map_or(0, |x| u16::from_le_bytes([x[0], x[1]]))
}

fn u32le(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4)
        .map_or(0, |x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]))
}

fn u64le(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).map_or(0, |x| {
        let mut a = [0u8; 8];
        a.copy_from_slice(x);
        u64::from_le_bytes(a)
    })
}

fn id_ok(t: &[u8]) -> bool {
    t.len() == 4 && t.iter().all(|c| c.is_ascii_alphanumeric())
}

/// A valid common block header: a 4-character type and a matching
/// checksum (5.1).
pub fn header_ok(h: &[u8]) -> bool {
    h.len() >= DB_HDR && id_ok(&h[..4]) && xor16(&h[..50]) == u16le(h, 50)
}

/// A valid header of a DBLK type the specification defines.
pub fn known_header_ok(h: &[u8]) -> bool {
    header_ok(h) && KNOWN_DBLKS.iter().any(|k| &h[..4] == *k)
}

/// A valid stream header (6.1).
pub fn stream_ok(h: &[u8]) -> bool {
    h.len() >= STREAM_HDR && id_ok(&h[..4]) && xor16(&h[..20]) == u16le(h, 20)
}

/// An MTF_DATE_TIME (4.3): year, month, day, hour, minute, second; `None`
/// for all zeros (unknown) or impossible values.
pub fn date_time(b: &[u8]) -> Option<(i64, u32, u32, u32, u32, u32)> {
    if b.len() < 5 || b[..5].iter().all(|&x| x == 0) {
        return None;
    }
    let v = b[..5].iter().fold(0u64, |a, &x| (a << 8) | u64::from(x));
    let y = (v >> 26) as i64;
    let mo = ((v >> 22) & 0xf) as u32;
    let d = ((v >> 17) & 0x1f) as u32;
    let h = ((v >> 12) & 0x1f) as u32;
    let mi = ((v >> 6) & 0x3f) as u32;
    let s = (v & 0x3f) as u32;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 59 {
        return None;
    }
    Some((y, mo, d, h, mi, s))
}

/// Unix seconds of an MTF_DATE_TIME recorded in a zone `tz` quarter hours
/// from UTC (5.2.2 Time Zone; 127 or out of range: taken as UTC).
pub fn unix_time(b: &[u8], tz: Option<i8>) -> Option<i64> {
    let (y, mo, d, h, mi, s) = date_time(b)?;
    let t = crate::time::days_from_civil(y, mo, d) * 86400
        + i64::from(h) * 3600
        + i64::from(mi) * 60
        + i64::from(s);
    Some(t - tz.map_or(0, |z| i64::from(z) * 900))
}

fn date_text(b: &[u8], tz: Option<i8>) -> Option<String> {
    let (y, mo, d, h, mi, s) = date_time(b)?;
    let zone = match tz {
        Some(z) => {
            let m = i32::from(z) * 15;
            format!(
                " UTC{}{:02}:{:02}",
                if m < 0 { '-' } else { '+' },
                m.abs() / 60,
                m.abs() % 60
            )
        }
        None => String::new(),
    };
    Some(format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}{zone}"))
}

/// A string of a DBLK (5.1.2): ANSI (taken as Latin-1) or UTF-16LE.
pub fn decode(b: &[u8], string_type: u8) -> String {
    let s: String = if string_type == 2 {
        let w: Vec<u16> = b
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&w)
    } else {
        b.iter().map(|&c| char::from(c)).collect()
    };
    s
}

/// The bytes an MTF_TAPE_ADDRESS (4.2) at `at` of `blk` points to.
fn addr(blk: &[u8], at: usize) -> Option<&[u8]> {
    let size = usize::from(u16le(blk, at));
    let off = usize::from(u16le(blk, at + 2));
    if size == 0 {
        return None;
    }
    blk.get(off..off + size)
}

fn text_at(blk: &[u8], at: usize, st: u8) -> Option<String> {
    let s = decode(addr(blk, at)?, st);
    let s = s.trim_end_matches('\0').trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// One name component, safe to join with `/`.
fn component(s: &str) -> String {
    let c: String = s
        .trim_end_matches('\0')
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            c => c,
        })
        .collect();
    if c.is_empty() {
        "_".into()
    } else {
        c
    }
}

fn round_up(v: u64, to: u64) -> u64 {
    if to <= 1 {
        v
    } else {
        v.div_ceil(to).saturating_mul(to)
    }
}

/// A medium (one TAPE block) in the report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Medium {
    /// Media Sequence Number (1 for the first medium of a family).
    pub sequence: u16,
    /// Media Family ID.
    pub family_id: u32,
    /// Media Name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Media Description (or a software media label).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The description is a software media label.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub media_label: bool,
    /// Software Name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub software: Option<String>,
    /// Software Vendor ID.
    pub vendor_id: u16,
    /// Media Date (as recorded, local time).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// MTF Major Version.
    pub mtf_major: u8,
    /// Format Logical Block size.
    pub logical_block: u16,
    /// Media Based Catalog Type (0 none, 1, 2).
    pub catalog_type: u16,
    /// Soft filemarks (a `.bkf` file or a medium without filemarks).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub soft_filemarks: bool,
    /// The medium has a password.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub password: bool,
    /// A continuation medium of a spanning set.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub continuation: bool,
    /// An EOTM block: the family continues on another medium.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub continues: bool,
    /// Where its TAPE block is.
    pub at: String,
}

/// A source volume of a data set (VOLB).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Volume {
    /// Device Name (`C:`, a UNC name, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Volume Name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Machine Name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// Media Write Date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Members of this volume start with this path.
    pub path: String,
}

/// A data set (backup set): an SSET and what follows up to its ESET.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DataSet {
    /// Data Set Number.
    pub number: u16,
    /// Data Set Name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Data Set Description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// User Name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// copy, normal, differential, incremental, daily or transfer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_type: Option<String>,
    /// The software that wrote the medium (TAPE Software Name).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub software: Option<String>,
    /// Software Major.Minor Version.
    pub software_version: String,
    /// Software Vendor ID.
    pub vendor_id: u16,
    /// MTF version (major from the TAPE, minor from the SSET).
    pub mtf_version: String,
    /// Media Write Date of the set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Time Zone in quarter hours from UTC (`None`: local time).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<i8>,
    /// Encrypted set: its data is never decrypted.
    pub encrypted: bool,
    /// Software compression may be in use.
    pub compressed: bool,
    /// Software Compression Algorithm (0x0ABE: Stac LZS221).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression_algorithm: Option<u16>,
    /// Password protected: listed, not extracted.
    pub password: bool,
    /// Source volumes.
    pub volumes: Vec<Volume>,
    /// Directories listed.
    pub directories: u64,
    /// Files listed (alternate data streams not counted).
    pub files: u64,
    /// File bytes.
    pub bytes: u64,
    /// Its ESET was found.
    pub ended: bool,
    /// The ESET says the set was aborted while written.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub aborted: bool,
    /// Number Of Corrupt Files from the ESET (the backup program could not
    /// read them).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrupt_files: Option<u32>,
    /// Continued from an earlier medium.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub continued: bool,
    /// Media based catalog streams seen with the ESET.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub catalog: Vec<String>,
}

/// What an MTF read found besides the members.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MtfInfo {
    /// Media (TAPE blocks) in order.
    pub media: Vec<Medium>,
    /// Data sets in order.
    pub sets: Vec<DataSet>,
    /// Descriptor blocks of types the specification does not define, by type.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unknown_blocks: Vec<(String, u64)>,
    /// Streams of types this reader does not know, by type.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unknown_streams: Vec<(String, u64)>,
}

/// One input of a medium: a `.bkf` file, an image, or one tape file.
#[derive(Debug, Clone)]
pub struct Part {
    /// The bytes.
    pub input: Input,
    /// For notes: "medium 2, file-0003.bin".
    pub label: String,
    /// Medium number (0 for the first given).
    pub medium: usize,
}

/// A `tape read` folder whose tape files hold MTF.
pub fn is_mtf_dir(dir: &Path) -> bool {
    let Ok(r) = tape::load(dir) else {
        return false;
    };
    r.files.iter().take(4).any(|f| {
        if f.image.contains(['/', '\\']) {
            return false;
        }
        Input::open(&dir.join(&f.image), &BadRanges::new())
            .ok()
            .and_then(|i| i.read_prefix(0, DB_HDR).ok())
            .is_some_and(|h| known_header_ok(&h))
    })
}

/// The parts of a medium given as a path: every tape file of a `tape read`
/// folder (with its bad blocks), or one file (with its mapfile, or its bad
/// blocks when it is a `file-NNNN.bin` of a tape read).
pub fn parts_of(
    path: &Path,
    map: Option<&Path>,
    medium: usize,
) -> Result<(Vec<Part>, Vec<String>), Error> {
    if path.is_dir() {
        let r = tape::load(path).map_err(Error)?;
        let mut parts = Vec::new();
        for f in &r.files {
            if f.image.contains(['/', '\\']) || f.image.starts_with('.') {
                return Err(Error(format!(
                    "{}: odd image name {:?}",
                    path.display(),
                    f.image
                )));
            }
            let p = path.join(&f.image);
            let input = Input::open_with_gaps(&p, &BadRanges::new(), &tape::gaps(f))
                .map_err(|e| Error(format!("{}: {e}", p.display())))?;
            parts.push(Part {
                input,
                label: format!("medium {}, {}", medium + 1, f.image),
                medium,
            });
        }
        let bad: usize = r.files.iter().map(|f| f.bad_blocks.len()).sum();
        let notes = vec![format!(
            "tape read folder {}: {} tape files, {bad} bad blocks",
            path.display(),
            r.files.len()
        )];
        return Ok((parts, notes));
    }
    let (input, notes) = crate::open_input(path, map)?;
    Ok((
        vec![Part {
            input,
            label: format!("medium {}, {}", medium + 1, path.display()),
            medium,
        }],
        notes,
    ))
}

/// Read MTF from `path` (a `.bkf`, an image or a `tape read` folder) and
/// the continuation media in `opts.mtf_next`.
pub fn read_media(
    path: &Path,
    map: Option<&Path>,
    opts: &Options,
    sink: &mut dyn Sink,
    report: &mut Report,
) -> Result<(), Error> {
    let (mut parts, mut notes) = parts_of(path, map, 0)?;
    for (i, p) in opts.mtf_next.iter().enumerate() {
        let (more, n) = parts_of(p, None, i + 1)?;
        parts.extend(more);
        notes.extend(n);
    }
    report.input = path.display().to_string();
    report.notes.extend(notes);
    read(&parts, opts, sink, report);
    Ok(())
}

/// XOR-32 of a stream's data (6.2.1.4), independent of how it is cut.
#[derive(Debug, Clone, Copy)]
struct Xor32 {
    acc: [u8; 4],
    /// Every byte was seen.
    whole: bool,
}

impl Xor32 {
    fn new() -> Self {
        Xor32 {
            acc: [0; 4],
            whole: true,
        }
    }
    fn feed(&mut self, off: u64, b: &[u8]) {
        for (i, &x) in b.iter().enumerate() {
            self.acc[((off + i as u64) % 4) as usize] ^= x;
        }
    }
    fn value(&self) -> u32 {
        u32::from_le_bytes(self.acc)
    }
}

/// What a CSUM stream would check.
#[derive(Debug, Clone, Copy)]
enum Sum {
    /// The FILE's standard data.
    Main,
    /// A member already in the report (an alternate data stream).
    Member(usize),
}

/// What a pass over stream bytes found.
#[derive(Debug, Clone, Default)]
struct Passed {
    /// Bytes of the range before the input ended.
    reached: u64,
    /// A hole of uncertain length: positions after it are not reliable.
    inexact: bool,
    /// The sink refused data (output limit, write error).
    failed: Option<String>,
}

/// Give `[start, start+len)` of the input to `sink` as file bytes at `off`
/// (when `want`); holes become damage of `m`; checksums are fed.
#[allow(clippy::too_many_arguments)]
fn pass(
    input: &Input,
    start: u64,
    len: u64,
    off: u64,
    mut m: Option<&mut Member>,
    want: bool,
    sink: &mut dyn Sink,
    buf: &mut [u8],
    seg: &mut Xor32,
    cum: &mut Xor32,
) -> Passed {
    let end = start.saturating_add(len);
    let mut p = start;
    let mut out = Passed::default();
    while p < end {
        match input.run_at(p) {
            Run::End => break,
            Run::Hole { len: hl, exact } => {
                let e = p.saturating_add(hl).min(end);
                // After a hole of a guessed length nothing is certain.
                let dend = if exact { e } else { end };
                if let Some(m) = m.as_deref_mut() {
                    m.damage(off + (p - start), off + (dend - start));
                }
                seg.whole = false;
                cum.whole = false;
                if !exact {
                    out.inexact = true;
                }
                p = e;
            }
            Run::Data(n) => {
                let k = n.min(end - p).min(buf.len() as u64) as usize;
                let got = input.read_at(p, &mut buf[..k]).unwrap_or(0);
                if got == 0 {
                    // A read error: the bytes are missing.
                    if let Some(m) = m.as_deref_mut() {
                        m.damage(off + (p - start), off + (p - start) + k as u64);
                    }
                    seg.whole = false;
                    cum.whole = false;
                    p += k as u64;
                    continue;
                }
                let b = &buf[..got];
                seg.feed(p - start, b);
                cum.feed(off + (p - start), b);
                if want {
                    if let Err(e) = sink.data(off + (p - start), b) {
                        out.failed = Some(e);
                        out.reached = p - start;
                        return out;
                    }
                }
                p += got as u64;
            }
        }
    }
    out.reached = p - start;
    out
}

/// Skip to the next valid header of a defined DBLK type at a multiple of 4
/// at or after `from`. Returns where it is and whether anything but zero
/// bytes (data or holes) was skipped.
pub fn resync(input: &Input, from: u64) -> (Option<u64>, bool) {
    let mut junk = false;
    let mut p = from;
    loop {
        match input.run_at(p) {
            Run::End => return (None, junk),
            Run::Hole { len, .. } => {
                junk = true;
                p = p.saturating_add(len.max(1));
            }
            Run::Data(n) => {
                let a = round_up(p, 4);
                if a > p {
                    let b = input.read_prefix(p, (a - p) as usize).unwrap_or_default();
                    junk |= b.iter().any(|&x| x != 0);
                    p += (b.len() as u64).max(1);
                    continue;
                }
                let k = n.min(1 << 20) as usize;
                let b = input.read_prefix(p, k + DB_HDR - 1).unwrap_or_default();
                if b.len() < DB_HDR {
                    junk |= b.iter().any(|&x| x != 0);
                    p += (b.len() as u64).max(1);
                    continue;
                }
                let mut i = 0usize;
                while i + DB_HDR <= b.len() && i < k {
                    if known_header_ok(&b[i..i + DB_HDR]) {
                        junk |= b[..i].iter().any(|&x| x != 0);
                        return (Some(p + i as u64), junk);
                    }
                    i += 4;
                }
                junk |= b[..i.min(b.len())].iter().any(|&x| x != 0);
                p += (i as u64).max(4);
            }
        }
    }
}

fn count(v: &mut Vec<(String, u64)>, k: &str) -> u64 {
    if let Some(e) = v.iter_mut().find(|e| e.0 == k) {
        e.1 += 1;
        return e.1;
    }
    if v.len() < 256 {
        v.push((k.to_string(), 1));
    }
    1
}

fn attr_notes(m: &mut Member, attrs: u32) {
    let mut a = Vec::new();
    if attrs & ATTR_READ_ONLY != 0 {
        a.push("read-only");
    }
    if attrs & ATTR_HIDDEN != 0 {
        a.push("hidden");
    }
    if attrs & ATTR_SYSTEM != 0 {
        a.push("system");
    }
    if !a.is_empty() {
        m.notes.push(format!("attributes: {}", a.join(", ")));
    }
}

/// What a metadata stream is (6.2.2-6.2.6); `None` for unknown IDs.
fn meta_name(id: &[u8; 4]) -> Option<&'static str> {
    Some(match id {
        b"NACL" => "Windows NT security descriptor",
        b"NTEA" => "Windows NT extended attributes",
        b"NTOI" => "Windows NT object ID",
        b"NTRP" => "Windows NT reparse data",
        b"NTQU" => "Windows NT quota data",
        b"NTPR" => "Windows NT property data",
        b"OACL" => "OS/2 HPFS security data",
        b"O2EA" => "OS/2 extended attributes",
        b"MRSC" => "Macintosh resource fork",
        b"MPRV" => "Macintosh privileges",
        b"MINF" => "Macintosh comment",
        b"N386" => "NetWare trustees",
        b"NBND" => "NetWare bindery",
        b"SMSD" => "NetWare SMS data",
        b"GERC" => "Windows 95 registry",
        _ => return None,
    })
}

/// The FILE being read.
struct Open {
    m: Member,
    dir: String,
    begun: bool,
    want: bool,
    /// Index in `report.members` once ended.
    idx: Option<usize>,
    /// Next file offset of the standard data (for a continued stream).
    got: u64,
    /// A standard data stream was seen.
    has_data: bool,
    /// The standard data was read to its end.
    data_done: bool,
    /// The standard data stream was cut by the end of a tape file or medium.
    cut: bool,
    /// Stream number of the first STAN (a CFIL refers to it).
    stan_no: Option<u16>,
    file_id: u32,
    name: String,
    sparse: bool,
    /// Bytes of metadata streams by kind.
    meta: Vec<(String, u64)>,
}

struct SetCtx {
    idx: usize,
    tz: Option<i8>,
    encrypted: bool,
    password: bool,
    /// `set-N`.
    top: String,
    /// `set-N/C`.
    vol: String,
    /// The current directory.
    dir: String,
    /// Directory ID of the current DIRB (5.2.4).
    dir_id: Option<u32>,
    vols: usize,
}

struct Walker<'a> {
    opts: &'a Options,
    sink: &'a mut dyn Sink,
    rep: &'a mut Report,
    info: MtfInfo,
    flb: u64,
    sfm: u64,
    set: Option<SetCtx>,
    open: Option<Open>,
    dirs: HashSet<String>,
    buf: Vec<u8>,
    base: u64,
    total: u64,
    stop: bool,
    /// The last FILE member pushed (for a CFIL after an early end).
    last_file: Option<usize>,
    /// A PNAM stream's directory name for the DIRB being read.
    pnam: Option<String>,
    /// Metadata streams of the DIRB being read.
    dir_meta: Vec<(String, u64)>,
    /// What the next CSUM checks: (segment, cumulative, target).
    sum: Option<(Xor32, Xor32, Sum)>,
    /// Soft filemarks are in use (TAPE attribute, or an SFMB was seen).
    soft: bool,
    /// A stream was cut by a soft filemark here: the next block.
    resume: Option<u64>,
}

/// Read the parts (in order) and fill `report`.
pub fn read(parts: &[Part], opts: &Options, sink: &mut dyn Sink, report: &mut Report) {
    report.format = "mtf".into();
    report.input_bytes = parts.iter().map(|p| p.input.len()).sum();
    report.missing_bytes = parts.iter().map(|p| p.input.hole_bytes()).sum();
    let total = report.input_bytes;
    let mut w = Walker {
        opts,
        sink,
        rep: report,
        info: MtfInfo::default(),
        flb: 512,
        sfm: 0,
        set: None,
        open: None,
        dirs: HashSet::new(),
        buf: vec![0u8; 1 << 16],
        base: 0,
        total,
        stop: false,
        last_file: None,
        pnam: None,
        dir_meta: Vec::new(),
        sum: None,
        soft: false,
        resume: None,
    };
    for p in parts {
        if w.stop {
            break;
        }
        w.part(p);
        w.base += p.input.len();
    }
    w.close_open();
    if let Some(s) = &w.set {
        let set = &w.info.sets[s.idx];
        if !set.ended && !w.stop {
            let n = set.number;
            w.note(format!(
                "data set {n} has no end-of-set block (ESET): the backup is incomplete or \
                 continues on a medium that was not given (--next)"
            ));
        }
    }
    if w.info.media.last().is_some_and(|m| m.continues) && !w.stop {
        w.note(
            "the last medium ends with an end-of-medium marker (EOTM): the backup continues \
             on the next medium; give it with --next"
                .into(),
        );
    }
    if w.info.media.is_empty() && !w.info.sets.is_empty() {
        w.note("no TAPE header block: the start of the medium is missing".into());
    }
    let unknown = w.info.unknown_streams.clone();
    for (t, n) in unknown {
        w.note(format!(
            "stream type '{t}' (not in MTF 1.00a; a vendor extension) skipped {n} times"
        ));
    }
    if w.rep.variant.is_none() {
        w.rep.variant = w
            .info
            .media
            .iter()
            .find_map(|m| m.software.clone())
            .or_else(|| w.info.sets.iter().find_map(|s| s.software.clone()));
    }
    let info = std::mem::take(&mut w.info);
    w.rep.mtf = Some(info);
}

impl Walker<'_> {
    fn note(&mut self, s: String) {
        if self.rep.notes.len() < MAX_REPORT_NOTES {
            self.rep.notes.push(s);
        } else if self.rep.notes.len() == MAX_REPORT_NOTES {
            self.rep.notes.push("... more notes not kept".into());
        }
    }

    fn fail(&mut self, e: String) {
        self.stop = true;
        self.rep.complete = false;
        self.note(e);
    }

    fn cancelled(&mut self) -> bool {
        if !self.stop && self.sink.cancelled() {
            self.stop = true;
            self.rep.complete = false;
            self.note("interrupted".into());
        }
        self.stop
    }

    fn part(&mut self, p: &Part) {
        let input = &p.input;
        let len = input.len();
        let mut pos = 0u64;
        let mut mark = false;
        while pos < len && !self.cancelled() {
            self.sink.progress(Progress {
                done: self.base + pos,
                total: self.total,
                members: self.rep.members.len() as u64,
            });
            let head = input.read_prefix(pos, DB_HDR).unwrap_or_default();
            if header_ok(&head) {
                let before = self.rep.members.len();
                let next = self.dblk(input, pos, &p.label);
                if mark {
                    for m in &mut self.rep.members[before..] {
                        m.resynced = true;
                    }
                    if let Some(o) = self.open.as_mut().filter(|o| o.idx.is_none()) {
                        o.m.resynced = true;
                    }
                    mark = false;
                }
                pos = next.max(pos + 4);
                continue;
            }
            let (next, junk) = resync(input, pos);
            if junk {
                let end = next.unwrap_or(len);
                let why = if pos == 0 {
                    "the start of this part is not an MTF block (missing or damaged): \
                     members that started here are lost"
                } else {
                    "unreadable or damaged data skipped to the next valid block: members \
                     that started here are lost"
                };
                self.rep.lost_regions.push(LostRegion {
                    start: self.base + pos,
                    end: self.base + end,
                    reason: why.into(),
                });
                self.close_open();
                mark = true;
            }
            match next {
                Some(n) => pos = n,
                None => break,
            }
        }
    }

    /// One descriptor block at `pos` (its header is valid); returns where
    /// the next one should be.
    fn dblk(&mut self, input: &Input, pos: u64, label: &str) -> u64 {
        let head = input.read_prefix(pos, DB_HDR).unwrap_or_default();
        let fe = u64::from(u16le(&head, 8));
        let want = (fe as usize).clamp(1024, 65535);
        let blk = input.read_prefix(pos, want).unwrap_or_default();
        let ty: [u8; 4] = [blk[0], blk[1], blk[2], blk[3]];
        let attrs = u32le(&blk, 4);
        let cont = attrs & MTF_CONTINUATION != 0;
        let cut = self.open.as_ref().is_some_and(|o| o.cut && !o.data_done);
        // The previous FILE ends here, unless this block belongs to it.
        let keep = match &ty {
            b"CFIL" => true,
            b"FILE" | b"SSET" | b"VOLB" | b"DIRB" => cont && cut,
            b"EOTM" | b"TAPE" | b"SFMB" | b"ESPB" => cut,
            _ => false,
        };
        if !keep {
            self.close_open();
        }
        self.sum = None;
        match &ty {
            b"TAPE" => self.tape(&blk, pos, label),
            b"SSET" => self.sset(&blk, pos),
            b"VOLB" => self.volb(&blk),
            b"FILE" => self.file_start(&blk, pos, cont),
            b"CFIL" => self.cfil(&blk),
            b"ESET" => self.eset(&blk, label),
            b"EOTM" => self.eotm(&blk, label),
            b"DIRB" | b"SFMB" | b"ESPB" => {}
            other => {
                let t = String::from_utf8_lossy(other).into_owned();
                if count(&mut self.info.unknown_blocks, &t) == 1 {
                    self.note(format!(
                        "descriptor block type '{t}' (not in MTF 1.00a; a vendor extension) \
                         skipped by its header, first at byte {}",
                        self.base + pos
                    ));
                }
            }
        }
        if &ty == b"SFMB" {
            self.soft = true;
            // No streams (5.2.10): the next block follows its fixed size.
            let size = if self.sfm >= DB_HDR as u64 {
                self.sfm
            } else {
                self.flb
            };
            return pos + size;
        }
        self.pnam = None;
        self.dir_meta.clear();
        let at = if fe >= DB_HDR as u64 {
            pos + fe
        } else {
            pos + self.flb
        };
        let next = self.streams(input, at, &blk, &ty);
        if &ty == b"DIRB" {
            self.dirb(&blk, pos, cont);
        }
        next
    }

    /// The data streams of a DBLK from `s`; returns where the next DBLK is.
    fn streams(&mut self, input: &Input, mut s: u64, blk: &[u8], ty: &[u8; 4]) -> u64 {
        let len = input.len();
        let st = blk[48];
        let mut no: u16 = 0;
        loop {
            if self.stop {
                return len;
            }
            if s >= len {
                return len;
            }
            let h = input.read_prefix(s, STREAM_HDR).unwrap_or_default();
            if !stream_ok(&h) {
                // An early draft wrote no SPAD (Appendix D): a DBLK may be
                // here or at the next logical block; else damage.
                let r = round_up(s, self.flb);
                if r != s && r < len {
                    let hb = input.read_prefix(r, DB_HDR).unwrap_or_default();
                    let zeros = input
                        .read_prefix(s, (r - s) as usize)
                        .is_ok_and(|b| b.len() as u64 == r - s && b.iter().all(|&x| x == 0));
                    if header_ok(&hb) && zeros {
                        return r;
                    }
                }
                return s;
            }
            no = no.wrapping_add(1);
            let id: [u8; 4] = [h[0], h[1], h[2], h[3]];
            let fsa = u16le(&h, 4);
            let mfa = u16le(&h, 6);
            let slen = u64le(&h, 8);
            let data = s + STREAM_HDR as u64;
            let end = data.saturating_add(slen);
            let reached = self.stream(input, ty, &id, no, fsa, mfa, data, slen, st, &h);
            if let Some(q) = self.resume.take() {
                return q;
            }
            if reached < slen || end > len {
                return len;
            }
            if &id == b"SPAD" {
                return round_up(end, 4);
            }
            s = round_up(end, 4);
        }
    }

    /// One stream; returns how many of its data bytes the input has.
    #[allow(clippy::too_many_arguments)]
    fn stream(
        &mut self,
        input: &Input,
        ty: &[u8; 4],
        id: &[u8; 4],
        no: u16,
        fsa: u16,
        mfa: u16,
        data: u64,
        slen: u64,
        st: u8,
        h: &[u8],
    ) -> u64 {
        let avail = slen.min(input.len().saturating_sub(data));
        let file = ty == b"FILE" && self.open.is_some();
        let checksummed = mfa & STREAM_CHECKSUMED != 0;
        match id {
            b"SPAD" => avail,
            b"FNAM" if file => {
                let name = self.name_stream(input, data, slen, st);
                if let Some(o) = self.open.as_mut() {
                    if !o.begun {
                        o.name = name.clone();
                        o.m.path = format!("{}/{}", o.dir, component(&name));
                    }
                }
                avail
            }
            b"PNAM" if ty == b"DIRB" => {
                self.pnam = Some(self.name_stream(input, data, slen, st));
                avail
            }
            b"STAN" if file => self.stan(input, no, fsa, mfa, data, slen, h),
            b"SPAR" if file => self.spar(input, data, slen, checksummed),
            b"ADAT" if file => self.adat(input, mfa, data, slen, checksummed),
            b"CSUM" => {
                self.csum(input, data, slen);
                avail
            }
            b"CRPT" => {
                if let Some(o) = self.open.as_mut().filter(|o| o.idx.is_none()) {
                    o.m.checksum_ok = Some(false);
                    o.m.notes.push(format!(
                        "stream {} was marked corrupt by the backup program (CRPT)",
                        no.saturating_sub(1)
                    ));
                }
                avail
            }
            b"NTED" if file => {
                if let Some(o) = self.open.as_mut() {
                    o.m.status = Status::Encrypted;
                    o.m.encrypted = true;
                    o.data_done = true;
                    o.m.notes.push(
                        "EFS-encrypted file: the raw encrypted data (NTED) is not decrypted".into(),
                    );
                }
                avail
            }
            b"TSMP" | b"TFDD" | b"MAP2" | b"FDD2" => {
                let t = String::from_utf8_lossy(id).into_owned();
                if let Some(set) = self.info.sets.last_mut() {
                    if !set.catalog.contains(&t) {
                        set.catalog.push(t);
                    }
                }
                avail
            }
            _ => {
                if let Some(what) = meta_name(id) {
                    let k = format!("{what} ({})", String::from_utf8_lossy(id));
                    match self.open.as_mut().filter(|o| file && o.idx.is_none()) {
                        Some(o) => add_meta(&mut o.meta, &k, slen),
                        None if ty == b"DIRB" => add_meta(&mut self.dir_meta, &k, slen),
                        None => {}
                    }
                } else if !matches!(id, b"STAN" | b"SPAR" | b"ADAT" | b"FNAM" | b"PNAM") {
                    let t = String::from_utf8_lossy(id).into_owned();
                    count(&mut self.info.unknown_streams, &t);
                    if let Some(o) = self.open.as_mut().filter(|o| file && o.idx.is_none()) {
                        if o.m.notes.len() < MAX_NOTES {
                            o.m.notes.push(format!(
                                "stream '{t}' ({slen} bytes) of an unknown type skipped"
                            ));
                        }
                    }
                }
                avail
            }
        }
    }

    fn name_stream(&self, input: &Input, data: u64, slen: u64, st: u8) -> String {
        let n = slen.min(MAX_NAME_STREAM) as usize;
        let b = input.read_prefix(data, n).unwrap_or_default();
        let st = if st == 0 { 2 } else { st };
        decode(&b, st)
    }

    fn begin_main(&mut self) {
        if let Some(o) = self.open.as_mut() {
            if !o.begun {
                o.want = self.sink.begin(&o.m);
                o.begun = true;
            }
        }
    }

    /// Standard data (6.2.1.1), plain, variable, continued or compressed.
    #[allow(clippy::too_many_arguments)]
    fn stan(
        &mut self,
        input: &Input,
        no: u16,
        fsa: u16,
        mfa: u16,
        data: u64,
        slen: u64,
        h: &[u8],
    ) -> u64 {
        let avail = slen.min(input.len().saturating_sub(data));
        let Some(o) = self.open.as_mut() else {
            return avail;
        };
        if o.idx.is_some() {
            if o.m.notes.len() < MAX_NOTES {
                o.m.notes
                    .push("a second standard data stream after the others was skipped".into());
            }
            return avail;
        }
        o.stan_no.get_or_insert(no);
        if fsa & STREAM_IS_SPARSE != 0 {
            // The data follows in SPAR streams (6.1 STREAM_IS_SPARSE).
            o.sparse = true;
            o.has_data = true;
            return avail;
        }
        if mfa & STREAM_ENCRYPTED != 0 {
            o.m.status = Status::Encrypted;
            o.m.encrypted = true;
            o.data_done = true;
            o.has_data = true;
            let alg = u16le(h, 16);
            o.m.method = Some(format!("encrypted stream (algorithm {alg:#06x})"));
            return avail;
        }
        if matches!(o.m.status, Status::Encrypted | Status::Unsupported) {
            o.data_done = true;
            o.has_data = true;
            return avail;
        }
        let variable = mfa & STREAM_VARIABLE != 0;
        let continued = mfa & STREAM_CONTINUE != 0;
        let off = if continued && !o.has_data {
            // The first part is on a medium that was not given.
            let start = o.m.size.saturating_sub(slen);
            o.m.damage(0, start);
            start
        } else {
            o.got
        };
        o.has_data = true;
        if mfa & STREAM_COMPRESSED != 0 {
            return self.frames(input, data, slen, off, u16le(h, 18), variable, mfa);
        }
        // On a medium with soft filemarks a stream cut at the end of the
        // medium is followed by an SFMB and an EOTM inside its length.
        let eom = self.soft_eom(input, data, slen);
        let take = eom.map_or(slen, |q| q - data);
        let Some(o) = self.open.as_mut() else {
            return avail;
        };
        if !variable && !continued && off == 0 && slen != o.m.size {
            if o.m.size != 0 && o.m.notes.len() < MAX_NOTES {
                o.m.notes.push(format!(
                    "the data stream holds {slen} bytes, the block says {}",
                    o.m.size
                ));
            }
            o.m.size = slen;
        } else if off + slen > o.m.size {
            o.m.size = off + slen;
        }
        self.begin_main();
        let o = self.open.as_mut().expect("open");
        let mut seg = Xor32::new();
        let mut cum = if o.got == 0 {
            Xor32::new()
        } else {
            self.sum.map_or(Xor32::new(), |s| s.1)
        };
        let p = pass(
            input,
            data,
            take,
            off,
            Some(&mut o.m),
            o.want,
            &mut *self.sink,
            &mut self.buf,
            &mut seg,
            &mut cum,
        );
        o.got = off + p.reached;
        if let Some(q) = eom {
            o.cut = true;
            self.resume = Some(q);
            if let Some(e) = p.failed {
                self.fail(e);
            }
            return p.reached;
        }
        if p.inexact && o.m.notes.len() < MAX_NOTES {
            o.m.notes.push(
                "a tape block of unknown size is missing in the data: the rest of the stream \
                 is counted as damaged"
                    .into(),
            );
        }
        if p.reached < slen {
            o.cut = true;
        } else {
            o.cut = false;
            o.data_done = !variable || mfa & STREAM_VAR_END != 0;
        }
        self.sum = Some((seg, cum, Sum::Main));
        if let Some(e) = p.failed {
            self.fail(e);
        }
        p.reached
    }

    /// Where a soft filemark followed by an EOTM cuts the stream at `data`
    /// (only looked for when the stream does not fit where it is).
    fn soft_eom(&self, input: &Input, data: u64, slen: u64) -> Option<u64> {
        if !self.soft {
            return None;
        }
        let end = data.saturating_add(slen);
        if end <= input.len() {
            let next = input
                .read_prefix(round_up(end, 4), STREAM_HDR)
                .unwrap_or_default();
            if stream_ok(&next) || end == input.len() {
                return None;
            }
        }
        // The SFMB's size from the TAPE block, else the usual ones.
        let sizes: &[u64] = if self.sfm >= DB_HDR as u64 {
            &[self.sfm]
        } else {
            &[512, 1024]
        };
        let stop = end.min(input.len());
        let mut q = round_up(data, self.flb);
        while q < stop {
            let h = input.read_prefix(q, DB_HDR).unwrap_or_default();
            if known_header_ok(&h) && &h[..4] == b"SFMB" {
                for &size in sizes {
                    let e = input.read_prefix(q + size, DB_HDR).unwrap_or_default();
                    if known_header_ok(&e) && &e[..4] == b"EOTM" {
                        return Some(q);
                    }
                }
            }
            q += self.flb;
        }
        None
    }

    /// A compressed standard data stream (6.4): frames stored uncompressed
    /// are read, compressed frames are reported.
    #[allow(clippy::too_many_arguments)]
    fn frames(
        &mut self,
        input: &Input,
        data: u64,
        slen: u64,
        off: u64,
        alg: u16,
        variable: bool,
        mfa: u16,
    ) -> u64 {
        let end = data.saturating_add(slen);
        let mut p = data;
        let mut uoff = off;
        let mut first = off == 0;
        let mut compressed_frames = 0u64;
        self.begin_main();
        while p.saturating_add(FRAME_HDR as u64) <= end && !self.stop {
            let Some(o) = self.open.as_mut() else {
                break;
            };
            let h = match input.read_good(p, FRAME_HDR) {
                Ok(Some(h)) => h,
                _ => {
                    let size = o.m.size;
                    o.m.damage(uoff, size.max(uoff + 1));
                    o.m.notes
                        .push("a compression frame header is missing: the rest is lost".into());
                    break;
                }
            };
            if &h[..2] != b"FH" || xor16(&h[..22]) != u16le(&h, 22) {
                let size = o.m.size;
                o.m.damage(uoff, size.max(uoff + 1));
                o.m.notes.push(format!(
                    "a damaged compression frame header at byte {}: the rest is lost",
                    self.base + p
                ));
                break;
            }
            let remaining = u64le(&h, 4);
            let usize_ = u64::from(u32le(&h, 12));
            let csize = u64::from(u32le(&h, 16));
            if first && remaining > 0 {
                o.m.size = off + remaining;
            }
            first = false;
            if uoff + usize_ > o.m.size {
                o.m.size = uoff + usize_;
            }
            let body = p + FRAME_HDR as u64;
            if csize == usize_ {
                // Stored: the frame holds the data as it is (6.4.1).
                let mut seg = Xor32::new();
                let mut cum = Xor32::new();
                let r = pass(
                    input,
                    body,
                    csize,
                    uoff,
                    Some(&mut o.m),
                    o.want,
                    &mut *self.sink,
                    &mut self.buf,
                    &mut seg,
                    &mut cum,
                );
                if let Some(e) = r.failed {
                    self.fail(e);
                    break;
                }
                if r.reached < csize {
                    let o = self.open.as_mut().expect("open");
                    o.got = uoff + r.reached;
                    o.cut = true;
                    return body - data + r.reached;
                }
            } else {
                compressed_frames += 1;
            }
            uoff += usize_;
            p = body.saturating_add(csize);
        }
        let avail = slen.min(input.len().saturating_sub(data));
        if let Some(o) = self.open.as_mut() {
            o.got = uoff;
            o.data_done = !variable || mfa & STREAM_VAR_END != 0;
            if avail < slen {
                o.cut = true;
                o.data_done = false;
            }
            if compressed_frames > 0 {
                o.m.status = Status::Unsupported;
                o.m.method = Some(if alg == 0x0abe {
                    "software compression (Stac LZS221, 0x0ABE)".into()
                } else {
                    format!("software compression (algorithm {alg:#06x})")
                });
                if o.m.notes.len() < MAX_NOTES {
                    o.m.notes.push(format!(
                        "{compressed_frames} compressed frames not decoded: MTF 1.00a names \
                         the algorithm but does not document it"
                    ));
                }
            }
        }
        avail
    }

    /// A sparse frame (6.2.1.7): an 8-byte offset, then data there.
    fn spar(&mut self, input: &Input, data: u64, slen: u64, checksummed: bool) -> u64 {
        let avail = slen.min(input.len().saturating_sub(data));
        let Some(o) = self.open.as_mut().filter(|o| o.idx.is_none()) else {
            return avail;
        };
        if matches!(o.m.status, Status::Encrypted | Status::Unsupported) {
            return avail;
        }
        o.has_data = true;
        if slen < 8 {
            return avail;
        }
        let Ok(Some(h)) = input.read_good(data, 8) else {
            o.m.checksum_ok = Some(false);
            o.m.notes.push(
                "a sparse frame's offset is unreadable: its data (at an unknown place) is lost"
                    .into(),
            );
            return avail;
        };
        let at = u64le(&h, 0);
        let n = slen - 8;
        if at.saturating_add(n) > o.m.size {
            o.m.size = at.saturating_add(n);
        }
        self.begin_main();
        let o = self.open.as_mut().expect("open");
        let mut seg = Xor32::new();
        let mut cum = Xor32::new();
        let p = pass(
            input,
            data + 8,
            n,
            at,
            Some(&mut o.m),
            o.want,
            &mut *self.sink,
            &mut self.buf,
            &mut seg,
            &mut cum,
        );
        if p.reached < n {
            let size = o.m.size;
            o.m.damage(at + p.reached, (at + n).min(size));
        }
        if let Some(e) = p.failed {
            self.fail(e);
        }
        if checksummed {
            self.sum = None;
        }
        (p.reached + 8).min(avail)
    }

    /// An NTFS alternate data stream (6.2.2.1): a separate member `FILE:NAME`.
    fn adat(&mut self, input: &Input, mfa: u16, data: u64, slen: u64, checksummed: bool) -> u64 {
        let avail = slen.min(input.len().saturating_sub(data));
        let Some(o) = self.open.as_ref() else {
            return avail;
        };
        let (mtime, base_path, mode, status) = (o.m.mtime, o.m.path.clone(), o.m.mode, o.m.status);
        let nb = match input.read_good(data, 4) {
            Ok(Some(b)) => u64::from(u32le(&b, 0)),
            _ => {
                if let Some(o) = self.open.as_mut() {
                    o.m.notes
                        .push("an alternate data stream with an unreadable name was lost".into());
                }
                return avail;
            }
        };
        if nb > slen.saturating_sub(4) || nb > MAX_NAME_STREAM {
            if let Some(o) = self.open.as_mut() {
                o.m.notes
                    .push("an alternate data stream with a bad name size was skipped".into());
            }
            return avail;
        }
        let name_b = input.read_prefix(data + 4, nb as usize).unwrap_or_default();
        let raw = decode(&name_b, 2);
        let name = raw.trim_start_matches(':');
        let name = name.strip_suffix(":$DATA").unwrap_or(name);
        let name = component(name);
        // The main file is complete by now: end it first.
        self.finish_main();
        if self.member_limit() {
            return avail;
        }
        let dlen = slen - 4 - nb;
        let mut m = Member::new(format!("{base_path}:{name}"), Kind::File);
        m.size = dlen;
        m.mode = mode;
        m.mtime = mtime;
        m.offset = self.base + data;
        m.notes
            .push(format!("NTFS alternate data stream of {base_path}"));
        if mfa & STREAM_ENCRYPTED != 0 || status == Status::Encrypted {
            m.status = Status::Encrypted;
            m.encrypted = true;
        } else if mfa & STREAM_COMPRESSED != 0 {
            m.status = Status::Unsupported;
            m.method = Some("software compression".into());
        } else if status == Status::Unsupported {
            m.status = Status::Unsupported;
        }
        let want = self.sink.begin(&m);
        let mut seg = Xor32::new();
        let mut cum = Xor32::new();
        // The checksum covers the name size and name too (the stream data).
        if let Ok(b) = input.read_prefix(data, (4 + nb) as usize) {
            seg.feed(0, &b);
            if b.len() as u64 != 4 + nb {
                seg.whole = false;
            }
        }
        let mut p = Passed::default();
        if !matches!(m.status, Status::Encrypted | Status::Unsupported) {
            let start = data + 4 + nb;
            let mut seg2 = Xor32::new();
            p = pass(
                input,
                start,
                dlen,
                0,
                Some(&mut m),
                want,
                &mut *self.sink,
                &mut self.buf,
                &mut seg2,
                &mut cum,
            );
            // Fold the data's checksum in at its place in the stream.
            let shift = ((4 + nb) % 4) as usize;
            for i in 0..4 {
                seg.acc[(i + shift) % 4] ^= seg2.acc[i];
            }
            seg.whole &= seg2.whole;
            if p.reached < dlen {
                m.damage(p.reached, dlen);
                m.notes.push("cut at the end of the input".into());
            }
        }
        m.settle();
        self.sink.end(&m);
        self.rep.members.push(m);
        let idx = self.rep.members.len() - 1;
        if checksummed {
            self.sum = Some((seg, cum, Sum::Member(idx)));
        }
        if let Some(e) = p.failed {
            self.fail(e);
        }
        if p.reached < dlen {
            return (4 + nb + p.reached).min(avail);
        }
        avail
    }

    /// A checksum stream (6.2.1.4) for the stream before it.
    fn csum(&mut self, input: &Input, data: u64, slen: u64) {
        let Some((seg, cum, target)) = self.sum.take() else {
            return;
        };
        if slen < 4 || !seg.whole {
            return;
        }
        let Ok(Some(b)) = input.read_good(data, 4) else {
            return;
        };
        let want = u32le(&b, 0);
        let ok = want == seg.value() || (cum.whole && want == cum.value());
        match target {
            Sum::Main => {
                if let Some(o) = self.open.as_mut().filter(|o| o.idx.is_none()) {
                    if !ok {
                        o.m.checksum_ok = Some(false);
                        o.m.notes.push(format!(
                            "checksum stream mismatch (recorded {want:08x}, data {:08x})",
                            seg.value()
                        ));
                    } else if o.m.checksum_ok.is_none() {
                        o.m.checksum_ok = Some(true);
                    }
                }
            }
            Sum::Member(i) => {
                if let Some(m) = self.rep.members.get_mut(i) {
                    if ok {
                        m.checksum_ok.get_or_insert(true);
                    } else {
                        m.checksum_ok = Some(false);
                        m.settle();
                        let m = m.clone();
                        self.sink.amend(&m);
                    }
                }
            }
        }
    }

    fn cfil(&mut self, blk: &[u8]) {
        let attrs = u32le(blk, 52);
        let off = u64le(blk, 64);
        let sno = u16le(blk, 72);
        let mut why = Vec::new();
        if attrs & (1 << 16) != 0 {
            why.push("the file changed size while it was read");
        }
        if attrs & (1 << 17) != 0 {
            why.push("a bad sector on the source disk");
        }
        if attrs & (1 << 18) != 0 {
            why.push("the file was locked");
        }
        let why = if why.is_empty() {
            String::new()
        } else {
            format!(" ({})", why.join(", "))
        };
        let apply = |m: &mut Member, stan: Option<u16>| {
            m.notes.push(format!(
                "the backup program could not read stream {sno} from byte {off}{why}; it \
                 wrote zeros there"
            ));
            if stan == Some(sno) || stan.is_none() {
                let size = m.size;
                m.damage(off, size);
            }
            m.checksum_ok = Some(false);
        };
        if let Some(o) = self.open.as_mut().filter(|o| o.idx.is_none()) {
            let stan = o.stan_no;
            apply(&mut o.m, stan);
            return;
        }
        let target = self
            .open
            .as_ref()
            .and_then(|o| o.idx.map(|i| (i, o.stan_no)))
            .or_else(|| self.last_file.map(|i| (i, None)));
        if let Some((i, stan)) = target {
            if let Some(m) = self.rep.members.get_mut(i) {
                apply(m, stan);
                m.settle();
                let m = m.clone();
                self.sink.amend(&m);
            }
        }
    }

    /// End the open FILE's main member (it stays open for a CFIL).
    fn finish_main(&mut self) {
        let Some(o) = self.open.as_mut() else {
            return;
        };
        if o.idx.is_some() {
            return;
        }
        let special = matches!(o.m.status, Status::Encrypted | Status::Unsupported);
        if !special && !o.data_done && !o.sparse && o.m.size > o.got {
            let (g, s) = (o.got, o.m.size);
            o.m.damage(g, s);
            o.m.notes.push(if o.has_data {
                format!(
                    "the data stops at byte {g} of {s} (cut by the end of a tape file or \
                     medium, or its next stream header is lost)"
                )
            } else {
                "its data stream is missing".to_string()
            });
        }
        for (k, n) in std::mem::take(&mut o.meta) {
            if o.m.notes.len() < MAX_NOTES {
                o.m.notes.push(format!("{k}: {n} bytes, not extracted"));
            }
        }
        if !special {
            o.m.settle();
        }
        if !o.begun {
            o.want = self.sink.begin(&o.m);
            o.begun = true;
        }
        self.sink.end(&o.m);
        let (size, idx) = (o.m.size, self.rep.members.len());
        self.rep.members.push(o.m.clone());
        o.idx = Some(idx);
        self.last_file = Some(idx);
        if let Some(s) = &self.set {
            let set = &mut self.info.sets[s.idx];
            set.files += 1;
            set.bytes += size;
        }
    }

    fn close_open(&mut self) {
        self.finish_main();
        self.open = None;
    }

    fn member_limit(&mut self) -> bool {
        if self.rep.members.len() as u64 >= self.opts.limits.max_members {
            if !self.stop {
                self.stop = true;
                self.rep.complete = false;
                let n = self.opts.limits.max_members;
                self.note(format!("stopped after {n} members (--max-members)"));
            }
            return true;
        }
        false
    }

    fn tape(&mut self, blk: &[u8], pos: u64, label: &str) {
        let attrs = u32le(blk, 4);
        let st = blk[48];
        let flb = u16le(blk, 84);
        if flb >= 512 && flb.is_multiple_of(512) {
            self.flb = u64::from(flb);
        } else {
            let f = self.flb;
            self.note(format!(
                "TAPE block at byte {}: odd format logical block size {flb}; using {f}",
                self.base + pos
            ));
        }
        let tattr = u32le(blk, 56);
        self.sfm = u64::from(u16le(blk, 64)) * 512;
        self.soft = tattr & TAPE_SOFT_FILEMARK != 0;
        let m = Medium {
            family_id: u32le(blk, 52),
            sequence: u16le(blk, 60),
            name: text_at(blk, 68, st),
            description: text_at(blk, 72, st),
            media_label: tattr & TAPE_MEDIA_LABEL != 0,
            password: u16le(blk, 76) > 0,
            software: text_at(blk, 80, st),
            vendor_id: u16le(blk, 86),
            date: date_text(blk.get(88..93).unwrap_or(&[]), None),
            mtf_major: *blk.get(93).unwrap_or(&0),
            logical_block: flb,
            catalog_type: u16le(blk, 66),
            soft_filemarks: tattr & TAPE_SOFT_FILEMARK != 0,
            continuation: attrs & MTF_CONTINUATION != 0,
            continues: false,
            at: label.to_string(),
        };
        if let Some(prev) = self.info.media.last() {
            if m.continuation && prev.family_id != m.family_id {
                let (a, b) = (prev.family_id, m.family_id);
                self.note(format!(
                    "{label}: a continuation medium of another media family \
                     ({b:08x}, expected {a:08x})"
                ));
            }
        }
        if m.password {
            self.note(format!(
                "{label}: the medium has a password: its sets are listed but not extracted"
            ));
        }
        if m.mtf_major > 1 {
            let v = m.mtf_major;
            self.note(format!(
                "{label}: MTF major version {v} (this reader knows 1.00a)"
            ));
        }
        self.info.media.push(m);
    }

    fn sset(&mut self, blk: &[u8], pos: u64) {
        let attrs = u32le(blk, 4);
        let st = blk[48];
        let number = u16le(blk, 62);
        let cont = attrs & MTF_CONTINUATION != 0;
        let tz = match *blk.get(95).unwrap_or(&127) as i8 {
            z if (-48..=48).contains(&z) => Some(z),
            _ => None,
        };
        if cont {
            if let Some(s) = &self.set {
                let set = &self.info.sets[s.idx];
                if set.number == number && !set.ended {
                    // The same set goes on (8, continuation blocks).
                    return;
                }
            }
        }
        let sa = u32le(blk, 52);
        let backup_type = [
            (1u32 << 1, "copy"),
            (1 << 2, "normal"),
            (1 << 3, "differential"),
            (1 << 4, "incremental"),
            (1 << 5, "daily"),
            (1, "transfer"),
        ]
        .iter()
        .find(|(b, _)| sa & b != 0)
        .map(|(_, n)| (*n).to_string());
        let medium = self.info.media.last();
        let compressed = attrs & MTF_COMPRESSION != 0;
        let alg = u16le(blk, 58);
        let set = DataSet {
            number,
            name: text_at(blk, 64, st),
            description: text_at(blk, 68, st),
            user: text_at(blk, 76, st),
            backup_type,
            software: medium.and_then(|m| m.software.clone()),
            software_version: format!(
                "{}.{}",
                blk.get(93).unwrap_or(&0),
                blk.get(94).unwrap_or(&0)
            ),
            vendor_id: u16le(blk, 60),
            mtf_version: format!(
                "{}.{}",
                medium.map_or(1, |m| m.mtf_major),
                blk.get(96).unwrap_or(&0)
            ),
            date: date_text(blk.get(88..93).unwrap_or(&[]), tz),
            time_zone: tz,
            encrypted: attrs & SSET_MTF_ENCRYPTION != 0,
            compressed,
            compression_algorithm: (compressed && alg != 0).then_some(alg),
            password: u16le(blk, 72) > 0 || medium.is_some_and(|m| m.password),
            continued: cont,
            ..DataSet::default()
        };
        let idx = self.info.sets.len();
        let name = set.name.clone().unwrap_or_default();
        if set.encrypted {
            self.note(format!(
                "data set {number} ({name}) is encrypted: listed, never decrypted"
            ));
        }
        if set.password {
            self.note(format!(
                "data set {number} ({name}) is password protected: listed, not extracted"
            ));
        }
        if cont {
            self.note(format!(
                "data set {number} continues from an earlier medium (byte {}): what was on \
                 that medium is not here",
                self.base + pos
            ));
        }
        let top = if self.info.sets.iter().any(|s| s.number == number) {
            format!("set-{number}-{}", idx + 1)
        } else {
            format!("set-{number}")
        };
        self.set = Some(SetCtx {
            idx,
            tz,
            encrypted: set.encrypted,
            password: set.password,
            vol: top.clone(),
            dir: top.clone(),
            dir_id: None,
            top,
            vols: 0,
        });
        self.info.sets.push(set);
    }

    fn need_set(&mut self) -> &mut SetCtx {
        if self.set.is_none() {
            let idx = self.info.sets.len();
            self.info.sets.push(DataSet {
                name: Some("(the start of the set is missing)".into()),
                software_version: "?".into(),
                mtf_version: "1.?".into(),
                ..DataSet::default()
            });
            let top = format!("set-unknown-{}", idx + 1);
            self.set = Some(SetCtx {
                idx,
                tz: None,
                encrypted: false,
                password: false,
                vol: top.clone(),
                dir: top.clone(),
                dir_id: None,
                top,
                vols: 0,
            });
        }
        self.set.as_mut().expect("set")
    }

    fn volb(&mut self, blk: &[u8]) {
        let attrs = u32le(blk, 4);
        let st = blk[48];
        let device = text_at(blk, 56, st);
        let name = text_at(blk, 60, st);
        let machine = text_at(blk, 64, st);
        let dev = device
            .as_deref()
            .map(|d| {
                d.split(['\\', '/'])
                    .map(|c| c.trim_end_matches(':').trim())
                    .filter(|c| !c.is_empty() && *c != "." && *c != "..")
                    .map(component)
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .filter(|d| !d.is_empty());
        let s = self.need_set();
        let (tz, idx) = (s.tz, s.idx);
        let path = match dev {
            Some(d) => format!("{}/{d}", s.top),
            None => format!("{}/volume-{}", s.top, s.vols + 1),
        };
        s.vol = path.clone();
        s.dir = path.clone();
        s.dir_id = None;
        let cont = attrs & MTF_CONTINUATION != 0;
        let set = &mut self.info.sets[idx];
        if cont && set.volumes.iter().any(|v| v.path == path) {
            return;
        }
        if let Some(s) = self.set.as_mut() {
            s.vols += 1;
        }
        set.volumes.push(Volume {
            device,
            name,
            machine,
            date: date_text(blk.get(68..73).unwrap_or(&[]), tz),
            path,
        });
    }

    fn dirb(&mut self, blk: &[u8], pos: u64, cont: bool) {
        let attrs = u32le(blk, 52);
        let st = blk[48];
        let raw = match self.pnam.take() {
            Some(n) => n,
            None => addr(blk, 80).map(|b| decode(b, st)).unwrap_or_default(),
        };
        if attrs & NAME_IN_STREAM != 0 && raw.is_empty() {
            self.note(format!(
                "directory block at byte {} keeps its name in a stream that was not read",
                self.base + pos
            ));
        }
        let s = self.need_set();
        let tz = s.tz;
        let mut path = s.vol.clone();
        for c in raw.split('\0').filter(|c| !c.is_empty()) {
            path.push('/');
            if c == "." || c == ".." {
                path.push('_');
            } else {
                path.push_str(&component(c));
            }
        }
        s.dir = path.clone();
        s.dir_id = Some(u32le(blk, 76));
        let idx = s.idx;
        let meta = std::mem::take(&mut self.dir_meta);
        if cont || !self.dirs.insert(path.clone()) || self.member_limit() {
            return;
        }
        let mut m = Member::new(path, Kind::Dir);
        m.mode = if attrs & ATTR_READ_ONLY != 0 {
            0o555
        } else {
            0o755
        };
        m.mtime = unix_time(blk.get(56..61).unwrap_or(&[]), tz);
        m.offset = self.base + pos;
        attr_notes(&mut m, attrs);
        if attrs & OBJ_CORRUPT != 0 {
            m.notes
                .push("the backup program could not read this directory's data".into());
        }
        for (k, n) in meta {
            m.notes.push(format!("{k}: {n} bytes, not extracted"));
        }
        self.info.sets[idx].directories += 1;
        self.sink.begin(&m);
        self.sink.end(&m);
        self.rep.members.push(m);
    }

    fn file_start(&mut self, blk: &[u8], pos: u64, cont: bool) {
        let attrs = u32le(blk, 52);
        let st = blk[48];
        let size = u64le(blk, 12);
        let file_id = u32le(blk, 80);
        let dir_id = u32le(blk, 76);
        let name = addr(blk, 84).map(|b| decode(b, st)).unwrap_or_default();
        let name = name.trim_end_matches('\0').to_string();
        if cont {
            if let Some(o) = self.open.as_mut() {
                if o.cut
                    && !o.data_done
                    && o.idx.is_none()
                    && o.file_id == file_id
                    && (o.name == name || name.is_empty())
                {
                    o.cut = false;
                    o.m.notes.push("continued on the next medium".into());
                    return;
                }
            }
        }
        self.close_open();
        if self.member_limit() {
            return;
        }
        let s = self.need_set();
        let tz = s.tz;
        // A FILE belongs to the last DIRB (3.3.2.1); when that DIRB was
        // lost, the Directory ID tells (5.2.5).
        let lost_dir = s.dir_id.is_some_and(|d| d != dir_id);
        let dir = if lost_dir {
            format!("{}/_lost-dir-{dir_id}", s.vol)
        } else {
            s.dir.clone()
        };
        let (enc, pw) = (s.encrypted, s.password);
        let path = if name.is_empty() {
            format!("{dir}/_unnamed-{file_id}")
        } else {
            format!("{dir}/{}", component(&name))
        };
        let mut m = Member::new(path, Kind::File);
        m.size = size;
        m.mode = if attrs & ATTR_READ_ONLY != 0 {
            0o444
        } else {
            0o644
        };
        m.mtime = unix_time(blk.get(56..61).unwrap_or(&[]), tz);
        m.offset = self.base + pos;
        attr_notes(&mut m, attrs);
        if lost_dir {
            m.notes.push(format!(
                "the block of its directory (ID {dir_id}) was lost: placed under _lost-dir-{dir_id}"
            ));
        }
        if attrs & FILE_IN_USE != 0 {
            m.notes
                .push("the file was in use when it was backed up".into());
        }
        if attrs & OBJ_CORRUPT != 0 {
            m.notes
                .push("the backup program could not read all of this file".into());
            m.checksum_ok = Some(false);
        }
        if cont {
            m.notes.push(
                "continued from an earlier medium that was not given: the first part is missing"
                    .into(),
            );
        }
        if enc {
            m.status = Status::Encrypted;
            m.encrypted = true;
            m.method = Some("encrypted backup set".into());
        } else if pw {
            m.status = Status::Unsupported;
            m.method = Some("password-protected backup set".into());
        }
        self.open = Some(Open {
            m,
            dir,
            begun: false,
            want: false,
            idx: None,
            got: 0,
            has_data: false,
            data_done: false,
            cut: false,
            stan_no: None,
            file_id,
            name,
            sparse: false,
            meta: Vec::new(),
        });
    }

    fn eset(&mut self, blk: &[u8], label: &str) {
        let attrs = u32le(blk, 4);
        let ea = u32le(blk, 52);
        let corrupt = u32le(blk, 56);
        let number = u16le(blk, 78);
        let idx = self
            .set
            .as_ref()
            .map(|s| s.idx)
            .filter(|&i| self.info.sets[i].number == number || number == 0);
        match idx {
            Some(i) => {
                let set = &mut self.info.sets[i];
                set.ended = true;
                set.aborted = attrs & ESET_MTF_ABORTED_SET != 0;
                set.corrupt_files = (corrupt > 0).then_some(corrupt);
                if set.backup_type.is_none() && ea & 0x3f != 0 {
                    set.backup_type = Some("(see ESET)".into());
                }
                if set.aborted {
                    self.note(format!(
                        "data set {number} was aborted while it was written (ESET)"
                    ));
                }
            }
            None => {
                self.note(format!(
                    "{label}: end of data set {number} (ESET) without its start in the input"
                ));
            }
        }
        if attrs & MTF_EOS_AT_EOM != 0 {
            self.note(format!(
                "{label}: the end of the medium was reached while data set {number} was \
                 being closed"
            ));
        }
        // Later blocks belong to no set until the next SSET; the catalog
        // streams of this ESET go to the last set.
        self.set = None;
    }

    fn eotm(&mut self, blk: &[u8], label: &str) {
        let attrs = u32le(blk, 4);
        if let Some(m) = self.info.media.last_mut() {
            m.continues = true;
        }
        self.note(format!(
            "{label}: end-of-medium marker (EOTM): the media family continues on the next \
             medium{}",
            if attrs & EOTM_NO_ESET_PBA != 0 {
                " (no data set ends on this medium)"
            } else {
                ""
            }
        ));
    }
}

fn add_meta(v: &mut Vec<(String, u64)>, k: &str, n: u64) {
    if let Some(e) = v.iter_mut().find(|e| e.0 == k) {
        e.1 += n;
    } else if v.len() < MAX_NOTES {
        v.push((k.to_string(), n));
    }
}
