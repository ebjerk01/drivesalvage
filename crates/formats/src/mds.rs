// SPDX-License-Identifier: GPL-3.0-or-later
//! Alcohol 120% images: the binary MDS descriptor and the MDF sector file.
//!
//! The MDS file holds a header, one block per session, per session one data block
//! per TOC point (A0h, A1h, A2h, then the tracks), index blocks (the length of
//! index 00 and index 01 of each track), filename blocks, and optionally a
//! "read errors" (DPM) block. The MDF holds the sectors of each track at a file
//! offset the track's data block gives, 2048 to 2352 bytes per sector, optionally
//! followed by 96 bytes of raw interleaved P-W subchannel.
//!
//! Reading: version 1 descriptors (CD and DVD). Version 2 descriptors (DAEMON
//! Tools) and MDX files have no public documentation and are refused with a
//! message. A recorded read-error/DPM block is kept byte for byte as evidence
//! ([`Protection`]); it is written to an MDS output only when the caller opts in.
//! Nothing in it is generated or altered.
//!
//! Writing: CD images, one MDF with all tracks as raw 2352-byte sectors (2448
//! with subchannel when the input has subchannel), pregaps stored (track 1's
//! 150-sector pregap before LBA 0 is not stored, as in Alcohol's own images).
//!
//! # Provenance
//!
//! Field layout from the public "CDROM Disk Images MDS/MDF (Alcohol 120%)"
//! section of Martin Korth's psx-spx documentation (problemkaputt.de/psx-spx.htm),
//! including the swapped ADR/Control nibbles, the -150 session start, the track
//! mode values, index blocks and the read-error block. How the track start offset
//! relates to stored pregaps, and the session end value, were checked by loading
//! MDS files written by this module into CDEmu (as a black box) and comparing its
//! TOC and sectors. No code of libMirage, Alcohol or any other tool was read.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::bytes::{c_string, c_string_utf16le, Reader};
use crate::error::FormatError;
use crate::layout::{
    lba_to_msf, DiscLayout, DiscType, Extent, ExtentData, Flags, ImageFile, Index, SectorFormat,
    Track, TrackMode,
};

/// The signature at the start of an MDS (and MDX) file.
pub const SIGNATURE: &[u8; 16] = b"MEDIA DESCRIPTOR";
/// Largest MDS file read.
pub const MAX_MDS: u64 = 16 << 20;
/// Bytes of the header.
const HEADER_LEN: usize = 0x58;
const SESSION_LEN: usize = 0x18;
const BLOCK_LEN: usize = 0x50;
const INDEX_LEN: usize = 8;
const FILENAME_LEN: usize = 0x10;

/// MDS media type codes (header offset 12h).
pub mod media {
    /// CD-ROM.
    pub const CD_ROM: u16 = 0x00;
    /// CD-R.
    pub const CD_R: u16 = 0x01;
    /// CD-RW.
    pub const CD_RW: u16 = 0x02;
    /// DVD-ROM.
    pub const DVD_ROM: u16 = 0x10;
    /// DVD-R.
    pub const DVD_R: u16 = 0x12;
}

/// Protection-significant data recorded in an image (grey: kept as evidence,
/// exported only on request, never generated).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Protection {
    /// What it is.
    pub kind: String,
    /// Where it was in the control file.
    pub offset: u64,
    /// Its bytes (not serialised; `len` says how many).
    #[serde(skip)]
    pub bytes: Vec<u8>,
    /// Bytes recorded.
    pub len: u64,
    /// LBAs the block lists as read errors, when its layout could be decoded.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub read_error_lbas: Vec<i64>,
}

/// What [`parse`] found besides the layout.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MdsExtra {
    /// The header's media type.
    pub media_type: u16,
    /// The descriptor version (major, minor).
    pub version: (u8, u8),
    /// A read-error/DPM block.
    pub protection: Option<Protection>,
}

struct Block {
    mode: u8,
    subchannels: u8,
    adr_ctl: u8,
    point: u8,
    msf: (u8, u8, u8),
    index_off: u32,
    sector_size: u16,
    start: i32,
    offset: u64,
    filename_off: u32,
}

