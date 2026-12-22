// SPDX-License-Identifier: GPL-3.0-or-later
//! The user data of an image's data sectors as one seekable byte stream: LBA `n`
//! at byte `2048 n`, from LBA 0 to the last lead-out. File system code (ISO 9660,
//! UDF) reads any image format through it as if it were an ISO.
//!
//! Sectors without 2048 bytes of user data (audio, unstored gaps, areas between
//! sessions, sectors the files do not hold) read as zeros and are listed by
//! [`UserData::unreadable`], so callers can mark files that use them as damaged.
//! Mode 1 user data is bytes 16..2064 of a raw sector, Mode 2 (Form 1 and Form 2)
//! bytes 24..2072 (Form 2 sectors carry 2324 bytes; their first 2048 are given).
//!
//! Provenance: ECMA-130 sector layouts via `drivesalvage-cdsector`. Original code.

use std::io::{self, Read, Seek, SeekFrom};

use drivesalvage_cdsector::{analyze, Mode};

use crate::error::FormatError;
use crate::layout::{DiscLayout, ExtentData, TrackMode};
use crate::open::Image;
use crate::source::{Content, SectorSource};

/// Bytes per logical sector.
pub const BLOCK: u64 = 2048;

/// A `Read + Seek` view of the user data of an image.
pub struct UserData {
    src: Box<dyn SectorSource>,
    len: u64,
    pos: u64,
    cached: Option<(i64, Vec<u8>)>,
    unreadable: Vec<(u64, u64)>,
}

/// Sector ranges `(first, count)` from LBA 0 to the lead-out that hold no user
/// data: outside data tracks, unstored, or beyond the end of their file.
pub fn unreadable_ranges(l: &DiscLayout) -> Vec<(u64, u64)> {
    let end = l.leadout().max(0);
    let mut bad: Vec<(u64, u64)> = Vec::new();
    let mut push = |a: i64, b: i64| {
        let (a, b) = (a.max(0), b.min(end));
        if b > a {
            match bad.last_mut() {
                Some(last) if last.0 + last.1 == a as u64 => last.1 += (b - a) as u64,
                _ => bad.push((a as u64, (b - a) as u64)),
            }
        }
    };
    let mut cursor = 0i64;
    for e in &l.extents {
        if e.start > cursor {
            push(cursor, e.start);
        }
        let t = &l.tracks[e.track];
        match e.data {
            _ if t.mode == TrackMode::Audio => push(e.start, e.end()),
            ExtentData::Unstored => push(e.start, e.end()),
            ExtentData::Stored { file, offset } => {
                let size = t.format.size();
                let have = l.files[file].data_len.saturating_sub(offset) / size;
                if have < e.sectors {
                    push(e.start + have as i64, e.end());
                }
            }
        }
        cursor = cursor.max(e.end());
    }
    if cursor < end {
        push(cursor, end);
    }
    bad
}

/// The 2048 user bytes of a sector's content, if it has any.
pub fn user_bytes(content: &Content, mode: TrackMode) -> Option<Vec<u8>> {
    if mode == TrackMode::Audio {
        return None;
    }
    match content {
        Content::User2048(d) => Some(d.clone()),
        Content::Mode2Body(b) => b.get(8..2056).map(<[u8]>::to_vec),
        Content::Raw(r) => match analyze(r).mode {
            Some(Mode::Mode1) => Some(r[16..2064].to_vec()),
            Some(Mode::Mode2Form1 | Mode::Mode2Form2) => Some(r[24..2072].to_vec()),
            Some(Mode::Mode2Formless) => Some(r[16..2064].to_vec()),
            _ if mode == TrackMode::Mode1 => Some(r[16..2064].to_vec()),
            _ => None,
        },
        Content::Unstored | Content::Missing => None,
    }
}

impl UserData {
    /// A view of `img`.
    pub fn new(img: &Image) -> Result<UserData, FormatError> {
        let src = img.source()?;
        let l = src.layout();
        Ok(UserData {
            len: l.leadout().max(0) as u64 * BLOCK,
            unreadable: unreadable_ranges(l),
            src,
            pos: 0,
            cached: None,
        })
    }

    /// Sector ranges `(first, count)` that read as zeros.
    pub fn unreadable(&self) -> &[(u64, u64)] {
        &self.unreadable
    }

    fn sector(&mut self, lba: i64) -> io::Result<&[u8]> {
        if self.cached.as_ref().map(|c| c.0) != Some(lba) {
            let l = self.src.layout();
            let data = match l.extent_at(lba).map(|e| l.tracks[e.track].mode) {
                Some(mode) => {
                    let s = self
                        .src
                        .read(lba)
                        .map_err(|e| io::Error::other(e.to_string()))?;
                    user_bytes(&s.content, mode)
                }
                None => None,
            };
            self.cached = Some((lba, data.unwrap_or_else(|| vec![0u8; BLOCK as usize])));
        }
        Ok(&self.cached.as_ref().expect("cached").1)
    }
}

impl Read for UserData {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let lba = (self.pos / BLOCK) as i64;
        let within = (self.pos % BLOCK) as usize;
        let n = (BLOCK as usize - within)
            .min(buf.len())
            .min((self.len - self.pos) as usize);
        let s = self.sector(lba)?;
        buf[..n].copy_from_slice(&s[within..within + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for UserData {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of range"))?;
        self.pos = p;
        Ok(p)
    }
}
