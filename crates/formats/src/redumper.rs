// SPDX-License-Identifier: GPL-3.0-or-later
//! Import of a redumper CD dump into BIN/CUE.
//!
//! What redumper's public documentation says about its files, and what this
//! import uses:
//! - `NAME.scram`: every sector read as 2352 bytes of audio, i.e. data sectors still
//!   scrambled; the file starts at LBA −45150 and the drive's read offset is
//!   already corrected. Used: sector `L` of the disc is at byte
//!   `(L + 45150) × 2352 + write offset` (the write offset, in bytes, is found here).
//! - `NAME.subcode`: the raw, interleaved 96-byte P-W subchannel of each sector,
//!   uncorrected, aligned with `.scram` (taken to start at the same LBA). Used for
//!   the track layout: track and index numbers, CONTROL flags, the lead-out and
//!   session boundaries, from Q frames whose CRC is good (ECMA-130 clause 22); a
//!   change of track or index counts only when the next good frame agrees.
//! - `NAME.toc`: taken, when it parses as the raw READ TOC format 0000b response
//!   (MMC-6, with its 4-byte header), for track starts and CONTROL when there is no
//!   `.subcode`. Without either the import is refused.
//! - `NAME.state`: its byte values are not documented; not used (noted).
//!
//! The write offset is measured, not guessed: the sync pattern of a data sector is
//! not scrambled, so its byte position in `.scram` against the address in the
//! descrambled header gives the offset (the value most sectors agree on). An
//! audio-only disc has nothing to measure it by: offset 0 is used (or the
//! operator's value), with a note.
//!
//! Output follows redump.org's layout: one BIN per track holding its sectors from
//! index 00 (track 1 from index 01: the 150-sector pregap before LBA 0 is not
//! stored) to the next track's first sector or the session's lead-out, data sectors
//! descrambled, and a cue sheet with `INDEX 00`/`INDEX 01`, `FLAGS` and
//! `REM SESSION` lines. A data-track sector without a sync pattern (not read, or
//! damaged) is written as found, and counted.
//!
//! Provenance: redumper's public README (output files and their meaning), MMC-6
//! READ TOC, ECMA-130 (sector layout, scrambler, subcode Q). Original code; the
//! scrambler is `drivesalvage-cdsector`'s. No redumper source was read.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_cdsector::layout::SYNC;
use drivesalvage_cdsector::scramble::descramble;
use drivesalvage_cdsector::SECTOR_SIZE;

use crate::container::{pread, Progress};
use crate::error::FormatError;
use crate::fsio::{self, Outputs};
use crate::layout::TrackMode;
use crate::subq::{self, SUB_LEN};

/// The LBA of the first `.scram` sector.
pub const FIRST_LBA: i64 = -45_150;
/// Largest write offset searched for, in samples (4 bytes each).
pub const MAX_OFFSET_SAMPLES: i64 = 6_000;

const SS: u64 = SECTOR_SIZE as u64;

/// The files of a dump.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Inputs {
    /// `.scram`.
    pub scram: PathBuf,
    /// `.subcode`, if present.
    pub subcode: Option<PathBuf>,
    /// `.toc`, if present.
    pub toc: Option<PathBuf>,
    /// `.state`, if present (not used).
    pub state: Option<PathBuf>,
}

impl Inputs {
    /// The files of the dump named by `path`: the `.scram` file itself, or the
    /// dump's path without extension.
    pub fn find(path: &Path) -> Result<Inputs, FormatError> {
        let base = if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("scram"))
        {
            path.with_extension("")
        } else {
            path.to_path_buf()
        };
        let with = |ext: &str| {
            let mut s = base.clone().into_os_string();
            s.push(".");
            s.push(ext);
            PathBuf::from(s)
        };
        let scram = with("scram");
        fsio::regular_input(&scram).map_err(|_| {
            FormatError::Refused(format!(
                "{} not found: give the dump's .scram file or its name without extension",
                scram.display()
            ))
        })?;
        let opt = |ext: &str| Some(with(ext)).filter(|p| p.is_file());
        Ok(Inputs {
            scram,
            subcode: opt("subcode"),
            toc: opt("toc"),
            state: opt("state"),
        })
    }
}

