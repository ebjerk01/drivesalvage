// SPDX-License-Identifier: GPL-3.0-or-later
//! CUE sheets: parsing, writing, and the mapping to and from [`DiscLayout`].
//!
//! # Provenance
//!
//! The CDRWIN cue sheet language as publicly documented: the CDRWIN user guide's
//! cue sheet appendix, the cdrdao manual (section on cue files), and the
//! Hydrogenaudio knowledgebase article "Cue sheet". Commands: CATALOG (13-digit
//! media catalog number), CDTEXTFILE, FILE name type (BINARY, MOTOROLA, AIFF,
//! WAVE, MP3), TRACK nn type (AUDIO, CDG, MODE1/2048, MODE1/2352, MODE2/2336,
//! MODE2/2352, CDI/2336, CDI/2352), INDEX nn mm:ss:ff (relative to the start of
//! the current FILE), PREGAP and POSTGAP (gaps not stored in the file), FLAGS (DCP,
//! 4CH, PRE, SCMS), ISRC (12 characters), TITLE, PERFORMER, SONGWRITER, REM.
//! `REM SESSION nn` (the multi-session convention of disc preservation cue sheets)
//! starts a session. Original code.
//!
//! # Mapping to LBAs
//!
//! Files are laid out back to back from LBA 0; INDEX positions count sectors from
//! the start of their file whatever the sector size, so a file may mix track types.
//! A PREGAP inserts unstored sectors before the track's first stored sector, a
//! POSTGAP after its last. Before the first track of session `n` > 1 an unstored
//! area of 11 400 sectors (session 2) or 6 900 sectors (later sessions) is
//! inserted: the lead-out, lead-in and 2-second pregap that the Orange Book
//! multi-session layout puts between sessions (6750 + 4500 + 150 sectors for the
//! first, 2250 + 4500 + 150 for later ones). A sheet that marks no session is one
//! session.
//!
//! # Robustness
//!
//! Keywords are case-insensitive; a UTF-8 BOM, CRLF line ends, tabs and blank
//! lines are accepted. Every error names its line. Unknown CD-TEXT keywords some
//! tools write (ARRANGER, COMPOSER, MESSAGE, ...) are skipped with a warning. The
//! parser never panics on any input (see the fuzz test).

use std::collections::BTreeSet;

use crate::error::FormatError;
use crate::layout::{
    CdText, DiscLayout, DiscType, Extent, ExtentData, FileKind, Flags, ImageFile, Index,
    SectorFormat, Track, TrackMode,
};
use crate::msf;

/// Unstored sectors between session 1 and session 2.
pub const SESSION_GAP_FIRST: u32 = 11_400;
/// Unstored sectors before each later session.
pub const SESSION_GAP_LATER: u32 = 6_900;

/// The unstored sectors before the first track of session `n` (n >= 2).
pub fn session_gap(n: u8) -> u32 {
    if n <= 2 {
        SESSION_GAP_FIRST
    } else {
        SESSION_GAP_LATER
    }
}

/// A cue sheet track type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CueTrackType {
    /// AUDIO, 2352.
    Audio,
    /// CDG: audio with 96 bytes of raw subchannel, 2448.
    Cdg,
    /// MODE1/2048.
    Mode1Cooked,
    /// MODE1/2352.
    Mode1Raw,
    /// MODE2/2336.
    Mode2Body,
    /// MODE2/2352.
    Mode2Raw,
    /// CDI/2336.
    CdiBody,
    /// CDI/2352.
    CdiRaw,
}

impl CueTrackType {
    /// All types, for parsing.
    pub const ALL: [CueTrackType; 8] = [
        CueTrackType::Audio,
        CueTrackType::Cdg,
        CueTrackType::Mode1Cooked,
        CueTrackType::Mode1Raw,
        CueTrackType::Mode2Body,
        CueTrackType::Mode2Raw,
        CueTrackType::CdiBody,
        CueTrackType::CdiRaw,
    ];

    /// The keyword.
    pub fn keyword(self) -> &'static str {
        match self {
            CueTrackType::Audio => "AUDIO",
            CueTrackType::Cdg => "CDG",
            CueTrackType::Mode1Cooked => "MODE1/2048",
            CueTrackType::Mode1Raw => "MODE1/2352",
            CueTrackType::Mode2Body => "MODE2/2336",
            CueTrackType::Mode2Raw => "MODE2/2352",
            CueTrackType::CdiBody => "CDI/2336",
            CueTrackType::CdiRaw => "CDI/2352",
        }
    }

    /// The track mode and storage format.
    pub fn layout(self) -> (TrackMode, SectorFormat) {
        match self {
            CueTrackType::Audio => (TrackMode::Audio, SectorFormat::Raw2352),
            CueTrackType::Cdg => (TrackMode::Audio, SectorFormat::Raw2448),
            CueTrackType::Mode1Cooked => (TrackMode::Mode1, SectorFormat::User2048),
            CueTrackType::Mode1Raw => (TrackMode::Mode1, SectorFormat::Raw2352),
            CueTrackType::Mode2Body | CueTrackType::CdiBody => {
                (TrackMode::Mode2, SectorFormat::Mode2Body2336)
            }
            CueTrackType::Mode2Raw | CueTrackType::CdiRaw => {
                (TrackMode::Mode2, SectorFormat::Raw2352)
            }
        }
    }

    /// Whether this is a CD-I type.
    pub fn is_cdi(self) -> bool {
        matches!(self, CueTrackType::CdiBody | CueTrackType::CdiRaw)
    }

    /// The type for a track of the layout, if a cue sheet can name it.
    pub fn from_layout(mode: TrackMode, format: SectorFormat, cdi: bool) -> Option<Self> {
        Some(match (mode, format) {
            (TrackMode::Audio, SectorFormat::Raw2352) => CueTrackType::Audio,
            (TrackMode::Audio, SectorFormat::Raw2448) => CueTrackType::Cdg,
            (TrackMode::Mode1, SectorFormat::User2048) => CueTrackType::Mode1Cooked,
            (TrackMode::Mode1, SectorFormat::Raw2352) => CueTrackType::Mode1Raw,
            (TrackMode::Mode2, SectorFormat::Mode2Body2336) if cdi => CueTrackType::CdiBody,
            (TrackMode::Mode2, SectorFormat::Mode2Body2336) => CueTrackType::Mode2Body,
            (TrackMode::Mode2, SectorFormat::Raw2352) if cdi => CueTrackType::CdiRaw,
            (TrackMode::Mode2, SectorFormat::Raw2352) => CueTrackType::Mode2Raw,
            _ => return None,
        })
    }
}

