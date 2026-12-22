// SPDX-License-Identifier: GPL-3.0-or-later
//! The disc layout model shared by every image format.
//!
//! A disc is a sequence of sessions; a session a sequence of tracks followed by a
//! lead-out; a track a run of sectors with indexes (index 00 is the pregap, 01 the
//! start of the track proper, more may follow). Each sector of a track is either
//! **stored** in one of the image files, in that track's [`SectorFormat`], or
//! **unstored** (a cue sheet PREGAP or POSTGAP: silence or empty data sectors the
//! image does not hold). [`Extent`]s map every LBA of every track to one of those.
//!
//! # Provenance
//!
//! - Sessions, tracks, indexes, pregaps and the lead-out: ECMA-130 (2nd ed.)
//!   clauses 20-22 and the MMC-6 READ TOC/PMA/ATIP description.
//! - Track CONTROL bits (four-channel, data, digital copy permitted,
//!   pre-emphasis): ECMA-130 22.3.2 and the MMC-6 Q sub-channel CONTROL field.
//!   SCMS (the serial copy management system) is not a CONTROL bit; cue sheets carry
//!   it as a FLAGS word.
//! - Disc type codes of the TOC A0 entry (00h CD-DA or CD-ROM, 10h CD-I, 20h
//!   CD-ROM XA): MMC-6, READ TOC/PMA/ATIP format 0010b.
//! - Storage sizes per track type (2352, 2448 with CD+G subcode, 2048, 2336): the
//!   CDRWIN cue sheet track types. Original code.

use std::path::{Path, PathBuf};

use serde::{Serialize, Serializer};

/// The data layout of a track's sectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackMode {
    /// CD-DA: 2352 bytes of audio samples per sector, no sync, EDC or ECC.
    Audio,
    /// Mode 1: 2048 bytes of user data with EDC and ECC.
    Mode1,
    /// Mode 2: CD-ROM XA (Form 1 or Form 2 per sector, as each sector's subheader
    /// says) or formless Mode 2. The session's [`DiscType`] says whether the disc
    /// declares XA; inspection with verification counts the forms found.
    Mode2,
}

impl TrackMode {
    /// Whether the track holds data sectors (sync, header).
    pub fn is_data(self) -> bool {
        self != TrackMode::Audio
    }

    /// The CloneCD `MODE=` value and the TOC-style mode number.
    pub fn number(self) -> u8 {
        match self {
            TrackMode::Audio => 0,
            TrackMode::Mode1 => 1,
            TrackMode::Mode2 => 2,
        }
    }

    /// A short name.
    pub fn name(self) -> &'static str {
        match self {
            TrackMode::Audio => "audio",
            TrackMode::Mode1 => "mode1",
            TrackMode::Mode2 => "mode2",
        }
    }
}

/// The disc type recorded in the TOC (A0 entry, PSEC field).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DiscType {
    /// 00h: CD-DA or CD-ROM.
    #[default]
    CdDaOrCdRom,
    /// 10h: CD-I.
    CdI,
    /// 20h: CD-ROM XA.
    CdRomXa,
}

impl DiscType {
    /// The TOC code.
    pub fn code(self) -> u8 {
        match self {
            DiscType::CdDaOrCdRom => 0x00,
            DiscType::CdI => 0x10,
            DiscType::CdRomXa => 0x20,
        }
    }

    /// From a TOC code.
    pub fn from_code(c: u8) -> Option<DiscType> {
        match c {
            0x00 => Some(DiscType::CdDaOrCdRom),
            0x10 => Some(DiscType::CdI),
            0x20 => Some(DiscType::CdRomXa),
            _ => None,
        }
    }
}