fn read_block(r: &mut Reader) -> Result<Block, FormatError> {
    let mode = r.u8()?;
    let subchannels = r.u8()?;
    let adr_ctl = r.u8()?;
    let _tno = r.u8()?;
    let point = r.u8()?;
    r.skip(4)?;
    let msf = (r.u8()?, r.u8()?, r.u8()?);
    let index_off = r.u32le()?;
    let sector_size = r.u16le()?;
    r.skip(1 + 0x11)?;
    let start = r.i32le()?;
    let offset = r.u64le()?;
    let _nfiles = r.u32le()?;
    let filename_off = r.u32le()?;
    r.skip(0x18)?;
    Ok(Block {
        mode,
        subchannels,
        adr_ctl,
        point,
        msf,
        index_off,
        sector_size,
        start,
        offset,
        filename_off,
    })
}

/// The data file an MDS names: `*.mdf` means the MDS name with `.mdf`.
fn data_file(mds: &Path, name: &str) -> PathBuf {
    let dir = mds.parent().unwrap_or(Path::new("."));
    if let Some(ext) = name.strip_prefix("*.") {
        for e in [
            ext.to_string(),
            ext.to_ascii_lowercase(),
            ext.to_ascii_uppercase(),
        ] {
            let p = mds.with_extension(&e);
            if p.is_file() {
                return p;
            }
        }
        return mds.with_extension(ext);
    }
    let rel = name.replace('\\', "/");
    let leaf = rel.rsplit('/').next().unwrap_or(&rel).to_string();
    let p = dir.join(&rel);
    if p.is_file() {
        return p;
    }
    // Absolute Windows paths: look beside the MDS.
    dir.join(leaf)
}

fn track_kind(b: &Block, number: u8) -> Result<(TrackMode, SectorFormat), FormatError> {
    let mode = match b.mode & 0x0F {
        0x9 => TrackMode::Audio,
        0xA => TrackMode::Mode1,
        0xB..=0xD => TrackMode::Mode2,
        _ if b.adr_ctl & 0x04 == 0 => TrackMode::Audio,
        _ => TrackMode::Mode1,
    };
    let format = match (b.sector_size, b.subchannels) {
        (2352, _) => SectorFormat::Raw2352,
        (2448, 8) | (2448, 0) => SectorFormat::Raw2448Sub,
        (2048, _) => SectorFormat::User2048,
        (2336, _) if mode == TrackMode::Mode2 => SectorFormat::Mode2Body2336,
        (s, _) => {
            return Err(FormatError::Unsupported(format!(
                "MDS track {number}: {s}-byte sectors (track mode {:#04x}) are not read",
                b.mode
            )))
        }
    };
    Ok((mode, format))
}

