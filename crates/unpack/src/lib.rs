// SPDX-License-Identifier: GPL-3.0-or-later
//! Damaged archive recovery: the files inside a tar, cpio, zip, LTFS or
//! MTF (NTBackup, Backup Exec) archive, possibly compressed with gzip,
//! bzip2, xz or zstd, read from an image with holes.
//!
//! An [`Input`] is a file plus what is known to be missing from it: the
//! unrescued ranges of a GNU ddrescue mapfile (bytes present but not valid)
//! and the bad blocks of a `drivesalvage tape read` folder (bytes absent).
//! A compression layer ([`gzip`], [`codec`]) turns the input into a decoded
//! [`stream::Stream`] that carries holes of known or unknown length; the
//! archive readers ([`tar`], [`cpio`]) walk such a stream once, resyncing to
//! the next valid header after damage. [`zip`] and [`ltfs`] read the input
//! at random; [`mtf`] walks descriptor blocks across tape files and media. Every member gets a [`Status`] and, when damaged, the byte
//! ranges of the file that could not be recovered.
//!
//! Members and their data go to a [`Sink`]: [`NullSink`] for listing,
//! [`extract::Extractor`] to write them into a folder safely (no path
//! traversal, absolute paths, symlink escapes or device nodes; size limits
//! against decompression bombs).
//!
//! Provenance: original code (the shared types and the dispatch). Each
//! module names the public specification it implements: POSIX.1-2008
//! `pax` (ustar and pax interchange formats), the GNU tar manual's format
//! chapter, the cpio(5) manual pages, PKWARE APPNOTE.TXT 6.3.10, RFC 1951
//! and RFC 1952, the bzip2/xz/zstd container descriptions (RFC 8878, the
//! .xz file format 1.2.1), the SNIA LTFS Format Specification 2.5 and the
//! Microsoft Tape Format Specification 1.00a. No
//! source of GNU tar, libarchive/bsdtar, cpio, Info-ZIP, 7-Zip or the LTFS
//! reference implementation was read; those tools were run only as black
//! boxes to make test archives.
//!
//! # Safety
//!
//! Read-only: the input is opened read-only and read with positional reads;
//! bytes a mapfile marks as not rescued are never used. Parsers are
//! bounds-checked and fuzz-tested; memory is bounded (stream buffers, name
//! and metadata size caps) and decoded output is capped by [`Limits`].
//! Encrypted zip members are listed as encrypted, never attacked.

pub mod acronis;
pub mod codec;
pub mod cpio;
pub mod detect;
pub mod extract;
pub mod gzip;
pub mod input;
pub mod ltfs;
pub mod mtf;
pub mod stream;
pub mod tape;
pub mod tar;
pub mod time;
pub mod zip;

#[cfg(test)]
mod mtf_tests;
#[cfg(test)]
mod tests;

use std::fmt;
use std::path::Path;

use drivesalvage_discfs::BadRanges;
use serde::Serialize;

pub use detect::{Container, Format};
pub use input::Input;

/// What a member is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Regular file.
    File,
    /// Directory.
    Dir,
    /// Symbolic link (`link` is the target).
    Symlink,
    /// Hard link to an earlier member (`link` is its path).
    Hardlink,
    /// Character device.
    CharDevice,
    /// Block device.
    BlockDevice,
    /// FIFO.
    Fifo,
    /// Socket.
    Socket,
    /// Tape volume label (GNU tar `V`).
    VolumeLabel,
    /// Anything else.
    Other,
}

impl Kind {
    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            Kind::File => "file",
            Kind::Dir => "dir",
            Kind::Symlink => "symlink",
            Kind::Hardlink => "hardlink",
            Kind::CharDevice => "char",
            Kind::BlockDevice => "block",
            Kind::Fifo => "fifo",
            Kind::Socket => "socket",
            Kind::VolumeLabel => "label",
            Kind::Other => "other",
        }
    }
}

/// How much of a member was recovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Every byte recovered (and its checksum matches, where there is one).
    Intact,
    /// Some bytes recovered; `damaged` lists the ranges that are not.
    Damaged,
    /// Known to exist, but no byte of its data could be recovered.
    Lost,
    /// Encrypted (zip): listed, never decrypted.
    Encrypted,
    /// A compression method or member type this tool does not decode.
    Unsupported,
}

