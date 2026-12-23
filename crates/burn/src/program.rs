// SPDX-License-Identifier: GPL-3.0-or-later
//! The program to write: tracks and where their blocks come from.
//!
//! A track's blocks are numbered relative to its index 01 (negative in the
//! pregap). Data tracks are written as 2048-byte Mode 1 user data (the
//! drive adds sync, header, EDC and ECC); audio tracks as 2352-byte CD-DA,
//! byte for byte as the image stores it.
//!
//! Sources: an opened image ([`from_image`]: ISO, CUE/BIN, CloneCD; one
//! session; audio and Mode 1 tracks) or any stream of 2048-byte sectors
//! ([`StreamData`], used for a folder mastered on the fly).
//!
//! Provenance: original code over `drivesalvage-formats`.

use std::io::{Read, Seek, SeekFrom};

use drivesalvage_formats::{Content, Image, SectorSource, TrackMode};
use serde::Serialize;

use crate::Error;

/// A track's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackKind {
    /// CD-DA, 2352 bytes per block.
    Audio,
    /// Mode 1 user data, 2048 bytes per block.
    Data,
}

impl TrackKind {
    pub fn block_size(self) -> usize {
        match self {
            TrackKind::Audio => 2352,
            TrackKind::Data => 2048,
        }
    }
}

/// One track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProgramTrack {
    pub number: u8,
    pub kind: TrackKind,
    /// Blocks before index 01 (the source supplies them, or zeros).
    pub pregap: u32,
    /// Blocks from index 01 to the end of the track.
    pub blocks: u64,
    /// Indexes 02, 03, ...: where each starts, in blocks from index 01
    /// (ascending, inside the track).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<u64>,
    /// Digital copy permitted (CONTROL bit 1).
    pub copy: bool,
    /// Pre-emphasis (audio, CONTROL bit 0).
    pub preemphasis: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub songwriter: Option<String>,
}

impl ProgramTrack {
    /// The Q-channel CONTROL nibble.
    pub fn control(&self) -> u8 {
        let mut c = if self.kind == TrackKind::Data { 0x4 } else { 0 };
        if self.copy {
            c |= 0x2;
        }
        if self.preemphasis && self.kind == TrackKind::Audio {
            c |= 0x1;
        }
        c
    }

    /// A data track of `blocks` 2048-byte blocks.
    pub fn data(number: u8, blocks: u64) -> ProgramTrack {
        ProgramTrack {
            number,
            kind: TrackKind::Data,
            pregap: 0,
            blocks,
            indexes: Vec::new(),
            copy: false,
            preemphasis: false,
            isrc: None,
            title: None,
            performer: None,
            songwriter: None,
        }
    }
}

/// The tracks of one session and the disc-level codes and text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Program {
    pub tracks: Vec<ProgramTrack>,
    /// Media Catalog Number (13 digits).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub songwriter: Option<String>,
    /// CD-TEXT packs stored in the image (CloneCD); used as they are.
    #[serde(skip)]
    pub cdtext_packs: Vec<[u8; 18]>,
    /// What it was made from, for reports.
    pub source: String,
}

impl Program {
    /// One data track of `blocks` blocks.
    pub fn single_data(blocks: u64, source: impl Into<String>) -> Program {
        Program {
            tracks: vec![ProgramTrack::data(1, blocks)],
            source: source.into(),
            ..Program::default()
        }
    }

    pub fn has_audio(&self) -> bool {
        self.tracks.iter().any(|t| t.kind == TrackKind::Audio)
    }

    /// Any CD-TEXT to write.
    pub fn has_cdtext(&self) -> bool {
        !self.cdtext_packs.is_empty()
            || [&self.title, &self.performer, &self.songwriter]
                .iter()
                .any(|s| s.is_some())
            || self
                .tracks
                .iter()
                .any(|t| t.title.is_some() || t.performer.is_some() || t.songwriter.is_some())
    }

    /// A catalog number or an ISRC to write.
    pub fn has_codes(&self) -> bool {
        self.catalog.is_some() || self.tracks.iter().any(|t| t.isrc.is_some())
    }

