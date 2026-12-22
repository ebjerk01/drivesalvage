// SPDX-License-Identifier: GPL-3.0-or-later
//! CloneCD control files (`.ccd`), and their mapping to and from [`DiscLayout`].
//!
//! A CloneCD image is three files with one stem: the `.ccd` control file (INI
//! text), the `.img` main channel (2352 bytes per sector, sector `n` = LBA `n`), and
//! the optional `.sub` subchannel (96 bytes per sector, de-interleaved P-W, see
//! [`crate::subq`]).
//!
//! # Provenance
//!
//! Community descriptions of the CloneCD file format (publicly available wiki pages
//! that list the INI sections and keys): `[CloneCD]` Version; `[Disc]` TocEntries,
//! Sessions, DataTracksScrambled, CDTextLength, CATALOG; `[CDText]` Entries and
//! `Entry n` lines of hex bytes; `[Session n]` PreGapMode, PreGapSubC; `[Entry n]`
//! Session, Point, ADR, Control, TrackNo, AMin, ASec, AFrame, ALBA, Zero, PMin,
//! PSec, PFrame, PLBA; `[TRACK n]` MODE, `INDEX n`, ISRC. The entry fields are the
//! raw TOC as MMC-6 READ TOC/PMA/ATIP format 0010b returns it (binary values):
//! point A0h holds the first track number in PMIN and the disc type in PSEC, A1h
//! the last track number in PMIN, A2h the lead-out start time; points 01h-63h a
//! track's start time. ALBA and PLBA are the A and P times as LBAs (time - 150).
//! Original code; no CloneCD files from other tools were used as templates.

use crate::error::FormatError;
use crate::layout::{
    lba_to_msf, CdText, DiscLayout, DiscType, Extent, ExtentData, Flags, ImageFile, Index,
    SectorFormat, TocEntry, Track, TrackMode, POINT_A0, POINT_A1, POINT_A2,
};

/// A `[Session n]` section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CcdSession {
    /// Session number.
    pub number: u8,
    /// PreGapMode.
    pub pregap_mode: u8,
    /// PreGapSubC.
    pub pregap_subc: u8,
}

/// A `[TRACK n]` section.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CcdTrack {
    /// Track number.
    pub number: u8,
    /// MODE: 0 audio, 1, 2.
    pub mode: u8,
    /// `INDEX n=lba` lines.
    pub indexes: Vec<(u8, i64)>,
    /// ISRC.
    pub isrc: Option<String>,
}

/// A parsed control file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CcdFile {
    /// `[CloneCD] Version`.
    pub version: u32,
    /// `[Disc] Sessions`.
    pub sessions: u8,
    /// `[Disc] DataTracksScrambled`.
    pub data_tracks_scrambled: bool,
    /// `[Disc] CDTextLength`.
    pub cdtext_length: u32,
    /// `[Disc] CATALOG`.
    pub catalog: Option<String>,
    /// `[Session n]` sections.
    pub session_info: Vec<CcdSession>,
    /// `[Entry n]` sections, in order.
    pub entries: Vec<TocEntry>,
    /// `[TRACK n]` sections.
    pub tracks: Vec<CcdTrack>,
    /// `[CDText]` packs.
    pub cdtext_packs: Vec<Vec<u8>>,
    /// Things that were skipped or inconsistent.
    pub warnings: Vec<String>,
}

fn int(s: &str) -> Option<i64> {
    let s = s.trim();
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let v = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) if !h.is_empty() && h.len() <= 8 => i64::from_str_radix(h, 16).ok()?,
        Some(_) => return None,
        None if !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().ok()?
        }
        None => return None,
    };
    Some(if neg { -v } else { v })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    CloneCd,
    Disc,
    CdText,
    Session(usize),
    Entry(usize),
    Track(usize),
    Unknown,
}

