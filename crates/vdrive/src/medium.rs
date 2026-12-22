// SPDX-License-Identifier: GPL-3.0-or-later
//! The medium in the virtual drive: an image opened with `drivesalvage-formats`,
//! seen as the sectors a drive reads from a disc.
//!
//! Cooked (2048-byte) reads come straight from the image where it stores user
//! data; raw (2352-byte) reads of such images are synthesized with
//! `drivesalvage-cdsector` (sync, header, EDC/ECC), and cooked reads of raw images
//! take the user data out of the stored sector. Subchannel comes from the image
//! (CloneCD `.sub`, CD+G tracks) or is generated (P in index 00, a mode 1 position
//! Q). A [`Replay`] can override sectors with captured evidence.
//!
//! Provenance: MMC-6 (T10/1836-D revision 2g) profile numbers (Table 91), the CD
//! sector layouts of ECMA-130 as modelled by `drivesalvage-cdsector`, and the
//! 2-second pregap before the first track (ECMA-130 22.3.3.3: LBA -150 is time
//! 00:00:00). The DVD-ROM capacity bound is the dual-layer DVD-ROM size of ECMA-267.
//! Original code.

use std::ops::Range;
use std::path::Path;

use drivesalvage_cdsector::layout::SYNC;
use drivesalvage_cdsector::{
    analyze, build_sector, build_xa_sector, repair, C2Map, Mode, Msf, Subheader, SECTOR_SIZE,
};
use drivesalvage_formats::{subq, Content, DiscLayout, SectorFormat, SectorSource, TrackMode};
use serde::Serialize;

use crate::replay::{Replay, Replayed};
use crate::sense::{Sense, HARDWARE_ERROR};
use crate::Error;

/// Bytes of C2 error pointers per CD sector (one bit per byte of 2352).
pub const C2_LEN: usize = 294;
/// Bytes of P-W subchannel per CD sector.
pub const SUB_LEN: usize = 96;
/// Bytes per logical block on every medium.
pub const BLOCK: usize = 2048;
/// Lowest LBA a CD read may address: the start of the first track's pregap.
pub const CD_FIRST_LBA: i64 = -150;
/// One past the last LBA with an MSF address below 100 minutes.
pub const CD_MAX_END: i64 = 449_850;
/// Largest single-track image that the automatic choice treats as a CD (80 min).
pub const CD_AUTO_LIMIT: i64 = 360_000;
/// Largest DVD-ROM in blocks (dual layer, ECMA-267).
pub const DVD_MAX: i64 = 4_173_824;

/// What kind of disc the medium is presented as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaKind {
    /// Profile 0008h: a pressed CD.
    CdRom,
    /// Profile 0009h: a recorded, closed CD-R.
    CdR,
    /// Profile 0010h: DVD-ROM.
    DvdRom,
    /// Profile 0040h: BD-ROM.
    BdRom,
}

impl MediaKind {
    /// Every kind, by descending profile number (the order of the profile list).
    pub const ALL: [MediaKind; 4] = [
        MediaKind::BdRom,
        MediaKind::DvdRom,
        MediaKind::CdR,
        MediaKind::CdRom,
    ];

    /// The MMC profile number.
    pub fn profile(self) -> u16 {
        match self {
            MediaKind::CdRom => 0x0008,
            MediaKind::CdR => 0x0009,
            MediaKind::DvdRom => 0x0010,
            MediaKind::BdRom => 0x0040,
        }
    }

    /// Whether this is a CD (TOC, READ CD, subchannel).
    pub fn is_cd(self) -> bool {
        matches!(self, MediaKind::CdRom | MediaKind::CdR)
    }

    /// A display name.
    pub fn name(self) -> &'static str {
        match self {
            MediaKind::CdRom => "CD-ROM",
            MediaKind::CdR => "CD-R",
            MediaKind::DvdRom => "DVD-ROM",
            MediaKind::BdRom => "BD-ROM",
        }
    }

    /// From a command-line word: `cd`, `cdr`, `dvd` or `bd`.
    pub fn parse(s: &str) -> Option<MediaKind> {
        match s.to_ascii_lowercase().as_str() {
            "cd" | "cd-rom" | "cdrom" => Some(MediaKind::CdRom),
            "cdr" | "cd-r" => Some(MediaKind::CdR),
            "dvd" | "dvd-rom" | "dvdrom" => Some(MediaKind::DvdRom),
            "bd" | "bd-rom" | "bdrom" => Some(MediaKind::BdRom),
            _ => None,
        }
    }
}