    /// Blocks of user data in every track (pregaps excluded).
    pub fn data_blocks(&self) -> u64 {
        self.tracks.iter().map(|t| t.blocks).sum()
    }
}

/// Where a program's blocks come from.
pub trait ProgramData {
    /// Fills `out` (the track's block size) with block `rel` of track
    /// `track` (an index into [`Program::tracks`]); `rel` counts from index
    /// 01 and is negative in the pregap.
    fn block(&mut self, track: usize, rel: i64, out: &mut [u8]) -> Result<(), Error>;
}

/// An image's sectors.
pub struct ImageData {
    src: Box<dyn SectorSource>,
    /// Index 01 LBA of each track in the image.
    starts: Vec<i64>,
    kinds: Vec<TrackKind>,
}

impl std::fmt::Debug for ImageData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageData")
            .field("starts", &self.starts)
            .finish()
    }
}

fn text(s: &Option<String>) -> Option<String> {
    s.as_ref().filter(|s| !s.is_empty()).cloned()
}

/// The program of an opened image, and its data.
pub fn from_image(img: &Image) -> Result<(Program, ImageData), Error> {
    let l = &img.layout;
    if l.sessions.len() > 1 {
        return Err(Error::refused(format!(
            "{} has {} sessions; burning writes one session (convert or split the image first)",
            img.path.display(),
            l.sessions.len()
        )));
    }
    let missing = l.missing_sectors();
    if missing > 0 {
        return Err(Error::source(format!(
            "{} is missing {missing} sectors (a data file is shorter than its control file says)",
            img.path.display()
        )));
    }
    let mut p = Program {
        catalog: l
            .catalog
            .clone()
            .filter(|c| c.len() == 13 && c.bytes().all(|b| b.is_ascii_digit())),
        title: text(&l.cdtext.title),
        performer: text(&l.cdtext.performer),
        songwriter: text(&l.cdtext.songwriter),
        source: img.path.display().to_string(),
        ..Program::default()
    };
    for pk in &l.cdtext_packs {
        if let Ok(a) = <[u8; 18]>::try_from(pk.as_slice()) {
            p.cdtext_packs.push(a);
        }
    }
    let mut starts = Vec::new();
    let mut kinds = Vec::new();
    for t in &l.tracks {
        let kind = match t.mode {
            TrackMode::Audio => TrackKind::Audio,
            TrackMode::Mode1 => TrackKind::Data,
            TrackMode::Mode2 => {
                return Err(Error::refused(format!(
                    "track {} is Mode 2 (CD-ROM XA); burning writes audio and Mode 1 tracks only",
                    t.number
                )))
            }
        };
        let start = t.start();
        p.tracks.push(ProgramTrack {
            number: t.number,
            kind,
            pregap: u32::try_from(t.pregap()).unwrap_or(u32::MAX),
            blocks: (t.end - start).max(0) as u64,
            indexes: t
                .indexes
                .iter()
                .filter(|i| i.number >= 2 && i.lba > start && i.lba < t.end)
                .map(|i| (i.lba - start) as u64)
                .collect(),
            copy: t.flags.dcp,
            preemphasis: t.flags.pre_emphasis,
            isrc: t.isrc.clone().filter(|i| i.len() == 12),
            title: text(&t.cdtext.title),
            performer: text(&t.cdtext.performer),
            songwriter: text(&t.cdtext.songwriter),
        });
        starts.push(start);
        kinds.push(kind);
    }
    if p.tracks.is_empty() {
        return Err(Error::source(format!(
            "{} has no tracks",
            img.path.display()
        )));
    }
    let src = img
        .source()
        .map_err(|e| Error::source(format!("{}: {e}", img.path.display())))?;
    Ok((p, ImageData { src, starts, kinds }))
}

