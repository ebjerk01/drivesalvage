// SPDX-License-Identifier: GPL-3.0-or-later
//! Append-only, crash-safe on-disk store of read samples.
//!
//! One file: a 32-byte header, then length-prefixed records, each with its own
//! CRC-32. The byte layout is specified in `FORMAT.md` next to this crate's
//! `Cargo.toml`. Our own design.
//!
//! # Durability
//!
//! [`SampleStore::append`] writes each record (or batch) with a single `write` at
//! the end of the file. A sample is durable once [`SampleStore::sync`] returns. A
//! crash can leave a torn last record; [`SampleStore::open`] detects it by length
//! and CRC and truncates it away. A damaged record in the middle of the file (bit
//! rot, a bad block under the store) is skipped by scanning forward for the next
//! record that parses and passes its CRC; the skipped byte ranges are reported.
//!
//! One writer at a time: the store takes no lock, so two processes appending to the
//! same file would interleave records. Use one store per reader process and combine
//! them with [`StoreSet`](crate::run::StoreSet) or [`SampleStore::import_from`].
//!
//! # Versions
//!
//! Version 2 (written by [`SampleStore::create`]) adds to every record a timestamp
//! and a list of tagged extensions ([`RecordMeta`]): subchannel, timing and other
//! per-read data. Version 1 files are still read, and appended to as version 1
//! (their records carry no metadata). Unknown extension tags are kept verbatim, so
//! copying records between stores never loses them.
//!
//! Provenance: original code; our own format (FORMAT.md) with CRC-32/ISO-HDLC
//! from [`crate::crc32`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::crc32::{crc32, Crc32};
use crate::sample::{c2_len, ReadOutcome, ReadSample, SourceId};

/// File magic: a non-ASCII byte, "DSM", CR LF, Ctrl-Z, LF (catches text-mode
/// transfers and truncation to 7 bits, like PNG's signature).
pub const MAGIC: [u8; 8] = *b"\x89DSM\r\n\x1a\n";
/// Newest format version: read, and written by [`SampleStore::create`].
pub const VERSION: u16 = 2;
/// Oldest format version still read (and appended to in its own layout).
pub const MIN_VERSION: u16 = 1;
/// Length of the file header in bytes.
pub const HEADER_LEN: u64 = 32;
/// Magic at the start of every record.
pub const RECORD_MAGIC: [u8; 4] = *b"SMPL";
/// Largest record body accepted (1 MiB).
pub const MAX_BODY: u32 = 1 << 20;
/// Largest sector size accepted.
pub const MAX_SECTOR_SIZE: usize = 65_536;

/// Registered extension tags of version-2 records (FORMAT.md, "Extensions").
///
/// Subchannel and timing data are protection-significant ("grey") data: writers
/// add them only when the operator explicitly asked for them.
pub mod ext {
    /// 96 bytes of raw P-W subchannel as READ CD returns it (sub-channel
    /// selection 001b, interleaved).
    pub const SUBCHANNEL_PW_RAW: u16 = 1;
    /// 16 bytes of formatted Q subchannel (READ CD sub-channel selection 010b).
    pub const SUBCHANNEL_Q: u16 = 2;
    /// Duration of the read command that returned this sample, `u32` LE, in
    /// microseconds (sector timing).
    pub const READ_DURATION_US: u16 = 3;
    /// The complete sense data of a failed read (SPC fixed or descriptor format).
    pub const SENSE_FULL: u16 = 4;
    /// The block-error byte(s) of a 296-byte C2 field (MMC error field 10b).
    pub const C2_BLOCK_ERROR: u16 = 5;
    /// First tag of the private/experimental range (`0x8000..=0xFFFF`).
    pub const PRIVATE_FIRST: u16 = 0x8000;

    /// Whether `tag` holds protection-significant ("grey") data that is only
    /// written on request: subchannel and timing.
    pub fn is_grey(tag: u16) -> bool {
        matches!(tag, SUBCHANNEL_PW_RAW | SUBCHANNEL_Q | READ_DURATION_US)
    }
}

/// One tagged extension of a version-2 record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extension {
    /// Tag (see [`ext`]); unknown tags are preserved.
    pub tag: u16,
    /// Value bytes.
    pub value: Vec<u8>,
}