/// A FILE line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueFile {
    /// The name as written (relative to the cue sheet's directory, or absolute).
    pub name: String,
    /// Container type.
    pub kind: FileKind,
    /// Line number (0 when built in code).
    pub line: usize,
}

/// An INDEX line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CueIndex {
    /// Index number, 0..=99.
    pub number: u8,
    /// The FILE it is in (index into [`CueSheet::files`]).
    pub file: usize,
    /// Position in that file, in sectors.
    pub frames: u32,
    /// Line number.
    pub line: usize,
}

/// A TRACK and everything under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueTrack {
    /// Track number.
    pub number: u8,
    /// Type.
    pub kind: CueTrackType,
    /// The FILE in effect at the TRACK line.
    pub file: usize,
    /// Session (from `REM SESSION`), 1 if none.
    pub session: u8,
    /// FLAGS.
    pub flags: Flags,
    /// ISRC.
    pub isrc: Option<String>,
    /// TITLE, PERFORMER, SONGWRITER.
    pub cdtext: CdText,
    /// PREGAP in sectors.
    pub pregap: u32,
    /// POSTGAP in sectors.
    pub postgap: u32,
    /// INDEX lines.
    pub indexes: Vec<CueIndex>,
    /// REM lines (text after `REM `).
    pub rems: Vec<String>,
    /// Line number of the TRACK line.
    pub line: usize,
}

/// A parsed cue sheet.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CueSheet {
    /// CATALOG.
    pub catalog: Option<String>,
    /// CDTEXTFILE.
    pub cdtext_file: Option<String>,
    /// Disc TITLE, PERFORMER, SONGWRITER.
    pub cdtext: CdText,
    /// Disc-level REM lines.
    pub rems: Vec<String>,
    /// FILE lines.
    pub files: Vec<CueFile>,
    /// Tracks.
    pub tracks: Vec<CueTrack>,
    /// Lines that were skipped, with the reason.
    pub warnings: Vec<String>,
}

/// CD-TEXT keywords some writers use that CDRWIN does not define; skipped.
const SKIPPED_CDTEXT: [&str; 9] = [
    "ARRANGER",
    "COMPOSER",
    "MESSAGE",
    "DISC_ID",
    "GENRE",
    "TOC_INFO1",
    "TOC_INFO2",
    "UPC_EAN",
    "SIZE_INFO",
];

struct Tok {
    text: String,
}

fn tokenize(line: &str) -> Result<Vec<Tok>, String> {
    let mut out = Vec::new();
    let mut chars = line.char_indices().peekable();
    while let Some(&(i, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '"' {
            chars.next();
            let start = i + 1;
            let mut end = None;
            for (j, d) in chars.by_ref() {
                if d == '"' {
                    end = Some(j);
                    break;
                }
            }
            let end = end.ok_or("unterminated quoted string")?;
            out.push(Tok {
                text: line[start..end].to_string(),
            });
            if let Some(&(_, d)) = chars.peek() {
                if !d.is_whitespace() {
                    return Err("text directly after a closing quote".into());
                }
            }
        } else {
            let start = i;
            let mut end = line.len();
            while let Some(&(j, d)) = chars.peek() {
                if d.is_whitespace() {
                    end = j;
                    break;
                }
                if d == '"' {
                    return Err("quote inside a word".into());
                }
                chars.next();
            }
            out.push(Tok {
                text: line[start..end].to_string(),
            });
        }
    }
    Ok(out)
}

fn number(s: &str, max: u32) -> Option<u32> {
    if s.is_empty() || s.len() > 3 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|&v| v <= max)
}

