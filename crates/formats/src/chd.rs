// SPDX-License-Identifier: GPL-3.0-or-later
//! CHD (MAME "Compressed Hunks of Data") images of CD-ROMs and DVD-ROMs: reading,
//! writing and SHA-1 verification.
//!
//! A CHD stores a logical byte stream in fixed-size hunks, each compressed with one
//! of up to four codecs named in the header, and a map from hunk number to stored
//! data. CD-ROM CHDs store frames of 2448 bytes (2352 bytes of sector data, then
//! 96 bytes of subchannel) with one `CHT2` metadata entry per track; each track is
//! padded to a multiple of 4 frames; audio samples are stored big-endian. DVD-ROM
//! CHDs store 2048-byte sectors and carry a `DVD ` metadata entry.
//!
//! The container, its codecs (zlib/deflate, LZMA, Huffman, FLAC, the CD variants
//! `cdzl`, `cdlz`, `cdfl`, and zstd) and the map are handled by the `chd` crate
//! (BSD-3-Clause, pure Rust), used as a dependency. This module maps CHD track
//! metadata onto the [`DiscLayout`] model, reads sectors by LBA, writes CHDs from
//! any image, and verifies the SHA-1 checksums of the header.
//!
//! # Provenance
//!
//! - Header fields, metadata chunk layout, the `CHT2`/`CHTR`/`CHCD` track metadata
//!   keys and values, track padding to 4 frames and big-endian audio: the public
//!   "CDROM Disk Images CHD (MAME)" section of Martin Korth's psx-spx
//!   documentation (problemkaputt.de/psx-spx.htm).
//! - What `FRAMES`, `PREGAP`, the `V` prefix of `PGTYPE` and `POSTGAP` mean for the
//!   stored frames, and the `DVD ` entry: black-box observation of chdman 0.285
//!   (`createcd`/`createdvd`/`info`/`extractcd` on images we generated).
//! - The SHA-1 rules (raw SHA-1 over the logical data; the overall SHA-1 over the
//!   raw SHA-1 and the sorted tag + SHA-1 of every checksummed metadata entry):
//!   checked against the SHA-1 values chdman reports for our test images.
//! - `SUBTYPE:RW_RAW` holds the 96 subchannel bytes as READ CD returns raw P-W
//!   (the cdrdao TOC file documentation names the sub-channel modes `RW` and
//!   `RW_RAW`); packed `RW` subchannel is not converted.
//!
//! No code of MAME, chdman or libchdr was read. Original code over the `chd` crate.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use chd::header::CodecType;
use chd::metadata::{KnownMetadata, Metadata};
use chd::Chd;
use serde::Serialize;
use sha1::{Digest, Sha1};

use drivesalvage_cdsector::SECTOR_SIZE;

use crate::error::FormatError;
use crate::layout::{
    DiscLayout, Extent, ExtentData, ImageFile, Index, SectorFormat, Track, TrackMode,
};
use crate::source::{Content, Sector, SectorSource};
use crate::subq::{self, SUB_LEN};

/// Bytes per CD frame in a CHD: sector data and subchannel.
pub const CD_FRAME: u64 = 2448;
/// Tracks of a CD CHD are padded to a multiple of this many frames.
pub const CD_TRACK_PADDING: u64 = 4;
/// Bytes per DVD sector.
pub const DVD_SECTOR: u64 = 2048;
/// Largest hunk accepted when reading (chdman writes at most 512 KiB).
pub const MAX_HUNK_BYTES: u32 = 1 << 20;
/// Most hunks accepted when reading (the map is held in memory).
pub const MAX_HUNKS: u64 = 1 << 23;
/// Largest metadata entry kept in a report.
const MAX_META_SHOWN: usize = 256;

/// What the CHD holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChdMedium {
    /// A CD-ROM (track metadata, 2448-byte frames).
    Cd,
    /// A DVD-ROM (2048-byte sectors).
    Dvd,
}

/// The header and metadata of a CHD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChdInfo {
    /// Container version (3, 4 or 5).
    pub version: u32,
    /// CD or DVD.
    pub medium: ChdMedium,
    /// Bytes of logical data.
    pub logical_bytes: u64,
    /// Bytes per hunk.
    pub hunk_bytes: u32,
    /// Bytes per unit (frame or sector).
    pub unit_bytes: u32,
    /// Hunks.
    pub hunks: u32,
    /// Codecs named in the header (empty: uncompressed).
    pub codecs: Vec<String>,
    /// SHA-1 of the logical data and metadata, as recorded (hex).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    /// SHA-1 of the logical data, as recorded (hex).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_sha1: Option<String>,
    /// Metadata entries, as `TAG text` (binary entries as their size).
    pub metadata: Vec<String>,
}

/// The sector type of a CHD track (`TYPE` and `PGTYPE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ChdTrackType {
    /// `MODE1_RAW` (`MODE1/2352`).
    Mode1Raw,
    /// `MODE1` (`MODE1/2048`).
    Mode1,
    /// `MODE2_RAW` (`MODE2/2352`, `CDI/2352`).
    Mode2Raw,
    /// `MODE2` (`MODE2/2336`).
    Mode2,
    /// `MODE2_FORM1` (`MODE2/2048`).
    Mode2Form1,
    /// `MODE2_FORM2` (`MODE2/2324`).
    Mode2Form2,
    /// `MODE2_FORM_MIX` (2336 bytes).
    Mode2FormMix,
    /// `AUDIO`.
    Audio,
}