/// Parses the MDS bytes; `path` names it (and locates the data file).
pub fn parse(
    data: &[u8],
    path: &Path,
    notes: &mut Vec<String>,
) -> Result<(DiscLayout, MdsExtra), FormatError> {
    let name = path.display().to_string();
    let r = Reader::new(data, &name);
    let mut h = r.clone();
    if h.bytes(16)? != SIGNATURE {
        return Err(r.err("not an MDS file (no MEDIA DESCRIPTOR signature)"));
    }
    let version = (h.u8()?, h.u8()?);
    if version.0 != 1 {
        return Err(FormatError::Unsupported(format!(
            "{name}: MDS version {}.{} (DAEMON Tools MDS v2 and MDX) is not publicly \
             documented and is not read",
            version.0, version.1
        )));
    }
    let media_type = h.u16le()?;
    let nsessions = h.u16le()?;
    if nsessions == 0 || nsessions > 99 {
        return Err(r.err(format!("{nsessions} sessions")));
    }
    let mut hr = r.at(0x40)?;
    if hr.u32le()? != 0 {
        notes.push("the MDS holds DVD disc structures; they are not used".into());
    }
    let mut hr = r.at(0x50)?;
    let session_off = hr.u32le()?;
    let dpm_off = hr.u32le()?;
    let mut layout = DiscLayout::default();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut disc_types = Vec::new();
    let mut leadouts = Vec::new();
    for s in 0..nsessions as u64 {
        let mut sr = r.at(session_off as u64 + s * SESSION_LEN as u64)?;
        let _start = sr.i32le()?;
        let end = sr.i32le()?;
        let number = sr.u16le()?;
        let nblocks = sr.u8()?;
        let _nleadin = sr.u8()?;
        let _first = sr.u16le()?;
        let _last = sr.u16le()?;
        sr.skip(4)?;
        let blocks_off = sr.u32le()?;
        if number as u64 != s + 1 {
            return Err(r.err(format!("session block {} has number {number}", s + 1)));
        }
        let mut br = r.at(blocks_off as u64)?;
        let mut leadout = None;
        let mut disc_type = None;
        for _ in 0..nblocks {
            let b = read_block(&mut br)?;
            let control = b.adr_ctl & 0x0F;
            match b.point {
                0xA0 => disc_type = DiscType::from_code(b.msf.1),
                0xA2 => {
                    leadout = Some(crate::layout::msf_to_lba(b.msf.0, b.msf.1, b.msf.2));
                }
                p @ 1..=99 => {
                    let (mode, format) = track_kind(&b, p)?;
                    let mut ir = r.at(b.index_off as u64)?;
                    let (idx0, idx1) = if b.index_off != 0 {
                        (ir.u32le()?, ir.u32le()?)
                    } else {
                        (0, 0)
                    };
                    if idx0 > 1_000_000 || idx1 > 10_000_000 {
                        return Err(r.err(format!("track {p}: index lengths out of range")));
                    }
                    let fname = if b.filename_off != 0 {
                        let mut fr = r.at(b.filename_off as u64)?;
                        let str_off = fr.u32le()?;
                        let wide = fr.u8()? == 1;
                        let s = r.at(str_off as u64)?;
                        let rest = &data[s.pos()..];
                        let rest = &rest[..rest.len().min(1024)];
                        if wide {
                            c_string_utf16le(rest)
                        } else {
                            c_string(rest)
                        }
                    } else {
                        "*.mdf".to_string()
                    };
                    let fpath = data_file(path, &fname);
                    let fi = match files.iter().position(|f| *f == fpath) {
                        Some(i) => i,
                        None => {
                            files.push(fpath);
                            files.len() - 1
                        }
                    };
                    let start = b.start as i64;
                    let mut t = Track::new(p, number as u8, mode, format);
                    t.flags = Flags::from_control(control);
                    t.first = start - idx0 as i64;
                    t.end = start + idx1 as i64;
                    t.indexes.push(Index {
                        number: 1,
                        lba: start,
                    });
                    layout.tracks.push(t);
                    // Remember the data block for the extents below.
                    layout.extents.push(Extent {
                        start,
                        sectors: idx1 as u64,
                        track: layout.tracks.len() - 1,
                        data: ExtentData::Stored {
                            file: fi,
                            offset: b.offset,
                        },
                    });
                }
                _ => {}
            }
        }
        disc_types.push(disc_type);
        leadouts.push(leadout.or(Some(end as i64)));
    }
    if layout.tracks.is_empty() {
        return Err(r.err("no tracks"));
    }
    // Tracks in order; fill lengths that the index blocks do not give.
    let mut order: Vec<usize> = (0..layout.tracks.len()).collect();
    order.sort_by_key(|&i| layout.tracks[i].number);
    let tracks: Vec<Track> = order.iter().map(|&i| layout.tracks[i].clone()).collect();
    let stored: Vec<Extent> = order.iter().map(|&i| layout.extents[i]).collect();
    layout.tracks = tracks;
    layout.extents.clear();
    let n = layout.tracks.len();
    for i in 0..n {
        let session = layout.tracks[i].session;
        let next_first = layout
            .tracks
            .get(i + 1)
            .filter(|t| t.session == session)
            .map(|t| t.first);
        let lead = leadouts[session as usize - 1];
        let t = &mut layout.tracks[i];
        if t.end <= t.start() {
            t.end = next_first.or(lead).unwrap_or(t.start());
        }
        if i == 0 && t.first < 0 {
            // Track 1's pregap before LBA 0 is not stored in an MDF.
            t.first = t.start().min(0);
        }
        if t.start() > t.first {
            t.indexes.insert(
                0,
                Index {
                    number: 0,
                    lba: t.first,
                },
            );
        }
    }
    // Extents: the pregap is stored right before the track start offset when the
    // previous track's data ends there; otherwise it is not stored.
    let mut prev_end: Option<(usize, u64)> = None;
    for (i, e) in stored.iter().enumerate() {
        let t = &layout.tracks[i];
        let size = t.format.size();
        let ExtentData::Stored { file, offset } = e.data else {
            unreachable!()
        };
        let start = t.start();
        let pregap = (start - t.first).max(0) as u64;
        let pg_bytes = pregap.saturating_mul(size);
        let pregap_stored = pregap > 0
            && offset >= pg_bytes
            && match prev_end {
                Some((f, end)) => f == file && end == offset - pg_bytes,
                None => offset == pg_bytes,
            };
        if pregap > 0 {
            if pregap_stored {
                layout.extents.push(Extent {
                    start: t.first,
                    sectors: pregap,
                    track: i,
                    data: ExtentData::Stored {
                        file,
                        offset: offset - pg_bytes,
                    },
                });
            } else {
                layout.extents.push(Extent {
                    start: t.first,
                    sectors: pregap,
                    track: i,
                    data: ExtentData::Unstored,
                });
            }
        }
        let len = (t.end - start).max(0) as u64;
        layout.extents.push(Extent {
            start,
            sectors: len,
            track: i,
            data: ExtentData::Stored { file, offset },
        });
        let t = &mut layout.tracks[i];
        if !pregap_stored {
            t.pregap_unstored = pregap as u32;
        }
        prev_end = Some((file, offset.saturating_add(len.saturating_mul(size))));
    }
    layout.files = files
        .iter()
        .map(|p| {
            let m = crate::fsio::regular_input(p)?;
            let n = p
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            Ok(ImageFile::binary(&n, p.clone(), m.len()))
        })
        .collect::<Result<_, FormatError>>()?;
    layout.rebuild_sessions(&[]);
    for (i, s) in layout.sessions.iter_mut().enumerate() {
        if let Some(Some(t)) = disc_types.get(i) {
            s.disc_type = *t;
        }
        if let Some(Some(l)) = leadouts.get(i) {
            if *l >= s.leadout {
                s.leadout = *l;
            }
        }
    }
    layout.validate().map_err(FormatError::Layout)?;
    let mut extra = MdsExtra {
        media_type,
        version,
        protection: None,
    };
    if dpm_off != 0 {
        let mut pr = r.at(dpm_off as u64)?;
        let bytes = data[pr.pos()..].to_vec();
        // The read-error list as documented: count at +14h, then LBAs.
        let mut lbas = Vec::new();
        if pr.skip(0x14).is_ok() {
            if let Ok(count) = pr.u32le() {
                for _ in 0..count.min(1_000_000) {
                    match pr.u32le() {
                        Ok(l) => lbas.push(l as i64),
                        Err(_) => break,
                    }
                }
            }
        }
        notes.push(format!(
            "the MDS records a read-error/DPM block of {} bytes; it is kept as evidence and \
             written to MDS output only with --keep-protection-data",
            bytes.len()
        ));
        extra.protection = Some(Protection {
            kind: "mds-read-errors-dpm".into(),
            offset: dpm_off as u64,
            len: bytes.len() as u64,
            bytes,
            read_error_lbas: lbas,
        });
    }
    Ok((layout, extra))
}

