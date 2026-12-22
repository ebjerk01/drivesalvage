// SPDX-License-Identifier: GPL-3.0-or-later
//! Disc structure answers: READ TOC/PMA/ATIP, READ DISC INFORMATION, READ TRACK
//! INFORMATION and READ SUB-CHANNEL, from the medium's layout.
//!
//! Provenance: MMC-6 (T10/1836-D revision 2g) 6.33 READ TOC/PMA/ATIP (Tables
//! 473-485, including the fabricated DVD and BD answers of Tables 477, 478 and 482),
//! 6.29 READ DISC INFORMATION (Table 470ff), 6.34 READ TRACK INFORMATION (Tables
//! 493-494); READ SUB-CHANNEL from MMC-3 (T10/1363-D revision 10g) 5.22. Original
//! code.

use drivesalvage_formats::layout::{lba_to_msf, POINT_A0, POINT_A1, POINT_A2};
use drivesalvage_formats::{DiscLayout, Track};

use crate::config::be16;
use crate::medium::{MediaKind, Medium};
use crate::sense::Sense;

/// A 4-byte address field: a signed LBA, or 0, M, S, F of the absolute time
/// (clamped to FFh:3Bh:4Ah past the MSF range).
pub fn address(lba: i64, msf: bool) -> [u8; 4] {
    if !msf {
        return (lba.clamp(i32::MIN.into(), i32::MAX.into()) as i32).to_be_bytes();
    }
    let t = (lba + 150).max(0);
    if t >= 256 * 4500 {
        return [0, 0xFF, 0x3B, 0x4A];
    }
    [0, (t / 4500) as u8, (t / 75 % 60) as u8, (t % 75) as u8]
}

fn msf3(lba: i64) -> [u8; 3] {
    let (m, s, f) = lba_to_msf(lba).unwrap_or((0, 0, 0));
    [m, s, f]
}

fn control(t: &Track) -> u8 {
    t.flags.control(t.mode)
}

fn finish(mut d: Vec<u8>) -> Vec<u8> {
    let n = d.len() - 2;
    d[0..2].copy_from_slice(&be16(n));
    d
}

/// READ TOC/PMA/ATIP formats 0 (TOC), 1 (session info), 2 (raw TOC) and 5
/// (CD-TEXT). PMA and ATIP (3, 4) are not recorded on these media.
pub fn read_toc(cdb: &[u8], m: &Medium) -> Result<Vec<u8>, Sense> {
    let msf = cdb[1] & 0x02 != 0;
    let mut format = cdb[2] & 0x0F;
    if format == 0 {
        // The older Format field in the control byte (bits 7-6).
        format = cdb[9] >> 6;
    }
    let num = cdb[6];
    if !m.kind().is_cd() {
        return read_toc_fabricated(format, num, msf, m);
    }
    let l = m.layout();
    match format {
        0 => toc(l, num, msf),
        1 => {
            let s = l.sessions.last().ok_or(Sense::INVALID_FIELD)?;
            let t = &l.tracks[s.first_track];
            let mut d = vec![0, 0, 1, s.number, 0, 0x10 | control(t), t.number, 0];
            d.extend_from_slice(&address(t.start(), msf));
            Ok(finish(d))
        }
        2 => raw_toc(l, num),
        5 => {
            let mut d = vec![0, 0, 0, 0];
            for p in &m.layout().cdtext_packs {
                d.extend_from_slice(p);
            }
            Ok(finish(d))
        }
        _ => Err(Sense::INVALID_FIELD),
    }
}

fn toc(l: &DiscLayout, num: u8, msf: bool) -> Result<Vec<u8>, Sense> {
    let (first, last) = match (l.tracks.first(), l.tracks.last()) {
        (Some(f), Some(t)) => (f.number, t.number),
        _ => return Err(Sense::INVALID_FIELD),
    };
    if num != 0xAA && num > last {
        return Err(Sense::INVALID_FIELD);
    }
    let mut d = vec![0, 0, first, last];
    if num != 0xAA {
        for t in l.tracks.iter().filter(|t| t.number >= num) {
            d.extend_from_slice(&[0, 0x10 | control(t), t.number, 0]);
            d.extend_from_slice(&address(t.start(), msf));
        }
    }
    let lt = l.tracks.last().ok_or(Sense::INVALID_FIELD)?;
    d.extend_from_slice(&[0, 0x10 | control(lt), 0xAA, 0]);
    d.extend_from_slice(&address(l.leadout(), msf));
    Ok(finish(d))
}

/// Order of a POINT within a session's raw TOC: A0h-AFh, tracks, B0h-BFh, C0h on.
fn point_rank(point: u8) -> (u8, u8) {
    match point {
        0xA0..=0xAF => (0, point),
        0x01..=0x99 => (1, point),
        0xB0..=0xBF => (2, point),
        _ => (3, point),
    }
}