/// How each sector of a track is stored in its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SectorFormat {
    /// 2352 bytes: the whole sector (audio samples, or sync, header, data, EDC
    /// and ECC).
    Raw2352,
    /// 2352 bytes followed by 96 bytes of raw (interleaved) P-W subchannel, as in
    /// the cue sheet `CDG` track type.
    Raw2448,
    /// 2048 bytes of user data (Mode 1, or Mode 2 Form 1 user data).
    User2048,
    /// 2336 bytes: a Mode 2 sector without its sync and header (bytes 16..2352).
    Mode2Body2336,
    /// 2352 bytes followed by 96 bytes of raw (interleaved) P-W subchannel as read
    /// from the disc (Alcohol MDF, Nero, DiscJuggler and CHD images with
    /// subchannel): all eight channels are meaningful, unlike [`Raw2448`].
    ///
    /// [`Raw2448`]: SectorFormat::Raw2448
    Raw2448Sub,
    /// 2352 bytes followed by 16 bytes of Q subchannel (12 bytes with CRC, 3 bytes
    /// of padding, then a byte whose bit 7 is the P flag), as DiscJuggler stores it.
    Raw2368Pq,
}

impl SectorFormat {
    /// Bytes per sector in the file.
    pub fn size(self) -> u64 {
        match self {
            SectorFormat::Raw2352 => 2352,
            SectorFormat::Raw2448 => 2448,
            SectorFormat::User2048 => 2048,
            SectorFormat::Mode2Body2336 => 2336,
            SectorFormat::Raw2448Sub => 2448,
            SectorFormat::Raw2368Pq => 2368,
        }
    }

    /// Whether the whole 2352-byte sector is stored.
    pub fn is_raw(self) -> bool {
        matches!(
            self,
            SectorFormat::Raw2352
                | SectorFormat::Raw2448
                | SectorFormat::Raw2448Sub
                | SectorFormat::Raw2368Pq
        )
    }

    /// Whether each stored sector carries subchannel read from the disc.
    pub fn has_disc_subchannel(self) -> bool {
        matches!(self, SectorFormat::Raw2448Sub | SectorFormat::Raw2368Pq)
    }
}

/// Track flags: the CONTROL bits of the Q subchannel, and SCMS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
pub struct Flags {
    /// Digital copy permitted (CONTROL bit 1).
    pub dcp: bool,
    /// Four-channel audio (CONTROL bit 3).
    pub four_channel: bool,
    /// Pre-emphasis (CONTROL bit 0, audio tracks).
    pub pre_emphasis: bool,
    /// Serial copy management system (cue sheet FLAGS only).
    pub scms: bool,
}

/// CONTROL bit 0: pre-emphasis (audio).
pub const CONTROL_PRE: u8 = 0x1;
/// CONTROL bit 1: digital copy permitted.
pub const CONTROL_DCP: u8 = 0x2;
/// CONTROL bit 2: data track.
pub const CONTROL_DATA: u8 = 0x4;
/// CONTROL bit 3: four-channel audio.
pub const CONTROL_4CH: u8 = 0x8;

impl Flags {
    /// The 4-bit CONTROL field of a track of `mode` with these flags.
    pub fn control(self, mode: TrackMode) -> u8 {
        let mut c = 0;
        if mode.is_data() {
            c |= CONTROL_DATA;
        } else {
            if self.four_channel {
                c |= CONTROL_4CH;
            }
            if self.pre_emphasis {
                c |= CONTROL_PRE;
            }
        }
        if self.dcp {
            c |= CONTROL_DCP;
        }
        c
    }

    /// Flags from a CONTROL field (bits 0 and 3 count only for audio tracks).
    pub fn from_control(c: u8) -> Flags {
        let data = c & CONTROL_DATA != 0;
        Flags {
            dcp: c & CONTROL_DCP != 0,
            four_channel: !data && c & CONTROL_4CH != 0,
            pre_emphasis: !data && c & CONTROL_PRE != 0,
            scms: false,
        }
    }

    /// Whether no flag is set.
    pub fn is_empty(self) -> bool {
        self == Flags::default()
    }
}

/// The CD-TEXT strings a cue sheet carries.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct CdText {
    /// TITLE.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// PERFORMER.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performer: Option<String>,
    /// SONGWRITER.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub songwriter: Option<String>,
}

impl CdText {
    /// Whether no string is set.
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.performer.is_none() && self.songwriter.is_none()
    }
}