/// Per-record metadata of version-2 stores.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RecordMeta {
    /// When the sample was read: microseconds since 1970-01-01 UTC; 0 = unknown
    /// (always 0 for version-1 records).
    pub time_us: u64,
    /// Tagged extensions, in record order.
    pub extensions: Vec<Extension>,
}

impl RecordMeta {
    /// Metadata stamped with time `t` and no extensions.
    pub fn at(t: SystemTime) -> Self {
        let time_us = t
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX));
        RecordMeta {
            time_us,
            extensions: Vec::new(),
        }
    }

    /// Metadata stamped with the current time.
    pub fn now() -> Self {
        Self::at(SystemTime::now())
    }

    /// The value of the first extension with `tag`.
    pub fn extension(&self, tag: u16) -> Option<&[u8]> {
        self.extensions
            .iter()
            .find(|e| e.tag == tag)
            .map(|e| e.value.as_slice())
    }
}

/// A sample with its metadata, as stored in one record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The read attempt.
    pub sample: ReadSample,
    /// Timestamp and extensions (empty for version-1 records).
    pub meta: RecordMeta,
}

const KIND_FAILED: u8 = 0;
const KIND_DATA: u8 = 1;
const FLAG_C2: u8 = 1;
const FLAG_SENSE: u8 = 2;

/// Errors from the sample store.
#[derive(Debug)]
pub enum StoreError {
    /// File I/O failed.
    Io(io::Error),
    /// The file header is missing, damaged or not ours.
    BadHeader(String),
    /// The file was written by a newer format version.
    UnsupportedVersion(u16),
    /// A sample was rejected before writing (wrong size, string too long, ...).
    InvalidSample(String),
    /// Two stores or a store and a sample disagree on the sector size.
    SectorSizeMismatch {
        /// Sector size of the store.
        expected: usize,
        /// Sector size found.
        found: usize,
    },
    /// A record that was valid when the store was opened no longer is.
    Corrupt {
        /// Byte offset of the record.
        offset: u64,
        /// What is wrong.
        reason: String,
    },
    /// The store was opened read-only.
    ReadOnly,
    /// An earlier failed append could not be rolled back; the file needs reopening.
    Poisoned,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "sample store I/O error: {e}"),
            StoreError::BadHeader(why) => write!(f, "not a valid sample store: {why}"),
            StoreError::UnsupportedVersion(v) => {
                write!(f, "sample store format version {v} is newer than {VERSION}")
            }
            StoreError::InvalidSample(why) => write!(f, "sample rejected: {why}"),
            StoreError::SectorSizeMismatch { expected, found } => {
                write!(f, "sector size mismatch: store has {expected}, got {found}")
            }
            StoreError::Corrupt { offset, reason } => {
                write!(f, "record at offset {offset:#x} is corrupt: {reason}")
            }
            StoreError::ReadOnly => write!(f, "sample store is open read-only"),
            StoreError::Poisoned => {
                write!(
                    f,
                    "a failed append could not be rolled back; reopen the store"
                )
            }
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StoreError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

/// What [`SampleStore::open`] found while scanning the file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenReport {
    /// Valid records found.
    pub records: u64,
    /// Damaged byte ranges `(offset, length)` in the middle of the file that were
    /// skipped because valid records follow them.
    pub skipped: Vec<(u64, u64)>,
    /// Bytes after the last valid record that do not form a valid record (a torn
    /// write). Zero for a cleanly closed store.
    pub torn_tail_bytes: u64,
    /// Whether the torn tail was truncated away (writable opens only).
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy)]
struct RecordRef {
    offset: u64,
    body_len: u32,
    pass: u32,
}

impl RecordRef {
    fn total_len(&self) -> u64 {
        8 + u64::from(self.body_len) + 4
    }
}

/// An append-only file of [`ReadSample`]s with an in-memory index by LBA.
///
/// Sample bytes stay on disk; the index holds only offsets, so a store of many
/// full-disc passes needs little memory.
#[derive(Debug)]
pub struct SampleStore {
    file: File,
    path: PathBuf,
    sector_size: usize,
    version: u16,
    writable: bool,
    poisoned: bool,
    end: u64,
    /// File length when the store was opened read-only (for [`Self::into_writable`]).
    scanned_len: u64,
    records: u64,
    index: BTreeMap<i64, Vec<RecordRef>>,
}