impl ProgramData for ImageData {
    fn block(&mut self, track: usize, rel: i64, out: &mut [u8]) -> Result<(), Error> {
        let lba = self.starts[track] + rel;
        let kind = self.kinds[track];
        let s = self
            .src
            .read(lba)
            .map_err(|e| Error::source(format!("image sector {lba}: {e}")))?;
        match (s.content, kind) {
            (Content::Unstored, _) => out.fill(0),
            (Content::Raw(r), TrackKind::Audio) => out.copy_from_slice(&r[..]),
            (Content::Raw(r), TrackKind::Data) => {
                if r[15] != 1 {
                    return Err(Error::source(format!(
                        "image sector {lba} in a Mode 1 track has mode {} in its header",
                        r[15]
                    )));
                }
                out.copy_from_slice(&r[16..2064]);
            }
            (Content::User2048(v), TrackKind::Data) if v.len() == 2048 => out.copy_from_slice(&v),
            (Content::Missing, _) => {
                return Err(Error::source(format!(
                    "image sector {lba} is missing from its file"
                )))
            }
            (_, k) => {
                return Err(Error::source(format!(
                    "image sector {lba} is not stored as {k:?} data"
                )))
            }
        }
        Ok(())
    }
}

/// A single data track read from a stream of 2048-byte sectors (a mastered
/// folder, an ISO); a short last sector is padded with zeros.
#[derive(Debug)]
pub struct StreamData<R> {
    r: R,
    len: u64,
}

impl<R: Read + Seek> StreamData<R> {
    pub fn new(mut r: R) -> Result<StreamData<R>, Error> {
        let len = r
            .seek(SeekFrom::End(0))
            .map_err(|e| Error::source(format!("source: {e}")))?;
        Ok(StreamData { r, len })
    }

    /// Its length in 2048-byte blocks (rounded up).
    pub fn blocks(&self) -> u64 {
        self.len.div_ceil(2048)
    }
}

impl<R: Read + Seek> ProgramData for StreamData<R> {
    fn block(&mut self, _track: usize, rel: i64, out: &mut [u8]) -> Result<(), Error> {
        out.fill(0);
        if rel < 0 {
            return Ok(());
        }
        let off = rel as u64 * 2048;
        if off >= self.len {
            return Ok(());
        }
        self.r
            .seek(SeekFrom::Start(off))
            .map_err(|e| Error::source(format!("source: {e}")))?;
        let n = ((self.len - off) as usize).min(out.len());
        self.r
            .read_exact(&mut out[..n])
            .map_err(|e| Error::source(format!("source block {rel}: {e}")))?;
        Ok(())
    }
}

/// A track's user data as a byte stream (for the file-system listing used
/// by per-file verification).
pub struct TrackReader<'a, D: ProgramData + ?Sized> {
    data: &'a mut D,
    track: usize,
    blocks: u64,
    pos: u64,
    cache: Option<(u64, Vec<u8>)>,
}

impl<'a, D: ProgramData + ?Sized> TrackReader<'a, D> {
    pub fn new(data: &'a mut D, track: usize, blocks: u64) -> TrackReader<'a, D> {
        TrackReader {
            data,
            track,
            blocks,
            pos: 0,
            cache: None,
        }
    }
}

impl<D: ProgramData + ?Sized> Read for TrackReader<'_, D> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = self.blocks * 2048;
        if self.pos >= len || buf.is_empty() {
            return Ok(0);
        }
        let blk = self.pos / 2048;
        if self.cache.as_ref().map(|c| c.0) != Some(blk) {
            let mut b = vec![0u8; 2048];
            self.data
                .block(self.track, blk as i64, &mut b)
                .map_err(|e| std::io::Error::other(e.message))?;
            self.cache = Some((blk, b));
        }
        let b = &self.cache.as_ref().map(|c| &c.1).expect("cached")[..];
        let off = (self.pos % 2048) as usize;
        let n = (2048 - off).min(buf.len());
        buf[..n].copy_from_slice(&b[off..off + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl<D: ProgramData + ?Sized> Seek for TrackReader<'_, D> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let len = (self.blocks * 2048) as i128;
        let p = match to {
            SeekFrom::Start(p) => i128::from(p),
            SeekFrom::End(d) => len + i128::from(d),
            SeekFrom::Current(d) => i128::from(self.pos) + i128::from(d),
        };
        if p < 0 {
            return Err(std::io::Error::other("seek before the start"));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}
