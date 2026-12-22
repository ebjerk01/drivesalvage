// SPDX-License-Identifier: GPL-3.0-or-later
//! Reading sectors by absolute LBA from the files of an image.
//!
//! # Provenance
//!
//! Original code over the [`DiscLayout`] model. Byte order of MOTOROLA audio files
//! (big-endian samples, swapped to the little-endian CD-DA order) from the CDRWIN
//! cue sheet documentation; the CD+G (`CDG`) 2448-byte layout (2352 bytes of audio
//! then 96 bytes of raw P-W subchannel) from the same; the subchannel conversion in
//! [`crate::subq`].

use std::io::{self, Read, Seek, SeekFrom};

use drivesalvage_cdsector::SECTOR_SIZE;

use crate::error::FormatError;
use crate::layout::{DiscLayout, ExtentData, FileKind, SectorFormat, TrackMode};
use crate::subq::{self, SUB_LEN};

/// What the image holds for a sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// The whole 2352-byte sector.
    Raw(Box<[u8; SECTOR_SIZE]>),
    /// 2048 bytes of user data only.
    User2048(Vec<u8>),
    /// The 2336 bytes after the header of a Mode 2 sector.
    Mode2Body(Vec<u8>),
    /// Inside an unstored gap (cue PREGAP/POSTGAP): nothing stored.
    Unstored,
    /// The layout places the sector in a file that is too short to hold it.
    Missing,
}

/// One sector as read from the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sector {
    /// Its LBA.
    pub lba: i64,
    /// Index of its track in the layout.
    pub track: usize,
    /// Main channel content.
    pub content: Content,
    /// De-interleaved P-W subchannel, if the image stores it for this sector.
    pub sub: Option<[u8; SUB_LEN]>,
    /// Whether `sub` came from a CD+G track (R-W meaningful, P and Q usually not).
    pub sub_from_cdg: bool,
}

/// Anything that yields sectors of a laid-out disc by LBA.
pub trait SectorSource {
    /// The layout the LBAs refer to.
    fn layout(&self) -> &DiscLayout;
    /// Reads the sector at `lba`, which must be inside a track.
    fn read(&mut self, lba: i64) -> Result<Sector, FormatError>;
}

impl<T: SectorSource + ?Sized> SectorSource for Box<T> {
    fn layout(&self) -> &DiscLayout {
        (**self).layout()
    }

    fn read(&mut self, lba: i64) -> Result<Sector, FormatError> {
        (**self).read(lba)
    }
}

struct Handle<R> {
    r: R,
    pos: Option<u64>,
    name: String,
}

impl<R: Read + Seek> Handle<R> {
    /// Reads up to `buf.len()` bytes at `at`; returns how many were read.
    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> Result<usize, FormatError> {
        let ioerr = |e: io::Error, name: &str| FormatError::Io {
            context: format!("cannot read {name}"),
            error: e,
        };
        if self.pos != Some(at) {
            self.r
                .seek(SeekFrom::Start(at))
                .map_err(|e| ioerr(e, &self.name))?;
        }
        let mut got = 0;
        while got < buf.len() {
            match self.r.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.pos = None;
                    return Err(ioerr(e, &self.name));
                }
            }
        }
        self.pos = Some(at + got as u64);
        Ok(got)
    }
}

/// Sectors from readers over the layout's files (and its sub file).
pub struct FileSource<R> {
    layout: DiscLayout,
    files: Vec<Handle<R>>,
    sub: Option<Handle<R>>,
}

impl<R: Read + Seek> FileSource<R> {
    /// A source over `files[i]` for `layout.files[i]`, and `sub` for `layout.sub`.
    pub fn new(layout: DiscLayout, files: Vec<R>, sub: Option<R>) -> Self {
        let files = files
            .into_iter()
            .zip(&layout.files)
            .map(|(r, f)| Handle {
                r,
                pos: None,
                name: f.name.clone(),
            })
            .collect();
        let sub = sub.map(|r| Handle {
            r,
            pos: None,
            name: layout
                .sub
                .as_ref()
                .map_or(String::new(), |s| s.name.clone()),
        });
        FileSource { layout, files, sub }
    }
}