impl ChdTrackType {
    /// From a `TYPE` value (with or without a `V` prefix for `PGTYPE`).
    pub fn parse(s: &str) -> Option<ChdTrackType> {
        Some(match s {
            "MODE1_RAW" | "MODE1/2352" => ChdTrackType::Mode1Raw,
            "MODE1" | "MODE1/2048" => ChdTrackType::Mode1,
            "MODE2_RAW" | "MODE2/2352" | "CDI/2352" => ChdTrackType::Mode2Raw,
            "MODE2" | "MODE2/2336" => ChdTrackType::Mode2,
            "MODE2_FORM1" | "MODE2/2048" => ChdTrackType::Mode2Form1,
            "MODE2_FORM2" | "MODE2/2324" => ChdTrackType::Mode2Form2,
            "MODE2_FORM_MIX" => ChdTrackType::Mode2FormMix,
            "AUDIO" => ChdTrackType::Audio,
            _ => return None,
        })
    }

    /// The numeric type of `CHCD` metadata.
    fn from_chcd(n: u32) -> Option<ChdTrackType> {
        Some(match n {
            0 => ChdTrackType::Mode1,
            1 => ChdTrackType::Mode1Raw,
            2 => ChdTrackType::Mode2,
            3 => ChdTrackType::Mode2Form1,
            4 => ChdTrackType::Mode2Form2,
            5 => ChdTrackType::Mode2FormMix,
            6 => ChdTrackType::Mode2Raw,
            7 => ChdTrackType::Audio,
            _ => return None,
        })
    }

    /// The `TYPE` keyword chdman writes.
    pub fn name(self) -> &'static str {
        match self {
            ChdTrackType::Mode1Raw => "MODE1_RAW",
            ChdTrackType::Mode1 => "MODE1",
            ChdTrackType::Mode2Raw => "MODE2_RAW",
            ChdTrackType::Mode2 => "MODE2",
            ChdTrackType::Mode2Form1 => "MODE2_FORM1",
            ChdTrackType::Mode2Form2 => "MODE2_FORM2",
            ChdTrackType::Mode2FormMix => "MODE2_FORM_MIX",
            ChdTrackType::Audio => "AUDIO",
        }
    }

    /// The layout mode and storage format, if this crate models the type.
    pub fn layout(self) -> Option<(TrackMode, SectorFormat)> {
        Some(match self {
            ChdTrackType::Mode1Raw => (TrackMode::Mode1, SectorFormat::Raw2352),
            ChdTrackType::Mode1 => (TrackMode::Mode1, SectorFormat::User2048),
            ChdTrackType::Mode2Raw => (TrackMode::Mode2, SectorFormat::Raw2352),
            ChdTrackType::Mode2 | ChdTrackType::Mode2FormMix => {
                (TrackMode::Mode2, SectorFormat::Mode2Body2336)
            }
            ChdTrackType::Mode2Form1 => (TrackMode::Mode2, SectorFormat::User2048),
            ChdTrackType::Audio => (TrackMode::Audio, SectorFormat::Raw2352),
            ChdTrackType::Mode2Form2 => return None,
        })
    }

    /// The type for a track of the layout.
    pub fn from_layout(mode: TrackMode, format: SectorFormat) -> ChdTrackType {
        match (mode, format) {
            (TrackMode::Audio, _) => ChdTrackType::Audio,
            (TrackMode::Mode1, SectorFormat::User2048) => ChdTrackType::Mode1,
            (TrackMode::Mode1, _) => ChdTrackType::Mode1Raw,
            (TrackMode::Mode2, SectorFormat::User2048) => ChdTrackType::Mode2Form1,
            (TrackMode::Mode2, SectorFormat::Mode2Body2336) => ChdTrackType::Mode2,
            (TrackMode::Mode2, _) => ChdTrackType::Mode2Raw,
        }
    }
}

/// How a CHD track stores subchannel (`SUBTYPE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChdSub {
    /// `NONE`.
    None,
    /// `RW`: packed R-W (not converted by this crate).
    Rw,
    /// `RW_RAW`: raw interleaved P-W.
    RwRaw,
}

impl ChdSub {
    fn parse(s: &str) -> Option<ChdSub> {
        Some(match s {
            "NONE" => ChdSub::None,
            "RW" => ChdSub::Rw,
            "RW_RAW" => ChdSub::RwRaw,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            ChdSub::None => "NONE",
            ChdSub::Rw => "RW",
            ChdSub::RwRaw => "RW_RAW",
        }
    }
}

/// One track as CHD metadata describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChdTrack {
    /// Track number.
    pub number: u8,
    /// Sector type.
    pub kind: ChdTrackType,
    /// Subchannel storage.
    pub sub: ChdSub,
    /// Frames stored for the track (a stored pregap included).
    pub frames: u32,
    /// Pregap frames.
    pub pregap: u32,
    /// Whether the pregap is among the stored frames (`PGTYPE` with a `V` prefix).
    pub pregap_stored: bool,
    /// Sector type of the pregap (`PGTYPE` without the `V`), if valid.
    pub pregap_kind: Option<ChdTrackType>,
    /// Postgap frames (never stored).
    pub postgap: u32,
}

impl ChdTrack {
    /// The `CHT2` metadata text (without the terminating NUL).
    pub fn cht2(&self) -> String {
        // chdman writes PGTYPE:MODE1 PGSUB:NONE for a pregap it does not store,
        // and V<type> with the track's subtype for a stored one.
        let (pg, pgsub) = if self.pregap_stored {
            (
                format!("V{}", self.pregap_kind.unwrap_or(self.kind).name()),
                self.sub.name(),
            )
        } else {
            ("MODE1".to_string(), ChdSub::None.name())
        };
        format!(
            "TRACK:{} TYPE:{} SUBTYPE:{} FRAMES:{} PREGAP:{} PGTYPE:{pg} PGSUB:{pgsub} POSTGAP:{}",
            self.number,
            self.kind.name(),
            self.sub.name(),
            self.frames,
            self.pregap,
            self.postgap
        )
    }
}