fn raw_toc(l: &DiscLayout, num: u8) -> Result<Vec<u8>, Sense> {
    let sessions = l.sessions.len() as u8;
    if num > sessions {
        return Err(Sense::INVALID_FIELD);
    }
    let from = num.max(1);
    let mut d = vec![0, 0, 1, sessions];
    if !l.toc.is_empty() {
        // A CloneCD image keeps the TOC it read: return it as recorded.
        let mut entries: Vec<_> = l.toc.iter().filter(|e| e.session >= from).collect();
        entries.sort_by_key(|e| (e.session, point_rank(e.point)));
        for e in entries {
            d.extend_from_slice(&[
                e.session,
                (e.adr << 4) | (e.control & 0x0F),
                e.track_no,
                e.point,
                e.amin,
                e.asec,
                e.aframe,
                e.zero,
                e.pmin,
                e.psec,
                e.pframe,
            ]);
        }
        return Ok(finish(d));
    }
    for (i, s) in l.sessions.iter().enumerate() {
        if s.number < from {
            continue;
        }
        let ft = &l.tracks[s.first_track];
        let lt = &l.tracks[s.last_track];
        let mut entry = |adr: u8, ctl: u8, point: u8, a: [u8; 3], zero: u8, p: [u8; 3]| {
            d.extend_from_slice(&[
                s.number,
                (adr << 4) | ctl,
                0,
                point,
                a[0],
                a[1],
                a[2],
                zero,
                p[0],
                p[1],
                p[2],
            ]);
        };
        entry(
            1,
            control(ft),
            POINT_A0,
            [0; 3],
            0,
            [ft.number, s.disc_type.code(), 0],
        );
        entry(1, control(lt), POINT_A1, [0; 3], 0, [lt.number, 0, 0]);
        entry(1, control(lt), POINT_A2, [0; 3], 0, msf3(s.leadout));
        for t in &l.tracks[s.first_track..=s.last_track] {
            entry(1, control(t), t.number, [0; 3], 0, msf3(t.start()));
        }
        if let Some(next) = l.sessions.get(i + 1) {
            // Mode 5 pointer to the next session's program area.
            let start = l.tracks[next.first_track].first;
            entry(5, 0, 0xB0, msf3(start), 1, msf3(l.leadout()));
        }
    }
    Ok(finish(d))
}

/// The TOC answers MMC-6 gives for DVD and BD media: one track from LBA 0.
fn read_toc_fabricated(format: u8, num: u8, msf: bool, m: &Medium) -> Result<Vec<u8>, Sense> {
    match format {
        0 => {
            let bd = m.kind() == MediaKind::BdRom;
            let valid = num <= 1 || (num == 0xAA && !bd);
            if !valid {
                return Err(Sense::INVALID_FIELD);
            }
            let mut d = vec![0, 0, 1, 1];
            if num != 0xAA {
                d.extend_from_slice(&[0, 0x14, 1, 0]);
                d.extend_from_slice(&address(0, msf));
            }
            d.extend_from_slice(&[0, 0x14, 0xAA, 0]);
            d.extend_from_slice(&address(m.capacity(), msf));
            Ok(finish(d))
        }
        1 => {
            let mut d = vec![0, 0, 1, 1, 0, 0x14, 1, 0];
            d.extend_from_slice(&address(0, msf));
            Ok(finish(d))
        }
        _ => Err(Sense::INVALID_FIELD),
    }
}

/// READ DISC INFORMATION, data type 000b: a complete, finalized disc.
pub fn disc_information(cdb: &[u8], m: &Medium) -> Result<Vec<u8>, Sense> {
    if cdb[1] & 0x07 != 0 {
        return Err(Sense::INVALID_FIELD);
    }
    let l = m.layout();
    let mut d = vec![0u8; 34];
    d[0..2].copy_from_slice(&32u16.to_be_bytes());
    d[2] = 0x0E; // last session complete, disc complete, not erasable
    let first = l.tracks.first().map_or(1, |t| t.number);
    d[3] = first;
    let sessions = l.sessions.len().max(1) as u16;
    let (lfirst, llast) = l.sessions.last().map_or((1u16, 1u16), |s| {
        (
            u16::from(l.tracks[s.first_track].number),
            u16::from(l.tracks[s.last_track].number),
        )
    });
    d[4] = sessions as u8;
    d[5] = lfirst as u8;
    d[6] = llast as u8;
    d[7] = 0x20; // URU
    d[8] = if m.kind().is_cd() {
        l.sessions.first().map_or(0, |s| s.disc_type.code())
    } else {
        0
    };
    d[9] = (sessions >> 8) as u8;
    d[10] = (lfirst >> 8) as u8;
    d[11] = (llast >> 8) as u8;
    if m.kind() == MediaKind::CdR {
        // A closed CD-R: no next session, no further lead-out.
        d[16..24].fill(0xFF);
    }
    Ok(d)
}

