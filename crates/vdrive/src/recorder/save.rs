// SPDX-License-Identifier: GPL-3.0-or-later
//! Saving what a [`super::VirtualRecorder`] disc holds, so a burn can be
//! inspected with ordinary tools after the drive is gone.
//!
//! [`save`] writes, next to a base path `BASE`:
//!
//! - `BASE.json`: the disc's state (media, sessions, tracks, closed or
//!   finalized, the cue sheet's catalog and ISRC codes, decoded CD-TEXT) and
//!   the files written;
//! - `BASE.iso`: the 2048-byte user data of every data block from LBA 0 to
//!   the end of the last data block, unwritten blocks as zeros (a sparse
//!   file). A single-session data disc compares byte for byte with the image
//!   that was burned;
//! - CD only, `BASE.bin` and `BASE.cue`: every sector of the program area as
//!   2352 raw bytes (audio as sent, data blocks sent as 2048 bytes as
//!   Mode 1 sectors with sync, header, EDC and ECC built here), with the
//!   tracks, pregaps, flags, catalog, ISRC, CD-TEXT titles and `REM SESSION`
//!   lines. The gap between sessions is not stored, as in disc-preservation
//!   cue sheets, so `drivesalvage` (and the `vdrive mount` read-only drive)
//!   opens the sheet with every track at the LBA the recorder gave it.
//!
//! Files of these names that the current disc does not produce are removed,
//! so a directory never mixes two discs. Each file is written to a temporary
//! name and renamed into place.
//!
//! Provenance: original code; the cue sheet syntax as `drivesalvage-formats`
//! reads it, MMC-3 Table 293/294 for the catalog and ISRC cue entries.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_formats::cdtext::{self, CdTextData};
use drivesalvage_formats::cue::session_gap;

use super::disc::{Disc, Track};

/// What [`save`] wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Saved {
    /// The files written, JSON first.
    pub files: Vec<PathBuf>,
    /// Anything an inspector should know (sectors that could not be
    /// represented, session gaps that differ from the usual ones).
    pub notes: Vec<String>,
}

/// The JSON summary.
#[derive(Serialize)]
struct Summary<'a> {
    tool: &'static str,
    media: &'static str,
    profile: String,
    blank: bool,
    written_blocks: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    isrc: Vec<(u8, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cd_text: Option<CdTextData>,
    files: Vec<String>,
    notes: &'a [String],
    disc: &'a Disc,
}

fn with_ext(base: &Path, ext: &str) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

fn tmp_of(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(format!(".tmp{}", std::process::id()));
    PathBuf::from(s)
}

