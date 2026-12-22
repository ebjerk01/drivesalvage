// SPDX-License-Identifier: GPL-3.0-or-later
//! Nero images (`.nrg`): sector data from the start of the file, then a chain of
//! big-endian chunks, found through a footer at the end of the file.
//!
//! - Footer: `NERO` + 32-bit offset of the first chunk (version 1, last 8 bytes)
//!   or `NER5` + 64-bit offset (version 2, last 12 bytes).
//! - Disc-at-once images: per session a `CUES`/`CUEX` chunk (one entry per track
//!   index: ADR/Control, track, index, position) and a `DAOI`/`DAOX` chunk
//!   (catalog number, disc type, and per track the ISRC, sector size, mode and
//!   the file offsets of its pregap, its index 01 and its end).
//! - Track-at-once images: `TINF`/`ETNF`/`ETN2` (file offset, length, mode and,
//!   in the extended chunks, the start LBA of each track), `SINF` (tracks per
//!   session).
//! - `CDTX` (CD-TEXT packs), `MTYP`, `AFNM`, `VOLM`, `RELO`, `TOCT`, `END!`.
//!
//! Writing: version 2 (`NER5`), one session, disc-at-once (`CUEX`, `DAOX`,
//! `END!`), every track as raw 2352-byte sectors (mode 07h audio, 06h Mode 2,
//! 05h Mode 1), or 2448 with subchannel (10h, 11h, 0Fh).
//!
//! # Provenance
//!
//! Chunk and field layout from the public "CDROM Disk Images NRG (Nero)" section
//! of Martin Korth's psx-spx documentation (problemkaputt.de/psx-spx.htm), which
//! also lists the track mode values. The audio byte order and the meaning of the
//! three DAO offsets were checked by loading NRG files written by this module into
//! CDEmu (as a black box) and comparing its TOC and sectors. No code of Nero,
//! libMirage or any other tool was read.

use std::path::Path;

use crate::bytes::Reader;
use crate::error::FormatError;
use crate::layout::{
    DiscLayout, DiscType, Extent, ExtentData, Flags, ImageFile, Index, SectorFormat, Track,
    TrackMode,
};
use crate::msf::from_bcd;

/// Most chunks followed.
const MAX_CHUNKS: usize = 4096;
/// Largest chunk read.
const MAX_CHUNK: u64 = 4 << 20;

/// Track storage from a Nero mode byte (and the sector size, when the mode is not
/// known).
fn kind(mode: u8, size: u32, control: u8) -> Option<(TrackMode, SectorFormat)> {
    Some(match (mode, size) {
        (0x00, _) => (TrackMode::Mode1, SectorFormat::User2048),
        (0x02, _) => (TrackMode::Mode2, SectorFormat::User2048),
        (0x03, _) => (TrackMode::Mode2, SectorFormat::Mode2Body2336),
        (0x05, _) => (TrackMode::Mode1, SectorFormat::Raw2352),
        (0x06, _) => (TrackMode::Mode2, SectorFormat::Raw2352),
        (0x07, _) => (TrackMode::Audio, SectorFormat::Raw2352),
        (0x0F, _) => (TrackMode::Mode1, SectorFormat::Raw2448Sub),
        (0x10, _) => (TrackMode::Audio, SectorFormat::Raw2448Sub),
        (0x11, _) => (TrackMode::Mode2, SectorFormat::Raw2448Sub),
        (_, 2048) => (TrackMode::Mode1, SectorFormat::User2048),
        (_, 2336) => (TrackMode::Mode2, SectorFormat::Mode2Body2336),
        (_, 2352) if control & 0x04 == 0 => (TrackMode::Audio, SectorFormat::Raw2352),
        (_, 2352) => (TrackMode::Mode1, SectorFormat::Raw2352),
        (_, 2448) if control & 0x04 == 0 => (TrackMode::Audio, SectorFormat::Raw2448Sub),
        (_, 2448) => (TrackMode::Mode1, SectorFormat::Raw2448Sub),
        _ => return None,
    })
}