/// The file offset of `lba` in the planned output layout.
fn offset_of(l: &DiscLayout, lba: i64) -> u64 {
    match l.extent_at(lba) {
        Some(e) => match e.data {
            ExtentData::Stored { offset, .. } => {
                offset + (lba - e.start) as u64 * l.tracks[e.track].format.size()
            }
            ExtentData::Unstored => 0,
        },
        None => 0,
    }
}

fn put_msf(v: &mut Vec<u8>, lba: i64) {
    let (m, s, f) = lba_to_msf(lba).unwrap_or((0, 0, 0));
    v.extend_from_slice(&[m, s, f]);
}

/// The MDS bytes for `l`, a layout whose single file is the MDF, stored from
/// LBA 0 (track 1's pregap before LBA 0 implied). `protection` is appended as
/// the read-error block.
pub fn to_bytes(
    l: &DiscLayout,
    media_type: u16,
    protection: Option<&Protection>,
) -> Result<Vec<u8>, FormatError> {
    let nsess = l.sessions.len();
    let nblocks: usize = l
        .sessions
        .iter()
        .map(|s| 3 + s.last_track - s.first_track + 1)
        .sum();
    let blocks_at = HEADER_LEN + nsess * SESSION_LEN;
    let index_at = blocks_at + nblocks * BLOCK_LEN;
    let fname_at = index_at + nblocks * INDEX_LEN;
    let str_at = fname_at + FILENAME_LEN;
    let end = str_at + 6;
    let dpm_at = if protection.is_some() { end } else { 0 };

    let mut v = Vec::with_capacity(end);
    v.extend_from_slice(SIGNATURE);
    v.extend_from_slice(&[1, 3]);
    v.extend_from_slice(&media_type.to_le_bytes());
    v.extend_from_slice(&(nsess as u16).to_le_bytes());
    v.extend_from_slice(&[2, 0, 0, 0]);
    v.resize(0x50, 0);
    v.extend_from_slice(&(HEADER_LEN as u32).to_le_bytes());
    v.extend_from_slice(&(dpm_at as u32).to_le_bytes());
    // Sessions.
    let mut block_no = 0usize;
    for s in &l.sessions {
        let first = &l.tracks[s.first_track];
        let start = if s.number == 1 { -150 } else { first.first };
        v.extend_from_slice(&(start as i32).to_le_bytes());
        v.extend_from_slice(&(s.leadout as i32).to_le_bytes());
        v.extend_from_slice(&(s.number as u16).to_le_bytes());
        let n = s.last_track - s.first_track + 1;
        v.push((3 + n) as u8);
        v.push(3);
        v.extend_from_slice(&(first.number as u16).to_le_bytes());
        v.extend_from_slice(&(l.tracks[s.last_track].number as u16).to_le_bytes());
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(&((blocks_at + block_no * BLOCK_LEN) as u32).to_le_bytes());
        block_no += 3 + n;
    }
    // Data blocks.
    let mut block_no = 0usize;
    for s in &l.sessions {
        let first = &l.tracks[s.first_track];
        let last = &l.tracks[s.last_track];
        for (point, t, msf) in [
            (0xA0u8, first, (first.number, s.disc_type.code(), 0)),
            (0xA1, last, (last.number, 0, 0)),
            (0xA2, last, lba_to_msf(s.leadout).unwrap_or((0, 0, 0))),
        ] {
            v.extend_from_slice(&[0, 0, 0x10 | t.flags.control(t.mode), 0, point, 0, 0, 0, 0]);
            v.extend_from_slice(&[msf.0, msf.1, msf.2]);
            v.resize(v.len() + BLOCK_LEN - 12, 0);
            block_no += 1;
        }
        for (i, t) in l.tracks[s.first_track..=s.last_track].iter().enumerate() {
            let ti = s.first_track + i;
            let mode = match t.mode {
                TrackMode::Audio => 0xA9,
                TrackMode::Mode1 => 0xAA,
                TrackMode::Mode2 => 0xAB,
            };
            let sub = t.format == SectorFormat::Raw2448Sub;
            v.extend_from_slice(&[
                mode,
                if sub { 8 } else { 0 },
                0x10 | t.flags.control(t.mode),
                0,
                t.number,
                0,
                0,
                0,
                0,
            ]);
            put_msf(&mut v, t.start());
            v.extend_from_slice(&((index_at + block_no * INDEX_LEN) as u32).to_le_bytes());
            v.extend_from_slice(&(t.format.size() as u16).to_le_bytes());
            v.push(2);
            v.resize(v.len() + 0x11, 0);
            v.extend_from_slice(&(t.start() as i32).to_le_bytes());
            v.extend_from_slice(&offset_of(l, t.start()).to_le_bytes());
            v.extend_from_slice(&1u32.to_le_bytes());
            v.extend_from_slice(&(fname_at as u32).to_le_bytes());
            v.resize(v.len() + 0x18, 0);
            block_no += 1;
            let _ = ti;
        }
    }
    // Index blocks: zero for the lead-in points, index 00/01 lengths for tracks.
    for s in &l.sessions {
        v.resize(v.len() + 3 * INDEX_LEN, 0);
        for t in &l.tracks[s.first_track..=s.last_track] {
            let mut pregap = (t.start() - t.first) as u32;
            if t.number == l.tracks[0].number {
                pregap += 150;
            }
            v.extend_from_slice(&pregap.to_le_bytes());
            v.extend_from_slice(&((t.end - t.start()) as u32).to_le_bytes());
        }
    }
    v.extend_from_slice(&(str_at as u32).to_le_bytes());
    v.push(0);
    v.resize(v.len() + 11, 0);
    v.extend_from_slice(b"*.mdf\0");
    debug_assert_eq!(v.len(), end);
    if let Some(p) = protection {
        let mut b = p.bytes.clone();
        // A pointer inside the block that points into the block itself moves with it.
        if b.len() >= 8 {
            let inner = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as u64;
            if inner > p.offset && inner < p.offset + p.len {
                let moved = inner - p.offset + dpm_at as u64;
                b[4..8].copy_from_slice(&(moved as u32).to_le_bytes());
            }
        }
        v.extend_from_slice(&b);
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_track_layout(sub: bool) -> DiscLayout {
        let f = if sub {
            SectorFormat::Raw2448Sub
        } else {
            SectorFormat::Raw2352
        };
        let mut t1 = Track::new(1, 1, TrackMode::Mode1, f);
        t1.indexes.push(Index { number: 1, lba: 0 });
        t1.end = 100;
        let mut t2 = Track::new(2, 1, TrackMode::Audio, f);
        t2.first = 100;
        t2.indexes.push(Index {
            number: 0,
            lba: 100,
        });
        t2.indexes.push(Index {
            number: 1,
            lba: 250,
        });
        t2.end = 400;
        let size = f.size();
        let mut l = DiscLayout {
            tracks: vec![t1, t2],
            files: vec![ImageFile::binary(
                "x.mdf",
                PathBuf::from("/nonexistent/x.mdf"),
                400 * size,
            )],
            extents: vec![
                Extent {
                    start: 0,
                    sectors: 100,
                    track: 0,
                    data: ExtentData::Stored { file: 0, offset: 0 },
                },
                Extent {
                    start: 100,
                    sectors: 300,
                    track: 1,
                    data: ExtentData::Stored {
                        file: 0,
                        offset: 100 * size,
                    },
                },
            ],
            ..DiscLayout::default()
        };
        l.rebuild_sessions(&[]);
        l.validate().unwrap();
        l
    }

    #[test]
    fn written_mds_parses_back() {
        for sub in [false, true] {
            let l = two_track_layout(sub);
            let bytes = to_bytes(&l, media::CD_ROM, None).unwrap();
            let dir = std::env::temp_dir().join(format!("ds-mds-{}-{sub}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let mds = dir.join("x.mds");
            std::fs::write(&mds, &bytes).unwrap();
            std::fs::write(
                dir.join("x.mdf"),
                vec![0u8; (400 * l.tracks[0].format.size()) as usize],
            )
            .unwrap();
            let (back, extra) = parse(&bytes, &mds, &mut Vec::new()).unwrap();
            assert_eq!(extra.version, (1, 3));
            assert_eq!(back.tracks.len(), 2);
            assert_eq!(back.tracks[1].first, 100);
            assert_eq!(back.tracks[1].start(), 250);
            assert_eq!(back.tracks[1].end, 400);
            assert_eq!(back.tracks[1].pregap_unstored, 0);
            assert_eq!(back.tracks[0].format, l.tracks[0].format);
            assert_eq!(
                back.extents,
                l.extents
                    .iter()
                    .flat_map(|e| {
                        if e.track == 1 {
                            let size = l.tracks[1].format.size();
                            vec![
                                Extent {
                                    start: 100,
                                    sectors: 150,
                                    track: 1,
                                    data: ExtentData::Stored {
                                        file: 0,
                                        offset: 100 * size,
                                    },
                                },
                                Extent {
                                    start: 250,
                                    sectors: 150,
                                    track: 1,
                                    data: ExtentData::Stored {
                                        file: 0,
                                        offset: 250 * size,
                                    },
                                },
                            ]
                        } else {
                            vec![*e]
                        }
                    })
                    .collect::<Vec<_>>()
            );
            assert_eq!(back.leadout(), 400);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn hostile_mds_never_panics() {
        let l = two_track_layout(false);
        let good = to_bytes(&l, media::CD_ROM, None).unwrap();
        let dir = std::env::temp_dir().join(format!("ds-mds-fuzz-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.mdf"), vec![0u8; 400 * 2352]).unwrap();
        let p = &dir.join("x.mds");
        let mut parsed = 0;
        let mut seed = 0x1234_5678u32;
        for round in 0..4000 {
            let mut b = good.clone();
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            match round % 3 {
                0 => b.truncate(seed as usize % good.len()),
                1 => {
                    for k in 0..4 {
                        let i = (seed as usize).wrapping_mul(k + 7) % b.len();
                        b[i] ^= (seed >> (k * 8)) as u8 | 1;
                    }
                }
                _ => {
                    let i = 16 + seed as usize % (b.len() - 20);
                    b[i..i + 4].copy_from_slice(&(seed | 0x8000_0000).to_le_bytes());
                }
            }
            parsed += usize::from(parse(&b, p, &mut Vec::new()).is_ok());
        }
        // Some mutations leave a valid descriptor: the fuzz reaches the layout code.
        assert!(parsed > 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
