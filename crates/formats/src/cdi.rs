// SPDX-License-Identifier: GPL-3.0-or-later
//! DiscJuggler images (`.cdi`), read only.
//!
//! The file holds the sectors of every track from 00:00:00 (track 1's pregap
//! included), then a footer: the number of sessions, per session a 15-byte
//! session block and a block per track, an empty session block, a disc info
//! block, and the footer size in the last 4 bytes. Each track block names the
//! track's mode, session, start address, length, index lengths, sector layout
//! (2048, 2336, 2352, 2352 + 16 bytes of P-Q, 2352 + 96 bytes of raw P-W),
//! control bits and ISRC; the disc info block the EAN-13 catalog number and
//! lead-in CD-TEXT.
//!
//! Only the layout the public documentation describes is read; track blocks that
//! carry CD-TEXT (whose layout is not documented) are refused with a message.
//! Track 1's pregap before LBA 0 is stored in the file but not used.
//!
//! # Provenance
//!
//! The "CDROM Disk Images CDI (DiscJuggler)" section of Martin Korth's psx-spx
//! documentation (problemkaputt.de/psx-spx.htm), and the P-Q subchannel layout from
//! its "CDROM Subchannel Images" section. Where the start address counts from
//! (00:00:00, the start of the pregap) is inferred from the documentation's own
//! example values. No code of DiscJuggler, libMirage or any other tool was read.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::bytes::Reader;
use crate::error::FormatError;
use crate::layout::{
    DiscLayout, DiscType, Extent, ExtentData, Flags, ImageFile, Index, SectorFormat, Track,
    TrackMode,
};

/// Largest footer read.
const MAX_FOOTER: u64 = 4 << 20;

struct CdiTrack {
    mode: u8,
    session: u32,
    start: u32,
    length: u32,
    indexes: Vec<u32>,
    read_mode: u32,
    control: u32,
    isrc: Option<String>,
    session_type: u8,
}

/// The track/disc header (30h + filename bytes).
fn header(r: &mut Reader) -> Result<(), FormatError> {
    r.skip(15)?;
    let _total = r.u8()?;
    let f = r.u8()? as usize;
    r.skip(f)?;
    r.skip(11 + 1 + 10 + 1 + 4 + 2)?;
    let _medium = r.u16le()?;
    Ok(())
}

fn track(r: &mut Reader) -> Result<CdiTrack, FormatError> {
    header(r)?;
    let nidx = r.u16le()? as usize;
    if nidx > 99 {
        return Err(r.err(format!("{nidx} indexes in a track")));
    }
    let mut indexes = Vec::with_capacity(nidx);
    for _ in 0..nidx {
        indexes.push(r.u32le()?);
    }
    let ncdtext = r.u32le()?;
    if ncdtext != 0 {
        return Err(FormatError::Unsupported(
            "CDI tracks with CD-TEXT blocks (layout not publicly documented)".into(),
        ));
    }
    r.skip(2)?;
    let mode = r.u8()?;
    r.skip(7)?;
    let session = r.u32le()?;
    let _number = r.u32le()?;
    let start = r.u32le()?;
    let length = r.u32le()?;
    r.skip(12 + 4)?;
    let read_mode = r.u32le()?;
    let control = r.u32le()?;
    r.skip(1 + 4 + 4)?;
    let isrc_b = r.bytes(12)?;
    let isrc_valid = r.u32le()?;
    r.skip(1 + 8 + 4 + 4 + 4 + 4 + 4 + 0x2A + 4 + 12)?;
    let session_type = r.u8()?;
    r.skip(5 + 1 + 1 + 4)?;
    let isrc = (isrc_valid != 0)
        .then(|| crate::bytes::c_string(isrc_b))
        .filter(|s| s.len() == 12 && s.chars().all(|c| c.is_ascii_alphanumeric()));
    Ok(CdiTrack {
        mode,
        session,
        start,
        length,
        indexes,
        read_mode,
        control,
        isrc,
        session_type,
    })
}