/// READ TRACK INFORMATION by LBA, track number or session number.
pub fn track_information(cdb: &[u8], m: &Medium) -> Result<Vec<u8>, Sense> {
    if cdb[1] & 0x04 != 0 {
        // OPEN: there are no open tracks on a finalized disc.
        return Err(Sense::INVALID_FIELD);
    }
    let value = u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]);
    let l = m.layout();
    let index = match cdb[1] & 0x03 {
        0 => {
            let lba = i64::from(value as i32);
            if lba >= m.capacity() {
                return Err(Sense::LBA_OUT_OF_RANGE);
            }
            m.track_index(lba).ok_or(Sense::LBA_OUT_OF_RANGE)?
        }
        1 => l
            .tracks
            .iter()
            .position(|t| u32::from(t.number) == value)
            .ok_or(Sense::INVALID_FIELD)?,
        2 => l
            .sessions
            .iter()
            .find(|s| u32::from(s.number) == value)
            .map(|s| s.first_track)
            .ok_or(Sense::INVALID_FIELD)?,
        _ => return Err(Sense::INVALID_FIELD),
    };
    let t = &l.tracks[index];
    let session = l
        .sessions
        .iter()
        .find(|s| (s.first_track..=s.last_track).contains(&index))
        .ok_or(Sense::INVALID_FIELD)?;
    let start = t.start();
    let end = if index < session.last_track {
        l.tracks[index + 1].start()
    } else {
        session.leadout
    };
    let mut d = vec![0u8; 48];
    d[0..2].copy_from_slice(&46u16.to_be_bytes());
    d[2] = t.number;
    d[3] = session.number;
    d[5] = control(t) & 0x0F;
    d[6] = if !m.kind().is_cd() {
        0x01
    } else {
        match t.mode {
            drivesalvage_formats::TrackMode::Mode1 => 0x01,
            drivesalvage_formats::TrackMode::Mode2 => 0x02,
            drivesalvage_formats::TrackMode::Audio => 0x0F,
        }
    };
    d[8..12].copy_from_slice(&(start as u32).to_be_bytes());
    d[24..28].copy_from_slice(&((end - start).max(0) as u32).to_be_bytes());
    Ok(d)
}

/// READ SUB-CHANNEL: current position (01h) at `position`, media catalog number
/// (02h) and track ISRC (03h). Audio play is not supported, so the audio status
/// is 00h.
pub fn read_subchannel(cdb: &[u8], m: &Medium, position: i64) -> Result<Vec<u8>, Sense> {
    if !m.kind().is_cd() {
        return Err(Sense::INVALID_FIELD);
    }
    let msf = cdb[1] & 0x02 != 0;
    let subq = cdb[2] & 0x40 != 0;
    let format = cdb[3];
    let l = m.layout();
    if !matches!(format, 1..=3) {
        return Err(Sense::INVALID_FIELD);
    }
    let mut d = vec![0, 0x00, 0, 0];
    if !subq {
        return Ok(d);
    }
    match format {
        1 => {
            let ti = m.track_index(position).unwrap_or(0);
            let t = &l.tracks[ti];
            let rel = position - t.start();
            d.extend_from_slice(&[0x01, 0x10 | control(t), t.number, t.index_at(position)]);
            d.extend_from_slice(&address(position, msf));
            if msf {
                let r = rel.unsigned_abs();
                d.extend_from_slice(&[0, (r / 4500) as u8, (r / 75 % 60) as u8, (r % 75) as u8]);
            } else {
                d.extend_from_slice(&(rel as i32).to_be_bytes());
            }
        }
        2 => {
            let mut b = [0u8; 20];
            b[0] = 0x02;
            if let Some(c) = &l.catalog {
                b[4] = 0x80;
                for (i, ch) in c.bytes().take(13).enumerate() {
                    b[5 + i] = ch;
                }
            }
            d.extend_from_slice(&b);
        }
        _ => {
            let t = l
                .tracks
                .iter()
                .find(|t| t.number == cdb[6])
                .ok_or(Sense::INVALID_FIELD)?;
            let mut b = [0u8; 20];
            b[0] = 0x03;
            b[1] = 0x30 | control(t);
            b[2] = t.number;
            if let Some(isrc) = &t.isrc {
                b[4] = 0x80;
                for (i, ch) in isrc.bytes().take(12).enumerate() {
                    b[5 + i] = ch;
                }
            }
            d.extend_from_slice(&b);
        }
    }
    let n = d.len() - 4;
    d[2..4].copy_from_slice(&be16(n));
    Ok(d)
}