/// The sector type of a CD sector, as READ CD's expected sector type names them
/// (MMC-6 Table 352), plus Mode 0 (empty data sectors in gaps).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SectorKind {
    CdDa,
    Mode0,
    Mode1,
    Mode2Formless,
    Mode2Form1,
    Mode2Form2,
}

impl SectorKind {
    fn from_mode(m: Mode) -> SectorKind {
        match m {
            Mode::Mode0 => SectorKind::Mode0,
            Mode::Mode1 => SectorKind::Mode1,
            Mode::Mode2Formless => SectorKind::Mode2Formless,
            Mode::Mode2Form1 => SectorKind::Mode2Form1,
            Mode::Mode2Form2 => SectorKind::Mode2Form2,
        }
    }

    /// Whether READ(10)/(12) can return this sector's 2048 bytes of user data.
    pub fn is_cooked(self) -> bool {
        matches!(self, SectorKind::Mode1 | SectorKind::Mode2Form1)
    }

    /// Where the user data is in the 2352-byte sector (all of it for CD-DA; the
    /// 2336 bytes after the header for Mode 0 and formless Mode 2).
    pub fn user_range(self) -> Range<usize> {
        match self {
            SectorKind::CdDa => 0..SECTOR_SIZE,
            SectorKind::Mode0 | SectorKind::Mode2Formless => 16..SECTOR_SIZE,
            SectorKind::Mode1 => 16..2064,
            SectorKind::Mode2Form1 => 24..2072,
            SectorKind::Mode2Form2 => 24..2348,
        }
    }

    /// Where the EDC (and for Mode 1 and Form 1 the ECC) is; empty when the
    /// sector has none.
    pub fn edc_ecc_range(self) -> Range<usize> {
        match self {
            SectorKind::CdDa | SectorKind::Mode0 | SectorKind::Mode2Formless => {
                SECTOR_SIZE..SECTOR_SIZE
            }
            SectorKind::Mode1 => 2064..SECTOR_SIZE,
            SectorKind::Mode2Form1 => 2072..SECTOR_SIZE,
            SectorKind::Mode2Form2 => 2348..SECTOR_SIZE,
        }
    }
}

/// One CD sector as the drive reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSector {
    /// The 2352 bytes of main channel.
    pub data: Box<[u8; SECTOR_SIZE]>,
    /// Its type.
    pub kind: SectorKind,
    /// De-interleaved P-W subchannel (12 bytes per channel, P first).
    pub sub: [u8; SUB_LEN],
    /// C2 error pointers (MSB first), when replayed evidence has them; `None`
    /// reads as no errors.
    pub c2: Option<Box<[u8; C2_LEN]>>,
}

/// A loaded disc.
pub struct Medium {
    kind: MediaKind,
    layout: DiscLayout,
    source: Box<dyn SectorSource>,
    label: String,
    notes: Vec<String>,
    replay: Option<Replay>,
    /// DVD copyright information (READ DISC STRUCTURE format 01h): the
    /// Copyright Protection System Type and Region Management Information.
    dvd_copyright: (u8, u8),
}

impl std::fmt::Debug for Medium {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Medium")
            .field("kind", &self.kind)
            .field("label", &self.label)
            .field("tracks", &self.layout.tracks.len())
            .field("replay", &self.replay.as_ref().map(|r| r.summary()))
            .finish()
    }
}

/// Whether the layout is one 2048-byte data track from LBA 0 (an ISO image),
/// the only layout a DVD or BD can have here.
fn single_cooked(l: &DiscLayout) -> bool {
    l.sessions.len() == 1
        && l.tracks.len() == 1
        && l.tracks[0].mode == TrackMode::Mode1
        && l.tracks[0].format == SectorFormat::User2048
        && l.tracks[0].first == 0
        && l.tracks[0].start() == 0
}

/// The media kind chosen when none is given: a large ISO image is a DVD-ROM (or a
/// BD-ROM past the DVD size), anything else a CD-ROM.
pub fn auto_kind(l: &DiscLayout) -> MediaKind {
    if single_cooked(l) && l.leadout() > CD_AUTO_LIMIT {
        if l.leadout() <= DVD_MAX {
            MediaKind::DvdRom
        } else {
            MediaKind::BdRom
        }
    } else {
        MediaKind::CdRom
    }
}

