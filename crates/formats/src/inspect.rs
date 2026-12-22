// SPDX-License-Identifier: GPL-3.0-or-later
//! A summary of an image: sessions, tracks, sizes, files, and (optionally) a
//! per-track verification of every sector.
//!
//! Verification classifies each raw data sector with `drivesalvage-cdsector`'s
//! `analyze` (EDC/ECC), checks its header address against its LBA, and checks the
//! Q subchannel CRC and position where subchannel is stored. Audio has nothing to
//! verify; 2048-byte sectors carry no EDC/ECC. Nothing is changed.
//!
//! Provenance: original code over this crate's model and `drivesalvage-cdsector`.

use std::collections::BTreeMap;

use serde::Serialize;

use drivesalvage_cdsector::layout::{MODE_BYTE, SYNC};
use drivesalvage_cdsector::{analyze, Integrity, Msf, SECTOR_SIZE};

use crate::chd::ChdVerify;
use crate::cue::CueTrackType;
use crate::error::FormatError;
use crate::layout::{CdText, DiscType, Flags, Index, SectorFormat, TrackMode};
use crate::open::{Container, Format, Image};
use crate::source::{Content, SectorSource};
use crate::subq;

/// LBAs listed per track in a verification.
pub const MAX_LISTED: usize = 64;

/// One file of the image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileSummary {
    /// Name as the control file gives it.
    pub name: String,
    /// Path.
    pub path: String,
    /// Container type.
    pub kind: String,
    /// Bytes of sector data.
    pub bytes: u64,
}

/// One track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrackSummary {
    /// Number.
    pub number: u8,
    /// Session.
    pub session: u8,
    /// Mode.
    pub mode: TrackMode,
    /// Storage.
    pub format: SectorFormat,
    /// The cue sheet type, if one exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cue_type: Option<&'static str>,
    /// First LBA of the region (pregap included).
    pub first: i64,
    /// LBA of index 01.
    pub start: i64,
    /// One past the last LBA.
    pub end: i64,
    /// Sectors from index 01 to the end.
    pub length: u64,
    /// Sectors before index 01.
    pub pregap: u64,
    /// Of these, not stored.
    pub pregap_unstored: u32,
    /// Unstored sectors at the end.
    pub postgap_unstored: u32,
    /// Indexes.
    pub indexes: Vec<Index>,
    /// Flags.
    pub flags: Flags,
    /// ISRC.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// CD-TEXT.
    #[serde(skip_serializing_if = "CdText::is_empty")]
    pub cdtext: CdText,
    /// Bytes stored for it.
    pub bytes_stored: u64,
}

/// Subchannel checks of one track.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct SubVerify {
    /// Sectors with stored subchannel.
    pub sectors: u64,
    /// Q frames whose CRC fails.
    pub q_crc_bad: u64,
    /// Mode 1 Q frames (CRC good) whose absolute time is not the sector's LBA.
    pub q_position_mismatch: u64,
}

/// Verification of one track.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct TrackVerify {
    /// Track number.
    pub number: u8,
    /// Sectors in the track's region.
    pub sectors: u64,
    /// Raw data sectors whose checks all pass.
    pub verified: u64,
    /// Raw data sectors with a failing check.
    pub damaged: u64,
    /// Raw data sectors without EDC (formless Mode 2, Form 2 without EDC).
    pub unprotected: u64,
    /// Sectors of a data track not recognised as data sectors.
    pub not_data: u64,
    /// Audio sectors (nothing to check).
    pub audio: u64,
    /// 2048-byte sectors (no EDC/ECC stored).
    pub cooked: u64,
    /// Sectors of unstored gaps.
    pub unstored: u64,
    /// Sectors the files do not hold.
    pub missing: u64,
    /// Mode 1 sectors whose header address is not their LBA.
    pub header_mismatch: u64,
    /// Sector modes found.
    pub modes: BTreeMap<String, u64>,
    /// The first damaged or unrecognised sectors.
    pub bad_lbas: Vec<i64>,
    /// Subchannel checks, when subchannel is stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub: Option<SubVerify>,
}

/// The summary of an image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InspectReport {
    /// The path given.
    pub path: String,
    /// Format.
    pub format: Format,
    /// Sessions and their disc types.
    pub sessions: Vec<(u8, DiscType)>,
    /// Lead-out LBA of the last session.
    pub leadout: i64,
    /// Media catalog number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<String>,
    /// Disc CD-TEXT.
    #[serde(skip_serializing_if = "CdText::is_empty")]
    pub cdtext: CdText,
    /// Whether subchannel is stored.
    pub subchannel: bool,
    /// Tracks.
    pub tracks: Vec<TrackSummary>,
    /// Files.
    pub files: Vec<FileSummary>,
    /// Raw TOC entries (CloneCD).
    pub toc_entries: usize,
    /// Sectors the files do not hold.
    pub missing_sectors: u64,
    /// Observations.
    pub notes: Vec<String>,
    /// Per-track verification, when asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<Vec<TrackVerify>>,
    /// Container details (CHD header, MDS media type, recorded protection data).
    #[serde(skip_serializing_if = "Container::is_empty")]
    pub container: Container,
    /// The CHD checksum check, when verifying a CHD.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chd_verify: Option<ChdVerify>,
}

impl InspectReport {
    /// Whether verification found damaged, unrecognised or missing sectors, or bad
    /// Q CRCs.
    pub fn has_problems(&self) -> bool {
        self.missing_sectors > 0
            || self.chd_verify.as_ref().is_some_and(|c| !c.ok)
            || self.verify.as_ref().is_some_and(|v| {
                v.iter().any(|t| {
                    t.damaged + t.not_data + t.missing > 0
                        || t.sub.as_ref().is_some_and(|s| s.q_crc_bad > 0)
                })
            })
    }
}