fn perr(path: &Path, message: impl Into<String>) -> FormatError {
    FormatError::Parse {
        file: path.display().to_string(),
        line: 0,
        message: message.into(),
    }
}

/// Parses one `CHT2`/`CHTR` text entry.
pub fn parse_track_text(text: &str) -> Result<ChdTrack, String> {
    let text = text.trim_end_matches('\0').trim();
    let mut t = ChdTrack {
        number: 0,
        kind: ChdTrackType::Mode1,
        sub: ChdSub::None,
        frames: 0,
        pregap: 0,
        pregap_stored: false,
        pregap_kind: None,
        postgap: 0,
    };
    let mut have = (false, false, false);
    for word in text.split_ascii_whitespace() {
        let (k, v) = word
            .split_once(':')
            .ok_or_else(|| format!("'{word}' is not KEY:VALUE"))?;
        let num = |v: &str| -> Result<u32, String> {
            v.parse::<u32>()
                .ok()
                .filter(|&n| n <= 10_000_000)
                .ok_or_else(|| format!("{k}:{v} is not a number of frames"))
        };
        match k {
            "TRACK" => {
                t.number = num(v)?
                    .try_into()
                    .ok()
                    .filter(|n| (1..=99).contains(n))
                    .ok_or_else(|| format!("TRACK:{v} is outside 1..99"))?;
                have.0 = true;
            }
            "TYPE" => {
                t.kind = ChdTrackType::parse(v).ok_or_else(|| format!("unknown TYPE:{v}"))?;
                have.1 = true;
            }
            "SUBTYPE" => {
                t.sub = ChdSub::parse(v).ok_or_else(|| format!("unknown SUBTYPE:{v}"))?;
            }
            "FRAMES" => {
                t.frames = num(v)?;
                have.2 = true;
            }
            "PREGAP" => t.pregap = num(v)?,
            "POSTGAP" => t.postgap = num(v)?,
            "PGTYPE" => {
                let (stored, name) = match v.strip_prefix('V') {
                    Some(rest) if ChdTrackType::parse(rest).is_some() => (true, rest),
                    _ => (false, v),
                };
                t.pregap_stored = stored;
                t.pregap_kind = ChdTrackType::parse(name);
            }
            // PGSUB, PAD and unknown keys carry nothing this crate uses.
            _ => {}
        }
    }
    if !(have.0 && have.1 && have.2) {
        return Err("TRACK, TYPE or FRAMES missing".into());
    }
    if t.pregap_stored && t.pregap > t.frames {
        return Err(format!(
            "track {}: a stored pregap of {} frames is longer than the {} frames stored",
            t.number, t.pregap, t.frames
        ));
    }
    Ok(t)
}

/// Parses binary `CHCD` metadata (the oldest CD layout).
fn parse_chcd(v: &[u8]) -> Result<Vec<ChdTrack>, String> {
    let mut r = crate::bytes::Reader::new(v, "CHCD");
    let e = |e: FormatError| e.to_string();
    let n = r.u32be().map_err(e)?;
    if !(1..=99).contains(&n) {
        return Err(format!("{n} tracks"));
    }
    let mut out = Vec::new();
    for i in 0..n {
        let ty = r.u32be().map_err(e)?;
        let sub = r.u32be().map_err(e)?;
        let _data = r.u32be().map_err(e)?;
        let _subsize = r.u32be().map_err(e)?;
        let frames = r.u32be().map_err(e)?;
        let _pad = r.u32be().map_err(e)?;
        out.push(ChdTrack {
            number: i as u8 + 1,
            kind: ChdTrackType::from_chcd(ty).ok_or_else(|| format!("track type {ty}"))?,
            sub: match sub {
                0 => ChdSub::Rw,
                1 => ChdSub::RwRaw,
                _ => ChdSub::None,
            },
            frames: frames.min(10_000_000),
            pregap: 0,
            pregap_stored: false,
            pregap_kind: None,
            postgap: 0,
        });
    }
    Ok(out)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn tag_text(tag: u32) -> String {
    tag.to_be_bytes()
        .iter()
        .map(|&c| {
            if c.is_ascii_graphic() || c == b' ' {
                c as char
            } else {
                '?'
            }
        })
        .collect()
}

fn codec_name(c: CodecType) -> String {
    match c {
        CodecType::None => "none".into(),
        CodecType::Zlib => "zlib (v1-4)".into(),
        CodecType::ZlibPlus => "zlib+ (v1-4)".into(),
        CodecType::AV => "av (v1-4)".into(),
        other => tag_text(other as u32),
    }
}

fn chd_err(path: &Path, what: &str, e: chd::Error) -> FormatError {
    match e {
        chd::Error::RequiresParent | chd::Error::InvalidParent => {
            FormatError::Unsupported(format!(
                "{}: a CHD that refers to a parent CHD is not read",
                path.display()
            ))
        }
        chd::Error::UnsupportedVersion => FormatError::Unsupported(format!(
            "{}: CHD version not supported (v3 to v5 are read)",
            path.display()
        )),
        e => perr(path, format!("{what}: {e}")),
    }
}

/// Runs `f`, turning a panic inside the `chd` crate into an error: a damaged file
/// must never abort the program.
fn guarded<T>(
    path: &Path,
    what: &str,
    f: impl FnOnce() -> Result<T, chd::Error>,
) -> Result<T, FormatError> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(chd_err(path, what, e)),
        Err(_) => Err(perr(path, format!("{what}: the CHD data is malformed"))),
    }
}