/// Writes `p` through a temporary file renamed into place.
fn write_atomic(p: &Path, f: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let tmp = tmp_of(p);
    let r = (|| {
        let mut file = File::create(&tmp)?;
        f(&mut file)?;
        file.sync_all()?;
        std::fs::rename(&tmp, p)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", p.display())))
}

/// The catalog number of the last cue sheet (two ADR 2 entries).
pub fn catalog(disc: &Disc) -> Option<String> {
    let e: Vec<&[u8; 8]> = disc.cue_codes.iter().filter(|e| e[0] & 0x0f == 2).collect();
    if e.len() < 2 {
        return None;
    }
    let mut b = e[0][1..8].to_vec();
    b.extend_from_slice(&e[1][1..7]);
    let s = String::from_utf8_lossy(&b).to_string();
    s.bytes().all(|c| c.is_ascii_digit()).then_some(s)
}

/// The ISRC codes of the last cue sheet (pairs of ADR 3 entries), by track.
pub fn isrc(disc: &Disc) -> Vec<(u8, String)> {
    let e: Vec<&[u8; 8]> = disc.cue_codes.iter().filter(|e| e[0] & 0x0f == 3).collect();
    e.as_chunks::<2>()
        .0
        .iter()
        .filter(|p| p[0][1] == p[1][1])
        .map(|p| {
            let mut b = p[0][2..8].to_vec();
            b.extend_from_slice(&p[1][2..8]);
            (p[0][1], String::from_utf8_lossy(&b).to_string())
        })
        .filter(|(_, s)| s.bytes().all(|c| c.is_ascii_alphanumeric()))
        .collect()
}

/// Tracks that hold (or reserve) blocks, in order.
fn tracks(disc: &Disc) -> Vec<&Track> {
    let mut t: Vec<&Track> = disc.tracks.iter().filter(|t| t.end() > t.start).collect();
    t.sort_by_key(|t| t.number);
    t
}

/// The 2048 bytes of user data of a written block, if it is a data block.
fn user_data(disc: &Disc, lba: i64) -> Option<Vec<u8>> {
    disc.read_user(lba).ok()
}

fn write_iso(disc: &Disc, path: &Path, end: i64) -> io::Result<()> {
    write_atomic(path, |f| {
        f.set_len(end as u64 * 2048)?;
        let mut next = -1i64;
        let mut w = BufWriter::with_capacity(1 << 20, f);
        for (&lba, _) in disc.sectors.range(0..end) {
            let Some(b) = user_data(disc, lba) else {
                continue;
            };
            if b.iter().all(|&x| x == 0) {
                continue;
            }
            if lba != next {
                w.seek(SeekFrom::Start(lba as u64 * 2048))?;
            }
            w.write_all(&b)?;
            next = lba + 1;
        }
        w.flush()
    })
}

/// One session's stored range and where it starts in the BIN.
struct Segment {
    session: u16,
    first: i64,
    end: i64,
    /// BIN position = LBA - shift.
    shift: i64,
}

fn segments(tracks: &[&Track], notes: &mut Vec<String>) -> Vec<Segment> {
    let mut segs: Vec<Segment> = Vec::new();
    for t in tracks {
        match segs.last_mut() {
            Some(s) if s.session == t.session => s.end = s.end.max(t.end()),
            _ => {
                let (first, shift) = match segs.last() {
                    None => (0, 0),
                    Some(p) => {
                        let gap = t.start - p.end;
                        let n = u8::try_from(t.session).unwrap_or(u8::MAX);
                        if gap != i64::from(session_gap(n)) {
                            notes.push(format!(
                                "session {} starts {gap} blocks after session {} (cue sheets \
                                 assume {}); its tracks open at other LBAs from the cue sheet",
                                t.session,
                                p.session,
                                session_gap(n)
                            ));
                        }
                        (t.start, p.shift + gap)
                    }
                };
                segs.push(Segment {
                    session: t.session,
                    first,
                    end: t.end(),
                    shift,
                });
            }
        }
    }
    segs
}

/// The raw 2352 bytes at `lba` of track `t` (or of the gap before it).
fn raw_sector(disc: &Disc, t: &Track, lba: i64, odd: &mut u64) -> Vec<u8> {
    match disc.sectors.get(&lba) {
        Some(b) if b.len() == 2352 => b.clone(),
        Some(b) if b.len() == 2448 => b[..2352].to_vec(),
        Some(b) if b.len() == 2048 && !t.audio => super::synth_mode1(lba, b)
            .map(|s| s.to_vec())
            .unwrap_or_else(|| vec![0u8; 2352]),
        Some(_) => {
            *odd += 1;
            vec![0u8; 2352]
        }
        None if t.audio => vec![0u8; 2352],
        None => super::synth_mode1(lba, &[0u8; 2048])
            .map(|s| s.to_vec())
            .unwrap_or_else(|| vec![0u8; 2352]),
    }
}

fn msf(frames: i64) -> String {
    let f = frames.max(0);
    format!("{:02}:{:02}:{:02}", f / 4500, (f / 75) % 60, f % 75)
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "'"))
}