impl Status {
    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            Status::Intact => "intact",
            Status::Damaged => "damaged",
            Status::Lost => "lost",
            Status::Encrypted => "encrypted",
            Status::Unsupported => "unsupported",
        }
    }
}

/// A byte range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct Range {
    /// First byte.
    pub start: u64,
    /// One past the last byte.
    pub end: u64,
}

impl Range {
    /// `[start, end)`.
    pub fn new(start: u64, end: u64) -> Self {
        Range {
            start,
            end: end.max(start),
        }
    }

    /// Bytes in the range.
    pub fn len(&self) -> u64 {
        self.end - self.start
    }

    /// Empty range.
    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

/// Add `r` to sorted, merged `v`.
pub fn add_range(v: &mut Vec<Range>, r: Range) {
    if r.is_empty() {
        return;
    }
    v.push(r);
    v.sort();
    let mut out: Vec<Range> = Vec::with_capacity(v.len());
    for r in v.drain(..) {
        match out.last_mut() {
            Some(l) if r.start <= l.end => l.end = l.end.max(r.end),
            _ => out.push(r),
        }
    }
    *v = out;
}

/// Total bytes of merged ranges.
pub fn ranges_len(v: &[Range]) -> u64 {
    v.iter().map(Range::len).sum()
}

/// One member of an archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Member {
    /// Path as recorded (`/`-separated; not sanitised).
    pub path: String,
    /// What it is.
    pub kind: Kind,
    /// Size of the file's data in bytes (the expanded size for sparse files).
    pub size: u64,
    /// Mode bits (permissions and, where recorded, the file type).
    pub mode: u32,
    /// Owner.
    pub uid: u64,
    /// Group.
    pub gid: u64,
    /// Owner name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Group name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Modification time (Unix seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
    /// Symlink target or hard link source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Device numbers (character and block devices).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<(u64, u64)>,
    /// Recovery status.
    pub status: Status,
    /// File byte ranges not recovered (sorted, merged).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub damaged: Vec<Range>,
    /// Where its header starts: the input byte (raw, zip, cpio, tar) or the
    /// decoded stream byte under a compression layer, or the tape block (LTFS).
    pub offset: u64,
    /// Zip compression method or similar, when not plain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Checksum verdict: `Some(true)` verified, `Some(false)` mismatch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum_ok: Option<bool>,
    /// Encrypted (zip).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub encrypted: bool,
    /// Found by resyncing after damage (the members before it may be lost).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub resynced: bool,
    /// Notes (pax extended attributes, GNU multi-volume, sparse, ...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl Member {
    /// A member with defaults.
    pub fn new(path: impl Into<String>, kind: Kind) -> Self {
        Member {
            path: path.into(),
            kind,
            size: 0,
            mode: 0,
            uid: 0,
            gid: 0,
            user: None,
            group: None,
            mtime: None,
            link: None,
            device: None,
            status: Status::Intact,
            damaged: Vec::new(),
            offset: 0,
            method: None,
            checksum_ok: None,
            encrypted: false,
            resynced: false,
            notes: Vec::new(),
        }
    }

    /// Mark `[start, end)` of the file as not recovered.
    pub fn damage(&mut self, start: u64, end: u64) {
        add_range(&mut self.damaged, Range::new(start, end.min(self.size)));
    }

    /// Set the status from the damage: intact, damaged or lost. Leaves
    /// `Encrypted` and `Unsupported` alone.
    pub fn settle(&mut self) {
        if matches!(self.status, Status::Encrypted | Status::Unsupported) {
            return;
        }
        let bad = ranges_len(&self.damaged);
        self.status = if self.checksum_ok == Some(false) && self.damaged.is_empty() {
            Status::Damaged
        } else if bad == 0 {
            Status::Intact
        } else if bad >= self.size && self.size > 0 {
            Status::Lost
        } else {
            Status::Damaged
        };
    }

    /// Bytes not recovered.
    pub fn damaged_bytes(&self) -> u64 {
        ranges_len(&self.damaged)
    }
}