/// Checks the header fields that size allocations before the `chd` crate reads
/// the map: hunk size, hunk count and map size against the file size.
fn precheck(path: &Path, f: &mut File, file_len: u64) -> Result<(), FormatError> {
    let mut h = [0u8; 124];
    let n = f
        .read(&mut h)
        .map_err(|e| FormatError::io("cannot read", path, e))?;
    if n < 16 || &h[..8] != b"MComprHD" {
        return Err(perr(path, "not a CHD file (no MComprHD signature)"));
    }
    let be32 = |o: usize| u32::from_be_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
    let be64 = |o: usize| ((be32(o) as u64) << 32) | be32(o + 4) as u64;
    let version = be32(12);
    let (hunks, hunk_bytes, map_min) = match version {
        3 | 4 => {
            if n < 0x6C {
                return Err(perr(path, "truncated CHD header"));
            }
            let hunks = be32(0x18) as u64;
            let hb = if version == 3 { be32(0x4C) } else { be32(0x2C) };
            (hunks, hb, hunks.saturating_mul(16))
        }
        5 => {
            if n < 124 {
                return Err(perr(path, "truncated CHD header"));
            }
            let logical = be64(32);
            let map_off = be64(40);
            let hb = be32(56);
            let unit = be32(60);
            if hb == 0 || unit == 0 || hb % unit != 0 {
                return Err(perr(
                    path,
                    format!("hunk size {hb} is not a multiple of the unit size {unit}"),
                ));
            }
            let hunks = logical.div_ceil(hb as u64);
            let compressed = be32(16) != 0;
            let map_min = if compressed {
                16
            } else {
                hunks.saturating_mul(4)
            };
            if map_off.saturating_add(map_min) > file_len {
                return Err(perr(path, "the hunk map lies past the end of the file"));
            }
            (hunks, hb, 0)
        }
        v => {
            return Err(FormatError::Unsupported(format!(
                "{}: CHD version {v} (only v3 to v5 CD-ROM and DVD-ROM CHDs are read)",
                path.display()
            )))
        }
    };
    if hunk_bytes == 0 || hunk_bytes > MAX_HUNK_BYTES {
        return Err(perr(
            path,
            format!("hunk size {hunk_bytes} is out of range"),
        ));
    }
    if hunks > MAX_HUNKS || map_min > file_len {
        return Err(perr(
            path,
            format!("{hunks} hunks: more than this reader accepts or the file can hold"),
        ));
    }
    f.seek(SeekFrom::Start(0))
        .map_err(|e| FormatError::io("cannot seek", path, e))?;
    Ok(())
}

/// An opened CHD: the `chd` crate's handle over a buffered file.
type Handle = Chd<BufReader<File>>;

fn open_handle(path: &Path) -> Result<Handle, FormatError> {
    let m = crate::fsio::regular_input(path)?;
    let mut f = File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
    precheck(path, &mut f, m.len())?;
    let r = BufReader::with_capacity(1 << 16, f);
    let chd = guarded(path, "cannot open the CHD", move || Chd::open(r, None))?;
    if chd.header().has_parent() {
        return Err(FormatError::Unsupported(format!(
            "{}: a CHD that refers to a parent CHD is not read",
            path.display()
        )));
    }
    Ok(chd)
}

fn read_metadata(path: &Path, chd: &mut Handle) -> Result<Vec<Metadata>, FormatError> {
    guarded(path, "cannot read the metadata", || {
        chd.metadata_refs().try_into()
    })
}

/// The layout of CD tracks, in the order stored: frame `k` of the CHD is the
/// `k`-th stored frame. Track 1's first stored frame is LBA 0, as in a cue sheet.
pub fn cd_layout(
    tracks: &[ChdTrack],
    file: ImageFile,
    notes: &mut Vec<String>,
) -> Result<DiscLayout, FormatError> {
    let mut l = DiscLayout {
        files: vec![file],
        ..DiscLayout::default()
    };
    let mut lba = 0i64;
    let mut frame = 0u64;
    for (i, t) in tracks.iter().enumerate() {
        let (mode, mut format) = t.kind.layout().ok_or_else(|| {
            FormatError::Unsupported(format!(
                "CHD track {}: {} sectors (2324 bytes of Form 2 data without headers) are \
                 not read",
                t.number,
                t.kind.name()
            ))
        })?;
        if t.sub == ChdSub::RwRaw && format == SectorFormat::Raw2352 {
            format = SectorFormat::Raw2448Sub;
        }
        if t.sub == ChdSub::Rw {
            notes.push(format!(
                "track {}: packed R-W subchannel (SUBTYPE:RW) is not read",
                t.number
            ));
        }
        let size = format.size();
        let mut tr = Track::new(t.number, 1, mode, format);
        tr.first = lba;
        let stored_start = if t.pregap_stored {
            lba
        } else {
            if t.pregap > 0 {
                l.extents.push(Extent {
                    start: lba,
                    sectors: t.pregap as u64,
                    track: i,
                    data: ExtentData::Unstored,
                });
            }
            tr.pregap_unstored = t.pregap;
            lba + t.pregap as i64
        };
        if t.pregap > 0 {
            tr.indexes.push(Index { number: 0, lba });
        }
        tr.indexes.push(Index {
            number: 1,
            lba: lba + t.pregap as i64,
        });
        if t.frames > 0 {
            l.extents.push(Extent {
                start: stored_start,
                sectors: t.frames as u64,
                track: i,
                data: ExtentData::Stored {
                    file: 0,
                    offset: frame * size,
                },
            });
        }
        let mut end = stored_start + t.frames as i64;
        if t.postgap > 0 {
            l.extents.push(Extent {
                start: end,
                sectors: t.postgap as u64,
                track: i,
                data: ExtentData::Unstored,
            });
            end += t.postgap as i64;
        }
        tr.postgap_unstored = t.postgap;
        tr.end = end;
        if tr.start() >= end {
            return Err(FormatError::Layout(format!(
                "CHD track {} has no frames after its pregap",
                t.number
            )));
        }
        l.tracks.push(tr);
        lba = end;
        frame += (t.frames as u64).div_ceil(CD_TRACK_PADDING) * CD_TRACK_PADDING;
    }
    if lba > crate::convert::MAX_CD_LBA + 1 {
        return Err(FormatError::Layout(format!(
            "the CHD tracks end at LBA {lba}, past the CD address range"
        )));
    }
    l.rebuild_sessions(&[]);
    l.validate().map_err(FormatError::Layout)?;
    let need = frame * CD_FRAME;
    if l.files[0].data_len < need {
        notes.push(format!(
            "the CHD holds {} bytes of logical data, its tracks need {need}: the rest reads \
             as missing",
            l.files[0].data_len
        ));
    }
    Ok(l)
}