/// One index of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Index {
    /// 0 (pregap) to 99.
    pub number: u8,
    /// Absolute LBA where it starts.
    pub lba: i64,
}

/// One track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Track {
    /// Track number, 1..=99.
    pub number: u8,
    /// Session number, from 1.
    pub session: u8,
    /// Data layout.
    pub mode: TrackMode,
    /// How stored sectors are stored.
    pub format: SectorFormat,
    /// CONTROL flags and SCMS.
    pub flags: Flags,
    /// ISRC (12 characters), if recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// CD-TEXT strings.
    #[serde(skip_serializing_if = "CdText::is_empty")]
    pub cdtext: CdText,
    /// Indexes, ascending by number and LBA; index 01 is always present.
    pub indexes: Vec<Index>,
    /// Sectors at the start of the track that no file stores (cue PREGAP).
    pub pregap_unstored: u32,
    /// Sectors at the end of the track that no file stores (cue POSTGAP).
    pub postgap_unstored: u32,
    /// First LBA of the track's region (its pregap included).
    pub first: i64,
    /// One past the last LBA of the region.
    pub end: i64,
    /// Cue sheet REM lines inside the track (kept for cue output).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rems: Vec<String>,
}

impl Track {
    /// A track with no flags, metadata, indexes or sectors yet (`first` and `end`
    /// at 0); readers fill in the rest.
    pub fn new(number: u8, session: u8, mode: TrackMode, format: SectorFormat) -> Track {
        Track {
            number,
            session,
            mode,
            format,
            flags: Flags::default(),
            isrc: None,
            cdtext: CdText::default(),
            indexes: Vec::new(),
            pregap_unstored: 0,
            postgap_unstored: 0,
            first: 0,
            end: 0,
            rems: Vec::new(),
        }
    }

    /// LBA of index `n`.
    pub fn index(&self, n: u8) -> Option<i64> {
        self.indexes.iter().find(|i| i.number == n).map(|i| i.lba)
    }

    /// LBA of index 01, the start of the track proper.
    pub fn start(&self) -> i64 {
        self.index(1).unwrap_or(self.first)
    }

    /// Sectors in the region.
    pub fn sectors(&self) -> u64 {
        (self.end - self.first).max(0) as u64
    }

    /// Sectors before index 01 (the pregap, stored or not).
    pub fn pregap(&self) -> u64 {
        (self.start() - self.first).max(0) as u64
    }

    /// The index in effect at `lba` (0 before index 01).
    pub fn index_at(&self, lba: i64) -> u8 {
        let mut n = 0;
        for i in &self.indexes {
            if i.lba <= lba {
                n = i.number;
            }
        }
        n
    }
}

/// One session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Session {
    /// Session number, from 1.
    pub number: u8,
    /// The disc type of its TOC.
    pub disc_type: DiscType,
    /// Index (into [`DiscLayout::tracks`]) of its first track.
    pub first_track: usize,
    /// Index of its last track.
    pub last_track: usize,
    /// LBA of its lead-out.
    pub leadout: i64,
    /// CloneCD `[Session n]` PreGapMode and PreGapSubC, as read from a CCD file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ccd_pregap: Option<(u8, u8)>,
}

/// The container type of an image file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    /// Plain sector data, audio samples little-endian.
    Binary,
    /// Plain sector data, audio samples big-endian.
    Motorola,
    /// RIFF WAVE, 44.1 kHz 16-bit stereo PCM.
    Wave,
    /// AIFF (not read).
    Aiff,
    /// MP3 (not read).
    Mp3,
}

impl FileKind {
    /// The cue sheet keyword.
    pub fn keyword(&self) -> &'static str {
        match self {
            FileKind::Binary => "BINARY",
            FileKind::Motorola => "MOTOROLA",
            FileKind::Wave => "WAVE",
            FileKind::Aiff => "AIFF",
            FileKind::Mp3 => "MP3",
        }
    }
}

fn display_path<S: Serializer>(p: &Path, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&p.display().to_string())
}