/// A stretch of the archive that could not be parsed: the members that
/// started there are lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LostRegion {
    /// Stream (or input) byte range skipped.
    pub start: u64,
    /// End of the skipped range.
    pub end: u64,
    /// Why.
    pub reason: String,
}

/// A compression layer and what happened in it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Layer {
    /// `gzip`, `bzip2`, `xz`, `zstd`.
    pub kind: String,
    /// Members (gzip), streams (bzip2, xz) or frames (zstd) decoded.
    pub members: u64,
    /// Of which damaged.
    pub damaged_members: u64,
    /// Compressed bytes read.
    pub compressed_bytes: u64,
    /// Decoded bytes.
    pub decoded_bytes: u64,
    /// Compressed byte ranges skipped after damage.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<Range>,
    /// Original file name from the gzip header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Decoded stream ranges that failed a check (a gzip member's CRC-32):
    /// corrupt somewhere inside.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suspect: Vec<Range>,
    /// A limit stopped the decoding.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub limited: bool,
    /// Events.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    /// Members listed.
    pub members: u64,
    /// Intact.
    pub intact: u64,
    /// Damaged.
    pub damaged: u64,
    /// Lost.
    pub lost: u64,
    /// Encrypted.
    pub encrypted: u64,
    /// Unsupported.
    pub unsupported: u64,
    /// Data bytes of all members.
    pub bytes: u64,
    /// Data bytes not recovered.
    pub damaged_bytes: u64,
}

impl Summary {
    /// Count `members`.
    pub fn of(members: &[Member]) -> Self {
        let mut s = Summary::default();
        for m in members {
            s.members += 1;
            match m.status {
                Status::Intact => s.intact += 1,
                Status::Damaged => s.damaged += 1,
                Status::Lost => s.lost += 1,
                Status::Encrypted => s.encrypted += 1,
                Status::Unsupported => s.unsupported += 1,
            }
            s.bytes += m.size;
            s.damaged_bytes += m.damaged_bytes();
        }
        s
    }
}

/// The result of reading an archive.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    /// The input as given.
    pub input: String,
    /// Input bytes (including absent tape blocks).
    pub input_bytes: u64,
    /// Input bytes known to be missing (mapfile holes, bad tape blocks).
    pub missing_bytes: u64,
    /// `tar`, `tar.gz`, `cpio.xz`, `zip`, `ltfs`, `gzip` (a single file), ...
    pub format: String,
    /// The header variant: `GNU`, `pax`, `ustar`, `v7`; `newc`, `odc`, ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// For people: "tar.gz (GNU, 3 members)".
    pub detail: String,
    /// Compression layer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<Layer>,
    /// Members in archive order.
    pub members: Vec<Member>,
    /// Counts.
    pub summary: Summary,
    /// Stretches skipped after damage.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lost_regions: Vec<LostRegion>,
    /// Archive-level notes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// MTF: media, data sets and volumes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtf: Option<mtf::MtfInfo>,
    /// The archive was read to its end (false: interrupted or a limit hit).
    pub complete: bool,
}

/// Limits against hostile input. Hitting one stops the read and says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Decoded bytes of a compression layer, in all.
    pub max_decoded: u64,
    /// Ratio of decoded to compressed bytes, checked once more than
    /// `ratio_floor` bytes were decoded (0: off).
    pub max_ratio: u64,
    /// Bytes decoded before `max_ratio` applies.
    pub ratio_floor: u64,
    /// Members listed.
    pub max_members: u64,
    /// Bytes written by an extraction, in all.
    pub max_output: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_decoded: 1 << 40,
            max_ratio: 250,
            ratio_floor: 256 << 20,
            max_members: 1_000_000,
            max_output: 64 << 30,
        }
    }
}

/// How to read.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Force a format instead of detecting it.
    pub format: Option<Format>,
    /// Force a compression layer (or none) instead of detecting it.
    pub container: Option<Container>,
    /// Limits.
    pub limits: Limits,
    /// LTFS: an index XML file to use instead of the newest one found.
    pub ltfs_index: Option<std::path::PathBuf>,
    /// LTFS: the tape read folder of the other partition.
    pub ltfs_other: Option<std::path::PathBuf>,
    /// MTF: the next media of a backup that spans media, in order (tape
    /// read folders or `.bkf`/image files).
    pub mtf_next: Vec<std::path::PathBuf>,
    /// Acronis `.tib`: the backup version (slice) to read; the newest when
    /// `None`.
    pub tib_version: Option<u32>,
}