/// One imported track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Track {
    /// Number.
    pub number: u8,
    /// Session.
    pub session: u8,
    /// Mode.
    pub mode: TrackMode,
    /// Q CONTROL nibble.
    pub control: u8,
    /// Index 00, if the subcode shows a pregap.
    pub index0: Option<i64>,
    /// Index 01.
    pub index1: i64,
    /// Further indexes (number, LBA).
    pub more: Vec<(u8, i64)>,
    /// One past its last sector.
    pub end: i64,
    /// The BIN file written.
    pub file: String,
}

/// What the import found and did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportReport {
    /// Inputs.
    pub inputs: Inputs,
    /// Write offset in samples.
    pub write_offset: i64,
    /// How it was found.
    pub offset_source: String,
    /// Where the layout came from (`subcode`, `toc`).
    pub layout_source: String,
    /// Tracks.
    pub tracks: Vec<Track>,
    /// Lead-out of the last session.
    pub leadout: i64,
    /// Sectors written.
    pub sectors: u64,
    /// Data sectors descrambled.
    pub descrambled: u64,
    /// Data-track sectors without a sync pattern, written as found.
    pub not_descrambled: u64,
    /// Sectors beyond the end of `.scram`, written as zeros.
    pub not_in_dump: u64,
    /// Files written (cue sheet first).
    pub outputs: Vec<String>,
    /// Observations.
    pub notes: Vec<String>,
}

/// Import options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// Write offset in samples, instead of measuring it.
    pub write_offset: Option<i64>,
    /// Replace existing outputs.
    pub force: bool,
}

fn from_bcd(b: u8) -> Option<u8> {
    let (h, l) = (b >> 4, b & 0x0F);
    (h < 10 && l < 10).then_some(h * 10 + l)
}

#[derive(Debug, Clone, Copy)]
struct Q {
    control: u8,
    tno: u8,
    index: u8,
}

/// Q of the subcode sector at `lba`, if mode 1 with a good CRC.
fn q_at(sub: &File, sub_len: u64, lba: i64) -> Option<Q> {
    let at = (lba - FIRST_LBA) as u64 * SUB_LEN as u64;
    if at + SUB_LEN as u64 > sub_len {
        return None;
    }
    let mut raw = [0u8; SUB_LEN];
    pread(sub, at, &mut raw).ok()?;
    let q = subq::q_of(&subq::deinterleave(&raw));
    if !subq::q_crc_ok(&q) || q[0] & 0x0F != 1 {
        return None;
    }
    let tno = if q[1] == 0xAA { 0xAA } else { from_bcd(q[1])? };
    Some(Q {
        control: q[0] >> 4,
        tno,
        index: from_bcd(q[2])?,
    })
}

/// A layout before modes are known.
struct Raw {
    tracks: Vec<Track>,
    leadout: i64,
}

fn new_track(number: u8, session: u8, control: u8) -> Track {
    Track {
        number,
        session,
        mode: TrackMode::Audio,
        control,
        index0: None,
        index1: i64::MIN,
        more: Vec::new(),
        end: 0,
        file: String::new(),
    }
}