/// Whether `s` is a valid ISRC: 12 ASCII letters or digits.
pub fn valid_isrc(s: &str) -> bool {
    s.len() == 12 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Whether `s` is a valid media catalog number: 13 digits.
pub fn valid_catalog(s: &str) -> bool {
    s.len() == 13 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Parses a cue sheet. `name` is used in error messages. Never panics.
pub fn parse(text: &str, name: &str) -> Result<CueSheet, FormatError> {
    let err = |line: usize, message: String| FormatError::Parse {
        file: name.to_string(),
        line,
        message,
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut sheet = CueSheet::default();
    let mut session: u8 = 1;
    let mut cur_file: Option<usize> = None;
    for (n, raw) in text.split('\n').enumerate() {
        let ln = n + 1;
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim();
        if line.is_empty() {
            continue;
        }
        let (kw, rest) = match line.find(char::is_whitespace) {
            Some(p) => (&line[..p], line[p..].trim()),
            None => (line, ""),
        };
        let kw = kw.to_ascii_uppercase();
        if kw == "REM" {
            let mut words = rest.split_whitespace();
            if words
                .next()
                .is_some_and(|w| w.eq_ignore_ascii_case("SESSION"))
            {
                let v = words
                    .next()
                    .and_then(|w| number(w, 99))
                    .filter(|&v| v >= 1)
                    .ok_or_else(|| err(ln, "REM SESSION needs a number 1..99".into()))?
                    as u8;
                if v < session || (v > session && sheet.tracks.is_empty() && v != 1) {
                    return Err(err(
                        ln,
                        format!("session {v} after session {session} (sessions ascend from 1)"),
                    ));
                }
                if v > session + 1 {
                    return Err(err(
                        ln,
                        format!("session {v} skips session {}", session + 1),
                    ));
                }
                session = v;
                continue;
            }
            match sheet.tracks.last_mut() {
                Some(t) => t.rems.push(rest.to_string()),
                None => sheet.rems.push(rest.to_string()),
            }
            continue;
        }
        let toks = tokenize(rest).map_err(|m| err(ln, m))?;
        let args: Vec<&str> = toks.iter().map(|t| t.text.as_str()).collect();
        let want = |count: usize| -> Result<(), FormatError> {
            if args.len() == count {
                Ok(())
            } else {
                Err(err(
                    ln,
                    format!("{kw} takes {count} argument(s), found {}", args.len()),
                ))
            }
        };
        let in_track = !sheet.tracks.is_empty();
        match kw.as_str() {
            "CATALOG" => {
                want(1)?;
                if in_track {
                    return Err(err(ln, "CATALOG must come before the first TRACK".into()));
                }
                if !valid_catalog(args[0]) {
                    return Err(err(ln, "CATALOG must be 13 digits".into()));
                }
                sheet.catalog = Some(args[0].to_string());
            }
            "CDTEXTFILE" => {
                want(1)?;
                sheet.cdtext_file = Some(args[0].to_string());
            }
            "TITLE" | "PERFORMER" | "SONGWRITER" => {
                want(1)?;
                let target = match sheet.tracks.last_mut() {
                    Some(t) => &mut t.cdtext,
                    None => &mut sheet.cdtext,
                };
                let v = Some(args[0].to_string());
                match kw.as_str() {
                    "TITLE" => target.title = v,
                    "PERFORMER" => target.performer = v,
                    _ => target.songwriter = v,
                }
            }
            k if SKIPPED_CDTEXT.contains(&k) => {
                sheet
                    .warnings
                    .push(format!("line {ln}: {k} is not a CDRWIN command; skipped"));
            }
            "FILE" => {
                want(2)?;
                let kind = match args[1].to_ascii_uppercase().as_str() {
                    "BINARY" => FileKind::Binary,
                    "MOTOROLA" => FileKind::Motorola,
                    "WAVE" => FileKind::Wave,
                    "AIFF" => FileKind::Aiff,
                    "MP3" => FileKind::Mp3,
                    o => return Err(err(ln, format!("unknown FILE type '{o}'"))),
                };
                if args[0].is_empty() {
                    return Err(err(ln, "empty file name".into()));
                }
                if let Some(t) = sheet.tracks.last() {
                    if t.indexes.is_empty() {
                        return Err(err(
                            ln,
                            format!("FILE before any INDEX of track {:02}", t.number),
                        ));
                    }
                }
                sheet.files.push(CueFile {
                    name: args[0].to_string(),
                    kind,
                    line: ln,
                });
                cur_file = Some(sheet.files.len() - 1);
            }
            "TRACK" => {
                want(2)?;
                let file = cur_file.ok_or_else(|| err(ln, "TRACK before any FILE".into()))?;
                let num = number(args[0], 99)
                    .filter(|&v| v >= 1)
                    .ok_or_else(|| err(ln, format!("bad track number '{}'", args[0])))?
                    as u8;
                if let Some(prev) = sheet.tracks.last() {
                    if prev.indexes.iter().all(|i| i.number != 1) {
                        return Err(err(ln, format!("track {:02} has no INDEX 01", prev.number)));
                    }
                    if num <= prev.number {
                        return Err(err(
                            ln,
                            format!("track {num:02} after track {:02}", prev.number),
                        ));
                    }
                }
                let ty = args[1].to_ascii_uppercase();
                let kind = CueTrackType::ALL
                    .into_iter()
                    .find(|t| t.keyword() == ty)
                    .ok_or_else(|| err(ln, format!("unknown track type '{}'", args[1])))?;
                sheet.tracks.push(CueTrack {
                    number: num,
                    kind,
                    file,
                    session,
                    flags: Flags::default(),
                    isrc: None,
                    cdtext: CdText::default(),
                    pregap: 0,
                    postgap: 0,
                    indexes: Vec::new(),
                    rems: Vec::new(),
                    line: ln,
                });
            }
            "INDEX" => {
                want(2)?;
                let file = cur_file.ok_or_else(|| err(ln, "INDEX before any FILE".into()))?;
                let t = sheet
                    .tracks
                    .last_mut()
                    .ok_or_else(|| err(ln, "INDEX before any TRACK".into()))?;
                let num = number(args[0], 99)
                    .ok_or_else(|| err(ln, format!("bad index number '{}'", args[0])))?
                    as u8;
                let frames = msf::parse(args[1])
                    .ok_or_else(|| err(ln, format!("bad time '{}' (mm:ss:ff)", args[1])))?;
                match t.indexes.last() {
                    None if num > 1 => {
                        return Err(err(ln, format!("first index is {num:02}, not 00 or 01")))
                    }
                    Some(p) if num != p.number + 1 => {
                        return Err(err(
                            ln,
                            format!("index {num:02} after index {:02}", p.number),
                        ))
                    }
                    _ => {}
                }
                if t.postgap > 0 {
                    return Err(err(ln, "INDEX after POSTGAP".into()));
                }
                t.indexes.push(CueIndex {
                    number: num,
                    file,
                    frames,
                    line: ln,
                });
            }
            "PREGAP" | "POSTGAP" => {
                want(1)?;
                let t = sheet
                    .tracks
                    .last_mut()
                    .ok_or_else(|| err(ln, format!("{kw} before any TRACK")))?;
                let frames = msf::parse(args[0])
                    .ok_or_else(|| err(ln, format!("bad time '{}' (mm:ss:ff)", args[0])))?;
                if kw == "PREGAP" {
                    if !t.indexes.is_empty() {
                        return Err(err(ln, "PREGAP must come before the INDEX lines".into()));
                    }
                    t.pregap = frames;
                } else {
                    if t.indexes.is_empty() {
                        return Err(err(ln, "POSTGAP must come after the INDEX lines".into()));
                    }
                    t.postgap = frames;
                }
            }
            "FLAGS" => {
                let t = sheet
                    .tracks
                    .last_mut()
                    .ok_or_else(|| err(ln, "FLAGS before any TRACK".into()))?;
                for a in &args {
                    match a.to_ascii_uppercase().as_str() {
                        "DCP" => t.flags.dcp = true,
                        "4CH" => t.flags.four_channel = true,
                        "PRE" => t.flags.pre_emphasis = true,
                        "SCMS" => t.flags.scms = true,
                        o => return Err(err(ln, format!("unknown flag '{o}'"))),
                    }
                }
            }
            "ISRC" => {
                want(1)?;
                let t = sheet
                    .tracks
                    .last_mut()
                    .ok_or_else(|| err(ln, "ISRC before any TRACK".into()))?;
                if !valid_isrc(args[0]) {
                    return Err(err(ln, "ISRC must be 12 letters or digits".into()));
                }
                t.isrc = Some(args[0].to_string());
            }
            _ => return Err(err(ln, format!("unknown command '{kw}'"))),
        }
    }
    match sheet.tracks.last() {
        None => return Err(err(0, "no TRACK".into())),
        Some(t) if t.indexes.iter().all(|i| i.number != 1) => {
            return Err(err(
                t.line,
                format!("track {:02} has no INDEX 01", t.number),
            ))
        }
        _ => {}
    }
    Ok(sheet)
}

fn quote(s: &str) -> String {
    format!("\"{s}\"")
}

/// Writes a cue sheet; lines end with CR LF when `crlf`, else LF.
pub fn to_text(sheet: &CueSheet, crlf: bool) -> String {
    let nl = if crlf { "\r\n" } else { "\n" };
    let mut out = String::new();
    let mut line = |indent: usize, s: String| {
        out.push_str(&" ".repeat(indent));
        out.push_str(&s);
        out.push_str(nl);
    };
    for r in &sheet.rems {
        line(0, format!("REM {r}"));
    }
    if let Some(c) = &sheet.catalog {
        line(0, format!("CATALOG {c}"));
    }
    if let Some(c) = &sheet.cdtext_file {
        line(0, format!("CDTEXTFILE {}", quote(c)));
    }
    let cdtext = |line: &mut dyn FnMut(usize, String), indent: usize, t: &CdText| {
        for (k, v) in [
            ("TITLE", &t.title),
            ("PERFORMER", &t.performer),
            ("SONGWRITER", &t.songwriter),
        ] {
            if let Some(v) = v {
                line(indent, format!("{k} {}", quote(v)));
            }
        }
    };
    cdtext(&mut line, 0, &sheet.cdtext);
    let multi = sheet.tracks.iter().any(|t| t.session != 1);
    let mut cur_file: Option<usize> = None;
    let mut cur_session = 0u8;
    let file_line = |f: usize| -> String {
        let file = &sheet.files[f];
        format!("FILE {} {}", quote(&file.name), file.kind.keyword())
    };
    for t in &sheet.tracks {
        if multi && t.session != cur_session {
            line(0, format!("REM SESSION {:02}", t.session));
            cur_session = t.session;
        }
        let f0 = t.indexes.first().map_or(t.file, |i| i.file);
        if cur_file != Some(f0) {
            line(0, file_line(f0));
            cur_file = Some(f0);
        }
        line(2, format!("TRACK {:02} {}", t.number, t.kind.keyword()));
        let f = t.flags;
        if !f.is_empty() {
            let mut words = Vec::new();
            for (on, w) in [
                (f.dcp, "DCP"),
                (f.four_channel, "4CH"),
                (f.pre_emphasis, "PRE"),
                (f.scms, "SCMS"),
            ] {
                if on {
                    words.push(w);
                }
            }
            line(4, format!("FLAGS {}", words.join(" ")));
        }
        if let Some(i) = &t.isrc {
            line(4, format!("ISRC {i}"));
        }
        cdtext(&mut line, 4, &t.cdtext);
        for r in &t.rems {
            line(4, format!("REM {r}"));
        }
        if t.pregap > 0 {
            line(4, format!("PREGAP {}", msf::format(t.pregap)));
        }
        for i in &t.indexes {
            if cur_file != Some(i.file) {
                line(0, file_line(i.file));
                cur_file = Some(i.file);
            }
            line(
                4,
                format!("INDEX {:02} {}", i.number, msf::format(i.frames)),
            );
        }
        if t.postgap > 0 {
            line(4, format!("POSTGAP {}", msf::format(t.postgap)));
        }
    }
    out
}

/// One stretch of a file that belongs to one track.
struct Piece {
    file: usize,
    frames: u32,
    sectors: u64,
    byte_offset: u64,
    track: usize,
}

/// Builds the layout of a parsed sheet. `files[i]` describes `sheet.files[i]` (its
/// resolved path, data offset and length). Notes about the input (trailing bytes,
/// implicit indexes) are appended to `notes`.
pub fn to_layout(
    sheet: &CueSheet,
    files: Vec<ImageFile>,
    notes: &mut Vec<String>,
) -> Result<DiscLayout, FormatError> {
    let lerr = FormatError::Layout;
    if files.len() != sheet.files.len() {
        return Err(lerr("file list does not match the sheet".into()));
    }
    for (cf, f) in sheet.files.iter().zip(&files) {
        if matches!(cf.kind, FileKind::Aiff | FileKind::Mp3) {
            return Err(FormatError::Unsupported(format!(
                "FILE {} is {}; only BINARY, MOTOROLA and WAVE are read",
                f.name,
                cf.kind.keyword()
            )));
        }
    }
    let n = sheet.tracks.len();
    let fmt: Vec<SectorFormat> = sheet.tracks.iter().map(|t| t.kind.layout().1).collect();
    // First stored position of each track: its first INDEX.
    let starts: Vec<(usize, u32)> = sheet
        .tracks
        .iter()
        .map(|t| {
            t.indexes
                .first()
                .map_or((t.file, 0), |i| (i.file, i.frames))
        })
        .collect();
    for w in 1..n {
        if starts[w] <= starts[w - 1] {
            return Err(lerr(format!(
                "track {:02} (line {}) does not start after track {:02}",
                sheet.tracks[w].number,
                sheet.tracks[w].line,
                sheet.tracks[w - 1].number
            )));
        }
    }
    for t in &sheet.tracks {
        for w in t.indexes.windows(2) {
            if (w[1].file, w[1].frames) < (w[0].file, w[0].frames) {
                return Err(lerr(format!(
                    "line {}: index {:02} is before index {:02}",
                    w[1].line, w[1].number, w[0].number
                )));
            }
        }
    }
    // Pieces per file, in order.
    let mut pieces: Vec<Piece> = Vec::new();
    let mut file_sectors = vec![0u64; files.len()];
    let mut active: Option<usize> = None;
    let mut implicit_first_index = false;
    for (f, file) in files.iter().enumerate() {
        let mut bounds: Vec<(u32, usize)> = Vec::new();
        let here: Vec<usize> = (0..n).filter(|&t| starts[t].0 == f).collect();
        match (active, here.first()) {
            (_, Some(&t)) if starts[t].1 == 0 => {}
            (Some(a), _) => bounds.push((0, a)),
            (None, Some(&t)) => {
                // Data before the first track's first index: give it to that track.
                implicit_first_index = true;
                bounds.push((0, t));
            }
            (None, None) => {}
        }
        for &t in &here {
            match bounds.last_mut() {
                Some(b) if b.0 == starts[t].1 => b.1 = t,
                _ => bounds.push((starts[t].1, t)),
            }
            active = Some(t);
        }
        if bounds.is_empty() {
            notes.push(format!("file {} holds no track and is ignored", file.name));
            continue;
        }
        let mut byte = 0u64;
        for k in 0..bounds.len() {
            let (fr, t) = bounds[k];
            let size = fmt[t].size();
            let sectors = match bounds.get(k + 1) {
                Some(&(next, _)) => {
                    let s = (next - fr) as u64;
                    if byte + s * size > file.data_len {
                        return Err(lerr(format!(
                            "file {} is too short: it holds {} bytes, but an index at {} \
                             needs {}",
                            file.name,
                            file.data_len,
                            msf::format(next),
                            byte + s * size
                        )));
                    }
                    s
                }
                None => {
                    let rest = file.data_len.saturating_sub(byte);
                    if rest % size != 0 {
                        notes.push(format!(
                            "file {} ends with {} bytes that do not form a whole {size}-byte \
                             sector; ignored",
                            file.name,
                            rest % size
                        ));
                    }
                    rest / size
                }
            };
            pieces.push(Piece {
                file: f,
                frames: fr,
                sectors,
                byte_offset: byte,
                track: t,
            });
            byte += sectors * size;
        }
        file_sectors[f] = pieces
            .iter()
            .filter(|p| p.file == f)
            .map(|p| p.sectors)
            .sum();
    }
    if implicit_first_index {
        notes.push("sectors before the first INDEX were assigned to the first track".into());
    }
    // Global stored position of each file's start.
    let mut base = vec![0u64; files.len()];
    for f in 1..files.len() {
        base[f] = base[f - 1] + file_sectors[f - 1];
    }
    let global = |file: usize, frames: u32| base[file] as i64 + frames as i64;
    for t in &sheet.tracks {
        for i in &t.indexes {
            if i.frames as u64 >= file_sectors[i.file] {
                return Err(lerr(format!(
                    "line {}: INDEX {:02} {} is at or past the end of {} ({} sectors)",
                    i.line,
                    i.number,
                    msf::format(i.frames),
                    files[i.file].name,
                    file_sectors[i.file]
                )));
            }
        }
    }

    let mut layout = DiscLayout {
        catalog: sheet.catalog.clone(),
        cdtext: sheet.cdtext.clone(),
        cdtext_file: sheet.cdtext_file.clone(),
        rems: sheet.rems.clone(),
        files,
        ..DiscLayout::default()
    };
    let mut shift: i64 = 0;
    let mut cdi_sessions = BTreeSet::new();
    for (ti, ct) in sheet.tracks.iter().enumerate() {
        if ti > 0 && ct.session != sheet.tracks[ti - 1].session {
            shift += session_gap(ct.session) as i64;
        }
        if ct.kind.is_cdi() {
            cdi_sessions.insert(ct.session);
        }
        let (mode, format) = ct.kind.layout();
        let first = if implicit_first_index && ti == 0 {
            global(0, 0) + shift
        } else {
            global(starts[ti].0, starts[ti].1) + shift
        };
        if ct.pregap > 0 {
            layout.extents.push(Extent {
                start: first,
                sectors: ct.pregap as u64,
                track: ti,
                data: ExtentData::Unstored,
            });
            shift += ct.pregap as i64;
        }
        let mut end = first + ct.pregap as i64;
        for p in pieces.iter().filter(|p| p.track == ti) {
            if p.sectors == 0 {
                continue;
            }
            let start = global(p.file, p.frames) + shift;
            layout.extents.push(Extent {
                start,
                sectors: p.sectors,
                track: ti,
                data: ExtentData::Stored {
                    file: p.file,
                    offset: p.byte_offset,
                },
            });
            end = start + p.sectors as i64;
        }
        let mut indexes: Vec<Index> = ct
            .indexes
            .iter()
            .map(|i| Index {
                number: i.number,
                lba: global(i.file, i.frames) + shift,
            })
            .collect();
        if indexes.first().is_some_and(|i| i.number == 1)
            && (ct.pregap > 0 || first < indexes[0].lba)
        {
            indexes.insert(
                0,
                Index {
                    number: 0,
                    lba: first,
                },
            );
        }
        if ct.postgap > 0 {
            layout.extents.push(Extent {
                start: end,
                sectors: ct.postgap as u64,
                track: ti,
                data: ExtentData::Unstored,
            });
            shift += ct.postgap as i64;
            end += ct.postgap as i64;
        }
        layout.tracks.push(Track {
            number: ct.number,
            session: ct.session,
            mode,
            format,
            flags: ct.flags,
            isrc: ct.isrc.clone(),
            cdtext: ct.cdtext.clone(),
            indexes,
            pregap_unstored: ct.pregap,
            postgap_unstored: ct.postgap,
            first,
            end,
            rems: ct.rems.clone(),
        });
    }
    let cdi: Vec<u8> = cdi_sessions.into_iter().collect();
    layout.rebuild_sessions(&cdi);
    layout.validate().map_err(lerr)?;
    Ok(layout)
}

/// The cue sheet describing `layout`, whose files are written under the names
/// `names` (one per layout file). Fails when a track or file arrangement cannot be
/// expressed (a format with no cue type, an index 01 in an unstored gap, a file
/// whose sectors are not in LBA order). CD-TEXT strings containing a double quote
/// get it replaced by an apostrophe, with a warning in the sheet.
pub fn from_layout(layout: &DiscLayout, names: &[String]) -> Result<CueSheet, FormatError> {
    let nr = FormatError::NotRepresentable;
    if names.len() != layout.files.len() {
        return Err(nr("one name per file is needed".into()));
    }
    for n in names {
        if n.is_empty() || n.contains(['"', '\n', '\r']) {
            return Err(nr(format!(
                "file name {n:?} cannot be written in a cue sheet"
            )));
        }
    }
    let mut warnings = Vec::new();
    let mut clean = |s: &Option<String>| -> Option<String> {
        s.as_ref().map(|v| {
            if v.contains(['"', '\n', '\r']) {
                warnings.push(format!("CD-TEXT {v:?}: quotes and line breaks replaced"));
                v.replace('"', "'").replace(['\n', '\r'], " ")
            } else {
                v.clone()
            }
        })
    };
    let mut clean_text = |t: &CdText| CdText {
        title: clean(&t.title),
        performer: clean(&t.performer),
        songwriter: clean(&t.songwriter),
    };
    let disc_text = clean_text(&layout.cdtext);
    let track_texts: Vec<CdText> = layout
        .tracks
        .iter()
        .map(|t| clean_text(&t.cdtext))
        .collect();

    // Sector position within its file of each stored extent.
    let mut cursor_frames = vec![0u64; layout.files.len()];
    let mut cursor_bytes = vec![0u64; layout.files.len()];
    let mut ext_frames = Vec::with_capacity(layout.extents.len());
    for e in &layout.extents {
        match e.data {
            ExtentData::Stored { file, offset } => {
                if offset != cursor_bytes[file] {
                    return Err(nr(format!(
                        "file {} is not filled in LBA order",
                        layout.files[file].name
                    )));
                }
                ext_frames.push(Some(cursor_frames[file]));
                cursor_frames[file] += e.sectors;
                cursor_bytes[file] += e.sectors * layout.tracks[e.track].format.size();
            }
            ExtentData::Unstored => ext_frames.push(None),
        }
    }
    let locate = |lba: i64| -> Option<(usize, u32)> {
        let i = layout
            .extents
            .iter()
            .position(|e| e.start <= lba && lba < e.end())?;
        let e = &layout.extents[i];
        match (e.data, ext_frames[i]) {
            (ExtentData::Stored { file, .. }, Some(fr)) => {
                Some((file, (fr + (lba - e.start) as u64) as u32))
            }
            _ => None,
        }
    };
    let mut tracks = Vec::new();
    for (ti, t) in layout.tracks.iter().enumerate() {
        let cdi = layout
            .sessions
            .iter()
            .any(|s| s.number == t.session && s.disc_type == DiscType::CdI);
        let kind = CueTrackType::from_layout(t.mode, t.format, cdi).ok_or_else(|| {
            nr(format!(
                "track {:02}: {} stored as {:?} has no cue sheet type",
                t.number,
                t.mode.name(),
                t.format
            ))
        })?;
        let mut indexes = Vec::new();
        for ix in &t.indexes {
            match locate(ix.lba) {
                Some((file, frames)) => indexes.push(CueIndex {
                    number: ix.number,
                    file,
                    frames,
                    line: 0,
                }),
                None if ix.number == 0 && t.pregap_unstored > 0 => {}
                None => {
                    return Err(nr(format!(
                        "track {:02} index {:02} is in an unstored gap",
                        t.number, ix.number
                    )))
                }
            }
        }
        if indexes.first().is_some_and(|i| i.number > 1) || indexes.is_empty() {
            return Err(nr(format!("track {:02} has no stored index 01", t.number)));
        }
        tracks.push(CueTrack {
            number: t.number,
            kind,
            file: indexes[0].file,
            session: t.session,
            flags: t.flags,
            isrc: t.isrc.clone(),
            cdtext: track_texts[ti].clone(),
            pregap: t.pregap_unstored,
            postgap: t.postgap_unstored,
            indexes,
            rems: t.rems.clone(),
            line: 0,
        });
    }
    Ok(CueSheet {
        catalog: layout.catalog.clone(),
        cdtext_file: layout.cdtext_file.clone(),
        cdtext: disc_text,
        rems: layout.rems.clone(),
        files: names
            .iter()
            .map(|n| CueFile {
                name: n.clone(),
                kind: FileKind::Binary,
                line: 0,
            })
            .collect(),
        tracks,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn strip_lines(mut s: CueSheet) -> CueSheet {
        for f in &mut s.files {
            f.line = 0;
        }
        for t in &mut s.tracks {
            t.line = 0;
            for i in &mut t.indexes {
                i.line = 0;
            }
        }
        s.warnings.clear();
        s
    }

    const MIXED: &str = "\u{feff}REM GENRE Test\r\n\
        CATALOG 0123456789012\r\n\
        PERFORMER \"The Band\"\r\n\
        TITLE \"Disc \"\r\n\
        FILE \"My Disc (Track 1).bin\" BINARY\r\n\
        \x20 TRACK 01 MODE1/2352\r\n\
        \x20   INDEX 01 00:00:00\r\n\
        \x20 TRACK 02 AUDIO\r\n\
        \tFLAGS DCP PRE\r\n\
        \x20   ISRC USABC9912345\r\n\
        \x20   TITLE \"Song, two\"\r\n\
        \x20   INDEX 00 00:10:00\r\n\
        \x20   INDEX 01 00:12:00\r\n\
        \x20   INDEX 02 00:13:00\r\n\
        \r\n\
        file track3.bin binary\r\n\
        \x20 track 03 audio\r\n\
        \x20   pregap 00:02:00\r\n\
        \x20   index 01 00:00:00\r\n\
        \x20   postgap 00:01:00\r\n";

    #[test]
    fn parses_a_mixed_sheet() {
        let s = parse(MIXED, "t.cue").unwrap();
        assert_eq!(s.catalog.as_deref(), Some("0123456789012"));
        assert_eq!(s.rems, vec!["GENRE Test"]);
        assert_eq!(s.cdtext.title.as_deref(), Some("Disc "));
        assert_eq!(s.files.len(), 2);
        assert_eq!(s.files[0].name, "My Disc (Track 1).bin");
        assert_eq!(s.files[1].name, "track3.bin");
        assert_eq!(s.tracks.len(), 3);
        let t2 = &s.tracks[1];
        assert_eq!(t2.kind, CueTrackType::Audio);
        assert!(t2.flags.dcp && t2.flags.pre_emphasis && !t2.flags.scms);
        assert_eq!(t2.isrc.as_deref(), Some("USABC9912345"));
        assert_eq!(t2.cdtext.title.as_deref(), Some("Song, two"));
        assert_eq!(t2.indexes.len(), 3);
        assert_eq!(t2.indexes[1].frames, 900);
        assert_eq!(t2.indexes[1].line, 13);
        let t3 = &s.tracks[2];
        assert_eq!((t3.pregap, t3.postgap), (150, 75));
        assert_eq!(t3.file, 1);
    }

    #[test]
    fn text_round_trip() {
        let a = parse(MIXED, "t.cue").unwrap();
        for crlf in [true, false] {
            let text = to_text(&a, crlf);
            let b = parse(&text, "out.cue").unwrap();
            assert_eq!(strip_lines(a.clone()), strip_lines(b.clone()));
            assert_eq!(to_text(&b, crlf), text);
        }
    }

    fn bin(name: &str, len: u64) -> ImageFile {
        ImageFile::binary(name, PathBuf::from(name), len)
    }

    #[test]
    fn layout_of_a_mixed_sheet() {
        let s = parse(MIXED, "t.cue").unwrap();
        let mut notes = Vec::new();
        // File 1: 1500 sectors (track 1: 750, track 2: 750). File 2: 300 sectors.
        let l = to_layout(
            &s,
            vec![bin("a", 1500 * 2352), bin("b", 300 * 2352 + 7)],
            &mut notes,
        )
        .unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(l.tracks[0].first, 0);
        assert_eq!(l.tracks[0].end, 750);
        assert_eq!(l.tracks[1].first, 750);
        assert_eq!(l.tracks[1].start(), 900);
        assert_eq!(l.tracks[1].index(2), Some(975));
        assert_eq!(l.tracks[1].end, 1500);
        // Track 3: 150 unstored, then 300 stored, then 75 unstored.
        let t3 = &l.tracks[2];
        assert_eq!((t3.first, t3.start(), t3.end), (1500, 1650, 2025));
        assert_eq!(t3.index(0), Some(1500));
        assert_eq!(l.leadout(), 2025);
        assert_eq!(l.extents.len(), 5);
        assert_eq!(l.extents[3].data, ExtentData::Stored { file: 1, offset: 0 });
        assert_eq!(l.sessions[0].disc_type, DiscType::CdDaOrCdRom);

        // Back to a sheet: same structure.
        let names = vec![
            "My Disc (Track 1).bin".to_string(),
            "track3.bin".to_string(),
        ];
        let back = from_layout(&l, &names).unwrap();
        let mut orig = strip_lines(s.clone());
        orig.files[1].kind = FileKind::Binary;
        assert_eq!(strip_lines(back), orig);
    }

    #[test]
    fn index_00_in_the_previous_file() {
        let text = "FILE \"1.wav\" BINARY\n TRACK 01 AUDIO\n INDEX 01 00:00:00\n \
                    TRACK 02 AUDIO\n INDEX 00 00:01:00\nFILE \"2.wav\" BINARY\n INDEX 01 00:00:00\n";
        let s = parse(text, "x").unwrap();
        let mut notes = Vec::new();
        let l = to_layout(
            &s,
            vec![bin("1", 100 * 2352), bin("2", 50 * 2352)],
            &mut notes,
        )
        .unwrap();
        assert_eq!(l.tracks[1].first, 75);
        assert_eq!(l.tracks[1].start(), 100);
        assert_eq!(l.tracks[1].end, 150);
        let back = from_layout(&l, &["1.wav".into(), "2.wav".into()]).unwrap();
        assert_eq!(strip_lines(back), strip_lines(s));
    }

    #[test]
    fn sessions_insert_the_gap() {
        let text = "REM SESSION 01\nFILE \"a.bin\" BINARY\n TRACK 01 AUDIO\n INDEX 01 00:00:00\n\
                    REM SESSION 02\nFILE \"b.bin\" BINARY\n TRACK 02 MODE2/2352\n INDEX 01 00:00:00\n";
        let s = parse(text, "x").unwrap();
        let l = to_layout(
            &s,
            vec![bin("a", 10 * 2352), bin("b", 20 * 2352)],
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(l.sessions.len(), 2);
        assert_eq!(l.sessions[0].leadout, 10);
        assert_eq!(l.tracks[1].first, 10 + 11_400);
        assert_eq!(l.sessions[1].disc_type, DiscType::CdRomXa);
        let text2 = to_text(
            &from_layout(&l, &["a.bin".into(), "b.bin".into()]).unwrap(),
            false,
        );
        assert!(text2.contains("REM SESSION 02"), "{text2}");
        assert_eq!(strip_lines(parse(&text2, "y").unwrap()), strip_lines(s));
    }

    #[test]
    fn errors_name_the_line() {
        let cases: &[(&str, usize, &str)] = &[
            ("TRACK 01 AUDIO", 1, "before any FILE"),
            (
                "FILE a BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:75",
                3,
                "bad time",
            ),
            (
                "FILE a BINARY\nTRACK 01 AUDIO\nINDEX 02 00:00:00",
                3,
                "not 00 or 01",
            ),
            (
                "FILE a BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 01 AUDIO",
                4,
                "after track",
            ),
            (
                "FILE a BINARY\nTRACK 01 AUDIO\nTRACK 02 AUDIO",
                3,
                "no INDEX 01",
            ),
            (
                "FILE a BINARY\nTRACK 01 MODE3/2352",
                2,
                "unknown track type",
            ),
            ("FILE \"a BINARY", 1, "unterminated"),
            ("FILE a FLAC", 1, "unknown FILE type"),
            ("CATALOG 123", 1, "13 digits"),
            ("FILE a BINARY\nTRACK 01 AUDIO\nISRC US-1", 3, "ISRC"),
            (
                "FILE a BINARY\nTRACK 01 AUDIO\nFLAGS XYZ",
                3,
                "unknown flag",
            ),
            (
                "FILE a BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nPREGAP 00:02:00",
                4,
                "PREGAP",
            ),
            ("BOGUS", 1, "unknown command"),
            ("", 0, "no TRACK"),
            ("REM SESSION 03", 1, "session"),
        ];
        for (text, line, what) in cases {
            match parse(text, "t.cue") {
                Err(FormatError::Parse {
                    line: l, message, ..
                }) => {
                    assert_eq!(l, *line, "{text}: {message}");
                    assert!(message.contains(what), "{text}: {message}");
                }
                other => panic!("{text}: {other:?}"),
            }
        }
    }

    #[test]
    fn layout_errors() {
        let s = parse(
            "FILE a BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:01:00",
            "x",
        )
        .unwrap();
        // File too short for track 2's index.
        let e = to_layout(&s, vec![bin("a", 10 * 2352)], &mut Vec::new()).unwrap_err();
        assert!(e.to_string().contains("too short"), "{e}");
        let s = parse("FILE a MP3\nTRACK 01 AUDIO\nINDEX 01 00:00:00", "x").unwrap();
        assert!(matches!(
            to_layout(&s, vec![bin("a", 2352)], &mut Vec::new()),
            Err(FormatError::Unsupported(_))
        ));
    }

    #[test]
    fn garbage_never_panics() {
        let alphabet: Vec<&str> = vec![
            "FILE",
            "TRACK",
            "INDEX",
            "PREGAP",
            "POSTGAP",
            "REM",
            "SESSION",
            "FLAGS",
            "ISRC",
            "CATALOG",
            "TITLE",
            "\"",
            "\"x y\"",
            "01",
            "00",
            "99",
            "100",
            "00:00:00",
            "99:59:74",
            "1:2",
            "AUDIO",
            "MODE1/2048",
            "MODE2/2352",
            "CDG",
            "BINARY",
            "WAVE",
            "\n",
            "\r\n",
            " ",
            "\t",
            "é",
            "\u{feff}",
            "0",
            "-1",
            "DCP",
        ];
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..3000 {
            let mut s = String::new();
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let len = (x % 40) as usize;
            for _ in 0..len {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                s.push_str(alphabet[(x % alphabet.len() as u64) as usize]);
                if x & 0x100 != 0 {
                    s.push(' ');
                }
            }
            if let Ok(sheet) = parse(&s, "fuzz") {
                let files = sheet
                    .files
                    .iter()
                    .map(|f| bin(&f.name, (x % 5000) * 2352))
                    .collect();
                if let Ok(l) = to_layout(&sheet, files, &mut Vec::new()) {
                    let names: Vec<String> =
                        (0..l.files.len()).map(|i| format!("f{i}.bin")).collect();
                    let _ = from_layout(&l, &names).map(|c| to_text(&c, true));
                }
            }
        }
    }
}