/// A file that holds sectors (or subchannel) of the image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImageFile {
    /// The name as the control file writes it.
    pub name: String,
    /// Where it is.
    #[serde(serialize_with = "display_path")]
    pub path: PathBuf,
    /// Container type.
    pub kind: FileKind,
    /// Byte offset of the sector data in the file (the WAVE header size).
    pub data_offset: u64,
    /// Bytes of sector data.
    pub data_len: u64,
}

impl ImageFile {
    /// A plain binary file of `data_len` bytes.
    pub fn binary(name: &str, path: PathBuf, data_len: u64) -> ImageFile {
        ImageFile {
            name: name.to_string(),
            path,
            kind: FileKind::Binary,
            data_offset: 0,
            data_len,
        }
    }
}

/// Where the sectors of an extent are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtentData {
    /// In file `file` (index into [`DiscLayout::files`]), the first sector at
    /// byte `offset` of its data; sectors follow each other in the track's format.
    Stored {
        /// File index.
        file: usize,
        /// Byte offset within the file's data.
        offset: u64,
    },
    /// Not stored: silence for audio, generated empty sectors for data.
    Unstored,
}

/// A run of consecutive LBAs of one track, stored the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Extent {
    /// First LBA.
    pub start: i64,
    /// Number of sectors.
    pub sectors: u64,
    /// Index of the track (into [`DiscLayout::tracks`]).
    pub track: usize,
    /// Where the sectors are.
    pub data: ExtentData,
}

impl Extent {
    /// One past the last LBA.
    pub fn end(&self) -> i64 {
        self.start + self.sectors as i64
    }
}

/// One raw TOC entry (MMC READ TOC format 0010b; the CloneCD `[Entry n]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct TocEntry {
    /// Session number.
    pub session: u8,
    /// POINT: a track number, or A0h/A1h/A2h/B0h/C0h...
    pub point: u8,
    /// ADR (low nibble of the CONTROL/ADR byte).
    pub adr: u8,
    /// CONTROL (high nibble of the CONTROL/ADR byte).
    pub control: u8,
    /// TNO (0 in the lead-in).
    pub track_no: u8,
    /// MIN, SEC, FRAME: the lead-in running time of the entry.
    pub amin: u8,
    /// See `amin`.
    pub asec: u8,
    /// See `amin`.
    pub aframe: u8,
    /// ZERO byte.
    pub zero: u8,
    /// PMIN, PSEC, PFRAME: the point's value (a start time, or other fields).
    pub pmin: u8,
    /// See `pmin`.
    pub psec: u8,
    /// See `pmin`.
    pub pframe: u8,
}

/// TOC POINT of the first-track entry.
pub const POINT_A0: u8 = 0xA0;
/// TOC POINT of the last-track entry.
pub const POINT_A1: u8 = 0xA1;
/// TOC POINT of the lead-out entry.
pub const POINT_A2: u8 = 0xA2;

impl TocEntry {
    /// The PMIN/PSEC/PFRAME time as an LBA (time - 150).
    pub fn p_lba(&self) -> i64 {
        msf_to_lba(self.pmin, self.psec, self.pframe)
    }

    /// The AMIN/ASEC/AFRAME time as an LBA.
    pub fn a_lba(&self) -> i64 {
        msf_to_lba(self.amin, self.asec, self.aframe)
    }
}

/// LBA of an absolute time (binary fields).
pub fn msf_to_lba(m: u8, s: u8, f: u8) -> i64 {
    (m as i64 * 60 + s as i64) * 75 + f as i64 - crate::msf::LBA_OFFSET
}

/// Absolute time (binary fields) of an LBA in 0..=449849 (time below 100 minutes).
pub fn lba_to_msf(lba: i64) -> Option<(u8, u8, u8)> {
    let t = lba + crate::msf::LBA_OFFSET;
    if !(0..100 * 4500).contains(&t) {
        return None;
    }
    Some(((t / 4500) as u8, (t / 75 % 60) as u8, (t % 75) as u8))
}