/// Track layout from the subcode Q channel.
fn layout_from_subcode(
    sub: &File,
    sub_len: u64,
    notes: &mut Vec<String>,
) -> Result<Raw, FormatError> {
    let last = FIRST_LBA + (sub_len / SUB_LEN as u64) as i64;
    let mut tracks: Vec<Track> = Vec::new();
    let mut session = 1u8;
    let mut in_leadout = false;
    let mut leadouts: Vec<i64> = Vec::new();
    let mut prev: Option<(i64, Q)> = None;
    let mut bad = 0u64;
    for lba in (-150).min(last)..last {
        let Some(q) = q_at(sub, sub_len, lba) else {
            bad += 1;
            continue;
        };
        let confirmed = prev.is_some_and(|(_, p)| p.tno == q.tno && p.index == q.index);
        let first_lba = prev.map_or(lba, |(l, _)| l);
        prev = Some((lba, q));
        if !confirmed {
            continue;
        }
        match q.tno {
            0xAA => {
                if !in_leadout {
                    leadouts.push(first_lba);
                    in_leadout = true;
                }
            }
            0 => {
                // The lead-in of the next session.
                if in_leadout {
                    session = session.saturating_add(1);
                    in_leadout = false;
                }
            }
            t @ 1..=99 => {
                if in_leadout {
                    session = session.saturating_add(1);
                    in_leadout = false;
                }
                let i = match tracks.iter().position(|x| x.number == t) {
                    Some(i) => i,
                    None => {
                        if tracks.last().is_some_and(|x| x.number >= t) {
                            continue;
                        }
                        tracks.push(new_track(t, session, q.control));
                        tracks.len() - 1
                    }
                };
                let tr = &mut tracks[i];
                match q.index {
                    0 if tr.index0.is_none() && tr.index1 == i64::MIN => {
                        tr.index0 = Some(first_lba)
                    }
                    1 if tr.index1 == i64::MIN => {
                        tr.index1 = first_lba;
                        tr.control = q.control;
                    }
                    k if k > 1 && tr.index1 != i64::MIN && !tr.more.iter().any(|m| m.0 == k) => {
                        tr.more.push((k, first_lba))
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if bad > 0 {
        notes.push(format!(
            "{bad} subcode Q frames failed their CRC (or were not position frames) and were \
             skipped"
        ));
    }
    tracks.retain(|t| t.index1 != i64::MIN);
    if tracks.is_empty() {
        return Err(FormatError::Layout(
            "the .subcode holds no track with a readable index 01".into(),
        ));
    }
    // Track 1 is stored from LBA 0 (index 01): its pregap is not part of a dump.
    tracks[0].index0 = None;
    let leadout = match leadouts.last() {
        Some(&l) => l,
        None => {
            notes
                .push("no lead-out found in the subcode: the last track ends with the dump".into());
            last
        }
    };
    for i in 0..tracks.len() {
        let end = match tracks.get(i + 1) {
            Some(n) if n.session == tracks[i].session => n.index0.unwrap_or(n.index1),
            _ => {
                let s = tracks[i].index1;
                leadouts.iter().copied().find(|&l| l > s).unwrap_or(leadout)
            }
        };
        if end <= tracks[i].index1 {
            return Err(FormatError::Layout(format!(
                "track {} ends at LBA {end}, before its index 01 at {}",
                tracks[i].number, tracks[i].index1
            )));
        }
        tracks[i].end = end;
    }
    Ok(Raw { tracks, leadout })
}

/// Track layout from a raw READ TOC (format 0000b) response.
fn layout_from_toc(b: &[u8], scram_end: i64) -> Option<Raw> {
    if b.len() < 12 || usize::from(u16::from_be_bytes([b[0], b[1]])) + 2 != b.len() {
        return None;
    }
    if !(b.len() - 4).is_multiple_of(8) {
        return None;
    }
    let mut tracks: Vec<Track> = Vec::new();
    let mut leadout = None;
    for d in b[4..].as_chunks::<8>().0 {
        let lba = i64::from(i32::from_be_bytes([d[4], d[5], d[6], d[7]]));
        match d[2] {
            0xAA => leadout = Some(lba),
            t @ 1..=99 => {
                if tracks
                    .last()
                    .is_some_and(|p| p.number >= t || p.index1 >= lba)
                {
                    return None;
                }
                let mut tr = new_track(t, 1, d[1] & 0x0F);
                tr.index1 = lba;
                tracks.push(tr);
            }
            _ => return None,
        }
    }
    let leadout = leadout.unwrap_or(scram_end);
    for i in 0..tracks.len() {
        tracks[i].end = tracks.get(i + 1).map_or(leadout, |n| n.index1);
        if tracks[i].end <= tracks[i].index1 {
            return None;
        }
    }
    (!tracks.is_empty()).then_some(Raw { tracks, leadout })
}

/// The scrambled bytes of disc sector `lba` at write offset `off` (bytes), or
/// `None` beyond the dump.
fn scram_sector(f: &File, len: u64, lba: i64, off: i64) -> Option<[u8; SECTOR_SIZE]> {
    let at = (lba - FIRST_LBA) * SS as i64 + off;
    if at < 0 || at as u64 + SS > len {
        return None;
    }
    let mut s = [0u8; SECTOR_SIZE];
    pread(f, at as u64, &mut s).ok()?;
    Some(s)
}

fn header_lba(d: &[u8; SECTOR_SIZE]) -> Option<i64> {
    let m = from_bcd(d[12])?;
    let s = from_bcd(d[13])?;
    let f = from_bcd(d[14])?;
    Some(crate::layout::msf_to_lba(m, s, f))
}

/// The write offset in bytes, measured at the data sectors near `lba`.
fn measure_offset(f: &File, len: u64, lba: i64) -> Option<i64> {
    let span = MAX_OFFSET_SAMPLES * 4;
    let centre = (lba - FIRST_LBA) * SS as i64;
    let from = (centre - span).max(0) as u64;
    let to = ((centre + span + 4 * SS as i64) as u64).min(len);
    if to <= from + SS {
        return None;
    }
    let mut win = vec![0u8; (to - from) as usize];
    pread(f, from, &mut win).ok()?;
    let mut votes: Vec<i64> = Vec::new();
    for p in 0..win.len() - SECTOR_SIZE {
        if win[p..p + 12] != SYNC {
            continue;
        }
        let mut s = [0u8; SECTOR_SIZE];
        s.copy_from_slice(&win[p..p + SECTOR_SIZE]);
        descramble(&mut s);
        if !matches!(s[15], 1 | 2) {
            continue;
        }
        if let Some(h) = header_lba(&s) {
            let off = from as i64 + p as i64 - (h - FIRST_LBA) * SS as i64;
            if off % 4 == 0 && off.abs() <= span {
                votes.push(off);
            }
        }
    }
    votes.sort_unstable();
    let mut best: Option<(i64, usize)> = None;
    let mut i = 0;
    while i < votes.len() {
        let j = votes[i..].iter().take_while(|&&v| v == votes[i]).count();
        if best.is_none_or(|(_, n)| j > n) {
            best = Some((votes[i], j));
        }
        i += j;
    }
    best.filter(|&(_, n)| n >= 2).map(|(v, _)| v)
}

fn cue_msf(sectors: i64) -> String {
    let s = sectors.max(0);
    format!("{:02}:{:02}:{:02}", s / 4500, s / 75 % 60, s % 75)
}

fn cue_text(tracks: &[Track]) -> String {
    let multi = tracks.iter().any(|t| t.session > 1);
    let mut text = String::new();
    let mut session = 0u8;
    for t in tracks {
        if multi && t.session != session {
            text.push_str(&format!("REM SESSION {:02}\n", t.session));
        }
        session = t.session;
        let start = t.index0.unwrap_or(t.index1);
        text.push_str(&format!("FILE \"{}\" BINARY\n", t.file));
        let ty = match t.mode {
            TrackMode::Audio => "AUDIO",
            TrackMode::Mode1 => "MODE1/2352",
            TrackMode::Mode2 => "MODE2/2352",
        };
        text.push_str(&format!("  TRACK {:02} {ty}\n", t.number));
        let mut flags = Vec::new();
        if t.control & 2 != 0 {
            flags.push("DCP");
        }
        if t.control & 8 != 0 {
            flags.push("4CH");
        }
        if t.control & 1 != 0 && !t.mode.is_data() {
            flags.push("PRE");
        }
        if !flags.is_empty() {
            text.push_str(&format!("    FLAGS {}\n", flags.join(" ")));
        }
        if let Some(i0) = t.index0 {
            text.push_str(&format!("    INDEX 00 {}\n", cue_msf(i0 - start)));
        }
        text.push_str(&format!("    INDEX 01 {}\n", cue_msf(t.index1 - start)));
        for (i, l) in &t.more {
            text.push_str(&format!("    INDEX {i:02} {}\n", cue_msf(l - start)));
        }
    }
    text
}

/// Imports the dump at `inputs` into the cue sheet `cue` and BIN files beside it
/// (`STEM (Track N).bin`, or `STEM.bin` for one track). Outputs appear only when
/// complete; existing files are replaced only with `force`.
pub fn import(
    inputs: &Inputs,
    cue: &Path,
    opts: &Options,
    progress: Progress,
) -> Result<ImportReport, FormatError> {
    let mut notes = Vec::new();
    let sm = fsio::regular_input(&inputs.scram)?;
    let scram =
        File::open(&inputs.scram).map_err(|e| FormatError::io("cannot open", &inputs.scram, e))?;
    let slen = sm.len();
    if slen < (45_150 + 1) * SS {
        return Err(FormatError::Layout(format!(
            "{} holds {} sectors, fewer than the 45150 lead-in sectors it starts with",
            inputs.scram.display(),
            slen / SS
        )));
    }
    if slen % SS != 0 {
        notes.push(format!(
            "{} ends with a partial sector",
            inputs.scram.display()
        ));
    }
    let scram_end = FIRST_LBA + (slen / SS) as i64;
    let (mut raw, layout_source) = match &inputs.subcode {
        Some(p) => {
            let m = fsio::regular_input(p)?;
            let f = File::open(p).map_err(|e| FormatError::io("cannot open", p, e))?;
            if m.len() / SUB_LEN as u64 != slen / SS {
                notes.push(format!(
                    "the .subcode holds {} sectors and the .scram {}",
                    m.len() / SUB_LEN as u64,
                    slen / SS
                ));
            }
            (layout_from_subcode(&f, m.len(), &mut notes)?, "subcode")
        }
        None => {
            let p = inputs.toc.as_ref().ok_or_else(|| {
                FormatError::Refused(
                    "neither a .subcode nor a .toc file: the track layout is unknown".into(),
                )
            })?;
            let m = fsio::regular_input(p)?;
            if m.len() > 64 << 10 {
                return Err(FormatError::Layout(format!(
                    "{} is too large for a TOC",
                    p.display()
                )));
            }
            let b = std::fs::read(p).map_err(|e| FormatError::io("cannot read", p, e))?;
            let r = layout_from_toc(&b, scram_end).ok_or_else(|| {
                FormatError::Unsupported(format!(
                    "{} is not a raw READ TOC response this import understands, and there is \
                     no .subcode",
                    p.display()
                ))
            })?;
            notes.push("no .subcode: pregaps (index 00) and sessions are not known".into());
            (r, "toc")
        }
    };
    if inputs.state.is_some() {
        notes.push(
            "the .state file is not used (its values are not publicly documented); sectors \
             are taken from .scram as they are"
                .into(),
        );
    }
    if raw.leadout > scram_end {
        notes.push(format!(
            "the dump ends at LBA {scram_end}, before the lead-out {}",
            raw.leadout
        ));
    }
    // Write offset.
    let first_data = raw
        .tracks
        .iter()
        .find(|t| t.control & 4 != 0)
        .map(|t| t.index1);
    let (off_bytes, offset_source) = match (opts.write_offset, first_data) {
        (Some(s), _) => (s * 4, "given".to_string()),
        (None, Some(l)) => match measure_offset(&scram, slen, l + 2) {
            Some(o) => (o, "measured at data sectors".to_string()),
            None => {
                return Err(FormatError::Layout(
                    "no data sector with a readable header near the first data track: the \
                     write offset cannot be measured; give it"
                        .into(),
                ))
            }
        },
        (None, None) => {
            notes.push(
                "audio-only disc: the write offset cannot be measured from data sectors; 0 \
                 used (give the disc's write offset when it is known)"
                    .into(),
            );
            (0, "assumed (audio only)".to_string())
        }
    };
    // Modes, from the descrambled header of a sector after index 01.
    for t in &mut raw.tracks {
        if t.control & 4 == 0 {
            t.mode = TrackMode::Audio;
            continue;
        }
        t.mode = match scram_sector(&scram, slen, t.index1 + 1, off_bytes) {
            Some(mut s) if s[..12] == SYNC => {
                descramble(&mut s);
                if s[15] == 2 {
                    TrackMode::Mode2
                } else {
                    TrackMode::Mode1
                }
            }
            _ => {
                notes.push(format!(
                    "track {}: mode not readable; Mode 1 assumed",
                    t.number
                ));
                TrackMode::Mode1
            }
        };
    }
    // Outputs.
    let stem = cue
        .file_stem()
        .map_or("disc".into(), |s| s.to_string_lossy().into_owned());
    let dir = cue.parent().unwrap_or(Path::new(""));
    let n = raw.tracks.len();
    for t in &mut raw.tracks {
        t.file = crate::hash::rom_name(&stem, t.number, n, crate::SectorFormat::Raw2352);
    }
    let mut paths = vec![cue.to_path_buf()];
    paths.extend(raw.tracks.iter().map(|t| dir.join(&t.file)));
    let mut ins = vec![inputs.scram.clone()];
    ins.extend(
        inputs
            .subcode
            .iter()
            .chain(&inputs.toc)
            .chain(&inputs.state)
            .cloned(),
    );
    fsio::check_outputs(&paths, &ins, opts.force)?;
    let total: u64 = raw
        .tracks
        .iter()
        .map(|t| (t.end - t.index0.unwrap_or(t.index1)).max(0) as u64)
        .sum();
    let mut outs = Outputs::new(opts.force);
    let (mut sectors, mut desc, mut nodesc, mut missing) = (0u64, 0u64, 0u64, 0u64);
    for t in &raw.tracks {
        let path = dir.join(&t.file);
        let mut w = outs.create(&path)?;
        for lba in t.index0.unwrap_or(t.index1)..t.end {
            let s = match scram_sector(&scram, slen, lba, off_bytes) {
                Some(mut s) => {
                    if t.mode.is_data() {
                        if s[..12] == SYNC {
                            descramble(&mut s);
                            desc += 1;
                        } else {
                            nodesc += 1;
                        }
                    }
                    s
                }
                None => {
                    missing += 1;
                    [0u8; SECTOR_SIZE]
                }
            };
            w.write_all(&s)
                .map_err(|e| FormatError::io("cannot write", &path, e))?;
            sectors += 1;
            if sectors % 1024 == 0 && !progress(sectors, total) {
                return Err(FormatError::Refused("cancelled; nothing was kept".into()));
            }
        }
        Outputs::finish(w, &path)?;
    }
    let text = cue_text(&raw.tracks);
    let mut w = outs.create(cue)?;
    fsio::write_all(&mut w, text.as_bytes(), cue)?;
    Outputs::finish(w, cue)?;
    outs.commit()?;
    progress(sectors, total);
    if nodesc > 0 {
        notes.push(format!(
            "{nodesc} data-track sectors have no sync pattern (unread or damaged) and were \
             written as found"
        ));
    }
    if missing > 0 {
        notes.push(format!(
            "{missing} sectors lie beyond the end of the dump and are zeros"
        ));
    }
    Ok(ImportReport {
        inputs: inputs.clone(),
        write_offset: off_bytes / 4,
        offset_source,
        layout_source: layout_source.into(),
        tracks: raw.tracks,
        leadout: raw.leadout,
        sectors,
        descrambled: desc,
        not_descrambled: nodesc,
        not_in_dump: missing,
        outputs: paths.iter().map(|p| p.display().to_string()).collect(),
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vhd::tests::tmp;
    use drivesalvage_cdsector::scramble::scramble;
    use drivesalvage_cdsector::{build_sector, Mode, Msf};

    fn data_sector(lba: i64, fill: u8) -> [u8; SECTOR_SIZE] {
        let mut d = vec![fill; 2048];
        for (i, b) in d.iter_mut().enumerate() {
            *b = b.wrapping_add((i as i64 * 3 + lba) as u8);
        }
        build_sector(Mode::Mode1, Msf::from_lba(lba as i32).unwrap(), &d).unwrap()
    }

    /// A synthetic dump: track 1 Mode 1 (LBA 0..300), track 2 audio with a
    /// 150-sector pregap (300..450 index 0, 450..700), lead-out at 700. Returns
    /// the dump base path and the expected BIN contents.
    fn dump(dir: &Path, offset_samples: i64, with_sub: bool) -> (PathBuf, Vec<u8>, Vec<u8>) {
        let leadout = 700i64;
        let mut disc: Vec<[u8; SECTOR_SIZE]> = Vec::new();
        let mut subs = Vec::new();
        for lba in FIRST_LBA..leadout + 100 {
            let (s, q) = if (0..300).contains(&lba) {
                (
                    data_sector(lba, 1),
                    Some(subq::position_q(4, 1, 1, lba as u32, lba)),
                )
            } else if (300..leadout).contains(&lba) {
                let mut s = [0u8; SECTOR_SIZE];
                for (i, b) in s.iter_mut().enumerate() {
                    *b = (i as i64 ^ (lba * 7)) as u8;
                }
                let (idx, rel) = if lba < 450 {
                    (0, (450 - lba) as u32)
                } else {
                    (1, (lba - 450) as u32)
                };
                (s, Some(subq::position_q(0, 2, idx, rel, lba)))
            } else if lba >= leadout {
                let mut q = subq::position_q(4, 1, 1, (lba - leadout) as u32, lba);
                q[1] = 0xAA;
                let body: [u8; 10] = q[..10].try_into().unwrap();
                (data_sector(lba, 0), Some(subq::with_crc(body)))
            } else if lba >= -150 {
                (
                    data_sector(lba, 0),
                    Some(subq::position_q(4, 1, 0, (-lba) as u32, lba)),
                )
            } else {
                ([0u8; SECTOR_SIZE], None)
            };
            disc.push(s);
            let mut de = [0u8; SUB_LEN];
            if let Some(q) = q {
                de[12..24].copy_from_slice(&q);
            }
            subs.extend_from_slice(&subq::interleave(&de));
        }
        let at = |l: i64| (l - FIRST_LBA) as usize;
        let bin1: Vec<u8> = disc[at(0)..at(300)].iter().flatten().copied().collect();
        let bin2: Vec<u8> = disc[at(300)..at(700)].iter().flatten().copied().collect();
        let mut stream = Vec::new();
        for (k, s) in disc.iter().enumerate() {
            let lba = FIRST_LBA + k as i64;
            let mut s = *s;
            if !(300..leadout).contains(&lba) && s[..12] == SYNC {
                scramble(&mut s);
            }
            stream.extend_from_slice(&s);
        }
        let off = offset_samples * 4;
        let scram: Vec<u8> = if off >= 0 {
            let mut v = vec![0u8; off as usize];
            v.extend_from_slice(&stream[..stream.len() - off as usize]);
            v
        } else {
            let mut v = stream[(-off) as usize..].to_vec();
            v.resize(stream.len(), 0);
            v
        };
        std::fs::write(dir.join("disc.scram"), &scram).unwrap();
        if with_sub {
            std::fs::write(dir.join("disc.subcode"), &subs).unwrap();
        }
        (dir.join("disc"), bin1, bin2)
    }

    fn yes(_: u64, _: u64) -> bool {
        true
    }

    #[test]
    fn imports_with_measured_offset() {
        for off in [0i64, 48, -30, 667] {
            let d = tmp(&format!("red{off}"));
            let (base, bin1, bin2) = dump(&d, off, true);
            let inputs = Inputs::find(&base).unwrap();
            let cue = d.join("out.cue");
            let opts = Options {
                force: true,
                ..Options::default()
            };
            let r = import(&inputs, &cue, &opts, &mut yes).unwrap();
            assert_eq!(r.write_offset, off, "{r:?}");
            assert_eq!(r.tracks.len(), 2);
            assert_eq!(r.tracks[0].mode, TrackMode::Mode1);
            assert_eq!(r.tracks[1].index0, Some(300));
            assert_eq!(r.tracks[1].index1, 450);
            assert_eq!(r.leadout, 700);
            assert_eq!(r.not_descrambled, 0);
            let b1 = std::fs::read(d.join("out (Track 1).bin")).unwrap();
            let b2 = std::fs::read(d.join("out (Track 2).bin")).unwrap();
            assert!(b1 == bin1, "track 1 differs at offset {off}");
            assert!(b2 == bin2, "track 2 differs at offset {off}");
            // The cue sheet parses, and every data sector verifies.
            let img = crate::open(&cue).unwrap();
            assert_eq!(img.layout.tracks[1].index(0), Some(300));
            let rep = crate::inspect(&img, true).unwrap();
            let v = rep.verify.unwrap();
            assert_eq!(v[0].verified, 300);
            assert_eq!(v[0].damaged, 0);
        }
    }

    #[test]
    fn toc_fallback_and_safe_outputs() {
        let d = tmp("red-nosub");
        let (base, _, _) = dump(&d, 0, false);
        let inputs = Inputs::find(&base).unwrap();
        assert!(import(&inputs, &d.join("o.cue"), &Options::default(), &mut yes).is_err());
        // A raw READ TOC response works instead.
        let mut toc = vec![0u8, 0, 1, 2];
        for (t, ctl, lba) in [(1u8, 4u8, 0i32), (2, 0, 450), (0xAA, 0, 700)] {
            toc.extend_from_slice(&[0, 0x10 | ctl, t, 0]);
            toc.extend_from_slice(&lba.to_be_bytes());
        }
        let l = (toc.len() - 2) as u16;
        toc[..2].copy_from_slice(&l.to_be_bytes());
        std::fs::write(d.join("disc.toc"), &toc).unwrap();
        let inputs = Inputs::find(&base).unwrap();
        let r = import(&inputs, &d.join("o.cue"), &Options::default(), &mut yes).unwrap();
        assert_eq!(r.layout_source, "toc");
        assert_eq!(r.tracks[1].index1, 450);
        // Never over an existing file without force.
        let again = import(&inputs, &d.join("o.cue"), &Options::default(), &mut yes);
        assert!(matches!(again, Err(FormatError::Refused(_))));
    }

    #[test]
    fn hostile_dumps_do_not_panic() {
        use crate::container::testutil::Rng;
        let d = tmp("red-hostile");
        let (base, _, _) = dump(&d, 12, true);
        let sub = std::fs::read(d.join("disc.subcode")).unwrap();
        let mut rng = Rng(77);
        for i in 0..16 {
            let mut m = sub.clone();
            for _ in 0..(i * 500) {
                let k = rng.below(m.len());
                m[k] ^= 1 << rng.below(8);
            }
            let cut = rng.below(m.len() / 2);
            m.truncate(m.len() - cut);
            std::fs::write(d.join("disc.subcode"), &m).unwrap();
            let inputs = Inputs::find(&base).unwrap();
            let o = Options {
                force: true,
                ..Options::default()
            };
            let _ = import(&inputs, &d.join("h.cue"), &o, &mut yes);
        }
        for toc in [
            vec![0u8, 2, 1, 1],
            vec![0, 10, 1, 1, 0, 0x14, 1, 0, 0xFF, 0xFF, 0xFF, 0xFF],
        ] {
            let _ = layout_from_toc(&toc, 0);
        }
    }
}