/// The Nero mode byte for writing a track.
fn mode_byte(mode: TrackMode, sub: bool) -> u8 {
    match (mode, sub) {
        (TrackMode::Audio, false) => 0x07,
        (TrackMode::Mode1, false) => 0x05,
        (TrackMode::Mode2, false) => 0x06,
        (TrackMode::Audio, true) => 0x10,
        (TrackMode::Mode1, true) => 0x0F,
        (TrackMode::Mode2, true) => 0x11,
    }
}

#[derive(Debug, Clone)]
struct CueEntry {
    control: u8,
    track: u8,
    index: u8,
    lba: i64,
}

#[derive(Debug, Clone)]
struct DaoTrack {
    isrc: Option<String>,
    size: u32,
    mode: u8,
    off_pregap: u64,
    off_start: u64,
    off_end: u64,
}

#[derive(Debug, Clone, Default)]
struct Dao {
    catalog: Option<String>,
    disc_type: u8,
    first: u8,
    tracks: Vec<DaoTrack>,
}

#[derive(Debug, Clone)]
struct TaoTrack {
    offset: u64,
    length: u64,
    mode: u8,
    lba: Option<i64>,
}

fn text_field(b: &[u8]) -> Option<String> {
    let s = crate::bytes::c_string(b);
    let s = s.trim().to_string();
    (!s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric())).then_some(s)
}

fn parse_cues(r: &mut Reader, len: usize, extended: bool) -> Result<Vec<CueEntry>, FormatError> {
    let mut v = Vec::new();
    for _ in 0..len / 8 {
        let adr_ctl = r.u8()?;
        let track = r.u8()?;
        let index = r.u8()?;
        r.u8()?;
        let lba = if extended {
            r.i32be()? as i64
        } else {
            r.u8()?;
            let (m, s, f) = (r.u8()?, r.u8()?, r.u8()?);
            let (m, s, f) = (
                from_bcd(m).unwrap_or(0),
                from_bcd(s).unwrap_or(0),
                from_bcd(f).unwrap_or(0),
            );
            crate::layout::msf_to_lba(m, s, f)
        };
        let track = if track == 0xAA {
            0xAA
        } else {
            from_bcd(track).unwrap_or(track)
        };
        v.push(CueEntry {
            control: adr_ctl >> 4,
            track,
            index: from_bcd(index).unwrap_or(index),
            lba,
        });
    }
    Ok(v)
}

fn parse_dao(r: &mut Reader, len: usize, extended: bool) -> Result<Dao, FormatError> {
    let start = r.pos();
    let _size = r.u32be()?;
    let catalog = text_field(r.bytes(13)?);
    r.u8()?;
    let disc_type = r.u8()?;
    r.u8()?;
    let first = r.u8()?;
    let _last = r.u8()?;
    let per = if extended {
        12 + 2 + 1 + 3 + 24
    } else {
        12 + 2 + 1 + 3 + 12
    };
    let mut tracks = Vec::new();
    while r.pos() + per <= start + len {
        let isrc = text_field(r.bytes(12)?);
        let size = r.u16be()? as u32;
        let mode = r.u8()?;
        r.skip(3)?;
        let mut off = || -> Result<u64, FormatError> {
            if extended {
                r.u64be()
            } else {
                Ok(r.u32be()? as u64)
            }
        };
        let (off_pregap, off_start, off_end) = (off()?, off()?, off()?);
        tracks.push(DaoTrack {
            isrc,
            size,
            mode,
            off_pregap,
            off_start,
            off_end,
        });
    }
    Ok(Dao {
        catalog,
        disc_type,
        first,
        tracks,
    })
}