/// The CHD frame index of a stored extent's first sector (inverse of the offset
/// encoding in [`cd_layout`]).
fn frame_of(offset: u64, format: SectorFormat) -> u64 {
    offset / format.size()
}

/// Reads the header and metadata of the CHD at `path` and builds its layout.
pub fn open(path: &Path) -> Result<(DiscLayout, ChdInfo, Vec<String>), FormatError> {
    let mut chd = open_handle(path)?;
    let metas = read_metadata(path, &mut chd)?;
    let h = chd.header();
    let version = h.version() as u32;
    let logical = h.logical_bytes();
    let unit = h.unit_bytes();
    let mut notes = Vec::new();
    let cd_tags = [
        KnownMetadata::CdRomTrack2 as u32,
        KnownMetadata::CdRomTrack as u32,
    ];
    let dvd_tag = u32::from_be_bytes(*b"DVD ");
    let mut tracks = Vec::new();
    let mut medium = None;
    let mut shown = Vec::new();
    for m in &metas {
        let text = if m
            .value
            .iter()
            .all(|&c| c == 0 || c.is_ascii_graphic() || c == b' ')
        {
            crate::bytes::c_string(&m.value)
        } else {
            format!("({} bytes)", m.value.len())
        };
        if shown.len() < MAX_META_SHOWN {
            shown.push(
                format!("{} {}", tag_text(m.metatag), text)
                    .trim_end()
                    .to_string(),
            );
        }
        if cd_tags.contains(&m.metatag) {
            let t = parse_track_text(&text).map_err(|e| {
                perr(
                    path,
                    format!("{} metadata '{text}': {e}", tag_text(m.metatag)),
                )
            })?;
            tracks.push(t);
            medium = Some(ChdMedium::Cd);
        } else if m.metatag == KnownMetadata::CdRomOld as u32 {
            tracks = parse_chcd(&m.value).map_err(|e| perr(path, format!("CHCD metadata: {e}")))?;
            medium = Some(ChdMedium::Cd);
        } else if m.metatag == KnownMetadata::GdRomTrack as u32
            || m.metatag == KnownMetadata::GdRomOld as u32
        {
            return Err(FormatError::Unsupported(format!(
                "{}: GD-ROM CHDs are not read",
                path.display()
            )));
        } else if m.metatag == dvd_tag {
            medium.get_or_insert(ChdMedium::Dvd);
        }
    }
    let Some(medium) = medium else {
        return Err(FormatError::Unsupported(format!(
            "{}: the CHD has no CD-ROM or DVD-ROM metadata (a hard disk, LaserDisc or raw \
             CHD is not a disc image)",
            path.display()
        )));
    };
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let file = ImageFile::binary(&name, path.to_path_buf(), logical);
    let layout = match medium {
        ChdMedium::Cd => {
            if unit as u64 != CD_FRAME {
                return Err(perr(
                    path,
                    format!("a CD-ROM CHD needs {CD_FRAME}-byte units, this one has {unit}"),
                ));
            }
            tracks.sort_by_key(|t| t.number);
            if tracks.is_empty() || tracks.len() > 99 {
                return Err(perr(path, "no CD tracks in the metadata"));
            }
            for (i, t) in tracks.iter().enumerate() {
                if t.number as usize != i + 1 {
                    return Err(perr(
                        path,
                        format!("track metadata out of sequence at track {}", t.number),
                    ));
                }
            }
            cd_layout(&tracks, file, &mut notes)?
        }
        ChdMedium::Dvd => {
            if unit as u64 != DVD_SECTOR {
                return Err(perr(
                    path,
                    format!("a DVD-ROM CHD needs 2048-byte units, this one has {unit}"),
                ));
            }
            crate::iso::layout(file, &mut notes)?
        }
    };
    let info = ChdInfo {
        version,
        medium,
        logical_bytes: logical,
        hunk_bytes: h.hunk_size(),
        unit_bytes: unit,
        hunks: h.hunk_count(),
        codecs: h
            .codecs()
            .iter()
            .flatten()
            .filter(|c| **c != CodecType::None)
            .map(|c| codec_name(*c))
            .collect(),
        sha1: h.sha1().map(|s| hex(&s)),
        raw_sha1: h.raw_sha1().map(|s| hex(&s)),
        metadata: shown,
    };
    Ok((layout, info, notes))
}

/// Sectors of a CHD by LBA.
pub struct ChdSource {
    layout: DiscLayout,
    chd: Handle,
    path: PathBuf,
    medium: ChdMedium,
    unit: u64,
    hunk_bytes: u64,
    hunks: u32,
    cached: Option<u32>,
    buf: Vec<u8>,
    cmp: Vec<u8>,
    bad: BTreeSet<u32>,
}