fn check_kind(l: &DiscLayout, kind: MediaKind) -> Result<(), Error> {
    if kind.is_cd() {
        if l.leadout() > CD_MAX_END {
            return Err(Error::Invalid(format!(
                "{} sectors do not fit a CD (100 minutes at most); choose dvd or bd",
                l.leadout()
            )));
        }
        if l.tracks.first().is_some_and(|t| t.first < 0) {
            return Err(Error::Invalid("the first track starts before LBA 0".into()));
        }
        return Ok(());
    }
    if !single_cooked(l) {
        return Err(Error::Invalid(format!(
            "a {} needs a single-track image of 2048-byte sectors (an ISO image)",
            kind.name()
        )));
    }
    if kind == MediaKind::DvdRom && l.leadout() > DVD_MAX {
        return Err(Error::Invalid(format!(
            "{} blocks do not fit a DVD-ROM; choose bd",
            l.leadout()
        )));
    }
    Ok(())
}

fn msf_of(lba: i64) -> Result<Msf, Sense> {
    i32::try_from(lba)
        .ok()
        .and_then(Msf::from_lba)
        .ok_or(Sense::LBA_OUT_OF_RANGE.at(lba))
}

fn internal(lba: i64) -> Sense {
    // INTERNAL TARGET FAILURE: the image could not be read.
    Sense::new(HARDWARE_ERROR, 0x44, 0x00).at(lba)
}

/// The sector type of a 2352-byte sector of a track of `mode`.
pub fn classify(mode: TrackMode, raw: &[u8; SECTOR_SIZE]) -> SectorKind {
    if mode == TrackMode::Audio {
        return SectorKind::CdDa;
    }
    match analyze(raw).mode {
        Some(m) => SectorKind::from_mode(m),
        None if mode == TrackMode::Mode1 => SectorKind::Mode1,
        None => SectorKind::Mode2Formless,
    }
}

/// A sector of an unstored gap: silence, or an empty data sector of the track's
/// mode (Mode 1 with zero user data, formless Mode 2).
fn gap_sector(mode: TrackMode, msf: Msf) -> [u8; SECTOR_SIZE] {
    let built = match mode {
        TrackMode::Audio => return [0u8; SECTOR_SIZE],
        TrackMode::Mode1 => build_sector(Mode::Mode1, msf, &[0u8; 2048]),
        TrackMode::Mode2 => build_sector(Mode::Mode2Formless, msf, &[0u8; 2336]),
    };
    built.unwrap_or([0u8; SECTOR_SIZE])
}

impl Medium {
    /// Opens an image (ISO, CUE/BIN, CCD/IMG/SUB, BIN) read-only. `kind` overrides
    /// the automatic choice ([`auto_kind`]).
    pub fn open(path: &Path, kind: Option<MediaKind>) -> Result<Medium, Error> {
        let image = drivesalvage_formats::open(path)?;
        let source = image.source()?;
        let mut m = Medium::new(Box::new(source), kind, path.display().to_string())?;
        m.notes = image.notes.clone();
        Ok(m)
    }

    /// A medium over any sector source (tests use in-memory files).
    pub fn new(
        source: Box<dyn SectorSource>,
        kind: Option<MediaKind>,
        label: impl Into<String>,
    ) -> Result<Medium, Error> {
        let layout = source.layout().clone();
        layout.validate().map_err(Error::Invalid)?;
        let kind = kind.unwrap_or_else(|| auto_kind(&layout));
        check_kind(&layout, kind)?;
        Ok(Medium {
            kind,
            layout,
            source,
            label: label.into(),
            notes: Vec::new(),
            replay: None,
            dvd_copyright: (0, 0),
        })
    }

    /// Makes a DVD report a copy-protection system in its copyright
    /// information (READ DISC STRUCTURE format 01h, MMC-6 6.22): `cpst` 01h
    /// is CSS/CPPM, 02h CPRM; `region` the Region Management Information.
    /// Only the reported fields change: the sectors are not scrambled, and
    /// there are no keys (a test bench for detection, nothing more).
    pub fn set_dvd_copyright(&mut self, cpst: u8, region: u8) -> Result<(), Error> {
        if self.kind != MediaKind::DvdRom {
            return Err(Error::Invalid(format!(
                "copyright information is a DVD field; this medium is a {}",
                self.kind.name()
            )));
        }
        self.dvd_copyright = (cpst, region);
        Ok(())
    }

    /// The DVD copyright information: (CPST, region management).
    pub fn dvd_copyright(&self) -> (u8, u8) {
        self.dvd_copyright
    }

    /// Attaches captured evidence to replay (see [`crate::replay`]). Raw (2352-byte)
    /// sample stores need a CD.
    pub fn set_replay(&mut self, replay: Replay) -> Result<(), Error> {
        if replay.sector_size() == Some(SECTOR_SIZE) && !self.kind.is_cd() {
            return Err(Error::Invalid(format!(
                "a store of 2352-byte samples cannot be replayed on a {}",
                self.kind.name()
            )));
        }
        self.replay = Some(replay);
        Ok(())
    }