/// Progress of a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Input bytes read so far.
    pub done: u64,
    /// Input bytes in all.
    pub total: u64,
    /// Members seen.
    pub members: u64,
}

/// Where members and their data go.
pub trait Sink {
    /// A member starts. Return true to receive its data.
    fn begin(&mut self, m: &Member) -> bool;
    /// Bytes of the member's file at offset `off` (sparse and damaged parts
    /// are simply not given).
    fn data(&mut self, off: u64, bytes: &[u8]) -> Result<(), String>;
    /// The member is complete; `m` has its final status and damage.
    fn end(&mut self, m: &Member);
    /// A member already ended turned out damaged after all (a compressed
    /// member's checksum failed later): `m` is its new state.
    fn amend(&mut self, _m: &Member) {}
    /// Stop reading.
    fn cancelled(&self) -> bool {
        false
    }
    /// Progress.
    fn progress(&mut self, _p: Progress) {}
}

/// A sink that only lists.
#[derive(Debug, Default)]
pub struct NullSink;

impl Sink for NullSink {
    fn begin(&mut self, _m: &Member) -> bool {
        false
    }
    fn data(&mut self, _off: u64, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
    fn end(&mut self, _m: &Member) {}
}

/// A sink with a cancel check and a progress callback around another.
pub struct Ctl<'a, S: Sink + ?Sized> {
    /// The sink.
    pub inner: &'a mut S,
    /// Cancel check.
    pub cancel: &'a dyn Fn() -> bool,
    /// Progress callback.
    pub progress: &'a mut dyn FnMut(Progress),
}

impl<S: Sink + ?Sized> Sink for Ctl<'_, S> {
    fn begin(&mut self, m: &Member) -> bool {
        self.inner.begin(m)
    }
    fn data(&mut self, off: u64, bytes: &[u8]) -> Result<(), String> {
        self.inner.data(off, bytes)
    }
    fn end(&mut self, m: &Member) {
        self.inner.end(m)
    }
    fn amend(&mut self, m: &Member) {
        self.inner.amend(m)
    }
    fn cancelled(&self) -> bool {
        (self.cancel)() || self.inner.cancelled()
    }
    fn progress(&mut self, p: Progress) {
        (self.progress)(p);
        self.inner.progress(p)
    }
}

/// Why a read could not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error(s)
    }
}

/// Open an image read-only with what is known to be missing: the holes of
/// its ddrescue mapfile `map`, or, for a `file-NNNN.bin` of a `tape read`
/// folder, its bad blocks. Also returns notes on what was used.
pub fn open_input(path: &Path, map: Option<&Path>) -> Result<(Input, Vec<String>), Error> {
    let mut notes = Vec::new();
    let meta = std::fs::metadata(path).map_err(|e| Error(format!("{}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(Error(format!(
            "{}: not a regular file (image a device first with `drivesalvage image`)",
            path.display()
        )));
    }
    let mut bad = BadRanges::new();
    let mut gaps = Vec::new();
    match map {
        Some(m) => {
            let mf = drivesalvage_image::Mapfile::load(m)
                .map_err(|e| Error(format!("{}: {e}", m.display())))?;
            bad = BadRanges::from_mapfile(&mf, 0);
            notes.push(format!("mapfile {}", m.display()));
        }
        None => {
            if let Some((dir, f)) = tape::find(path) {
                gaps = tape::gaps(&f);
                notes.push(format!(
                    "tape file {} of the tape read in {} ({} bad blocks)",
                    f.index,
                    dir.display(),
                    f.bad_blocks.len()
                ));
            }
        }
    }
    let input = Input::open_with_gaps(path, &bad, &gaps)
        .map_err(|e| Error(format!("{}: {e}", path.display())))?;
    Ok((input, notes))
}