impl ChdSource {
    /// Opens the CHD at `path` for the layout [`open`] built from it.
    pub fn open(
        path: &Path,
        layout: DiscLayout,
        medium: ChdMedium,
    ) -> Result<ChdSource, FormatError> {
        let chd = open_handle(path)?;
        let h = chd.header();
        let (unit, hunk_bytes, hunks) =
            (h.unit_bytes() as u64, h.hunk_size() as u64, h.hunk_count());
        let buf = chd.get_hunksized_buffer();
        Ok(ChdSource {
            layout,
            chd,
            path: path.to_path_buf(),
            medium,
            unit,
            hunk_bytes,
            hunks,
            cached: None,
            buf,
            cmp: Vec::new(),
            bad: BTreeSet::new(),
        })
    }

    /// Hunks that failed to decompress or whose checksum did not match.
    pub fn bad_hunks(&self) -> &BTreeSet<u32> {
        &self.bad
    }

    /// Loads hunk `n`; false if it cannot be read.
    fn load(&mut self, n: u32) -> bool {
        if self.cached == Some(n) {
            return true;
        }
        if n >= self.hunks || self.bad.contains(&n) {
            return false;
        }
        self.cached = None;
        let (chd, cmp, buf) = (&mut self.chd, &mut self.cmp, &mut self.buf);
        let ok = guarded(&self.path, "hunk", || {
            let mut h = chd.hunk(n)?;
            h.read_hunk_in(cmp, buf)
        })
        .is_ok();
        if ok {
            self.cached = Some(n);
        } else {
            self.bad.insert(n);
        }
        ok
    }

    /// The `unit` bytes of unit `index`, if readable.
    fn unit_bytes(&mut self, index: u64) -> Option<&[u8]> {
        let at = index.checked_mul(self.unit)?;
        let hunk = u32::try_from(at / self.hunk_bytes).ok()?;
        let within = (at % self.hunk_bytes) as usize;
        if !self.load(hunk) {
            return None;
        }
        self.buf.get(within..within + self.unit as usize)
    }
}

impl SectorSource for ChdSource {
    fn layout(&self) -> &DiscLayout {
        &self.layout
    }

    fn read(&mut self, lba: i64) -> Result<Sector, FormatError> {
        let e = *self
            .layout
            .extent_at(lba)
            .ok_or_else(|| FormatError::Layout(format!("LBA {lba} is not inside any track")))?;
        let track = &self.layout.tracks[e.track];
        let (mode, format) = (track.mode, track.format);
        let mut sector = Sector {
            lba,
            track: e.track,
            content: Content::Unstored,
            sub: None,
            sub_from_cdg: false,
        };
        let ExtentData::Stored { offset, .. } = e.data else {
            return Ok(sector);
        };
        let index = frame_of(offset, format) + (lba - e.start) as u64;
        let medium = self.medium;
        let Some(u) = self.unit_bytes(index) else {
            sector.content = Content::Missing;
            return Ok(sector);
        };
        if medium == ChdMedium::Dvd {
            sector.content = Content::User2048(u[..2048].to_vec());
            return Ok(sector);
        }
        sector.content = match format {
            SectorFormat::User2048 => Content::User2048(u[..2048].to_vec()),
            SectorFormat::Mode2Body2336 => Content::Mode2Body(u[..2336].to_vec()),
            _ => {
                let mut raw = Box::new([0u8; SECTOR_SIZE]);
                raw.copy_from_slice(&u[..SECTOR_SIZE]);
                if mode == TrackMode::Audio {
                    for pair in raw.as_chunks_mut::<2>().0 {
                        pair.swap(0, 1);
                    }
                }
                Content::Raw(raw)
            }
        };
        if format == SectorFormat::Raw2448Sub {
            let mut s = [0u8; SUB_LEN];
            s.copy_from_slice(&u[SECTOR_SIZE..SECTOR_SIZE + SUB_LEN]);
            sector.sub = Some(subq::deinterleave(&s));
        }
        Ok(sector)
    }
}

/// The result of checking a CHD's checksums.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChdVerify {
    /// Recorded SHA-1 of the logical data (hex).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_sha1_recorded: Option<String>,
    /// SHA-1 of the logical data as read.
    pub raw_sha1: String,
    /// Recorded overall SHA-1 (data and metadata).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha1_recorded: Option<String>,
    /// Overall SHA-1 as computed.
    pub sha1: String,
    /// Hunks that could not be decompressed (or failed their CRC).
    pub bad_hunks: Vec<u32>,
    /// Whether every recorded checksum matches and every hunk reads.
    pub ok: bool,
}

/// The overall SHA-1 of a CHD: over the raw SHA-1, then the 4-byte tag and the
/// SHA-1 of the data of every checksummed metadata entry, sorted bytewise.
pub fn overall_sha1(raw: &[u8; 20], metas: &[(u32, u8, Vec<u8>)]) -> [u8; 20] {
    let mut entries: Vec<[u8; 24]> = metas
        .iter()
        .filter(|(_, flags, _)| flags & 1 != 0)
        .map(|(tag, _, data)| {
            let mut e = [0u8; 24];
            e[..4].copy_from_slice(&tag.to_be_bytes());
            e[4..].copy_from_slice(&Sha1::digest(data));
            e
        })
        .collect();
    entries.sort();
    let mut h = Sha1::new();
    h.update(raw);
    for e in &entries {
        h.update(e);
    }
    h.finalize().into()
}