fn storage(t: &CdiTrack, number: u8) -> Result<(TrackMode, SectorFormat), FormatError> {
    let mode = match t.mode {
        0 => TrackMode::Audio,
        1 => TrackMode::Mode1,
        2 => TrackMode::Mode2,
        m => {
            return Err(FormatError::Unsupported(format!(
                "CDI track {number}: track mode {m}"
            )))
        }
    };
    let format = match t.read_mode {
        0 => SectorFormat::User2048,
        1 => SectorFormat::Mode2Body2336,
        2 => SectorFormat::Raw2352,
        3 => SectorFormat::Raw2368Pq,
        4 => SectorFormat::Raw2448Sub,
        m => {
            return Err(FormatError::Unsupported(format!(
                "CDI track {number}: sector layout {m}"
            )))
        }
    };
    Ok((mode, format))
}

/// Parses the footer bytes; `data_end` is where the sector data ends.
fn parse_footer(
    foot: &[u8],
    name: &str,
    path: &Path,
    data_end: u64,
    notes: &mut Vec<String>,
) -> Result<DiscLayout, FormatError> {
    let mut r = Reader::new(foot, name);
    let nsessions = r.u8()?;
    if nsessions == 0 || nsessions > 99 {
        return Err(r.err(format!("{nsessions} sessions")));
    }
    let mut tracks = Vec::new();
    loop {
        r.u8()?;
        let n = r.u8()?;
        r.skip(13)?;
        if n == 0 {
            break;
        }
        if tracks.len() + n as usize > 99 {
            return Err(r.err("more than 99 tracks"));
        }
        for _ in 0..n {
            tracks.push(track(&mut r)?);
        }
    }
    // Disc info block: header, size, volume id, catalog, lead-in CD-TEXT.
    let mut catalog = None;
    let mut packs = Vec::new();
    let mut d = r.clone();
    let disc_info = (|| -> Result<(), FormatError> {
        header(&mut d)?;
        let _size = d.u32le()?;
        let v = d.u8()? as usize;
        d.skip(v + 1 + 4 + 4)?;
        let ean = d.bytes(13)?;
        if d.u32le()? != 0 {
            let s = crate::bytes::c_string(ean);
            if s.len() == 13 && s.chars().all(|c| c.is_ascii_digit()) {
                catalog = Some(s);
            }
        }
        let t = d.u32le()? as usize;
        let text = d.bytes(t)?;
        if t.is_multiple_of(18) {
            packs = text
                .as_chunks::<18>()
                .0
                .iter()
                .map(|p| p.to_vec())
                .collect();
        }
        Ok(())
    })();
    if disc_info.is_err() {
        notes.push("the CDI disc info block could not be read; no catalog or CD-TEXT".into());
    }
    if tracks.is_empty() {
        return Err(r.err("no tracks"));
    }
    let fname = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mut layout = DiscLayout {
        catalog,
        cdtext_packs: packs,
        files: vec![ImageFile::binary(&fname, path.to_path_buf(), data_end)],
        ..DiscLayout::default()
    };
    let mut offset = 0u64;
    let mut session_types: Vec<(u32, u8)> = Vec::new();
    for (i, t) in tracks.iter().enumerate() {
        let number = i as u8 + 1;
        let (mode, format) = storage(t, number)?;
        let size = format.size();
        let session = u8::try_from(t.session + 1)
            .ok()
            .filter(|s| *s <= nsessions)
            .ok_or_else(|| r.err(format!("track {number}: session {}", t.session + 1)))?;
        let pregap = t.indexes.first().copied().unwrap_or(0) as i64;
        if t.length > 10_000_000 || t.start > 10_000_000 || pregap > t.length as i64 {
            return Err(r.err(format!("track {number}: sizes out of range")));
        }
        // Start address and length count from 00:00:00 and include the pregap.
        let region = t.start as i64 - 150;
        let start = region + pregap;
        let end = region + t.length as i64;
        let mut tr = Track::new(number, session, mode, format);
        tr.flags = Flags::from_control(t.control as u8 & 0x0F);
        tr.isrc = t.isrc.clone();
        let first = region.max(0).min(start);
        tr.first = first;
        tr.end = end;
        if start > first {
            tr.indexes.push(Index {
                number: 0,
                lba: first,
            });
        }
        let mut at = start;
        for (k, len) in t.indexes.iter().enumerate().skip(1) {
            if k > 1 && at < end {
                tr.indexes.push(Index {
                    number: k as u8,
                    lba: at,
                });
            } else if k == 1 {
                tr.indexes.push(Index { number: 1, lba: at });
            }
            at += *len as i64;
        }
        if tr.index(1).is_none() {
            tr.indexes.push(Index {
                number: 1,
                lba: start,
            });
        }
        layout.extents.push(Extent {
            start: first,
            sectors: (end - first).max(0) as u64,
            track: i,
            data: ExtentData::Stored {
                file: 0,
                offset: offset + (first - region) as u64 * size,
            },
        });
        if region < 0 {
            notes.push(format!(
                "track {number}: {} pregap sectors before LBA 0 are stored but not used",
                -region
            ));
        }
        offset += t.length as u64 * size;
        layout.tracks.push(tr);
        if session_types.last().map(|x| x.0) != Some(t.session) {
            session_types.push((t.session, t.session_type));
        } else if let Some(x) = session_types.last_mut() {
            x.1 = t.session_type;
        }
    }
    if offset > data_end {
        notes.push(format!(
            "the tracks need {offset} bytes, the sector data area holds {data_end}"
        ));
    }
    layout.rebuild_sessions(&[]);
    for (s, (_, ty)) in layout.sessions.iter_mut().zip(&session_types) {
        if *ty == 2 {
            s.disc_type = DiscType::CdRomXa;
        }
    }
    layout.validate().map_err(FormatError::Layout)?;
    Ok(layout)
}