/// Read an image file (with its mapfile) or an LTFS `tape read` folder.
pub fn read_path(
    path: &Path,
    map: Option<&Path>,
    opts: &Options,
    sink: &mut dyn Sink,
) -> Result<Report, Error> {
    // Acronis .tib file backups: their own reader (slices next to the file).
    if path.is_file() && acronis::is_tib(path) {
        let mut report = Report {
            complete: true,
            ..Report::default()
        };
        if map.is_some() {
            report.notes.push(
                "the mapfile is not used for .tib backups: damaged blocks are found by their \
                 checksums"
                    .into(),
            );
        }
        acronis::read(path, opts, sink, &mut report)?;
        report.summary = Summary::of(&report.members);
        report.detail = detail(&report);
        return Ok(report);
    }
    let mtf_wanted = opts.format == Some(Format::Mtf) || !opts.mtf_next.is_empty();
    if (path.is_dir() && !ltfs::is_ltfs_dir(path) && (mtf_wanted || mtf::is_mtf_dir(path)))
        || (path.is_file() && mtf_wanted)
    {
        let mut report = Report {
            complete: true,
            ..Report::default()
        };
        mtf::read_media(path, map, opts, sink, &mut report)?;
        report.summary = Summary::of(&report.members);
        report.detail = detail(&report);
        return Ok(report);
    }
    if path.is_dir() {
        if !ltfs::is_ltfs_dir(path) {
            return Err(Error(format!(
                "{}: a folder that is neither an LTFS nor an MTF tape read; give one of \
                 its files (file-NNNN.bin) instead",
                path.display()
            )));
        }
        let mut report = Report {
            complete: true,
            ..Report::default()
        };
        ltfs::read(path, opts, sink, &mut report)?;
        report.summary = Summary::of(&report.members);
        report.detail = detail(&report);
        return Ok(report);
    }
    let (input, notes) = open_input(path, map)?;
    let mut r = read(&input, opts, sink)?;
    r.notes.splice(0..0, notes);
    Ok(r)
}

/// Read the archive in `input`, give every member to `sink`, and report.
pub fn read(input: &Input, opts: &Options, sink: &mut dyn Sink) -> Result<Report, Error> {
    let mut report = Report {
        input: input.name().to_string(),
        input_bytes: input.len(),
        missing_bytes: input.hole_bytes(),
        complete: true,
        ..Report::default()
    };
    let found = detect::detect(input, opts);
    let container = opts.container.unwrap_or(found.container);
    match container {
        Container::None => {
            let format = match opts.format.or(found.format) {
                Some(f) => f,
                None => {
                    return Err(Error(format!(
                        "{}: not a recognised archive (tar, cpio, zip, MTF, gzip, bzip2, xz, \
                         zstd); try --format",
                        input.name()
                    )))
                }
            };
            report.format = format.name().to_string();
            match format {
                Format::Zip => zip::read(input, opts, sink, &mut report),
                Format::Mtf => {
                    let part = mtf::Part {
                        input: input.clone(),
                        label: input.name().to_string(),
                        medium: 0,
                    };
                    mtf::read(&[part], opts, sink, &mut report);
                }
                Format::Tar | Format::Cpio => {
                    let mut s = stream::RawStream::new(input.clone());
                    read_stream(&mut s, format, opts, sink, &mut report, input.len());
                }
                Format::Raw => {
                    return Err(Error(format!(
                        "{}: a raw file without a compression layer has nothing to unpack",
                        input.name()
                    )))
                }
            }
        }
        c => {
            let s: Box<dyn stream::Stream> = match c {
                Container::Gzip => Box::new(gzip::GzipStream::new(input.clone(), opts.limits)),
                other => Box::new(codec::CodecStream::new(input.clone(), other, opts.limits)),
            };
            // The inner format: forced, else what the decoded start looks like.
            let (mut s, format) = match opts.format {
                Some(f) => (s, f),
                None => detect::inner(s, input.name()),
            };
            report.format = if format == Format::Raw {
                c.name().to_string()
            } else {
                format!("{}.{}", format.name(), c.ext())
            };
            match format {
                Format::Zip | Format::Mtf => {
                    report.notes.push(format!(
                        "a {} inside a compression layer is not read (decompress it first)",
                        format.name()
                    ));
                    report.complete = false;
                }
                Format::Raw => {
                    raw_member(&mut *s, input, sink, &mut report);
                }
                f => read_stream(&mut *s, f, opts, sink, &mut report, input.len()),
            }
            report.layer = Some(s.layer());
        }
    }
    report.summary = Summary::of(&report.members);
    report.detail = detail(&report);
    Ok(report)
}