/// A whole disc image's layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct DiscLayout {
    /// Media catalog number (13 digits), if recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<String>,
    /// Disc-level CD-TEXT strings.
    #[serde(skip_serializing_if = "CdText::is_empty")]
    pub cdtext: CdText,
    /// A cue sheet CDTEXTFILE reference (not read).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdtext_file: Option<String>,
    /// Raw CD-TEXT packs (CloneCD `[CDText]`), kept for CloneCD output.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cdtext_packs: Vec<Vec<u8>>,
    /// Disc-level cue sheet REM lines.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rems: Vec<String>,
    /// Sessions, in order.
    pub sessions: Vec<Session>,
    /// Tracks, in order.
    pub tracks: Vec<Track>,
    /// Files holding sector data.
    pub files: Vec<ImageFile>,
    /// Every LBA of every track, in ascending order.
    pub extents: Vec<Extent>,
    /// A CloneCD-style subchannel file: 96 de-interleaved bytes per sector, LBA
    /// `n` at byte `96 n`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub: Option<ImageFile>,
    /// The raw TOC as read from a CloneCD file (empty for other formats).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub toc: Vec<TocEntry>,
}

impl DiscLayout {
    /// LBA of the last session's lead-out (0 for an empty layout).
    pub fn leadout(&self) -> i64 {
        self.sessions.last().map_or(0, |s| s.leadout)
    }

    /// The extent holding `lba`.
    pub fn extent_at(&self, lba: i64) -> Option<&Extent> {
        let i = self.extents.partition_point(|e| e.end() <= lba);
        self.extents.get(i).filter(|e| e.start <= lba)
    }

    /// Index (into `tracks`) of the track whose region holds `lba`.
    pub fn track_at(&self, lba: i64) -> Option<usize> {
        self.tracks
            .iter()
            .position(|t| t.first <= lba && lba < t.end)
    }

    /// Sectors of stored extents that lie past the end of their file.
    pub fn missing_sectors(&self) -> u64 {
        let mut n = 0;
        for e in &self.extents {
            if let ExtentData::Stored { file, offset } = e.data {
                let size = self.tracks[e.track].format.size();
                let have = self.files[file].data_len.saturating_sub(offset) / size;
                n += e.sectors.saturating_sub(have);
            }
        }
        n
    }

    /// Whether any track is stored with subchannel, or a sub file exists.
    pub fn has_subchannel(&self) -> bool {
        self.sub.is_some()
            || self
                .tracks
                .iter()
                .any(|t| t.format == SectorFormat::Raw2448 || t.format.has_disc_subchannel())
    }