    /// [`Medium::set_replay`], builder style.
    pub fn with_replay(mut self, replay: Replay) -> Result<Medium, Error> {
        self.set_replay(replay)?;
        Ok(self)
    }

    /// Removes the replay; the image is read as it is again.
    pub fn take_replay(&mut self) -> Option<Replay> {
        self.replay.take()
    }

    pub fn replay(&self) -> Option<&Replay> {
        self.replay.as_ref()
    }

    pub fn replay_mut(&mut self) -> Option<&mut Replay> {
        self.replay.as_mut()
    }

    pub fn kind(&self) -> MediaKind {
        self.kind
    }

    pub fn layout(&self) -> &DiscLayout {
        &self.layout
    }

    /// Where the medium came from (the image path).
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Notes from opening the image.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Blocks up to the last lead-out: READ CAPACITY reports this minus one.
    pub fn capacity(&self) -> i64 {
        self.layout.leadout()
    }

    /// The lowest readable LBA: -150 on a CD (the first pregap), else 0.
    pub fn first_lba(&self) -> i64 {
        if self.kind.is_cd() {
            CD_FIRST_LBA
        } else {
            0
        }
    }

    /// Whether the drive reports C2 error pointers: only when replayed evidence
    /// can carry them (a store of raw samples).
    pub fn c2_supported(&self) -> bool {
        self.kind.is_cd()
            && self
                .replay
                .as_ref()
                .is_some_and(|r| r.sector_size() == Some(SECTOR_SIZE))
    }

    /// The track (index into the layout) at `lba`; the first track for its
    /// pregap before LBA 0 on a CD.
    pub fn track_index(&self, lba: i64) -> Option<usize> {
        let first = self.layout.tracks.first()?;
        if self.kind.is_cd() && (CD_FIRST_LBA..first.first).contains(&lba) {
            return Some(0);
        }
        self.layout.track_at(lba)
    }

    fn track_or_range_error(&self, lba: i64) -> Result<usize, Sense> {
        self.track_index(lba).ok_or(Sense::LBA_OUT_OF_RANGE.at(lba))
    }

    fn lookup(&mut self, lba: i64) -> Replayed {
        match &mut self.replay {
            Some(r) => r.lookup(lba),
            None => Replayed::Image,
        }
    }

    /// What the image stores at `lba` of track `t` (nothing for the generated
    /// pregap before the first track).
    fn content(&mut self, lba: i64, t: usize) -> Result<(Content, Option<[u8; SUB_LEN]>), Sense> {
        if lba < self.layout.tracks[t].first {
            return Ok((Content::Unstored, None));
        }
        let s = self.source.read(lba).map_err(|_| internal(lba))?;
        Ok((s.content, s.sub))
    }

    fn to_raw(
        &self,
        lba: i64,
        t: usize,
        content: Content,
    ) -> Result<Box<[u8; SECTOR_SIZE]>, Sense> {
        let mode = self.layout.tracks[t].mode;
        let msf = msf_of(lba)?;
        let raw = match content {
            Content::Raw(r) => return Ok(r),
            Content::User2048(d) => match mode {
                TrackMode::Mode2 => build_xa_sector(msf, Subheader::data(false), &d, true),
                _ => build_sector(Mode::Mode1, msf, &d),
            }
            .map_err(|_| internal(lba))?,
            Content::Mode2Body(b) => {
                let mut r = [0u8; SECTOR_SIZE];
                r[..SYNC.len()].copy_from_slice(&SYNC);
                r[12..15].copy_from_slice(&msf.to_bcd());
                r[15] = 2;
                let n = b.len().min(SECTOR_SIZE - 16);
                r[16..16 + n].copy_from_slice(&b[..n]);
                r
            }
            Content::Unstored => gap_sector(mode, msf),
            Content::Missing => return Err(Sense::UNRECOVERED_READ.at(lba)),
        };
        Ok(Box::new(raw))
    }

    /// Generated subchannel for `lba` of track `t`.
    fn generated_sub(&self, lba: i64, t: usize) -> [u8; SUB_LEN] {
        if let Some(s) = subq::generate(&self.layout, lba) {
            return s;
        }
        // The pregap before the first track: index 00, counting down.
        let track = &self.layout.tracks[t];
        let rel = (track.start() - 1 - lba).max(0) as u32;
        let mut sub = [0u8; SUB_LEN];
        sub[..12].fill(0xFF);
        let q = subq::position_q(track.flags.control(track.mode), track.number, 0, rel, lba);
        sub[12..24].copy_from_slice(&q);
        sub
    }