/// The Nero version of a file from its last 12 bytes: the first chunk's offset
/// and whether it is version 2.
fn footer(tail: &[u8], file_len: u64) -> Option<(u64, bool)> {
    if tail.len() >= 12 && &tail[tail.len() - 12..tail.len() - 8] == b"NER5" {
        let o = u64::from_be_bytes(tail[tail.len() - 8..].try_into().ok()?);
        return (o < file_len).then_some((o, true));
    }
    if tail.len() >= 8 && &tail[tail.len() - 8..tail.len() - 4] == b"NERO" {
        let o = u32::from_be_bytes(tail[tail.len() - 4..].try_into().ok()?) as u64;
        return (o < file_len).then_some((o, false));
    }
    None
}

/// Whether the file ends with a Nero footer.
pub fn detect(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(len) = f.seek(SeekFrom::End(0)) else {
        return false;
    };
    let n = len.min(12);
    let mut tail = vec![0u8; n as usize];
    f.seek(SeekFrom::End(-(n as i64))).is_ok()
        && f.read_exact(&mut tail).is_ok()
        && footer(&tail, len).is_some()
}

/// Reads the chunk area of `path` (`file_len` bytes) and builds the layout.
pub fn open(path: &Path, notes: &mut Vec<String>) -> Result<DiscLayout, FormatError> {
    use std::io::{Read, Seek, SeekFrom};
    let m = crate::fsio::regular_input(path)?;
    let len = m.len();
    let name = path.display().to_string();
    let mut f = std::fs::File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
    let n = len.min(12);
    let mut tail = vec![0u8; n as usize];
    f.seek(SeekFrom::End(-(n as i64)))
        .and_then(|_| f.read_exact(&mut tail))
        .map_err(|e| FormatError::io("cannot read", path, e))?;
    let (chunk_at, v2) = footer(&tail, len).ok_or_else(|| FormatError::Parse {
        file: name.clone(),
        line: 0,
        message: "no NERO/NER5 footer: not a Nero image".into(),
    })?;
    let area_len = len - chunk_at;
    if area_len > MAX_CHUNK * 16 {
        return Err(FormatError::Refused(format!(
            "{name}: the chunk area is {area_len} bytes, more than is plausible"
        )));
    }
    let mut area = vec![0u8; area_len as usize];
    f.seek(SeekFrom::Start(chunk_at))
        .and_then(|_| f.read_exact(&mut area))
        .map_err(|e| FormatError::io("cannot read", path, e))?;
    let layout = parse_chunks(&area, &name, len, chunk_at, v2, path, notes)?;
    Ok(layout)
}