/// Summarises `img`; with `verify`, reads and checks every sector.
pub fn inspect(img: &Image, verify: bool) -> Result<InspectReport, FormatError> {
    let l = &img.layout;
    let tracks = l
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let cdi = l
                .sessions
                .iter()
                .any(|s| s.number == t.session && s.disc_type == DiscType::CdI);
            TrackSummary {
                number: t.number,
                session: t.session,
                mode: t.mode,
                format: t.format,
                cue_type: CueTrackType::from_layout(t.mode, t.format, cdi).map(|c| c.keyword()),
                first: t.first,
                start: t.start(),
                end: t.end,
                length: (t.end - t.start()).max(0) as u64,
                pregap: t.pregap(),
                pregap_unstored: t.pregap_unstored,
                postgap_unstored: t.postgap_unstored,
                indexes: t.indexes.clone(),
                flags: t.flags,
                isrc: t.isrc.clone(),
                cdtext: t.cdtext.clone(),
                bytes_stored: l
                    .extents
                    .iter()
                    .filter(|e| e.track == i && e.data != crate::layout::ExtentData::Unstored)
                    .map(|e| e.sectors * t.format.size())
                    .sum(),
            }
        })
        .collect();
    let mut files: Vec<FileSummary> = l
        .files
        .iter()
        .map(|f| FileSummary {
            name: f.name.clone(),
            path: f.path.display().to_string(),
            kind: f.kind.keyword().to_ascii_lowercase(),
            bytes: f.data_len,
        })
        .collect();
    if let Some(s) = &l.sub {
        files.push(FileSummary {
            name: s.name.clone(),
            path: s.path.display().to_string(),
            kind: "subchannel".into(),
            bytes: s.data_len,
        });
    }
    let chd_verify = if verify && img.format == Format::Chd {
        Some(crate::chd::verify(&img.path, &mut |_, _| true)?)
    } else {
        None
    };
    let verify = if verify { Some(verify_all(img)?) } else { None };
    Ok(InspectReport {
        path: img.path.display().to_string(),
        format: img.format,
        sessions: l.sessions.iter().map(|s| (s.number, s.disc_type)).collect(),
        leadout: l.leadout(),
        catalog: l.catalog.clone(),
        cdtext: l.cdtext.clone(),
        subchannel: l.has_subchannel(),
        tracks,
        files,
        toc_entries: l.toc.len(),
        missing_sectors: l.missing_sectors(),
        notes: img.notes.clone(),
        verify,
        container: img.container.clone(),
        chd_verify,
    })
}

fn verify_all(img: &Image) -> Result<Vec<TrackVerify>, FormatError> {
    let mut src = img.source()?;
    let l = &img.layout;
    let mut out = Vec::new();
    for t in &l.tracks {
        let mut v = TrackVerify {
            number: t.number,
            sectors: t.sectors(),
            ..TrackVerify::default()
        };
        let bad = |v: &mut TrackVerify, lba: i64| {
            if v.bad_lbas.len() < MAX_LISTED {
                v.bad_lbas.push(lba);
            }
        };
        for lba in t.first..t.end {
            let sec = src.read(lba)?;
            if let Some(s) = &sec.sub {
                let sv = v.sub.get_or_insert_with(SubVerify::default);
                sv.sectors += 1;
                let q = subq::q_of(s);
                if !subq::q_crc_ok(&q) {
                    sv.q_crc_bad += 1;
                } else if let Some(abs) = subq::q_absolute_lba(&q) {
                    if abs != lba {
                        sv.q_position_mismatch += 1;
                    }
                }
            }
            let raw: Box<[u8; SECTOR_SIZE]> = match sec.content {
                Content::Unstored => {
                    v.unstored += 1;
                    continue;
                }
                Content::Missing => {
                    v.missing += 1;
                    bad(&mut v, lba);
                    continue;
                }
                Content::User2048(_) => {
                    v.cooked += 1;
                    continue;
                }
                _ if t.mode == TrackMode::Audio => {
                    v.audio += 1;
                    continue;
                }
                Content::Mode2Body(b) => {
                    // The header is not stored; Form 1/2 checks do not cover it.
                    let mut r = Box::new([0u8; SECTOR_SIZE]);
                    r[..12].copy_from_slice(&SYNC);
                    if let Some(m) = i32::try_from(lba).ok().and_then(Msf::from_lba) {
                        r[12..15].copy_from_slice(&m.to_bcd());
                    }
                    r[MODE_BYTE] = 2;
                    r[16..].copy_from_slice(&b);
                    r
                }
                Content::Raw(r) => r,
            };
            let info = analyze(&raw);
            match info.mode {
                None => {
                    v.not_data += 1;
                    bad(&mut v, lba);
                }
                Some(m) => {
                    *v.modes.entry(m.name().to_string()).or_insert(0) += 1;
                    match info.integrity {
                        Integrity::Verified => v.verified += 1,
                        Integrity::Damaged => {
                            v.damaged += 1;
                            bad(&mut v, lba);
                        }
                        Integrity::Unprotected => v.unprotected += 1,
                    }
                    if m == drivesalvage_cdsector::Mode::Mode1
                        && info.msf.map(|x| x.to_lba() as i64) != Some(lba)
                    {
                        v.header_mismatch += 1;
                    }
                }
            }
        }
        out.push(v);
    }
    Ok(out)
}