    fn image_raw(&mut self, lba: i64, t: usize) -> Result<RawSector, Sense> {
        let (content, sub) = self.content(lba, t)?;
        let data = self.to_raw(lba, t, content)?;
        let kind = classify(self.layout.tracks[t].mode, &data);
        let sub = sub.unwrap_or_else(|| self.generated_sub(lba, t));
        Ok(RawSector {
            data,
            kind,
            sub,
            c2: None,
        })
    }

    fn sub_at(&mut self, lba: i64, t: usize) -> [u8; SUB_LEN] {
        let stored = match self.content(lba, t) {
            Ok((_, s)) => s,
            Err(_) => None,
        };
        stored.unwrap_or_else(|| self.generated_sub(lba, t))
    }

    /// Reads one CD sector as READ CD sees it: the image's sector, or the replayed
    /// evidence for it.
    pub fn read_raw(&mut self, lba: i64) -> Result<RawSector, Sense> {
        if !self.kind.is_cd() {
            return Err(Sense::ILLEGAL_MODE);
        }
        let t = self.track_or_range_error(lba)?;
        match self.lookup(lba) {
            Replayed::Image => self.image_raw(lba, t),
            Replayed::Fail(s) => Err(s),
            Replayed::Raw { data, c2 } => {
                let kind = classify(self.layout.tracks[t].mode, &data);
                let sub = self.sub_at(lba, t);
                Ok(RawSector {
                    data,
                    kind,
                    sub,
                    c2,
                })
            }
            Replayed::Cooked(user) => {
                let mode = self.layout.tracks[t].mode;
                if mode == TrackMode::Audio || user.len() != BLOCK {
                    return self.image_raw(lba, t);
                }
                let msf = msf_of(lba)?;
                let (built, kind) = if mode == TrackMode::Mode1 {
                    (build_sector(Mode::Mode1, msf, &user), SectorKind::Mode1)
                } else {
                    (
                        build_xa_sector(msf, Subheader::data(false), &user, true),
                        SectorKind::Mode2Form1,
                    )
                };
                let data = Box::new(built.map_err(|_| internal(lba))?);
                let sub = self.sub_at(lba, t);
                Ok(RawSector {
                    data,
                    kind,
                    sub,
                    c2: None,
                })
            }
        }
    }

    /// Reads the 2048 bytes of user data of one block, as READ(10)/(12) do. CD
    /// sectors other than Mode 1 and Mode 2 Form 1 are ILLEGAL MODE FOR THIS TRACK.
    /// A replayed raw sample goes through EDC/ECC correction (with its C2 pointers
    /// as erasures), as a drive's decoder would: uncorrectable is L-EC
    /// UNCORRECTABLE ERROR.
    pub fn read_user(&mut self, lba: i64) -> Result<Vec<u8>, Sense> {
        let t = self.track_or_range_error(lba)?;
        let mode = self.layout.tracks[t].mode;
        if mode == TrackMode::Audio {
            return Err(Sense::ILLEGAL_MODE.at(lba));
        }
        match self.lookup(lba) {
            Replayed::Fail(s) => Err(s),
            Replayed::Cooked(user) => Ok(user),
            Replayed::Raw { data, c2 } => decode_user(lba, mode, *data, c2.as_deref()),
            Replayed::Image => {
                let (content, _) = self.content(lba, t)?;
                if let Content::User2048(d) = content {
                    return Ok(d);
                }
                let raw = self.to_raw(lba, t, content)?;
                let kind = classify(mode, &raw);
                if !kind.is_cooked() {
                    return Err(Sense::ILLEGAL_MODE.at(lba));
                }
                Ok(raw[kind.user_range()].to_vec())
            }
        }
    }
}

fn decode_user(
    lba: i64,
    mode: TrackMode,
    mut raw: [u8; SECTOR_SIZE],
    c2: Option<&[u8; C2_LEN]>,
) -> Result<Vec<u8>, Sense> {
    let kind = classify(mode, &raw);
    if !kind.is_cooked() {
        return Err(Sense::ILLEGAL_MODE.at(lba));
    }
    let flagged = c2.is_some_and(|c| c.iter().any(|&b| b != 0));
    if !flagged && analyze(&raw).edc_ok() {
        return Ok(raw[kind.user_range()].to_vec());
    }
    let map = c2.and_then(|c| C2Map::from_mmc(c).ok());
    if repair(&mut raw, map.as_ref()).is_good() {
        Ok(raw[kind.user_range()].to_vec())
    } else {
        Err(Sense::LEC_UNCORRECTABLE.at(lba))
    }
}