fn parse_chunks(
    area: &[u8],
    name: &str,
    file_len: u64,
    data_end: u64,
    v2: bool,
    path: &Path,
    notes: &mut Vec<String>,
) -> Result<DiscLayout, FormatError> {
    let mut r = Reader::new(area, name);
    let mut cues: Vec<Vec<CueEntry>> = Vec::new();
    let mut daos: Vec<Dao> = Vec::new();
    let mut tao: Vec<TaoTrack> = Vec::new();
    let mut sinf: Vec<u32> = Vec::new();
    let mut cdtext: Vec<Vec<u8>> = Vec::new();
    let mut toct_type = None;
    for _ in 0..MAX_CHUNKS {
        if r.pos() + 8 > r.len() {
            break;
        }
        let id: [u8; 4] = r.bytes(4)?.try_into().unwrap_or([0; 4]);
        let size = r.u32be()? as usize;
        if &id == b"END!" {
            break;
        }
        if size as u64 > MAX_CHUNK {
            return Err(r.err(format!(
                "chunk {} of {size} bytes is too large",
                String::from_utf8_lossy(&id)
            )));
        }
        let body = r.bytes(size)?;
        let mut b = Reader::new(body, name);
        match &id {
            b"CUES" | b"CUEX" => cues.push(parse_cues(&mut b, size, &id == b"CUEX")?),
            b"DAOI" | b"DAOX" => daos.push(parse_dao(&mut b, size, &id == b"DAOX")?),
            b"TINF" | b"ETNF" | b"ETN2" => {
                let (per, wide, lba) = match &id {
                    b"TINF" => (12, false, false),
                    b"ETNF" => (20, false, true),
                    _ => (32, true, true),
                };
                for _ in 0..size / per {
                    let (offset, length) = if wide {
                        (b.u64be()?, b.u64be()?)
                    } else {
                        (b.u32be()? as u64, b.u32be()? as u64)
                    };
                    b.skip(3)?;
                    let mode = b.u8()?;
                    let start = if lba {
                        let s = b.u32be()? as i64;
                        b.skip(4)?;
                        Some(s)
                    } else {
                        None
                    };
                    tao.push(TaoTrack {
                        offset,
                        length,
                        mode,
                        lba: start,
                    });
                }
            }
            b"SINF" => sinf.push(b.u32be()?),
            b"CDTX" => {
                for p in body.as_chunks::<18>().0 {
                    cdtext.push(p.to_vec());
                }
            }
            b"TOCT" => toct_type = Some(b.u8()?),
            b"MTYP" | b"AFNM" | b"VOLM" | b"RELO" => {}
            other => notes.push(format!(
                "unknown Nero chunk {} skipped",
                String::from_utf8_lossy(other)
            )),
        }
    }
    let _ = v2;
    let fname = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mut layout = DiscLayout {
        files: vec![ImageFile::binary(&fname, path.to_path_buf(), data_end)],
        cdtext_packs: cdtext,
        ..DiscLayout::default()
    };
    let mut disc_types: Vec<u8> = Vec::new();
    if !daos.is_empty() {
        if cues.len() != daos.len() {
            return Err(FormatError::Parse {
                file: name.into(),
                line: 0,
                message: format!("{} cue chunks for {} DAO chunks", cues.len(), daos.len()),
            });
        }
        for (si, (cue, dao)) in cues.iter().zip(&daos).enumerate() {
            if si == 0 {
                layout.catalog = dao.catalog.clone();
            }
            disc_types.push(dao.disc_type);
            for (k, d) in dao.tracks.iter().enumerate() {
                let number = dao.first.saturating_add(k as u8);
                let entries: Vec<&CueEntry> = cue.iter().filter(|e| e.track == number).collect();
                let control = entries.first().map_or(0, |e| e.control);
                let (mode, format) = kind(d.mode, d.size, control).ok_or_else(|| {
                    FormatError::Unsupported(format!(
                        "{name}: track {number} mode {:#04x} with {}-byte sectors",
                        d.mode, d.size
                    ))
                })?;
                let size = format.size();
                let start = entries
                    .iter()
                    .find(|e| e.index == 1)
                    .map(|e| e.lba)
                    .ok_or_else(|| FormatError::Parse {
                        file: name.into(),
                        line: 0,
                        message: format!("track {number} has no index 01 in the cue chunk"),
                    })?;
                if d.off_start < d.off_pregap || d.off_end < d.off_start {
                    return Err(FormatError::Parse {
                        file: name.into(),
                        line: 0,
                        message: format!("track {number}: file offsets out of order"),
                    });
                }
                let mut stored_pregap = (d.off_start - d.off_pregap) / size;
                let mut off_pregap = d.off_pregap;
                let length = (d.off_end - d.off_start) / size;
                if stored_pregap > 1_000_000 || length > 10_000_000 || start.abs() > 10_000_000 {
                    return Err(FormatError::Parse {
                        file: name.into(),
                        line: 0,
                        message: format!("track {number}: sizes out of range"),
                    });
                }
                // Sectors stored before LBA 0 (track 1's pregap, from 00:00:00)
                // are not addressable: skip them.
                let before0 =
                    ((stored_pregap as i64).saturating_sub(start).max(0) as u64).min(stored_pregap);
                if before0 > 0 {
                    stored_pregap -= before0;
                    off_pregap += before0 * size;
                }
                if before0 > 0 && !(start == 0 && before0 == 150) {
                    notes.push(format!(
                        "track {number}: {before0} stored sector(s) before LBA 0 (the pregap \
                         from 00:00:00) are skipped"
                    ));
                }
                let mut first = entries
                    .iter()
                    .find(|e| e.index == 0)
                    .map_or(start, |e| e.lba.min(start));
                if first < 0 {
                    // Track 1's pregap before LBA 0 is never stored.
                    first = 0.min(start);
                }
                first = first.min(start - stored_pregap as i64);
                let mut t = Track::new(number, si as u8 + 1, mode, format);
                t.flags = Flags::from_control(control);
                t.isrc = d.isrc.clone();
                t.first = first;
                t.end = start + length as i64;
                if start > first {
                    t.indexes.push(Index {
                        number: 0,
                        lba: first,
                    });
                }
                for e in &entries {
                    if e.index >= 1 && e.lba >= start && e.lba < t.end {
                        if t.indexes.last().is_some_and(|x| x.number >= e.index) {
                            continue;
                        }
                        t.indexes.push(Index {
                            number: e.index,
                            lba: e.lba,
                        });
                    }
                }
                let ti = layout.tracks.len();
                let unstored = (start - first) as u64 - stored_pregap;
                t.pregap_unstored = unstored as u32;
                if unstored > 0 {
                    layout.extents.push(Extent {
                        start: first,
                        sectors: unstored,
                        track: ti,
                        data: ExtentData::Unstored,
                    });
                }
                layout.extents.push(Extent {
                    start: start - stored_pregap as i64,
                    sectors: stored_pregap + length,
                    track: ti,
                    data: ExtentData::Stored {
                        file: 0,
                        offset: off_pregap,
                    },
                });
                layout.tracks.push(t);
            }
        }
    } else if !tao.is_empty() {
        notes.push("track-at-once Nero image: no index or pregap information".into());
        let mut counts = sinf.clone();
        if counts.iter().map(|&c| c as usize).sum::<usize>() != tao.len() {
            counts = vec![tao.len() as u32];
        }
        let mut session = 1u8;
        let mut left = counts.first().copied().unwrap_or(0);
        let mut cursor = 0i64;
        for (k, t) in tao.iter().enumerate() {
            while left == 0 && (session as usize) < counts.len() {
                session += 1;
                left = counts[session as usize - 1];
            }
            left = left.saturating_sub(1);
            let (mode, format) = kind(t.mode, 0, 0x04).ok_or_else(|| {
                FormatError::Unsupported(format!("{name}: track mode {:#04x}", t.mode))
            })?;
            let n = t.length / format.size();
            let start = t.lba.unwrap_or(cursor);
            if n > 10_000_000 || start > 10_000_000 {
                return Err(FormatError::Parse {
                    file: name.into(),
                    line: 0,
                    message: format!("track {}: sizes out of range", k + 1),
                });
            }
            let mut tr = Track::new(k as u8 + 1, session, mode, format);
            tr.first = start;
            tr.end = start + n as i64;
            tr.indexes.push(Index {
                number: 1,
                lba: start,
            });
            layout.extents.push(Extent {
                start,
                sectors: n,
                track: k,
                data: ExtentData::Stored {
                    file: 0,
                    offset: t.offset,
                },
            });
            layout.tracks.push(tr);
            cursor = start + n as i64;
        }
        if let Some(t) = toct_type {
            disc_types = vec![t; counts.len()];
        }
    } else {
        return Err(FormatError::Parse {
            file: name.into(),
            line: 0,
            message: "no DAO or track chunk: no tracks".into(),
        });
    }
    if layout.tracks.is_empty() || layout.tracks.len() > 99 {
        return Err(FormatError::Layout(format!(
            "{} tracks",
            layout.tracks.len()
        )));
    }
    layout.rebuild_sessions(&[]);
    for (s, t) in layout.sessions.iter_mut().zip(&disc_types) {
        if let Some(d) = DiscType::from_code(*t) {
            s.disc_type = d;
        }
    }
    let _ = file_len;
    layout.validate().map_err(FormatError::Layout)?;
    Ok(layout)
}