    /// Checks the invariants every reader and writer relies on.
    pub fn validate(&self) -> Result<(), String> {
        if self.tracks.is_empty() {
            return Err("no tracks".into());
        }
        if self.sessions.is_empty() {
            return Err("no sessions".into());
        }
        let mut prev_number = 0u8;
        let mut prev_end = i64::MIN;
        for (i, t) in self.tracks.iter().enumerate() {
            if t.number == 0 || t.number > 99 || t.number <= prev_number {
                return Err(format!(
                    "track numbers must ascend within 1..=99 (track {} after {})",
                    t.number, prev_number
                ));
            }
            prev_number = t.number;
            if t.first > t.end || t.first < prev_end {
                return Err(format!("track {} overlaps the track before it", t.number));
            }
            prev_end = t.end;
            if t.index(1).is_none() {
                return Err(format!("track {} has no index 01", t.number));
            }
            let mut last: Option<Index> = None;
            for ix in &t.indexes {
                if ix.lba < t.first || ix.lba >= t.end.max(t.first + 1) {
                    return Err(format!(
                        "track {} index {:02} at LBA {} is outside the track ({}..{})",
                        t.number, ix.number, ix.lba, t.first, t.end
                    ));
                }
                if let Some(l) = last {
                    if ix.number <= l.number || ix.lba < l.lba {
                        return Err(format!(
                            "track {} indexes out of order at index {:02}",
                            t.number, ix.number
                        ));
                    }
                }
                last = Some(*ix);
            }
            let covered: u64 = self
                .extents
                .iter()
                .filter(|e| e.track == i)
                .map(|e| e.sectors)
                .sum();
            if covered != t.sectors() {
                return Err(format!(
                    "track {} has {} sectors but its extents cover {covered}",
                    t.number,
                    t.sectors()
                ));
            }
        }
        let mut prev = i64::MIN;
        for e in &self.extents {
            if e.start < prev {
                return Err("extents out of order".into());
            }
            prev = e.end();
            let t = self
                .tracks
                .get(e.track)
                .ok_or_else(|| "extent names a missing track".to_string())?;
            if e.start < t.first || e.end() > t.end {
                return Err(format!("extent outside track {}", t.number));
            }
            // A file shorter than its extents is not a layout error: the missing
            // sectors read as `Content::Missing` and are reported.
            if let ExtentData::Stored { file, .. } = e.data {
                if file >= self.files.len() {
                    return Err("extent names a missing file".into());
                }
            }
        }
        for (n, s) in self.sessions.iter().enumerate() {
            if s.number as usize != n + 1 {
                return Err("session numbers must count from 1".into());
            }
            let (a, b) = (s.first_track, s.last_track);
            if a > b || b >= self.tracks.len() {
                return Err(format!("session {} has no tracks", s.number));
            }
            if self.tracks[a..=b].iter().any(|t| t.session != s.number) {
                return Err(format!("session {} track list mismatch", s.number));
            }
            if s.leadout < self.tracks[b].end {
                return Err(format!("session {} lead-out inside a track", s.number));
            }
        }
        if self
            .sessions
            .iter()
            .map(|s| s.last_track - s.first_track + 1)
            .sum::<usize>()
            != self.tracks.len()
        {
            return Err("tracks not covered by sessions".into());
        }
        Ok(())
    }

    /// Builds the sessions from the tracks' session numbers and region ends; the
    /// lead-out of each session is the end of its last track. The disc type is
    /// CD-I if `cdi` names the session, CD-ROM XA if it has a Mode 2 track.
    pub fn rebuild_sessions(&mut self, cdi: &[u8]) {
        self.sessions.clear();
        for (i, t) in self.tracks.iter().enumerate() {
            match self.sessions.last_mut() {
                Some(s) if s.number == t.session => {
                    s.last_track = i;
                    s.leadout = t.end;
                }
                _ => self.sessions.push(Session {
                    number: t.session,
                    disc_type: DiscType::CdDaOrCdRom,
                    first_track: i,
                    last_track: i,
                    leadout: t.end,
                    ccd_pregap: None,
                }),
            }
        }
        for s in &mut self.sessions {
            let tracks = &self.tracks[s.first_track..=s.last_track];
            s.disc_type = if cdi.contains(&s.number) {
                DiscType::CdI
            } else if tracks.iter().any(|t| t.mode == TrackMode::Mode2) {
                DiscType::CdRomXa
            } else {
                DiscType::CdDaOrCdRom
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_round_trip() {
        let f = Flags {
            dcp: true,
            four_channel: true,
            pre_emphasis: true,
            scms: false,
        };
        assert_eq!(f.control(TrackMode::Audio), 0xB);
        assert_eq!(Flags::from_control(0xB), f);
        // Data tracks: only DCP survives.
        assert_eq!(f.control(TrackMode::Mode1), 0x6);
        assert_eq!(
            Flags::from_control(0x6),
            Flags {
                dcp: true,
                ..Flags::default()
            }
        );
    }

    #[test]
    fn msf_lba() {
        assert_eq!(lba_to_msf(0), Some((0, 2, 0)));
        assert_eq!(lba_to_msf(-150), Some((0, 0, 0)));
        assert_eq!(lba_to_msf(-151), None);
        assert_eq!(lba_to_msf(449_849), Some((99, 59, 74)));
        assert_eq!(lba_to_msf(449_850), None);
        assert_eq!(msf_to_lba(1, 0, 0), 4350);
    }
}