fn header_bytes(sector_size: usize, version: u16) -> [u8; HEADER_LEN as usize] {
    let mut h = [0u8; HEADER_LEN as usize];
    h[0..8].copy_from_slice(&MAGIC);
    h[8..10].copy_from_slice(&version.to_le_bytes());
    h[10..12].copy_from_slice(&(HEADER_LEN as u16).to_le_bytes());
    h[12..16].copy_from_slice(&(sector_size as u32).to_le_bytes());
    // 16..20 flags, 20..28 reserved: zero.
    let crc = crc32(&h[0..28]);
    h[28..32].copy_from_slice(&crc.to_le_bytes());
    h
}

/// Parses a header; returns the sector size and the format version.
fn parse_header(h: &[u8]) -> Result<(usize, u16), StoreError> {
    if h.len() < HEADER_LEN as usize {
        return Err(StoreError::BadHeader(format!(
            "file is {} bytes, shorter than the header",
            h.len()
        )));
    }
    if h[0..8] != MAGIC {
        return Err(StoreError::BadHeader("wrong magic".into()));
    }
    let stored_crc = u32::from_le_bytes([h[28], h[29], h[30], h[31]]);
    if crc32(&h[0..28]) != stored_crc {
        return Err(StoreError::BadHeader("header CRC mismatch".into()));
    }
    let version = u16::from_le_bytes([h[8], h[9]]);
    if version > VERSION {
        return Err(StoreError::UnsupportedVersion(version));
    }
    if version < MIN_VERSION {
        return Err(StoreError::BadHeader(format!("version {version}")));
    }
    let header_len = u16::from_le_bytes([h[10], h[11]]);
    if u64::from(header_len) != HEADER_LEN {
        return Err(StoreError::BadHeader(format!("header length {header_len}")));
    }
    let ss = u32::from_le_bytes([h[12], h[13], h[14], h[15]]) as usize;
    if ss == 0 || ss > MAX_SECTOR_SIZE {
        return Err(StoreError::BadHeader(format!("sector size {ss}")));
    }
    let flags = u32::from_le_bytes([h[16], h[17], h[18], h[19]]);
    if flags != 0 {
        return Err(StoreError::BadHeader(format!("unknown flags {flags:#x}")));
    }
    Ok((ss, version))
}

fn put_str(out: &mut Vec<u8>, s: &str, what: &str) -> Result<(), StoreError> {
    let len = u16::try_from(s.len())
        .map_err(|_| StoreError::InvalidSample(format!("{what} longer than 65535 bytes")))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

/// Encodes one sample as a complete record (magic, length, body, CRC). Version-1
/// records carry no metadata; `meta` is ignored for them.
fn encode_record(
    s: &ReadSample,
    meta: &RecordMeta,
    sector_size: usize,
    version: u16,
) -> Result<Vec<u8>, StoreError> {
    s.validate(sector_size).map_err(StoreError::InvalidSample)?;
    let mut body = Vec::with_capacity(32 + sector_size + c2_len(sector_size));
    body.extend_from_slice(&s.lba.to_le_bytes());
    body.extend_from_slice(&s.pass.to_le_bytes());
    let (kind, flags) = match &s.outcome {
        ReadOutcome::Data { c2, .. } => (KIND_DATA, if c2.is_some() { FLAG_C2 } else { 0 }),
        ReadOutcome::Failed { sense } => {
            (KIND_FAILED, if sense.is_some() { FLAG_SENSE } else { 0 })
        }
    };
    body.push(kind);
    body.push(flags);
    put_str(&mut body, &s.source.drive, "drive id")?;
    body.extend_from_slice(&s.source.speed_kbps.to_le_bytes());
    put_str(&mut body, &s.source.method, "read method")?;
    match &s.outcome {
        ReadOutcome::Data { bytes, c2 } => {
            body.extend_from_slice(bytes);
            if let Some(c2) = c2 {
                body.extend_from_slice(c2);
            }
        }
        ReadOutcome::Failed { sense } => {
            if let Some((k, asc, ascq)) = sense {
                body.extend_from_slice(&[*k, *asc, *ascq]);
            }
        }
    }
    if version >= 2 {
        body.extend_from_slice(&meta.time_us.to_le_bytes());
        let mut exts = Vec::new();
        for e in &meta.extensions {
            let len = u32::try_from(e.value.len())
                .ok()
                .filter(|&l| l <= MAX_BODY)
                .ok_or_else(|| StoreError::InvalidSample("extension too large".into()))?;
            exts.extend_from_slice(&e.tag.to_le_bytes());
            exts.extend_from_slice(&len.to_le_bytes());
            exts.extend_from_slice(&e.value);
        }
        let len = u32::try_from(exts.len())
            .map_err(|_| StoreError::InvalidSample("extensions too large".into()))?;
        body.extend_from_slice(&len.to_le_bytes());
        body.extend_from_slice(&exts);
    }
    let body_len = u32::try_from(body.len())
        .ok()
        .filter(|&l| l <= MAX_BODY)
        .ok_or_else(|| StoreError::InvalidSample("record too large".into()))?;
    let mut rec = Vec::with_capacity(body.len() + 12);
    rec.extend_from_slice(&RECORD_MAGIC);
    rec.extend_from_slice(&body_len.to_le_bytes());
    rec.extend_from_slice(&body);
    let mut c = Crc32::new();
    c.update(&rec[4..]);
    rec.extend_from_slice(&c.finish().to_le_bytes());
    Ok(rec)
}

struct Cursor<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&e| e <= self.b.len())
            .ok_or_else(|| "body too short".to_string())?;
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32, String> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn i64(&mut self) -> Result<i64, String> {
        let s = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Ok(i64::from_le_bytes(a))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(self.i64()? as u64)
    }
    fn string(&mut self) -> Result<String, String> {
        let n = self.u16()? as usize;
        let s = self.take(n)?;
        String::from_utf8(s.to_vec()).map_err(|_| "string is not UTF-8".to_string())
    }
}