impl FileSource<crate::container::Reader> {
    /// Opens every file of `layout` read-only (each must be a regular file). A
    /// container file (DMG, VHD, VHDX, ISZ) is read through its decoder.
    pub fn open(layout: DiscLayout) -> Result<Self, FormatError> {
        let open = |p: &std::path::Path| -> Result<crate::container::Reader, FormatError> {
            crate::container::open_reader(p).map(|(r, _)| r)
        };
        let files = layout
            .files
            .iter()
            .map(|f| open(&f.path))
            .collect::<Result<Vec<_>, _>>()?;
        let sub = layout.sub.as_ref().map(|s| open(&s.path)).transpose()?;
        Ok(FileSource::new(layout, files, sub))
    }
}

impl<R: Read + Seek> SectorSource for FileSource<R> {
    fn layout(&self) -> &DiscLayout {
        &self.layout
    }

    fn read(&mut self, lba: i64) -> Result<Sector, FormatError> {
        let e = *self
            .layout
            .extent_at(lba)
            .ok_or_else(|| FormatError::Layout(format!("LBA {lba} is not inside any track")))?;
        let track = &self.layout.tracks[e.track];
        let mut sector = Sector {
            lba,
            track: e.track,
            content: Content::Unstored,
            sub: None,
            sub_from_cdg: false,
        };
        if let ExtentData::Stored { file, offset } = e.data {
            let f = &self.layout.files[file];
            let size = track.format.size();
            let rel = ((lba - e.start) as u64)
                .checked_mul(size)
                .and_then(|r| r.checked_add(offset));
            let mut buf = vec![0u8; size as usize];
            let got = match rel {
                Some(rel) if rel.checked_add(size).is_some_and(|e| e <= f.data_len) => {
                    self.files[file].read_at(f.data_offset + rel, &mut buf)?
                }
                _ => 0,
            };
            sector.content = if got < buf.len() {
                Content::Missing
            } else {
                if f.kind == FileKind::Motorola && track.mode == TrackMode::Audio {
                    for pair in buf[..SECTOR_SIZE].as_chunks_mut::<2>().0 {
                        pair.swap(0, 1);
                    }
                }
                match track.format {
                    SectorFormat::Raw2352
                    | SectorFormat::Raw2448
                    | SectorFormat::Raw2448Sub
                    | SectorFormat::Raw2368Pq => {
                        let mut raw = Box::new([0u8; SECTOR_SIZE]);
                        raw.copy_from_slice(&buf[..SECTOR_SIZE]);
                        match track.format {
                            SectorFormat::Raw2448 | SectorFormat::Raw2448Sub => {
                                let mut s = [0u8; SUB_LEN];
                                s.copy_from_slice(&buf[SECTOR_SIZE..]);
                                sector.sub = Some(subq::deinterleave(&s));
                                sector.sub_from_cdg = track.format == SectorFormat::Raw2448;
                            }
                            SectorFormat::Raw2368Pq => {
                                sector.sub = Some(subq::from_pq16(&buf[SECTOR_SIZE..]));
                            }
                            _ => {}
                        }
                        Content::Raw(raw)
                    }
                    SectorFormat::User2048 => Content::User2048(buf),
                    SectorFormat::Mode2Body2336 => Content::Mode2Body(buf),
                }
            };
        }
        if let (Some(h), Some(sf), true) = (self.sub.as_mut(), self.layout.sub.as_ref(), lba >= 0) {
            let at = lba as u64 * SUB_LEN as u64;
            if at + SUB_LEN as u64 <= sf.data_len {
                let mut s = [0u8; SUB_LEN];
                if h.read_at(sf.data_offset + at, &mut s)? == SUB_LEN {
                    sector.sub = Some(s);
                    sector.sub_from_cdg = false;
                }
            }
        }
        Ok(sector)
    }
}