/// Reads every hunk of the CHD at `path`, computes its SHA-1 checksums and
/// compares them with the header. `progress(done, total)` is called per hunk and
/// stops the check when it returns false (the result then says `Refused`).
pub fn verify(
    path: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<ChdVerify, FormatError> {
    let mut chd = open_handle(path)?;
    let metas = read_metadata(path, &mut chd)?;
    let (hunks, logical, hunk_bytes) = {
        let h = chd.header();
        (h.hunk_count(), h.logical_bytes(), h.hunk_size() as u64)
    };
    let (raw_rec, sha_rec) = (chd.header().raw_sha1(), chd.header().sha1());
    let mut buf = chd.get_hunksized_buffer();
    let mut cmp = Vec::new();
    let mut sha = Sha1::new();
    let mut bad = Vec::new();
    let mut left = logical;
    for n in 0..hunks {
        if !progress(n as u64, hunks as u64) {
            return Err(FormatError::Refused("verification cancelled".into()));
        }
        let ok = guarded(path, "hunk", || {
            let mut h = chd.hunk(n)?;
            h.read_hunk_in(&mut cmp, &mut buf)
        })
        .is_ok();
        if !ok {
            bad.push(n);
            buf.fill(0);
        }
        let take = left.min(hunk_bytes) as usize;
        sha.update(&buf[..take]);
        left -= take as u64;
    }
    progress(hunks as u64, hunks as u64);
    let raw: [u8; 20] = sha.finalize().into();
    let entries: Vec<(u32, u8, Vec<u8>)> = metas
        .iter()
        .map(|m| (m.metatag, m.flags, m.value.clone()))
        .collect();
    let overall = overall_sha1(&raw, &entries);
    let raw_ok = raw_rec.is_none_or(|r| r == raw);
    let all_ok = sha_rec.is_none_or(|r| r == overall);
    Ok(ChdVerify {
        raw_sha1_recorded: raw_rec.map(|r| hex(&r)),
        raw_sha1: hex(&raw),
        sha1_recorded: sha_rec.map(|r| hex(&r)),
        sha1: hex(&overall),
        ok: raw_ok && all_ok && bad.is_empty(),
        bad_hunks: bad,
    })
}

/// The CHD tracks for writing a CD layout: types, pregaps (stored or not),
/// postgaps, and the LBA range of each track's stored frames.
pub(crate) struct CdPlan {
    pub tracks: Vec<ChdTrack>,
    /// Per track: the source LBAs written as frames.
    pub ranges: Vec<std::ops::Range<i64>>,
    /// Per track: the output format of the frame's sector data.
    pub formats: Vec<SectorFormat>,
    /// Whether subchannel is written.
    pub sub: bool,
    /// Observations that lose data (pregap generated or dropped).
    pub notes: Vec<String>,
}

/// Plans a CD CHD for `src`.
pub(crate) fn plan_cd(src: &DiscLayout) -> Result<CdPlan, FormatError> {
    let sub = src.has_subchannel();
    let mut p = CdPlan {
        tracks: Vec::new(),
        ranges: Vec::new(),
        formats: Vec::new(),
        sub,
        notes: Vec::new(),
    };
    for (i, t) in src.tracks.iter().enumerate() {
        let kind = ChdTrackType::from_layout(t.mode, t.format);
        let fmt = match kind {
            ChdTrackType::Mode1 | ChdTrackType::Mode2Form1 => SectorFormat::User2048,
            ChdTrackType::Mode2 => SectorFormat::Mode2Body2336,
            _ => SectorFormat::Raw2352,
        };
        let start = t.start();
        // Track 1 starts at LBA 0 when read back: a pregap before LBA 0 is dropped.
        let first = if i == 0 { t.first.max(0) } else { t.first };
        if first > t.first {
            p.notes.push(format!(
                "track {}: {} sectors before LBA 0 not written",
                t.number,
                first - t.first
            ));
        }
        let pregap = (start - first).max(0) as u32;
        let unstored = t.pregap_unstored.min(pregap);
        let pregap_stored = !(pregap > 0 && unstored == pregap);
        let data_from = if pregap_stored { first } else { start };
        let data_end = t.end - t.postgap_unstored as i64;
        if data_end <= data_from {
            return Err(FormatError::NotRepresentable(format!(
                "track {} stores no sectors",
                t.number
            )));
        }
        p.tracks.push(ChdTrack {
            number: t.number,
            kind,
            sub: if sub { ChdSub::RwRaw } else { ChdSub::None },
            frames: (data_end - data_from) as u32,
            pregap,
            pregap_stored: pregap_stored && pregap > 0,
            pregap_kind: Some(kind),
            postgap: t.postgap_unstored,
        });
        p.ranges.push(data_from..data_end);
        p.formats.push(fmt);
    }
    Ok(p)
}

/// Writes a CD CHD: `frame(lba, track_index)` yields the 2352 (or fewer, padded)
/// bytes of sector data and the subchannel for each stored LBA.
pub(crate) fn write_cd<W: Write + Seek>(
    out: W,
    plan: &CdPlan,
    mut frame: impl FnMut(i64, usize) -> Result<(Vec<u8>, Option<[u8; SUB_LEN]>), FormatError>,
    target: &Path,
) -> Result<W, FormatError> {
    let werr = |e: chd::Error| FormatError::Io {
        context: format!("cannot write the CHD {}", target.display()),
        error: std::io::Error::other(e.to_string()),
    };
    let mut w = chd::write::ChdWriter::new(out, chd::write::ChdWriteOptions::cd()).map_err(werr)?;
    for t in &plan.tracks {
        let text = CString::new(t.cht2()).map_err(|e| FormatError::Layout(e.to_string()))?;
        w.add_metadata(KnownMetadata::CdRomTrack2, text.as_c_str(), true)
            .map_err(werr)?;
    }
    let mut f = vec![0u8; CD_FRAME as usize];
    for (ti, r) in plan.ranges.iter().enumerate() {
        let audio = plan.tracks[ti].kind == ChdTrackType::Audio;
        for lba in r.clone() {
            let (main, sub) = frame(lba, ti)?;
            f.fill(0);
            let n = main.len().min(SECTOR_SIZE);
            f[..n].copy_from_slice(&main[..n]);
            if audio {
                for pair in f[..SECTOR_SIZE].as_chunks_mut::<2>().0 {
                    pair.swap(0, 1);
                }
            }
            if let Some(s) = sub {
                f[SECTOR_SIZE..].copy_from_slice(&subq::interleave(&s));
            }
            w.write_all(&f)
                .map_err(|e| FormatError::io("cannot write", target, e))?;
        }
        let n = (r.end - r.start) as u64;
        let pad = n.div_ceil(CD_TRACK_PADDING) * CD_TRACK_PADDING - n;
        f.fill(0);
        for _ in 0..pad {
            w.write_all(&f)
                .map_err(|e| FormatError::io("cannot write", target, e))?;
        }
    }
    w.finish().map_err(werr)
}

/// Writes a DVD CHD of 2048-byte sectors: `sector(k)` yields sector `k` of `count`.
pub(crate) fn write_dvd<W: Write + Seek>(
    out: W,
    count: u64,
    mut sector: impl FnMut(u64) -> Result<Vec<u8>, FormatError>,
    target: &Path,
) -> Result<W, FormatError> {
    let werr = |e: chd::Error| FormatError::Io {
        context: format!("cannot write the CHD {}", target.display()),
        error: std::io::Error::other(e.to_string()),
    };
    let mut w =
        chd::write::ChdWriter::new(out, chd::write::ChdWriteOptions::dvd()).map_err(werr)?;
    w.add_metadata(u32::from_be_bytes(*b"DVD "), c"", true)
        .map_err(werr)?;
    for k in 0..count {
        let mut s = sector(k)?;
        s.resize(DVD_SECTOR as usize, 0);
        w.write_all(&s)
            .map_err(|e| FormatError::io("cannot write", target, e))?;
    }
    w.finish().map_err(werr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_text() {
        let t = parse_track_text(
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:300 PREGAP:150 PGTYPE:VAUDIO PGSUB:NONE \
             POSTGAP:0\0",
        )
        .unwrap();
        assert_eq!(t.number, 2);
        assert_eq!(t.kind, ChdTrackType::Audio);
        assert!(t.pregap_stored);
        assert_eq!(t.pregap, 150);
        assert_eq!(
            t.cht2(),
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:300 PREGAP:150 PGTYPE:VAUDIO PGSUB:NONE \
             POSTGAP:0"
        );
        // Old chdman: PGTYPE:MODE1 for every track, pregap not stored.
        let t = parse_track_text(
            "TRACK:1 TYPE:MODE2_RAW SUBTYPE:RW_RAW FRAMES:10 PREGAP:0 PGTYPE:MODE1",
        )
        .unwrap();
        assert!(!t.pregap_stored);
        assert_eq!(t.sub, ChdSub::RwRaw);
        for bad in [
            "",
            "TRACK:0 TYPE:AUDIO FRAMES:1",
            "TRACK:1 TYPE:BOGUS FRAMES:1",
            "TRACK:1 TYPE:AUDIO",
            "TRACK:1 TYPE:AUDIO FRAMES:x",
            "TRACK:1 TYPE:AUDIO FRAMES:99999999999",
            "TRACK:1 TYPE:AUDIO FRAMES:5 PREGAP:6 PGTYPE:VAUDIO",
            "garbage",
        ] {
            assert!(parse_track_text(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn layout_of_tracks() {
        let t1 = parse_track_text(
            "TRACK:1 TYPE:MODE1_RAW SUBTYPE:NONE FRAMES:183 PREGAP:0 PGTYPE:MODE1 POSTGAP:0",
        )
        .unwrap();
        let t2 = parse_track_text(
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:300 PREGAP:150 PGTYPE:AUDIO POSTGAP:75",
        )
        .unwrap();
        let file = ImageFile::binary("x.chd", PathBuf::from("x.chd"), 484 * CD_FRAME);
        let l = cd_layout(&[t1, t2], file, &mut Vec::new()).unwrap();
        assert_eq!(l.tracks[0].end, 183);
        assert_eq!(l.tracks[1].first, 183);
        assert_eq!(l.tracks[1].start(), 333);
        assert_eq!(l.tracks[1].end, 708);
        assert_eq!(l.tracks[1].pregap_unstored, 150);
        // Track 2's frames start after track 1's padding (184 frames).
        let e = l.extent_at(333).unwrap();
        assert_eq!(
            e.data,
            ExtentData::Stored {
                file: 0,
                offset: 184 * 2352
            }
        );
        assert_eq!(frame_of(184 * 2352, SectorFormat::Raw2352), 184);
        assert_eq!(l.extent_at(650).unwrap().data, ExtentData::Unstored);
    }

    #[test]
    fn overall_sha1_sorts_and_filters() {
        let raw = [7u8; 20];
        let a = overall_sha1(
            &raw,
            &[
                (1, 1, b"a".to_vec()),
                (2, 1, b"b".to_vec()),
                (3, 0, b"c".to_vec()),
            ],
        );
        let b = overall_sha1(&raw, &[(2, 1, b"b".to_vec()), (1, 1, b"a".to_vec())]);
        assert_eq!(a, b);
        assert_ne!(a, overall_sha1(&raw, &[]));
    }
}