/// Decodes a record body. The whole body must be consumed.
fn decode_body(body: &[u8], sector_size: usize, version: u16) -> Result<Record, String> {
    let mut c = Cursor { b: body, at: 0 };
    let lba = c.i64()?;
    let pass = c.u32()?;
    let kind = c.u8()?;
    let flags = c.u8()?;
    let drive = c.string()?;
    let speed_kbps = c.u32()?;
    let method = c.string()?;
    let source = SourceId {
        drive,
        speed_kbps,
        method,
    };
    let outcome = match kind {
        KIND_DATA => {
            if flags & !FLAG_C2 != 0 {
                return Err(format!("unknown data flags {flags:#x}"));
            }
            let bytes = c.take(sector_size)?.to_vec();
            let c2 = if flags & FLAG_C2 != 0 {
                Some(c.take(c2_len(sector_size))?.to_vec())
            } else {
                None
            };
            ReadOutcome::Data { bytes, c2 }
        }
        KIND_FAILED => {
            if flags & !FLAG_SENSE != 0 {
                return Err(format!("unknown failure flags {flags:#x}"));
            }
            let sense = if flags & FLAG_SENSE != 0 {
                let s = c.take(3)?;
                Some((s[0], s[1], s[2]))
            } else {
                None
            };
            ReadOutcome::Failed { sense }
        }
        k => return Err(format!("unknown record kind {k}")),
    };
    let mut meta = RecordMeta::default();
    if version >= 2 {
        meta.time_us = c.u64()?;
        let n = c.u32()? as usize;
        let mut e = Cursor {
            b: c.take(n)?,
            at: 0,
        };
        while e.at < e.b.len() {
            let tag = e.u16()?;
            let len = e.u32()? as usize;
            let value = e.take(len)?.to_vec();
            meta.extensions.push(Extension { tag, value });
        }
    }
    if c.at != body.len() {
        return Err(format!("{} trailing bytes", body.len() - c.at));
    }
    Ok(Record {
        sample: ReadSample {
            lba,
            pass,
            source,
            outcome,
        },
        meta,
    })
}

/// Reads and fully validates the record at the reader's current position, which
/// is `pos`. Returns `None` if there is no valid record there.
fn read_record<R: Read>(
    r: &mut R,
    pos: u64,
    file_len: u64,
    sector_size: usize,
    version: u16,
) -> io::Result<Option<(RecordRef, Record)>> {
    if file_len.saturating_sub(pos) < 12 {
        return Ok(None);
    }
    let mut head = [0u8; 8];
    r.read_exact(&mut head)?;
    if head[0..4] != RECORD_MAGIC {
        return Ok(None);
    }
    let body_len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    if body_len > MAX_BODY || pos + 12 + u64::from(body_len) > file_len {
        return Ok(None);
    }
    let mut rest = vec![0u8; body_len as usize + 4];
    r.read_exact(&mut rest)?;
    let (body, crc_bytes) = rest.split_at(body_len as usize);
    let mut c = Crc32::new();
    c.update(&head[4..8]);
    c.update(body);
    let stored = u32::from_le_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]]);
    if c.finish() != stored {
        return Ok(None);
    }
    match decode_body(body, sector_size, version) {
        Ok(rec) => Ok(Some((
            RecordRef {
                offset: pos,
                body_len,
                pass: rec.sample.pass,
            },
            rec,
        ))),
        Err(_) => Ok(None),
    }
}