fn detail(r: &Report) -> String {
    let mut s = r.format.clone();
    if let Some(v) = &r.variant {
        s.push_str(&format!(" [{v}]"));
    }
    if let Some(m) = &r.mtf {
        let n = m.sets.len();
        s.push_str(&format!(
            " ({n} backup set{}, {} medi{})",
            if n == 1 { "" } else { "s" },
            m.media.len(),
            if m.media.len() == 1 { "um" } else { "a" }
        ));
    }
    if let Some(l) = &r.layer {
        let what = match l.kind.as_str() {
            "gzip" => "member",
            "zstd" => "frame",
            _ => "stream",
        };
        s.push_str(&format!(
            " ({} {what}{}{})",
            l.members,
            if l.members == 1 { "" } else { "s" },
            if l.damaged_members > 0 {
                format!(", {} damaged", l.damaged_members)
            } else {
                String::new()
            }
        ));
    }
    s
}

/// Walk a decoded stream with the tar or cpio reader.
fn read_stream(
    s: &mut dyn stream::Stream,
    format: Format,
    opts: &Options,
    sink: &mut dyn Sink,
    report: &mut Report,
    total: u64,
) {
    let mut feed = stream::Feed::new(s, total);
    match format {
        Format::Cpio => cpio::read(&mut feed, opts, sink, report),
        _ => tar::read(&mut feed, opts, sink, report),
    }
}

/// A single compressed file (`notes.txt.gz`): one member, the decoded data.
fn raw_member(s: &mut dyn stream::Stream, input: &Input, sink: &mut dyn Sink, report: &mut Report) {
    let name = s.layer().name.clone().unwrap_or_else(|| {
        let base = input
            .name()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("data")
            .to_string();
        for ext in [".gz", ".tgz", ".bz2", ".xz", ".zst", ".zstd", ".z", ".Z"] {
            if let Some(b) = base.strip_suffix(ext) {
                if !b.is_empty() {
                    return b.to_string();
                }
            }
        }
        format!("{base}.out")
    });
    let mut m = Member::new(name, Kind::File);
    m.mode = 0o644;
    let want = sink.begin(&m);
    let mut buf = vec![0u8; 1 << 16];
    let mut off = 0u64;
    let mut damaged_from: Option<u64> = None;
    let mut err = None;
    loop {
        if sink.cancelled() {
            report.complete = false;
            report.notes.push("interrupted".into());
            break;
        }
        match s.read(&mut buf) {
            Ok(stream::Piece::Data(n)) => {
                if want {
                    if let Err(e) = sink.data(off, &buf[..n]) {
                        err = Some(e);
                        break;
                    }
                }
                off += n as u64;
            }
            Ok(stream::Piece::Hole { len, exact }) => {
                if exact {
                    m.size = off + len;
                    m.damage(off, off + len);
                    off += len;
                } else {
                    damaged_from.get_or_insert(off);
                    m.notes.push(format!(
                        "data of unknown length lost after decoded byte {off}"
                    ));
                }
            }
            Ok(stream::Piece::End) => break,
            Err(e) => {
                err = Some(format!("read error: {e}"));
                break;
            }
        }
        sink.progress(Progress {
            done: s.src_pos(),
            total: input.len(),
            members: 1,
        });
    }
    m.size = off;
    if let Some(e) = err {
        report.notes.push(e);
        report.complete = false;
    }
    if let Some(from) = damaged_from {
        m.notes.push(format!(
            "the decoded size is unknown; data after decoded byte {from} is missing in places"
        ));
        m.status = Status::Damaged;
    }
    let l = s.layer();
    if l.damaged_members > 0 && m.damaged.is_empty() {
        m.checksum_ok = Some(false);
    } else if l.damaged_members == 0 {
        m.checksum_ok = Some(true);
    }
    if l.limited {
        report.complete = false;
    }
    m.settle();
    if damaged_from.is_some() {
        m.status = Status::Damaged;
    }
    sink.end(&m);
    report.members.push(m);
}