fn write_cd(
    disc: &Disc,
    base: &Path,
    tracks: &[&Track],
    text: Option<&CdTextData>,
    notes: &mut Vec<String>,
) -> io::Result<(PathBuf, PathBuf)> {
    let bin = with_ext(base, "bin");
    let cue = with_ext(base, "cue");
    let segs = segments(tracks, notes);
    let seg_of = |s: u16| segs.iter().find(|g| g.session == s);
    let mut odd = 0u64;
    write_atomic(&bin, |f| {
        let mut w = BufWriter::with_capacity(1 << 20, f);
        for g in &segs {
            let in_seg: Vec<&&Track> = tracks.iter().filter(|t| t.session == g.session).collect();
            for lba in g.first..g.end {
                // The track a block belongs to: the last one starting at or
                // before it, else (a gap before a track) the next one.
                let t = in_seg
                    .iter()
                    .rev()
                    .find(|t| t.start <= lba)
                    .or_else(|| in_seg.first())
                    .map(|t| **t);
                let Some(t) = t else { continue };
                let t = if lba >= t.end() {
                    in_seg.iter().find(|n| n.start > lba).map_or(t, |n| **n)
                } else {
                    t
                };
                w.write_all(&raw_sector(disc, t, lba, &mut odd))?;
            }
        }
        w.flush()
    })?;
    if odd > 0 {
        notes.push(format!(
            "{odd} written blocks were neither 2048-byte Mode 1 nor 2352-byte raw; they are \
             zeros in the BIN"
        ));
    }
    let name = bin
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let block = text.and_then(CdTextData::main);
    let get = |ty: u8, n: u8| block.and_then(|b| b.get(ty, n)).map(str::to_string);
    let mut s = String::new();
    let mut line = |l: String| {
        s.push_str(&l);
        s.push('\n');
    };
    line("REM written by drivesalvage vdrive (virtual recorder)".into());
    if let Some(c) = catalog(disc) {
        line(format!("CATALOG {c}"));
    }
    for (ty, k) in [(0x80, "TITLE"), (0x81, "PERFORMER"), (0x82, "SONGWRITER")] {
        if let Some(v) = get(ty, 0) {
            line(format!("{k} {}", quote(&v)));
        }
    }
    line(format!("FILE {} BINARY", quote(&name)));
    let isrc = isrc(disc);
    let multi = segs.len() > 1;
    let mut session = 0u16;
    for (i, t) in tracks.iter().enumerate() {
        let Some(g) = seg_of(t.session) else { continue };
        if multi && t.session != session {
            line(format!("REM SESSION {:02}", t.session));
            session = t.session;
        }
        let n = u8::try_from(t.number).unwrap_or(99);
        line(format!(
            "  TRACK {n:02} {}",
            if t.audio { "AUDIO" } else { "MODE1/2352" }
        ));
        if t.audio {
            let mut flags = Vec::new();
            if t.control & 0x02 != 0 {
                flags.push("DCP");
            }
            if t.control & 0x08 != 0 {
                flags.push("4CH");
            }
            if t.control & 0x01 != 0 {
                flags.push("PRE");
            }
            if !flags.is_empty() {
                line(format!("    FLAGS {}", flags.join(" ")));
            }
        }
        if let Some((_, code)) = isrc.iter().find(|(k, _)| *k == n) {
            line(format!("    ISRC {code}"));
        }
        for (ty, k) in [(0x80, "TITLE"), (0x81, "PERFORMER"), (0x82, "SONGWRITER")] {
            if let Some(v) = get(ty, n) {
                line(format!("    {k} {}", quote(&v)));
            }
        }
        let prev_end = if i > 0 && tracks[i - 1].session == t.session {
            Some(tracks[i - 1].end())
        } else {
            None
        };
        if let Some(pe) = prev_end.filter(|&pe| pe < t.start) {
            line(format!("    INDEX 00 {}", msf(pe - g.shift)));
        }
        line(format!("    INDEX 01 {}", msf(t.start - g.shift)));
        for e in disc
            .cue_indexes
            .iter()
            .filter(|e| u16::from(e.tno) == t.number && e.lba > t.start && e.lba < t.end())
        {
            line(format!("    INDEX {:02} {}", e.index, msf(e.lba - g.shift)));
        }
    }
    write_atomic(&cue, |f| f.write_all(s.as_bytes()))?;
    Ok((bin, cue))
}

/// Saves `disc` as `BASE.json` plus `BASE.iso` and, for a CD, `BASE.bin` and
/// `BASE.cue` (see the module documentation).
pub fn save(disc: &Disc, base: &Path) -> io::Result<Saved> {
    let mut notes = Vec::new();
    let mut files = Vec::new();
    let tracks = tracks(disc);
    let packs = disc.cd_text_packs();
    let text = (!packs.is_empty()).then(|| cdtext::decode(&packs));

    let data_end = disc
        .sectors
        .range(0..)
        .rev()
        .find(|(&lba, _)| user_data(disc, lba).is_some())
        .map(|(&lba, _)| lba + 1);
    let data_end = if disc.media.random_writable() {
        data_end
    } else {
        // Up to the end of the last data track (padding included).
        tracks
            .iter()
            .filter(|t| !t.audio && t.nwa > t.start)
            .map(|t| t.nwa)
            .max()
            .or(data_end)
    };
    let iso = with_ext(base, "iso");
    match data_end {
        Some(end) if end > 0 => {
            write_iso(disc, &iso, end)?;
            files.push(iso);
        }
        _ => remove(&iso)?,
    }
    let (bin, cue) = (with_ext(base, "bin"), with_ext(base, "cue"));
    if disc.media.is_cd() && !tracks.is_empty() {
        let (b, c) = write_cd(disc, base, &tracks, text.as_ref(), &mut notes)?;
        files.push(c);
        files.push(b);
    } else {
        remove(&bin)?;
        remove(&cue)?;
    }
    let json = with_ext(base, "json");
    let summary = Summary {
        tool: "drivesalvage vdrive recorder",
        media: disc.media.name(),
        profile: format!("{:04X}h", disc.media.profile()),
        blank: disc.is_blank(),
        written_blocks: disc.sectors.len(),
        catalog: catalog(disc),
        isrc: isrc(disc),
        cd_text: text,
        files: files.iter().map(|p| p.display().to_string()).collect(),
        notes: &notes,
        disc,
    };
    let body = serde_json::to_vec_pretty(&summary)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_atomic(&json, |f| {
        f.write_all(&body).and_then(|()| f.write_all(b"\n"))
    })?;
    files.insert(0, json);
    Ok(Saved { files, notes })
}

fn remove(p: &Path) -> io::Result<()> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(io::Error::new(e.kind(), format!("{}: {e}", p.display())))
        }
        _ => Ok(()),
    }
}

/// The files [`save`] may write for `base` (to check before overwriting).
pub fn outputs(base: &Path) -> [PathBuf; 4] {
    ["json", "iso", "cue", "bin"].map(|e| with_ext(base, e))
}