/// Finds the first offset at or after `from` where a valid record starts.
fn resync(
    file: &File,
    from: u64,
    file_len: u64,
    sector_size: usize,
    version: u16,
) -> io::Result<Option<u64>> {
    let mut f = file;
    let mut at = from;
    let mut buf = vec![0u8; 64 * 1024];
    while at + 12 <= file_len {
        f.seek(SeekFrom::Start(at))?;
        let want = buf.len().min((file_len - at) as usize);
        f.read_exact(&mut buf[..want])?;
        let hits: Vec<usize> = buf[..want]
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == RECORD_MAGIC)
            .map(|(i, _)| i)
            .collect();
        for i in hits {
            let cand = at + i as u64;
            f.seek(SeekFrom::Start(cand))?;
            let mut r = BufReader::new(f);
            if read_record(&mut r, cand, file_len, sector_size, version)?.is_some() {
                return Ok(Some(cand));
            }
        }
        if want < 4 {
            break;
        }
        // Overlap by 3 bytes so a magic split across chunks is not missed.
        at += (want - 3) as u64;
    }
    Ok(None)
}

struct Scan {
    index: BTreeMap<i64, Vec<RecordRef>>,
    valid_end: u64,
    report: OpenReport,
}

fn scan(file: &File, sector_size: usize, version: u16) -> io::Result<Scan> {
    let file_len = file.metadata()?.len();
    let mut index: BTreeMap<i64, Vec<RecordRef>> = BTreeMap::new();
    let mut report = OpenReport::default();
    let mut pos = HEADER_LEN;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    reader.seek(SeekFrom::Start(pos))?;
    while pos < file_len {
        match read_record(&mut reader, pos, file_len, sector_size, version)? {
            Some((rref, rec)) => {
                pos += rref.total_len();
                index.entry(rec.sample.lba).or_default().push(rref);
                report.records += 1;
            }
            None => match resync(file, pos + 1, file_len, sector_size, version)? {
                Some(next) => {
                    report.skipped.push((pos, next - pos));
                    pos = next;
                    reader.seek(SeekFrom::Start(pos))?;
                }
                None => {
                    report.torn_tail_bytes = file_len - pos;
                    break;
                }
            },
        }
    }
    let valid_end = file_len - report.torn_tail_bytes;
    Ok(Scan {
        index,
        valid_end,
        report,
    })
}

fn sync_parent_dir(path: &Path) {
    // Makes the new directory entry durable on Unix. Opening a directory is not
    // possible everywhere; the store is still consistent without it.
    if let Some(dir) = path.parent() {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
    }
}

impl SampleStore {
    /// Creates a new, empty store in the newest format ([`VERSION`]). Fails if
    /// `path` already exists.
    pub fn create(path: &Path, sector_size: usize) -> Result<Self, StoreError> {
        Self::create_with_version(path, sector_size, VERSION)
    }