/// Parses a control file. `name` is used in errors. Never panics.
pub fn parse(text: &str, name: &str) -> Result<CcdFile, FormatError> {
    let err = |line: usize, message: String| FormatError::Parse {
        file: name.to_string(),
        line,
        message,
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut c = CcdFile::default();
    let mut sec = Section::None;
    let mut toc_entries: Option<i64> = None;
    let mut entry_seen: Vec<[bool; 2]> = Vec::new(); // Point, Session given
    for (n, raw) in text.split('\n').enumerate() {
        let ln = n + 1;
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if let Some(h) = line.strip_prefix('[') {
            let h = h
                .strip_suffix(']')
                .ok_or_else(|| err(ln, "section header without ']'".into()))?
                .trim();
            let (word, num) = match h.split_once(char::is_whitespace) {
                Some((w, v)) => (w, Some(v.trim())),
                None => (h, None),
            };
            let numbered = |lo: i64, hi: i64| -> Result<i64, FormatError> {
                num.and_then(int)
                    .filter(|v| (lo..=hi).contains(v))
                    .ok_or_else(|| err(ln, format!("[{h}]: number out of range {lo}..{hi}")))
            };
            sec = match (word.to_ascii_lowercase().as_str(), num) {
                ("clonecd", None) => Section::CloneCd,
                ("disc", None) => Section::Disc,
                ("cdtext", None) => Section::CdText,
                ("session", Some(_)) => {
                    let v = numbered(1, 99)?;
                    c.session_info.push(CcdSession {
                        number: v as u8,
                        ..CcdSession::default()
                    });
                    Section::Session(c.session_info.len() - 1)
                }
                ("entry", Some(_)) => {
                    let v = numbered(0, 999)? as usize;
                    if v != c.entries.len() {
                        return Err(err(
                            ln,
                            format!("[Entry {v}] out of order (expected {})", c.entries.len()),
                        ));
                    }
                    c.entries.push(TocEntry::default());
                    entry_seen.push([false; 2]);
                    Section::Entry(v)
                }
                ("track", Some(_)) => {
                    let v = numbered(1, 99)?;
                    if c.tracks.iter().any(|t| t.number as i64 == v) {
                        return Err(err(ln, format!("[TRACK {v}] repeated")));
                    }
                    c.tracks.push(CcdTrack {
                        number: v as u8,
                        ..CcdTrack::default()
                    });
                    Section::Track(c.tracks.len() - 1)
                }
                _ => {
                    c.warnings
                        .push(format!("line {ln}: unknown section [{h}] skipped"));
                    Section::Unknown
                }
            };
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| err(ln, "expected key=value".into()))?;
        let (key, value) = (key.trim(), value.trim());
        let lkey = key.to_ascii_lowercase();
        let num = |lo: i64, hi: i64| -> Result<i64, FormatError> {
            int(value).filter(|v| (lo..=hi).contains(v)).ok_or_else(|| {
                err(
                    ln,
                    format!("{key}={value}: expected a number in {lo}..{hi}"),
                )
            })
        };
        let byte = || -> Result<u8, FormatError> { Ok(num(0, 255)? as u8) };
        let mut unknown = false;
        match sec {
            Section::None => return Err(err(ln, "key outside any section".into())),
            Section::Unknown => {}
            Section::CloneCd => match lkey.as_str() {
                "version" => c.version = num(0, 1000)? as u32,
                _ => unknown = true,
            },
            Section::Disc => match lkey.as_str() {
                "tocentries" => toc_entries = Some(num(0, 1000)?),
                "sessions" => c.sessions = num(0, 99)? as u8,
                "datatracksscrambled" => c.data_tracks_scrambled = num(0, 1)? == 1,
                "cdtextlength" => c.cdtext_length = num(0, 1 << 20)? as u32,
                "catalog" => {
                    if !crate::cue::valid_catalog(value) {
                        return Err(err(ln, "CATALOG must be 13 digits".into()));
                    }
                    c.catalog = Some(value.to_string());
                }
                _ => unknown = true,
            },
            Section::CdText => {
                if lkey.starts_with("entry ") {
                    let pack: Option<Vec<u8>> = value
                        .split_whitespace()
                        .map(|h| u8::from_str_radix(h, 16).ok())
                        .collect();
                    let pack = pack
                        .filter(|p| !p.is_empty() && p.len() <= 18)
                        .ok_or_else(|| err(ln, "CD-TEXT entry: expected hex bytes".into()))?;
                    c.cdtext_packs.push(pack);
                } else if lkey != "entries" {
                    unknown = true;
                }
            }
            Section::Session(i) => match lkey.as_str() {
                "pregapmode" => c.session_info[i].pregap_mode = byte()?,
                "pregapsubc" => c.session_info[i].pregap_subc = byte()?,
                _ => unknown = true,
            },
            Section::Entry(i) => {
                let e = &mut c.entries[i];
                match lkey.as_str() {
                    "session" => {
                        e.session = num(1, 99)? as u8;
                        entry_seen[i][1] = true;
                    }
                    "point" => {
                        e.point = byte()?;
                        entry_seen[i][0] = true;
                    }
                    "adr" => e.adr = num(0, 15)? as u8,
                    "control" => e.control = num(0, 15)? as u8,
                    "trackno" => e.track_no = byte()?,
                    "amin" => e.amin = byte()?,
                    "asec" => e.asec = byte()?,
                    "aframe" => e.aframe = byte()?,
                    "zero" => e.zero = byte()?,
                    "pmin" => e.pmin = byte()?,
                    "psec" => e.psec = byte()?,
                    "pframe" => e.pframe = byte()?,
                    // Derived from the MSF fields; checked loosely below.
                    "alba" | "plba" => {
                        num(-1_000_000, 1_000_000)?;
                    }
                    _ => unknown = true,
                }
            }
            Section::Track(i) => {
                let t = &mut c.tracks[i];
                if let Some(ix) = lkey.strip_prefix("index") {
                    let n = int(ix)
                        .filter(|v| (0..=99).contains(v))
                        .ok_or_else(|| err(ln, format!("bad index number in '{key}'")))?
                        as u8;
                    if t.indexes.iter().any(|&(k, _)| k == n) {
                        return Err(err(ln, format!("INDEX {n} repeated")));
                    }
                    t.indexes.push((n, num(-150, 500_000)?));
                } else {
                    match lkey.as_str() {
                        "mode" => t.mode = num(0, 2)? as u8,
                        "isrc" => {
                            if !crate::cue::valid_isrc(value) {
                                return Err(err(ln, "ISRC must be 12 letters or digits".into()));
                            }
                            t.isrc = Some(value.to_string());
                        }
                        _ => unknown = true,
                    }
                }
            }
        }
        if unknown {
            c.warnings
                .push(format!("line {ln}: unknown key '{key}' skipped"));
        }
    }
    if c.entries.is_empty() {
        return Err(err(0, "no [Entry] sections (no TOC)".into()));
    }
    for (i, s) in entry_seen.iter().enumerate() {
        if !s[0] || !s[1] {
            return Err(err(0, format!("[Entry {i}] lacks Point or Session")));
        }
    }
    if let Some(n) = toc_entries {
        if n as usize != c.entries.len() {
            c.warnings.push(format!(
                "TocEntries={n} but {} entries are present",
                c.entries.len()
            ));
        }
    }
    Ok(c)
}

/// Writes a control file (CR LF line ends, as CloneCD does on Windows).
pub fn to_text(c: &CcdFile) -> String {
    let mut o = String::new();
    let mut kv = |k: &str, v: String| {
        o.push_str(k);
        if !v.is_empty() || !k.starts_with('[') {
            o.push('=');
        }
        o.push_str(&v);
        o.push_str("\r\n");
    };
    kv("[CloneCD]", String::new());
    kv("Version", c.version.to_string());
    kv("[Disc]", String::new());
    kv("TocEntries", c.entries.len().to_string());
    kv("Sessions", c.sessions.to_string());
    kv(
        "DataTracksScrambled",
        u8::from(c.data_tracks_scrambled).to_string(),
    );
    kv("CDTextLength", c.cdtext_length.to_string());
    if let Some(cat) = &c.catalog {
        kv("CATALOG", cat.clone());
    }
    if !c.cdtext_packs.is_empty() {
        kv("[CDText]", String::new());
        kv("Entries", c.cdtext_packs.len().to_string());
        for (i, p) in c.cdtext_packs.iter().enumerate() {
            let hex: Vec<String> = p.iter().map(|b| format!("{b:02x}")).collect();
            kv(&format!("Entry {i}"), hex.join(" "));
        }
    }
    for s in &c.session_info {
        kv(&format!("[Session {}]", s.number), String::new());
        kv("PreGapMode", s.pregap_mode.to_string());
        kv("PreGapSubC", s.pregap_subc.to_string());
    }
    for (i, e) in c.entries.iter().enumerate() {
        kv(&format!("[Entry {i}]"), String::new());
        kv("Session", e.session.to_string());
        kv("Point", format!("0x{:02x}", e.point));
        kv("ADR", format!("0x{:02x}", e.adr));
        kv("Control", format!("0x{:02x}", e.control));
        kv("TrackNo", e.track_no.to_string());
        kv("AMin", e.amin.to_string());
        kv("ASec", e.asec.to_string());
        kv("AFrame", e.aframe.to_string());
        kv("ALBA", e.a_lba().to_string());
        kv("Zero", e.zero.to_string());
        kv("PMin", e.pmin.to_string());
        kv("PSec", e.psec.to_string());
        kv("PFrame", e.pframe.to_string());
        kv("PLBA", e.p_lba().to_string());
    }
    for t in &c.tracks {
        kv(&format!("[TRACK {}]", t.number), String::new());
        kv("MODE", t.mode.to_string());
        if let Some(i) = &t.isrc {
            kv("ISRC", i.clone());
        }
        for (n, lba) in &t.indexes {
            kv(&format!("INDEX {n}"), lba.to_string());
        }
    }
    o
}

/// Builds the layout of a parsed control file over its `.img` and optional
/// `.sub`. Notes about guesses and inconsistencies are appended to `notes`.
pub fn to_layout(
    c: &CcdFile,
    img: ImageFile,
    sub: Option<ImageFile>,
    notes: &mut Vec<String>,
) -> Result<DiscLayout, FormatError> {
    let lerr = FormatError::Layout;
    if c.data_tracks_scrambled {
        return Err(FormatError::Unsupported(
            "DataTracksScrambled=1 (scrambled data sectors in the IMG) is not read".into(),
        ));
    }
    let mut entries: Vec<&TocEntry> = c
        .entries
        .iter()
        .filter(|e| (1..=99).contains(&e.point) && e.adr == 1)
        .collect();
    entries.sort_by_key(|e| e.point);
    if entries.is_empty() {
        return Err(lerr("the TOC lists no tracks".into()));
    }
    for w in entries.windows(2) {
        if w[0].point == w[1].point {
            return Err(lerr(format!(
                "track {} listed twice in the TOC",
                w[0].point
            )));
        }
    }
    let img_sectors = (img.data_len / 2352) as i64;
    if !img.data_len.is_multiple_of(2352) {
        notes.push(format!(
            "{} ends with {} bytes that do not form a whole sector; ignored",
            img.name,
            img.data_len % 2352
        ));
    }
    let point_of = |session: u8, point: u8| {
        c.entries
            .iter()
            .find(|e| e.session == session && e.point == point)
    };
    let mut layout = DiscLayout {
        catalog: c.catalog.clone(),
        cdtext_packs: c.cdtext_packs.clone(),
        files: vec![img],
        sub,
        toc: c.entries.clone(),
        ..DiscLayout::default()
    };
    let mut starts = Vec::new();
    for e in &entries {
        let ct = c.tracks.iter().find(|t| t.number == e.point);
        let data = e.control & crate::layout::CONTROL_DATA != 0;
        let mode = match ct.map(|t| t.mode) {
            Some(0) => TrackMode::Audio,
            Some(1) => TrackMode::Mode1,
            Some(_) => TrackMode::Mode2,
            None if data => {
                notes.push(format!(
                    "track {}: no [TRACK] section; data track taken as Mode 1",
                    e.point
                ));
                TrackMode::Mode1
            }
            None => TrackMode::Audio,
        };
        if mode.is_data() != data {
            notes.push(format!(
                "track {}: MODE and the TOC CONTROL data bit disagree; MODE used",
                e.point
            ));
        }
        let mut indexes: Vec<Index> = ct
            .map(|t| {
                t.indexes
                    .iter()
                    .filter(|&&(_, lba)| lba >= 0)
                    .map(|&(number, lba)| Index { number, lba })
                    .collect()
            })
            .unwrap_or_default();
        indexes.sort_by_key(|i| i.number);
        let toc_start = e.p_lba();
        match indexes.iter().find(|i| i.number == 1) {
            Some(i) if i.lba != toc_start => notes.push(format!(
                "track {}: INDEX 1={} but the TOC says {}; INDEX used",
                e.point, i.lba, toc_start
            )),
            Some(_) => {}
            None => {
                indexes.push(Index {
                    number: 1,
                    lba: toc_start,
                });
                indexes.sort_by_key(|i| i.number);
            }
        }
        let first = indexes.first().map_or(toc_start, |i| i.lba);
        if first < 0 {
            return Err(lerr(format!("track {} starts before LBA 0", e.point)));
        }
        starts.push(first);
        layout.tracks.push(Track {
            number: e.point,
            session: e.session,
            mode,
            format: SectorFormat::Raw2352,
            flags: Flags::from_control(e.control),
            isrc: ct.and_then(|t| t.isrc.clone()),
            cdtext: CdText::default(),
            indexes,
            pregap_unstored: 0,
            postgap_unstored: 0,
            first,
            end: first,
            rems: Vec::new(),
        });
    }
    // Region ends: the next track of the session, or the session's lead-out.
    let n = layout.tracks.len();
    for i in 0..n {
        let s = layout.tracks[i].session;
        let end = if i + 1 < n && layout.tracks[i + 1].session == s {
            starts[i + 1]
        } else {
            match point_of(s, POINT_A2) {
                Some(a2) => a2.p_lba(),
                None if i + 1 == n => {
                    notes.push(format!(
                        "session {s}: no lead-out (A2) entry; the IMG length is used"
                    ));
                    img_sectors
                }
                None => return Err(lerr(format!("session {s}: no lead-out (A2) entry"))),
            }
        };
        let t = &mut layout.tracks[i];
        if end <= t.start() || end <= t.first {
            return Err(lerr(format!("track {} ends before it starts", t.number)));
        }
        t.end = end;
        layout.extents.push(Extent {
            start: t.first,
            sectors: (end - t.first) as u64,
            track: i,
            data: ExtentData::Stored {
                file: 0,
                offset: t.first as u64 * 2352,
            },
        });
    }
    layout.rebuild_sessions(&[]);
    for s in &mut layout.sessions {
        if let Some(a0) = point_of(s.number, POINT_A0) {
            match DiscType::from_code(a0.psec) {
                Some(d) => s.disc_type = d,
                None => notes.push(format!(
                    "session {}: unknown disc type {:#04x} in the TOC",
                    s.number, a0.psec
                )),
            }
        }
        if let Some(a2) = point_of(s.number, POINT_A2) {
            s.leadout = a2.p_lba();
        }
        s.ccd_pregap = c
            .session_info
            .iter()
            .find(|i| i.number == s.number)
            .map(|i| (i.pregap_mode, i.pregap_subc));
    }
    if layout.sessions.len() != c.sessions as usize && c.sessions != 0 {
        notes.push(format!(
            "Sessions={} but the TOC has {} session(s)",
            c.sessions,
            layout.sessions.len()
        ));
    }
    if layout.sessions.iter().any(|s| s.number == 0) {
        return Err(lerr("a TOC entry has session 0".into()));
    }
    layout.validate().map_err(lerr)?;
    let missing = layout.missing_sectors();
    if missing > 0 {
        notes.push(format!(
            "the IMG is {missing} sectors shorter than the TOC says; they read as missing"
        ));
    }
    Ok(layout)
}

fn entry(session: u8, point: u8, control: u8, p: (u8, u8, u8)) -> TocEntry {
    TocEntry {
        session,
        point,
        adr: 1,
        control,
        pmin: p.0,
        psec: p.1,
        pframe: p.2,
        ..TocEntry::default()
    }
}

/// The control file for `layout`. Returns it with notes on what was synthesized.
/// The layout's raw TOC (from a CloneCD source) is kept as it is; otherwise one is
/// built: A0, A1, A2 and one entry per track for each session.
pub fn from_layout(layout: &DiscLayout) -> Result<(CcdFile, Vec<String>), FormatError> {
    let nr = FormatError::NotRepresentable;
    let mut notes = Vec::new();
    let msf = |lba: i64| lba_to_msf(lba).ok_or_else(|| nr(format!("LBA {lba} has no CD time")));
    let entries = if layout.toc.is_empty() {
        let mut v = Vec::new();
        for s in &layout.sessions {
            let first = &layout.tracks[s.first_track];
            let last = &layout.tracks[s.last_track];
            v.push(entry(
                s.number,
                POINT_A0,
                first.flags.control(first.mode),
                (first.number, s.disc_type.code(), 0),
            ));
            v.push(entry(
                s.number,
                POINT_A1,
                last.flags.control(last.mode),
                (last.number, 0, 0),
            ));
            v.push(entry(
                s.number,
                POINT_A2,
                last.flags.control(last.mode),
                msf(s.leadout)?,
            ));
            for t in &layout.tracks[s.first_track..=s.last_track] {
                v.push(entry(
                    s.number,
                    t.number,
                    t.flags.control(t.mode),
                    msf(t.start())?,
                ));
            }
        }
        notes.push(
            "TOC synthesized: A0/A1/A2 and track entries; their lead-in times (AMin/ASec/\
             AFrame) are written as 0"
                .to_string(),
        );
        if layout.sessions.len() > 1 {
            notes.push("multi-session TOC: B0/C0 entries are not synthesized".to_string());
        }
        v
    } else {
        layout.toc.clone()
    };
    let session_info = layout
        .sessions
        .iter()
        .map(|s| {
            let (mode, subc) = s
                .ccd_pregap
                .unwrap_or((layout.tracks[s.first_track].mode.number(), 0));
            CcdSession {
                number: s.number,
                pregap_mode: mode,
                pregap_subc: subc,
            }
        })
        .collect();
    let tracks = layout
        .tracks
        .iter()
        .map(|t| CcdTrack {
            number: t.number,
            mode: t.mode.number(),
            indexes: t.indexes.iter().map(|i| (i.number, i.lba)).collect(),
            isrc: t.isrc.clone(),
        })
        .collect();
    Ok((
        CcdFile {
            version: 3,
            sessions: layout.sessions.len() as u8,
            data_tracks_scrambled: false,
            cdtext_length: 0,
            catalog: layout.catalog.clone(),
            session_info,
            entries,
            tracks,
            cdtext_packs: layout.cdtext_packs.clone(),
            warnings: Vec::new(),
        },
        notes,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const SAMPLE: &str = "[CloneCD]\r\nVersion=3\r\n[Disc]\r\nTocEntries=5\r\nSessions=1\r\n\
        DataTracksScrambled=0\r\nCDTextLength=0\r\nCATALOG=0000000000000\r\n\
        [Session 1]\r\nPreGapMode=1\r\nPreGapSubC=0\r\n\
        [Entry 0]\r\nSession=1\r\nPoint=0xa0\r\nADR=0x01\r\nControl=0x04\r\nTrackNo=0\r\n\
        AMin=0\r\nASec=0\r\nAFrame=0\r\nALBA=-150\r\nZero=0\r\nPMin=1\r\nPSec=0\r\nPFrame=0\r\nPLBA=4350\r\n\
        [Entry 1]\r\nSession=1\r\nPoint=0xa1\r\nADR=0x01\r\nControl=0x00\r\nPMin=2\r\n\
        [Entry 2]\r\nSession=1\r\nPoint=0xa2\r\nADR=0x01\r\nControl=0x00\r\nPMin=0\r\nPSec=8\r\nPFrame=0\r\n\
        [Entry 3]\r\nSession=1\r\nPoint=0x01\r\nADR=0x01\r\nControl=0x04\r\nPMin=0\r\nPSec=2\r\nPFrame=0\r\n\
        [Entry 4]\r\nSession=1\r\nPoint=0x02\r\nADR=0x01\r\nControl=0x02\r\nPMin=0\r\nPSec=5\r\nPFrame=0\r\n\
        [TRACK 1]\r\nMODE=1\r\nINDEX 1=0\r\n\
        [TRACK 2]\r\nMODE=0\r\nISRC=USABC9912345\r\nINDEX 0=150\r\nINDEX 1=225\r\n";

    #[test]
    fn parse_map_and_round_trip() {
        let c = parse(SAMPLE, "s.ccd").unwrap();
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        assert_eq!(c.entries.len(), 5);
        assert_eq!(c.entries[0].point, 0xA0);
        let img = ImageFile::binary("s.img", PathBuf::from("s.img"), 450 * 2352);
        let mut notes = Vec::new();
        let l = to_layout(&c, img, None, &mut notes).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(l.tracks.len(), 2);
        assert_eq!((l.tracks[0].first, l.tracks[0].end), (0, 150));
        assert_eq!(l.tracks[1].start(), 225);
        assert_eq!(l.tracks[1].pregap(), 75);
        assert!(l.tracks[1].flags.dcp);
        assert_eq!(l.tracks[1].isrc.as_deref(), Some("USABC9912345"));
        assert_eq!(l.leadout(), 450);
        assert_eq!(l.sessions[0].ccd_pregap, Some((1, 0)));
        let (back, notes) = from_layout(&l).unwrap();
        assert!(notes.is_empty());
        let text = to_text(&back);
        let again = parse(&text, "t.ccd").unwrap();
        assert_eq!(again, back);
        assert_eq!(again.entries, c.entries);
        assert_eq!(again.tracks, c.tracks);
    }

    #[test]
    fn synthesized_toc_maps_back() {
        let c = parse(SAMPLE, "s.ccd").unwrap();
        let img = ImageFile::binary("s.img", PathBuf::from("s.img"), 450 * 2352);
        let mut l = to_layout(&c, img.clone(), None, &mut Vec::new()).unwrap();
        l.toc.clear();
        let (synth, notes) = from_layout(&l).unwrap();
        assert_eq!(notes.len(), 1);
        let l2 = to_layout(&synth, img, None, &mut Vec::new()).unwrap();
        assert_eq!(l2.tracks, l.tracks);
        assert_eq!(l2.extents, l.extents);
        assert_eq!(l2.sessions, l.sessions);
    }

    #[test]
    fn short_img_is_reported_not_rejected() {
        let c = parse(SAMPLE, "s.ccd").unwrap();
        let img = ImageFile::binary("s.img", PathBuf::from("s.img"), 400 * 2352);
        let mut notes = Vec::new();
        let l = to_layout(&c, img, None, &mut notes).unwrap();
        assert_eq!(l.missing_sectors(), 50);
        assert!(
            notes.iter().any(|n| n.contains("50 sectors shorter")),
            "{notes:?}"
        );
    }

    #[test]
    fn errors_name_the_line() {
        for (text, line, what) in [
            ("Version=3", 1, "outside any section"),
            ("[CloneCD", 1, "without ']'"),
            ("[Entry 1]\nPoint=1", 1, "out of order"),
            ("[Entry 0]\nPoint=0x100", 2, "0..255"),
            (
                "[Entry 0]\nSession=1\nPoint=1\n[TRACK 1]\nINDEX x=0",
                5,
                "bad index",
            ),
            (
                "[Entry 0]\nSession=1\nPoint=1\n[TRACK 1]\nMODE=3",
                5,
                "0..2",
            ),
            ("[Disc]\nCATALOG=12", 2, "13 digits"),
            ("[Entry 0]\nSession=1", 0, "lacks Point"),
            ("[Disc]\njunk", 2, "key=value"),
        ] {
            match parse(text, "x.ccd") {
                Err(FormatError::Parse {
                    line: l, message, ..
                }) => {
                    assert_eq!(l, line, "{text}: {message}");
                    assert!(message.contains(what), "{text}: {message}");
                }
                other => panic!("{text}: {other:?}"),
            }
        }
    }

    #[test]
    fn garbage_never_panics() {
        let words = [
            "[CloneCD]",
            "[Disc]",
            "[Entry 0]",
            "[Entry 1]",
            "[TRACK 1]",
            "[Session 1]",
            "[CDText]",
            "Point=0xa2",
            "Point=1",
            "Session=1",
            "Session=0",
            "PMin=99",
            "PSec=255",
            "PFrame=74",
            "Control=4",
            "ADR=1",
            "MODE=2",
            "INDEX 1=0",
            "INDEX 0=-150",
            "Entry 0=80 00 01",
            "TocEntries=3",
            "=",
            "[",
            "]",
            "0x",
            "-",
        ];
        let mut x = 0xDEAD_BEEF_u64;
        for _ in 0..3000 {
            let mut s = String::new();
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            for _ in 0..(x % 30) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                s.push_str(words[(x % words.len() as u64) as usize]);
                s.push('\n');
            }
            if let Ok(c) = parse(&s, "fuzz") {
                let img = ImageFile::binary("i", PathBuf::from("i"), (x % 1000) * 2352);
                if let Ok(l) = to_layout(&c, img, None, &mut Vec::new()) {
                    let _ = from_layout(&l).map(|(c, _)| to_text(&c));
                }
            }
        }
    }
}