/// Opens the CDI image at `path`.
pub fn open(path: &Path, notes: &mut Vec<String>) -> Result<DiscLayout, FormatError> {
    let m = crate::fsio::regular_input(path)?;
    let len = m.len();
    let name = path.display().to_string();
    let perr = |msg: String| FormatError::Parse {
        file: name.clone(),
        line: 0,
        message: msg,
    };
    if len < 8 {
        return Err(perr("too short for a DiscJuggler image".into()));
    }
    let mut f = std::fs::File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
    let mut b = [0u8; 4];
    f.seek(SeekFrom::End(-4))
        .and_then(|_| f.read_exact(&mut b))
        .map_err(|e| FormatError::io("cannot read", path, e))?;
    let foot_len = u32::from_le_bytes(b) as u64;
    if foot_len < 20 || foot_len > len || foot_len > MAX_FOOTER {
        return Err(perr(format!(
            "footer size {foot_len} is not plausible: not a DiscJuggler image"
        )));
    }
    let mut foot = vec![0u8; foot_len as usize];
    f.seek(SeekFrom::Start(len - foot_len))
        .and_then(|_| f.read_exact(&mut foot))
        .map_err(|e| FormatError::io("cannot read", path, e))?;
    parse_footer(&foot, &name, path, len - foot_len, notes)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn put_header(v: &mut Vec<u8>, total: u8) {
        v.extend_from_slice(&[0xFF, 0xFF, 0, 0, 1, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF]);
        v.extend_from_slice(&[0xDA, 0x0A, 0xD5, total]);
        let name = b"C:\\x.cdi";
        v.push(name.len() as u8);
        v.extend_from_slice(name);
        v.extend_from_slice(&[0; 11]);
        v.push(2);
        v.extend_from_slice(&[0; 10]);
        v.push(0x80);
        v.extend_from_slice(&360000u32.to_le_bytes());
        v.extend_from_slice(&[0, 0]);
        v.extend_from_slice(&0x0098u16.to_le_bytes());
    }

    /// A footer for tracks of (mode, read_mode, control, start, pregap, length).
    pub(crate) fn footer(tracks: &[(u8, u32, u32, u32, u32, u32)]) -> Vec<u8> {
        let mut v = vec![1u8];
        v.extend_from_slice(&[
            0,
            tracks.len() as u8,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            0xFF,
            0xFF,
        ]);
        for (i, &(mode, rm, ctl, start, pregap, length)) in tracks.iter().enumerate() {
            put_header(&mut v, tracks.len() as u8);
            v.extend_from_slice(&2u16.to_le_bytes());
            v.extend_from_slice(&pregap.to_le_bytes());
            v.extend_from_slice(&(length - pregap).to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&[0, 0, mode, 0, 0, 0, 0, 0, 0, 0]);
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&(i as u32).to_le_bytes());
            v.extend_from_slice(&start.to_le_bytes());
            v.extend_from_slice(&length.to_le_bytes());
            v.extend_from_slice(&[0; 12]);
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&rm.to_le_bytes());
            v.extend_from_slice(&ctl.to_le_bytes());
            v.push(0);
            v.extend_from_slice(&length.to_le_bytes());
            v.extend_from_slice(&[0; 4]);
            v.extend_from_slice(b"USXYZ9912345");
            v.extend_from_slice(&1u32.to_le_bytes());
            v.push(0);
            v.extend_from_slice(&[0xFF; 8]);
            for x in [1u32, 0x80, 2, 0x10, 44100] {
                v.extend_from_slice(&x.to_le_bytes());
            }
            v.extend_from_slice(&[0; 0x2A]);
            v.extend_from_slice(&[0xFF; 4]);
            v.extend_from_slice(&[0; 12]);
            let last = i + 1 == tracks.len();
            v.push(if last { 1 } else { 0 });
            v.extend_from_slice(&[0; 5]);
            v.push(u8::from(!last));
            v.push(0);
            v.extend_from_slice(&[0, 0, 0xFF, 0xFF]);
        }
        v.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0xFF, 0xFF]);
        put_header(&mut v, tracks.len() as u8);
        v.extend_from_slice(&1000u32.to_le_bytes());
        v.push(4);
        v.extend_from_slice(b"DISC");
        v.push(0);
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(b"1234567890123");
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&[0; 8]);
        v.extend_from_slice(&[6, 0, 0, 0x80]);
        let n = v.len() as u32 + 4;
        v.extend_from_slice(&n.to_le_bytes());
        v
    }

    #[test]
    fn parses_two_tracks() {
        // Track 1: Mode 1 raw, 150 pregap + 300; track 2: audio, 150 + 200.
        let f = footer(&[(1, 2, 4, 0, 150, 450), (0, 2, 0, 450, 150, 350)]);
        let mut notes = Vec::new();
        let foot = &f[..f.len()];
        let data_end = 800 * 2352;
        let l = parse_footer(foot, "x", Path::new("x.cdi"), data_end, &mut notes).unwrap();
        assert_eq!(l.tracks.len(), 2);
        assert_eq!(l.tracks[0].first, 0);
        assert_eq!(l.tracks[0].start(), 0);
        assert_eq!(l.tracks[0].end, 300);
        assert_eq!(l.tracks[1].first, 300);
        assert_eq!(l.tracks[1].start(), 450);
        assert_eq!(l.tracks[1].end, 650);
        assert_eq!(l.tracks[1].mode, TrackMode::Audio);
        assert_eq!(l.catalog.as_deref(), Some("1234567890123"));
        assert_eq!(l.tracks[0].isrc.as_deref(), Some("USXYZ9912345"));
        // Track 1's data starts after its 150 stored pregap sectors.
        assert_eq!(
            l.extents[0].data,
            ExtentData::Stored {
                file: 0,
                offset: 150 * 2352
            }
        );
        assert_eq!(
            l.extents[1].data,
            ExtentData::Stored {
                file: 0,
                offset: 450 * 2352
            }
        );
        assert!(notes.iter().any(|n| n.contains("before LBA 0")));
    }

    #[test]
    fn hostile_footers_never_panic() {
        let good = footer(&[(1, 2, 4, 0, 150, 450), (0, 4, 0, 450, 150, 350)]);
        let mut seed = 0xC0FF_EE11u32;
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
                    b[i..i + 4].copy_from_slice(&seed.to_le_bytes());
                }
            }
            let _ = parse_footer(&b, "x", Path::new("x.cdi"), 1 << 30, &mut Vec::new());
        }
    }
    /// Writes `x.cdi` (track 1: Mode 1 from `data.bin` after 150 stored pregap
    /// sectors; track 2: audio, 150 + 500 sectors) into `$DS_CDI_ORACLE`, for
    /// `tests/oracle/formats-a-oracle.sh`.
    #[test]
    #[ignore = "fixture writer for the CDEmu oracle; needs DS_CDI_ORACLE"]
    fn write_cdi_for_oracle() {
        let Ok(dir) = std::env::var("DS_CDI_ORACLE") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let data = std::fs::read(dir.join("data.bin")).unwrap();
        let n = (data.len() / 2352) as u32;
        let mut out = vec![0u8; 150 * 2352];
        out.extend_from_slice(&data[..n as usize * 2352]);
        let mut x = 0x1234_5678u32;
        for _ in 0..650 * 2352 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            out.push(x as u8);
        }
        out.extend_from_slice(&footer(&[
            (1, 2, 4, 0, 150, 150 + n),
            (0, 2, 0, 150 + n, 150, 650),
        ]));
        std::fs::write(dir.join("x.cdi"), out).unwrap();
    }
}