    /// Creates a new, empty store in format `version` ([`MIN_VERSION`] to
    /// [`VERSION`]), e.g. version 1 for tools that do not read version 2 yet.
    pub fn create_with_version(
        path: &Path,
        sector_size: usize,
        version: u16,
    ) -> Result<Self, StoreError> {
        if !(MIN_VERSION..=VERSION).contains(&version) {
            return Err(StoreError::UnsupportedVersion(version));
        }
        if sector_size == 0 || sector_size > MAX_SECTOR_SIZE {
            return Err(StoreError::InvalidSample(format!(
                "sector size {sector_size} out of range 1..={MAX_SECTOR_SIZE}"
            )));
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        file.write_all(&header_bytes(sector_size, version))?;
        file.sync_all()?;
        sync_parent_dir(path);
        Ok(SampleStore {
            file,
            path: path.to_path_buf(),
            sector_size,
            version,
            writable: true,
            poisoned: false,
            end: HEADER_LEN,
            scanned_len: HEADER_LEN,
            records: 0,
            index: BTreeMap::new(),
        })
    }

    fn open_impl(path: &Path, writable: bool) -> Result<(Self, OpenReport), StoreError> {
        let mut file = OpenOptions::new().read(true).write(writable).open(path)?;
        let mut header = Vec::with_capacity(HEADER_LEN as usize);
        (&mut file).take(HEADER_LEN).read_to_end(&mut header)?;
        let (sector_size, version) = parse_header(&header)?;
        let Scan {
            index,
            valid_end,
            mut report,
        } = scan(&file, sector_size, version)?;
        let scanned_len = valid_end + report.torn_tail_bytes;
        if writable && report.torn_tail_bytes > 0 {
            file.set_len(valid_end)?;
            file.sync_all()?;
            report.truncated = true;
        }
        let store = SampleStore {
            file,
            path: path.to_path_buf(),
            sector_size,
            version,
            writable,
            poisoned: false,
            end: valid_end,
            scanned_len,
            records: report.records,
            index,
        };
        Ok((store, report))
    }

    /// Opens an existing store for reading and appending. A torn last record is
    /// truncated away; damaged records in the middle are skipped (see
    /// [`OpenReport`]).
    pub fn open(path: &Path) -> Result<(Self, OpenReport), StoreError> {
        Self::open_impl(path, true)
    }

    /// Opens an existing store without modifying it in any way.
    pub fn open_read_only(path: &Path) -> Result<(Self, OpenReport), StoreError> {
        Self::open_impl(path, false)
    }

    /// Reopens a store opened with [`Self::open_read_only`] for appending, keeping
    /// its index (no second scan). A torn tail found by the scan is truncated now;
    /// returns the bytes removed. Fails if the file changed size since the scan.
    pub fn into_writable(self) -> Result<(Self, u64), StoreError> {
        if self.writable {
            return Ok((self, 0));
        }
        let file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        let len = file.metadata()?.len();
        if len != self.scanned_len {
            return Err(StoreError::Corrupt {
                offset: len,
                reason: format!(
                    "the file changed size since it was opened ({} -> {len} bytes)",
                    self.scanned_len
                ),
            });
        }
        let torn = len - self.end;
        if torn > 0 {
            file.set_len(self.end)?;
            file.sync_all()?;
        }
        Ok((
            SampleStore {
                file,
                writable: true,
                scanned_len: self.end,
                ..self
            },
            torn,
        ))
    }

    /// Opens `path` if it exists (checking the sector size), else creates it.
    pub fn open_or_create(
        path: &Path,
        sector_size: usize,
    ) -> Result<(Self, OpenReport), StoreError> {
        if path.exists() {
            let (s, r) = Self::open(path)?;
            if s.sector_size != sector_size {
                return Err(StoreError::SectorSizeMismatch {
                    expected: s.sector_size,
                    found: sector_size,
                });
            }
            Ok((s, r))
        } else {
            Ok((Self::create(path, sector_size)?, OpenReport::default()))
        }
    }

    /// Path of the store file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sector size of every data sample in the store.
    pub fn sector_size(&self) -> usize {
        self.sector_size
    }

    /// Format version of the file (1 or 2).
    pub fn version(&self) -> u16 {
        self.version
    }

    /// Whether the store was opened for appending.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Byte length of the valid part of the file: the header and every record up
    /// to the last valid one (a torn tail is not counted).
    pub fn valid_len(&self) -> u64 {
        self.end
    }

    /// Number of samples (records) in the store.
    pub fn len(&self) -> u64 {
        self.records
    }

    /// Whether the store holds no samples.
    pub fn is_empty(&self) -> bool {
        self.records == 0
    }

    /// LBAs with at least one sample, ascending.
    pub fn lbas(&self) -> Vec<i64> {
        self.index.keys().copied().collect()
    }

    /// Number of samples recorded for `lba`.
    pub fn sample_count(&self, lba: i64) -> usize {
        self.index.get(&lba).map_or(0, Vec::len)
    }

    /// Distinct pass numbers in the store.
    pub fn passes(&self) -> BTreeSet<u32> {
        self.index.values().flatten().map(|r| r.pass).collect()
    }

    /// Number of samples per pass number.
    pub fn pass_counts(&self) -> BTreeMap<u32, u64> {
        let mut out = BTreeMap::new();
        for r in self.index.values().flatten() {
            *out.entry(r.pass).or_insert(0) += 1;
        }
        out
    }

    /// One more than the highest pass number in the store (1 for an empty store):
    /// a convenient number for the next pass.
    pub fn next_pass(&self) -> u32 {
        self.passes().last().map_or(1, |p| p.saturating_add(1))
    }

    fn ensure_writable(&self) -> Result<(), StoreError> {
        if !self.writable {
            return Err(StoreError::ReadOnly);
        }
        if self.poisoned {
            return Err(StoreError::Poisoned);
        }
        Ok(())
    }

    /// Appends one sample. Durable after [`SampleStore::sync`].
    pub fn append(&mut self, sample: &ReadSample) -> Result<(), StoreError> {
        self.append_batch(std::slice::from_ref(sample))
    }

    /// Appends several samples with one write, all stamped with the current
    /// time (version 2). Either all are indexed or, on error, none (the partial
    /// write is truncated away).
    pub fn append_batch(&mut self, samples: &[ReadSample]) -> Result<(), StoreError> {
        let meta = RecordMeta::now();
        let records: Vec<Record> = samples
            .iter()
            .map(|s| Record {
                sample: s.clone(),
                meta: meta.clone(),
            })
            .collect();
        self.append_records(&records)
    }

    /// Appends samples with their metadata, with one write. Either all are
    /// indexed or, on error, none. A version-1 store drops the metadata.
    pub fn append_records(&mut self, records: &[Record]) -> Result<(), StoreError> {
        self.ensure_writable()?;
        let mut buf = Vec::new();
        let mut refs = Vec::with_capacity(records.len());
        for r in records {
            let s = &r.sample;
            let rec = encode_record(s, &r.meta, self.sector_size, self.version)?;
            refs.push((
                s.lba,
                RecordRef {
                    offset: self.end + buf.len() as u64,
                    body_len: (rec.len() - 12) as u32,
                    pass: s.pass,
                },
            ));
            buf.extend_from_slice(&rec);
        }
        if buf.is_empty() {
            return Ok(());
        }
        let res = self
            .file
            .seek(SeekFrom::Start(self.end))
            .and_then(|_| self.file.write_all(&buf));
        if let Err(e) = res {
            if self.file.set_len(self.end).is_err() {
                self.poisoned = true;
            }
            return Err(e.into());
        }
        self.end += buf.len() as u64;
        self.records += refs.len() as u64;
        for (lba, r) in refs {
            self.index.entry(lba).or_default().push(r);
        }
        Ok(())
    }

    /// Flushes appended samples to stable storage.
    pub fn sync(&mut self) -> Result<(), StoreError> {
        if self.writable {
            self.file.sync_data()?;
        }
        Ok(())
    }

    fn read_ref(&mut self, r: RecordRef) -> Result<Record, StoreError> {
        self.file.seek(SeekFrom::Start(r.offset))?;
        let mut rec = vec![0u8; r.total_len() as usize];
        self.file.read_exact(&mut rec)?;
        let corrupt = |reason: &str| StoreError::Corrupt {
            offset: r.offset,
            reason: reason.to_string(),
        };
        if rec[0..4] != RECORD_MAGIC {
            return Err(corrupt("record magic"));
        }
        if u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]) != r.body_len {
            return Err(corrupt("record length"));
        }
        let n = rec.len();
        let stored = u32::from_le_bytes([rec[n - 4], rec[n - 3], rec[n - 2], rec[n - 1]]);
        if crc32(&rec[4..n - 4]) != stored {
            return Err(corrupt("CRC mismatch"));
        }
        decode_body(&rec[8..n - 4], self.sector_size, self.version).map_err(|e| corrupt(&e))
    }

    /// All samples for `lba`, in the order they were appended.
    pub fn samples(&mut self, lba: i64) -> Result<Vec<ReadSample>, StoreError> {
        Ok(self.records(lba)?.into_iter().map(|r| r.sample).collect())
    }

    /// All records (samples with metadata) for `lba`, in append order.
    pub fn records(&mut self, lba: i64) -> Result<Vec<Record>, StoreError> {
        let refs = self.index.get(&lba).cloned().unwrap_or_default();
        refs.into_iter().map(|r| self.read_ref(r)).collect()
    }

    /// Calls `f` for every sample in file (append) order, one at a time.
    pub fn for_each_sample(
        &mut self,
        mut f: impl FnMut(ReadSample) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.for_each_record(|r| f(r.sample))
    }

    /// Calls `f` for every record in file (append) order, one at a time.
    pub fn for_each_record(
        &mut self,
        mut f: impl FnMut(Record) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let mut refs: Vec<RecordRef> = self.index.values().flatten().copied().collect();
        refs.sort_by_key(|r| r.offset);
        for r in refs {
            let s = self.read_ref(r)?;
            f(s)?;
        }
        Ok(())
    }

    /// Copies every record of `other` into this store (same sector size
    /// required), in `other`'s append order, with its metadata. Returns the number
    /// of samples copied. Not deduplicated: importing the same store twice doubles
    /// its votes.
    pub fn import_from(&mut self, other: &mut SampleStore) -> Result<u64, StoreError> {
        if other.sector_size != self.sector_size {
            return Err(StoreError::SectorSizeMismatch {
                expected: self.sector_size,
                found: other.sector_size,
            });
        }
        self.ensure_writable()?;
        let mut batch = Vec::new();
        let mut n = 0u64;
        other.for_each_record(|r| {
            batch.push(r);
            if batch.len() >= 256 {
                n += batch.len() as u64;
                self.append_records(&batch)?;
                batch.clear();
            }
            Ok(())
        })?;
        n += batch.len() as u64;
        self.append_records(&batch)?;
        self.sync()?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_round_trip_in_memory() {
        let src = SourceId::new("ACME DVD-1 1.00 SN42", 1764, "read-cd-raw-c2");
        let mut c2 = vec![0u8; c2_len(20)];
        c2[1] = 0x81;
        let samples = [
            ReadSample::data(-150, 3, src.clone(), (0..20).collect(), Some(c2)),
            ReadSample::data(7, 1, src.clone(), vec![0xAA; 20], None),
            ReadSample::failed(8, 2, src.clone(), Some((3, 0x11, 5))),
            ReadSample::failed(9, 2, src, None),
        ];
        let meta = RecordMeta {
            time_us: 1_766_000_000_123_456,
            extensions: vec![
                Extension {
                    tag: ext::READ_DURATION_US,
                    value: 1234u32.to_le_bytes().to_vec(),
                },
                Extension {
                    tag: 0x9001,
                    value: vec![],
                },
            ],
        };
        for version in [1, 2] {
            for s in &samples {
                let rec = encode_record(s, &meta, 20, version).unwrap();
                let got = read_record(&mut &rec[..], 0, rec.len() as u64, 20, version)
                    .unwrap()
                    .unwrap();
                assert_eq!(&got.1.sample, s);
                let want = if version == 1 {
                    RecordMeta::default()
                } else {
                    meta.clone()
                };
                assert_eq!(got.1.meta, want);
                assert_eq!(got.0.total_len(), rec.len() as u64);
                // Any single flipped byte is rejected.
                for i in 0..rec.len() {
                    let mut bad = rec.clone();
                    bad[i] ^= 0x10;
                    assert!(read_record(&mut &bad[..], 0, bad.len() as u64, 20, version)
                        .unwrap()
                        .is_none());
                }
                // A version-2 record is not a valid version-1 record and back.
                let other = 3 - version;
                assert!(read_record(&mut &rec[..], 0, rec.len() as u64, 20, other)
                    .unwrap()
                    .is_none());
            }
        }
    }

    #[test]
    fn header_round_trip_and_rejects() {
        let h = header_bytes(2352, VERSION);
        assert_eq!(parse_header(&h).unwrap(), (2352, VERSION));
        assert_eq!(parse_header(&header_bytes(2048, 1)).unwrap(), (2048, 1));
        let mut bad = h;
        bad[3] ^= 1;
        assert!(matches!(parse_header(&bad), Err(StoreError::BadHeader(_))));
        assert!(matches!(
            parse_header(&h[..10]),
            Err(StoreError::BadHeader(_))
        ));
        let mut newer = h;
        newer[8] = 9;
        let crc = crc32(&newer[0..28]);
        newer[28..32].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            parse_header(&newer),
            Err(StoreError::UnsupportedVersion(9))
        ));
    }

    #[test]
    fn wrong_size_sample_is_rejected() {
        let s = ReadSample::data(0, 1, SourceId::new("d", 0, "m"), vec![0; 19], None);
        assert!(matches!(
            encode_record(&s, &RecordMeta::default(), 20, VERSION),
            Err(StoreError::InvalidSample(_))
        ));
    }
}