/// The chunk area (from the first chunk to the footer) of a disc-at-once NRG for
/// `l`, whose single file holds its sectors; `data_len` is that file's size and
/// `lead` the sectors of track 1's pregap stored before its LBA 0.
pub fn chunks(l: &DiscLayout, data_len: u64, lead: u64) -> Result<Vec<u8>, FormatError> {
    if l.sessions.len() != 1 {
        return Err(FormatError::NotRepresentable(
            "NRG output is written for single-session discs only".into(),
        ));
    }
    let bcd = |v: u8| crate::msf::bcd(v as u32);
    let mut cue = Vec::new();
    let entry = |cue: &mut Vec<u8>, ctl: u8, track: u8, index: u8, lba: i64| {
        cue.extend_from_slice(&[(ctl << 4) | 1, track, index, 0]);
        cue.extend_from_slice(&(lba as i32).to_be_bytes());
    };
    let first = &l.tracks[0];
    entry(&mut cue, first.flags.control(first.mode), 0, 0, -150);
    for t in &l.tracks {
        let ctl = t.flags.control(t.mode);
        let pre = if t.number == first.number {
            -150
        } else {
            t.first
        };
        // Every track gets an index 00 entry, also of length zero (CDEmu
        // misplaces a track without one).
        entry(&mut cue, ctl, bcd(t.number), 0, pre.min(t.start()));
        for ix in t.indexes.iter().filter(|i| i.number >= 1) {
            entry(&mut cue, ctl, bcd(t.number), bcd(ix.number), ix.lba);
        }
    }
    let last = l.tracks.last().expect("tracks");
    entry(
        &mut cue,
        last.flags.control(last.mode),
        0xAA,
        1,
        l.leadout(),
    );

    let mut dao = Vec::new();
    let mut cat = [0u8; 13];
    if let Some(c) = &l.catalog {
        for (d, s) in cat.iter_mut().zip(c.bytes()) {
            *d = s;
        }
    }
    dao.extend_from_slice(&cat);
    dao.push(0);
    dao.push(l.sessions[0].disc_type.code());
    dao.push(1);
    dao.push(first.number);
    dao.push(last.number);
    for t in &l.tracks {
        let mut isrc = [0u8; 12];
        if let Some(i) = &t.isrc {
            for (d, s) in isrc.iter_mut().zip(i.bytes()) {
                *d = s;
            }
        }
        dao.extend_from_slice(&isrc);
        let sub = t.format == SectorFormat::Raw2448Sub;
        dao.extend_from_slice(&(t.format.size() as u16).to_be_bytes());
        dao.push(mode_byte(t.mode, sub));
        dao.extend_from_slice(&[0, 0, 1]);
        let off = |lba: i64| -> u64 {
            l.extent_at(lba)
                .and_then(|e| match e.data {
                    ExtentData::Stored { offset, .. } => {
                        Some(offset + (lba - e.start) as u64 * t.format.size())
                    }
                    ExtentData::Unstored => None,
                })
                .unwrap_or(0)
        };
        let start = off(t.start());
        let pregap = if t.number == first.number {
            off(0).saturating_sub(lead * t.format.size())
        } else {
            off(t.first.max(0))
        };
        let end = start + (t.end - t.start()) as u64 * t.format.size();
        for o in [pregap, start, end] {
            dao.extend_from_slice(&o.to_be_bytes());
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"CUEX");
    out.extend_from_slice(&(cue.len() as u32).to_be_bytes());
    out.extend_from_slice(&cue);
    out.extend_from_slice(b"DAOX");
    let dao_len = dao.len() as u32 + 4;
    out.extend_from_slice(&dao_len.to_be_bytes());
    out.extend_from_slice(&dao_len.to_be_bytes());
    out.extend_from_slice(&dao);
    if !l.cdtext_packs.is_empty() {
        let packs: Vec<u8> = l
            .cdtext_packs
            .iter()
            .filter(|p| p.len() == 18)
            .flatten()
            .copied()
            .collect();
        out.extend_from_slice(b"CDTX");
        out.extend_from_slice(&(packs.len() as u32).to_be_bytes());
        out.extend_from_slice(&packs);
    }
    out.extend_from_slice(b"END!");
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(b"NER5");
    out.extend_from_slice(&data_len.to_be_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> DiscLayout {
        let mut t1 = Track::new(1, 1, TrackMode::Mode1, SectorFormat::Raw2352);
        t1.indexes.push(Index { number: 1, lba: 0 });
        t1.end = 50;
        let mut t2 = Track::new(2, 1, TrackMode::Audio, SectorFormat::Raw2352);
        t2.first = 50;
        t2.indexes = vec![Index { number: 0, lba: 50 }, Index { number: 1, lba: 60 }];
        t2.end = 90;
        t2.isrc = Some("USXYZ9912345".into());
        let mut l = DiscLayout {
            tracks: vec![t1, t2],
            catalog: Some("1234567890123".into()),
            files: vec![ImageFile::binary("x.nrg", "x.nrg".into(), 90 * 2352)],
            extents: vec![
                Extent {
                    start: 0,
                    sectors: 50,
                    track: 0,
                    data: ExtentData::Stored { file: 0, offset: 0 },
                },
                Extent {
                    start: 50,
                    sectors: 40,
                    track: 1,
                    data: ExtentData::Stored {
                        file: 0,
                        offset: 50 * 2352,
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
    fn chunks_parse_back() {
        let l = layout();
        let data_len = 90 * 2352;
        let c = chunks(&l, data_len, 0).unwrap();
        let foot = &c[c.len() - 12..];
        assert_eq!(
            footer(foot, data_len + c.len() as u64),
            Some((data_len, true))
        );
        let back = parse_chunks(
            &c,
            "x",
            data_len + c.len() as u64,
            data_len,
            true,
            Path::new("x.nrg"),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(back.tracks.len(), 2);
        assert_eq!(back.catalog.as_deref(), Some("1234567890123"));
        assert_eq!(back.tracks[1].isrc.as_deref(), Some("USXYZ9912345"));
        assert_eq!(back.tracks[1].first, 50);
        assert_eq!(back.tracks[1].start(), 60);
        assert_eq!(back.tracks[1].pregap_unstored, 0);
        assert_eq!(back.tracks[1].mode, TrackMode::Audio);
        assert_eq!(back.extents, l.extents);
        assert_eq!(back.tracks[0].first, 0);
    }

    #[test]
    fn hostile_chunks_never_panic() {
        let l = layout();
        let data_len = 90 * 2352;
        let good = chunks(&l, data_len, 0).unwrap();
        let mut seed = 0x9E37_79B9u32;
        for round in 0..4000 {
            let mut b = good.clone();
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            match round % 3 {
                0 => b.truncate(seed as usize % b.len()),
                1 => {
                    let i = seed as usize % b.len();
                    b[i] ^= (seed >> 8) as u8 | 1;
                }
                _ => {
                    let i = seed as usize % (b.len() - 4);
                    b[i..i + 4].copy_from_slice(&seed.to_be_bytes());
                }
            }
            let _ = parse_chunks(
                &b,
                "x",
                data_len + b.len() as u64,
                data_len,
                true,
                Path::new("x.nrg"),
                &mut Vec::new(),
            );
            let _ = footer(&b, data_len + b.len() as u64);
        }
    }
}
