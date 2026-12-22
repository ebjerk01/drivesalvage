// SPDX-License-Identifier: GPL-3.0-or-later
//! Conversion between image formats, with every lossy step reported.
//!
//! | from \ to | CUE/BIN | ISO | CCD/IMG/SUB |
//! |---|---|---|---|
//! | CUE/BIN | copy, lossless (re-split single/multi-bin) | first data track's user data | raw sectors; gaps, raw fields and subchannel generated as needed |
//! | ISO | Mode 1/2352, sync/header/EDC/ECC generated | byte copy | as CUE, plus Q/P generated |
//! | CCD/IMG/SUB | main channel lossless; subchannel and extra TOC entries dropped | as from CUE | copy, lossless |
//! | raw BIN | lossless | as from CUE | as from CUE |
//!
//! Every step that changes, drops or invents data is a [`Loss`] in the
//! [`ConvertReport`]: subchannel dropped or generated, raw fields generated or
//! dropped, tracks or pregaps dropped, gaps generated, TOC synthesized, metadata
//! dropped, sectors missing from the input, damaged sectors copied unverified,
//! sectors repaired. A conversion with no losses is byte-for-byte lossless for the
//! data both formats can hold.
//!
//! Raw output of data sectors is copied unchanged unless `repair` is set; ISO
//! output always checks each raw sector (EDC/ECC via `drivesalvage-cdsector`)
//! and lists the ones that fail. Nothing is silently "fixed".
//!
//! Provenance: original code over the modules of this crate and
//! `drivesalvage-cdsector` (ECMA-130 sector layouts, EDC/ECC, repair).

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_cdsector::layout::{MODE_BYTE, SYNC};
use drivesalvage_cdsector::{
    analyze, build_sector, build_xa_sector, repair, Integrity, Mode, Msf, RepairOutcome, Subheader,
    SECTOR_SIZE,
};

use crate::error::FormatError;
use crate::fsio::{self, Outputs};
use crate::layout::{
    DiscLayout, Extent, ExtentData, ImageFile, SectorFormat, Track, TrackMode, POINT_A0, POINT_A1,
    POINT_A2,
};
use crate::open::{Format, Image};
use crate::source::{Content, Sector, SectorSource};
use crate::subq::{self, SUB_LEN};
use crate::{ccd, cue};

/// LBAs listed per category in a report.
pub const MAX_LISTED: usize = 1000;
/// Highest LBA with a CD time (99:59:74).
pub const MAX_CD_LBA: i64 = 449_849;

/// An output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// CUE sheet and BIN file(s).
    Cue,
    /// ISO image.
    Iso,
    /// CloneCD CCD, IMG and SUB.
    Ccd,
    /// MAME CHD: a CD-ROM CHD, or a DVD-ROM CHD for an image of one 2048-byte
    /// data track (as from an ISO) or one too large for a CD.
    Chd,
    /// MAME CHD of a CD-ROM (`chdman createcd`).
    ChdCd,
    /// MAME CHD of a DVD-ROM (`chdman createdvd`): the first data track's user data.
    ChdDvd,
    /// Alcohol 120% MDS and MDF.
    Mds,
    /// Nero NRG (version 2, disc-at-once).
    Nrg,
}

impl Target {
    /// From an output path's extension (`.cue`, `.iso`, `.ccd`, `.chd`, `.mds`,
    /// `.nrg`).
    pub fn from_path(p: &Path) -> Option<Target> {
        match p
            .extension()?
            .to_string_lossy()
            .to_ascii_lowercase()
            .as_str()
        {
            "cue" => Some(Target::Cue),
            "iso" => Some(Target::Iso),
            "ccd" => Some(Target::Ccd),
            "chd" => Some(Target::Chd),
            "mds" => Some(Target::Mds),
            "nrg" => Some(Target::Nrg),
            _ => None,
        }
    }

    /// From a name (`cue`, `iso`, `ccd`, `chd`, `chd-cd`, `chd-dvd`, `mds`, `nrg`).
    pub fn from_name(s: &str) -> Option<Target> {
        match s.to_ascii_lowercase().as_str() {
            "cue" | "bin" => Some(Target::Cue),
            "iso" => Some(Target::Iso),
            "ccd" | "clonecd" => Some(Target::Ccd),
            "chd" => Some(Target::Chd),
            "chd-cd" | "chdcd" => Some(Target::ChdCd),
            "chd-dvd" | "chddvd" => Some(Target::ChdDvd),
            "mds" | "mdf" | "alcohol" => Some(Target::Mds),
            "nrg" | "nero" => Some(Target::Nrg),
            _ => None,
        }
    }

    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            Target::Cue => "cue",
            Target::Iso => "iso",
            Target::Ccd => "ccd",
            Target::Chd => "chd",
            Target::ChdCd => "chd-cd",
            Target::ChdDvd => "chd-dvd",
            Target::Mds => "mds",
            Target::Nrg => "nrg",
        }
    }
}

/// Conversion options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConvertOptions {
    /// Output format; `None` = from the output's extension.
    pub target: Option<Target>,
    /// Repair damaged data sectors with their ECC (accepted only when the EDC then
    /// matches); every repaired sector is reported.
    pub repair: bool,
    /// Replace existing output files (never an input).
    pub force: bool,
    /// CUE output: one BIN file per track instead of one for the whole disc.
    pub multi_bin: bool,
    /// Grey, off by default: copy protection-significant data recorded in the
    /// input (an MDS read-error/DPM block) into an output that can hold it, byte
    /// for byte. It is never generated or altered.
    pub keep_protection_data: bool,
}

/// What kind of data a lossy step affects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LossKind {
    /// Subchannel the input has is not written.
    SubchannelDropped,
    /// Subchannel is written that was not read from a disc.
    SubchannelGenerated,
    /// Sync, header, EDC/ECC (or a Mode 2 subheader) computed for sectors the input
    /// holds without them.
    RawFieldsGenerated,
    /// Sync, header, subheader, EDC and ECC of raw sectors not kept.
    RawFieldsDropped,
    /// Whole tracks not written.
    TrackDropped,
    /// Pregap sectors not written.
    PregapDropped,
    /// Unstored gaps (cue PREGAP/POSTGAP) written as generated sectors.
    GapsGenerated,
    /// Areas outside every track (between sessions) written as zeros.
    ZeroFilled,
    /// Input sectors outside every track (between sessions, after the lead-out)
    /// not kept.
    OutsideTracksDropped,
    /// The TOC is built from the layout, not copied.
    TocSynthesized,
    /// TOC entries the target cannot hold.
    TocEntriesDropped,
    /// Session placement the target cannot express.
    SessionLayoutChanged,
    /// Catalog, ISRC, CD-TEXT, flags, REM lines or format-specific fields dropped.
    MetadataDropped,
    /// Sectors the input files do not hold, written as zeros.
    MissingSectors,
    /// Data sectors that fail their EDC/ECC check, copied as they are.
    DamagedSectors,
    /// Sectors changed by ECC repair (verified by the EDC).
    SectorsRepaired,
}

/// One lossy step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Loss {
    /// Kind.
    pub kind: LossKind,
    /// What exactly.
    pub detail: String,
}

/// A counted list of LBAs (the first [`MAX_LISTED`] are listed).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct LbaList {
    /// How many.
    pub count: u64,
    /// The first ones.
    pub lbas: Vec<i64>,
}

impl LbaList {
    fn push(&mut self, lba: i64) {
        self.count += 1;
        if self.lbas.len() < MAX_LISTED {
            self.lbas.push(lba);
        }
    }

    fn summary(&self) -> String {
        let shown: Vec<String> = self.lbas.iter().take(10).map(|l| l.to_string()).collect();
        let more = if self.count > shown.len() as u64 {
            ", ..."
        } else {
            ""
        };
        format!("LBA {}{more}", shown.join(", "))
    }
}

/// The result of a conversion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConvertReport {
    /// The input path.
    pub input: String,
    /// Its format.
    pub input_format: Format,
    /// The output format.
    pub target: Target,
    /// Every file written.
    pub outputs: Vec<String>,
    /// Tracks written.
    pub tracks: usize,
    /// Main channel sectors written.
    pub sectors: u64,
    /// Whether nothing was lost, generated or changed.
    pub lossless: bool,
    /// Every lossy step.
    pub losses: Vec<Loss>,
    /// Observations that lose nothing (input notes, unverifiable sectors, ...).
    pub notes: Vec<String>,
    /// Data sectors that failed EDC/ECC and were copied as they are.
    pub damaged: LbaList,
    /// Sectors repaired with ECC.
    pub repaired: LbaList,
    /// Sectors missing from the input files.
    pub missing: LbaList,
}

impl ConvertReport {
    /// Whether the output holds sectors that are known bad or missing.
    pub fn has_bad_sectors(&self) -> bool {
        self.damaged.count > 0 || self.missing.count > 0
    }
}

#[derive(Default)]
pub(crate) struct Stats {
    damaged: LbaList,
    repaired: LbaList,
    missing: LbaList,
    raw_generated: u64,
    subheader_generated: u64,
    gaps_generated: u64,
    sub_generated: u64,
    sub_rw_from_cdg: u64,
    zero_filled: u64,
    unverifiable: u64,
    address_mismatch: u64,
    mode0: u64,
    pub(crate) sectors: u64,
}

/// What to write.
struct Plan {
    /// Output layout; its files are the output data files.
    layout: DiscLayout,
    /// Output LBA + `shift` = source LBA.
    shift: i64,
    /// The subchannel file to write (CCD).
    sub: Option<PathBuf>,
    /// Control file and its text, computed after planning.
    control: Option<PathBuf>,
    /// Bytes appended to the first data file after its sectors (the NRG chunks).
    trailer: Option<Vec<u8>>,
    /// Bytes written at the start of the first data file, before its sectors
    /// (the generated 150-sector pregap of track 1 in an NRG).
    prefix: Option<Vec<u8>>,
    losses: Vec<Loss>,
    notes: Vec<String>,
}

pub(crate) fn loss(kind: LossKind, detail: impl Into<String>) -> Loss {
    Loss {
        kind,
        detail: detail.into(),
    }
}

fn stem(out: &Path) -> Result<String, FormatError> {
    out.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FormatError::Refused(format!("{} names no file", out.display())))
}

/// Metadata the target drops, as losses.
fn metadata_losses(src: &DiscLayout, target: Target, losses: &mut Vec<Loss>) {
    let mut dropped = Vec::new();
    let cue_text = !src.cdtext.is_empty() || src.tracks.iter().any(|t| !t.cdtext.is_empty());
    match target {
        Target::Iso | Target::Chd | Target::ChdCd | Target::ChdDvd | Target::Mds => {
            if src.catalog.is_some() {
                dropped.push("catalog number".to_string());
            }
            if src.tracks.iter().any(|t| t.isrc.is_some()) {
                dropped.push("ISRCs".into());
            }
            let flags = src.tracks.iter().any(|t| {
                if target == Target::Mds {
                    t.flags.scms
                } else {
                    !t.flags.is_empty()
                }
            });
            if flags {
                dropped.push(if target == Target::Mds {
                    "SCMS flags".into()
                } else {
                    "track flags (DCP, 4CH, PRE, SCMS)".into()
                });
            }
            if cue_text || !src.cdtext_packs.is_empty() {
                dropped.push("CD-TEXT".into());
            }
        }
        Target::Nrg => {
            if cue_text {
                dropped.push("cue sheet CD-TEXT strings (TITLE/PERFORMER/SONGWRITER)".into());
            }
            if src.tracks.iter().any(|t| t.flags.scms) {
                dropped.push("SCMS flags".into());
            }
        }
        Target::Ccd => {
            if cue_text {
                dropped.push("cue sheet CD-TEXT strings (TITLE/PERFORMER/SONGWRITER)".into());
            }
            if src.tracks.iter().any(|t| t.flags.scms) {
                dropped.push("SCMS flags".into());
            }
        }
        Target::Cue => {
            if !src.cdtext_packs.is_empty() {
                dropped.push(format!("{} CD-TEXT packs", src.cdtext_packs.len()));
            }
            if src
                .sessions
                .iter()
                .any(|s| s.ccd_pregap.is_some_and(|p| p.1 != 0))
            {
                dropped.push("CloneCD PreGapSubC".into());
            }
        }
    }
    if target != Target::Cue {
        if src.cdtext_file.is_some() {
            dropped.push("CDTEXTFILE reference".into());
        }
        if !src.rems.is_empty() || src.tracks.iter().any(|t| !t.rems.is_empty()) {
            dropped.push("REM lines".into());
        }
    }
    if !dropped.is_empty() {
        losses.push(loss(
            LossKind::MetadataDropped,
            format!(
                "not representable in {}: {}",
                target.name(),
                dropped.join(", ")
            ),
        ));
    }
}

fn plan_iso(img: &Image, out: &Path) -> Result<Plan, FormatError> {
    let src = &img.layout;
    let ti = src
        .tracks
        .iter()
        .position(|t| t.mode.is_data())
        .ok_or_else(|| {
            FormatError::NotRepresentable(
                "the image has no data track; an ISO holds data only".into(),
            )
        })?;
    let t = &src.tracks[ti];
    let start = t.start();
    let end = t.end - t.postgap_unstored as i64;
    if end <= start {
        return Err(FormatError::NotRepresentable(format!(
            "track {} has no sectors after index 01",
            t.number
        )));
    }
    let mut losses = Vec::new();
    let mut notes = Vec::new();
    let others: Vec<String> = src
        .tracks
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != ti)
        .map(|(_, o)| format!("{} ({})", o.number, o.mode.name()))
        .collect();
    if !others.is_empty() {
        losses.push(loss(
            LossKind::TrackDropped,
            format!(
                "an ISO holds one data track; written: track {}; not written: track(s) {}",
                t.number,
                others.join(", ")
            ),
        ));
    }
    if t.pregap() > 0 {
        losses.push(loss(
            LossKind::PregapDropped,
            format!(
                "track {}: {} pregap sectors (before index 01)",
                t.number,
                t.pregap()
            ),
        ));
    }
    if t.format.is_raw() || t.format == SectorFormat::Mode2Body2336 {
        losses.push(loss(
            LossKind::RawFieldsDropped,
            "only the 2048-byte user data is kept: sync, headers, subheaders, EDC and ECC \
             are not",
        ));
    }
    if src.has_subchannel() {
        losses.push(loss(
            LossKind::SubchannelDropped,
            "an ISO has no subchannel",
        ));
    }
    if !src.toc.is_empty() || src.sessions.len() > 1 {
        losses.push(loss(
            LossKind::TocEntriesDropped,
            "an ISO has no TOC or sessions",
        ));
    }
    metadata_losses(src, Target::Iso, &mut losses);
    if start != 0 {
        notes.push(format!(
            "track {} starts at LBA {start}; the ISO starts at its index 01, so a file system \
             that uses absolute addresses (as on a second session) will not resolve",
            t.number
        ));
    }
    let sectors = (end - start) as u64;
    let file = ImageFile::binary(&stem(out)?, out.to_path_buf(), sectors * 2048);
    let mut layout = crate::iso::layout(file, &mut Vec::new())?;
    layout.tracks[0].number = 1;
    Ok(Plan {
        layout,
        shift: start,
        sub: None,
        control: None,
        trailer: None,
        prefix: None,
        losses,
        notes,
    })
}

/// The output layout for formats that keep the source LBAs: `format_of` chooses
/// each track's output format, `file_of` its output file.
fn relayout(
    src: &DiscLayout,
    files: Vec<ImageFile>,
    file_of: impl Fn(usize) -> usize,
    format_of: impl Fn(&Track) -> SectorFormat,
    keep_unstored: bool,
) -> DiscLayout {
    let mut l = src.clone();
    l.files = files;
    l.sub = None;
    l.extents.clear();
    for t in &mut l.tracks {
        t.format = format_of(t);
        if !keep_unstored {
            t.pregap_unstored = 0;
            t.postgap_unstored = 0;
        }
    }
    let mut cursor = vec![0u64; l.files.len()];
    for e in &src.extents {
        let fi = file_of(e.track);
        let size = l.tracks[e.track].format.size();
        let stored = !keep_unstored || e.data != ExtentData::Unstored;
        let data = if stored {
            let off = cursor[fi];
            cursor[fi] += e.sectors * size;
            ExtentData::Stored {
                file: fi,
                offset: off,
            }
        } else {
            ExtentData::Unstored
        };
        l.extents.push(Extent { data, ..*e });
    }
    for (f, c) in l.files.iter_mut().zip(&cursor) {
        f.data_len = *c;
    }
    l
}

fn plan_cue(img: &Image, out: &Path, opts: &ConvertOptions) -> Result<Plan, FormatError> {
    let src = &img.layout;
    let dir = out.parent().unwrap_or(Path::new(""));
    let stem = stem(out)?;
    let mut losses = Vec::new();
    let notes = Vec::new();
    let names: Vec<String> = if opts.multi_bin {
        src.tracks
            .iter()
            .map(|t| format!("{stem} (Track {:02}).bin", t.number))
            .collect()
    } else {
        vec![format!("{stem}.bin")]
    };
    let files = names
        .iter()
        .map(|n| ImageFile::binary(n, dir.join(n), 0))
        .collect();
    // Cue sources keep their track types; cooked sectors from other sources
    // (ISO, 2048-byte BIN) become raw 2352.
    let keep = img.format == Format::Cue;
    let layout = relayout(
        src,
        files,
        |t| if opts.multi_bin { t } else { 0 },
        |t| {
            if t.format.has_disc_subchannel() {
                SectorFormat::Raw2352
            } else if keep || t.format != SectorFormat::User2048 {
                t.format
            } else {
                SectorFormat::Raw2352
            }
        },
        true,
    );
    if src.sub.is_some() || src.tracks.iter().any(|t| t.format.has_disc_subchannel()) {
        losses.push(loss(
            LossKind::SubchannelDropped,
            "a cue sheet has no subchannel: the subchannel the input stores is not written",
        ));
    }
    protection_losses(img, Target::Cue, opts, &mut losses, &mut Vec::new());
    // TOC entries a cue sheet cannot hold.
    let extra: Vec<String> = src
        .toc
        .iter()
        .filter(|e| {
            !(e.adr == 1
                && ((1..=99).contains(&e.point)
                    || [POINT_A0, POINT_A1, POINT_A2].contains(&e.point)))
        })
        .map(|e| format!("session {} point {:#04x} ADR {}", e.session, e.point, e.adr))
        .collect();
    if !extra.is_empty() {
        losses.push(loss(
            LossKind::TocEntriesDropped,
            format!("TOC entries a cue sheet cannot hold: {}", extra.join("; ")),
        ));
    }
    for w in src.sessions.windows(2) {
        let gap = src.tracks[w[1].first_track].first - w[0].leadout;
        if gap != cue::session_gap(w[1].number) as i64 {
            losses.push(loss(
                LossKind::SessionLayoutChanged,
                format!(
                    "session {} starts {gap} sectors after the lead-out of session {}; a cue \
                     sheet implies {}, so it re-addresses that session",
                    w[1].number,
                    w[0].number,
                    cue::session_gap(w[1].number)
                ),
            ));
        }
    }
    for s in &src.sessions {
        let tracks = &src.tracks[s.first_track..=s.last_track];
        let implied = if tracks.iter().any(|t| t.mode == TrackMode::Mode2) {
            crate::layout::DiscType::CdRomXa
        } else {
            crate::layout::DiscType::CdDaOrCdRom
        };
        if s.disc_type != implied && s.disc_type != crate::layout::DiscType::CdI {
            losses.push(loss(
                LossKind::MetadataDropped,
                format!(
                    "session {}: disc type {:?} not expressible",
                    s.number, s.disc_type
                ),
            ));
        }
    }
    metadata_losses(src, Target::Cue, &mut losses);
    Ok(Plan {
        layout,
        shift: 0,
        sub: None,
        control: Some(out.to_path_buf()),
        trailer: None,
        prefix: None,
        losses,
        notes,
    })
}

fn plan_ccd(img: &Image, out: &Path) -> Result<Plan, FormatError> {
    let src = &img.layout;
    if !out
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("ccd"))
    {
        return Err(FormatError::Refused(format!(
            "CloneCD output must be named <name>.ccd (got {})",
            out.display()
        )));
    }
    if src.leadout() > MAX_CD_LBA + 1 {
        return Err(FormatError::NotRepresentable(format!(
            "{} sectors do not fit the CD address range (99:59:74)",
            src.leadout()
        )));
    }
    let img_path = out.with_extension("img");
    let sub_path = out.with_extension("sub");
    let img_name = img_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut layout = relayout(
        src,
        vec![ImageFile::binary(&img_name, img_path, 0)],
        |_| 0,
        |_| SectorFormat::Raw2352,
        false,
    );
    // CloneCD places LBA n at byte 2352 n: rebase the offsets.
    for e in &mut layout.extents {
        e.data = ExtentData::Stored {
            file: 0,
            offset: e.start.max(0) as u64 * 2352,
        };
    }
    layout.files[0].data_len = layout.leadout().max(0) as u64 * 2352;
    let mut losses = Vec::new();
    let mut notes = Vec::new();
    if img.format != Format::Ccd {
        layout.toc.clear();
    }
    let (_, ccd_notes) = ccd::from_layout(&layout)?;
    for n in ccd_notes {
        losses.push(loss(LossKind::TocSynthesized, n));
    }
    metadata_losses(src, Target::Ccd, &mut losses);
    protection_losses(
        img,
        Target::Ccd,
        &ConvertOptions::default(),
        &mut losses,
        &mut notes,
    );
    if src.files.len() > 1 {
        notes.push(format!(
            "{} input files joined into one IMG",
            src.files.len()
        ));
    }
    Ok(Plan {
        layout,
        shift: 0,
        sub: Some(sub_path),
        control: Some(out.to_path_buf()),
        trailer: None,
        prefix: None,
        losses,
        notes,
    })
}

/// The recorded protection data of `img` against an output that cannot hold it
/// (or, for MDS output, one that may with `keep_protection_data`).
fn protection_losses(
    img: &Image,
    target: Target,
    opts: &ConvertOptions,
    losses: &mut Vec<Loss>,
    notes: &mut Vec<String>,
) {
    let Some(p) = &img.container.protection else {
        return;
    };
    if target == Target::Mds && opts.keep_protection_data {
        notes.push(format!(
            "the recorded {} block ({} bytes) was copied byte for byte as evidence \
             (--keep-protection-data)",
            p.kind, p.len
        ));
    } else {
        let how = if target == Target::Mds {
            "; --keep-protection-data copies it"
        } else {
            ""
        };
        losses.push(loss(
            LossKind::MetadataDropped,
            format!(
                "the recorded {} block ({} bytes) is not written{how}",
                p.kind, p.len
            ),
        ));
    }
}

/// TOC entries the layout carries (from a CloneCD file) that a target rebuilding
/// the TOC from the tracks does not keep.
fn toc_losses(src: &DiscLayout, target: Target, losses: &mut Vec<Loss>) {
    // Standard ADR 1 entries (tracks, A0, A1, A2) are rebuilt from the tracks;
    // anything else (ADR 5 B0/C0 pointers, ADR 2/3 entries) is not stored.
    let extra: Vec<String> = src
        .toc
        .iter()
        .filter(|e| {
            !(e.adr == 1
                && ((1..=99).contains(&e.point)
                    || [POINT_A0, POINT_A1, POINT_A2].contains(&e.point)))
        })
        .map(|e| format!("session {} point {:#04x} ADR {}", e.session, e.point, e.adr))
        .collect();
    if !extra.is_empty() {
        losses.push(loss(
            LossKind::TocEntriesDropped,
            format!(
                "TOC entries {} cannot hold (it rebuilds the TOC from the tracks): {}",
                target.name(),
                extra.join("; ")
            ),
        ));
    }
}

/// Track 1 must start at LBA 0 in formats whose data file starts there.
fn check_first_lba0(src: &DiscLayout, target: Target) -> Result<(), FormatError> {
    match src.tracks.first() {
        Some(t) if t.first == 0 => Ok(()),
        Some(t) => Err(FormatError::NotRepresentable(format!(
            "track {} starts at LBA {}; {} output needs the first track to start at LBA 0",
            t.number,
            t.first,
            target.name()
        ))),
        None => Err(FormatError::Layout("no tracks".into())),
    }
}

/// The output layout of MDS and NRG: one data file, every track raw (with
/// subchannel if the input has any), unstored gaps written as generated sectors.
fn single_file_raw(
    src: &DiscLayout,
    data: &Path,
    target: Target,
    keep_sub: bool,
) -> Result<DiscLayout, FormatError> {
    check_first_lba0(src, target)?;
    if src.leadout() > MAX_CD_LBA + 1 {
        return Err(FormatError::NotRepresentable(format!(
            "{} output is written for CDs; {} sectors do not fit the CD address range (use \
             ISO or CHD for DVDs)",
            target.name(),
            src.leadout()
        )));
    }
    let sub = keep_sub && src.has_subchannel();
    let name = data
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(relayout(
        src,
        vec![ImageFile::binary(&name, data.to_path_buf(), 0)],
        |_| 0,
        |_| {
            if sub {
                SectorFormat::Raw2448Sub
            } else {
                SectorFormat::Raw2352
            }
        },
        false,
    ))
}

fn plan_mds(img: &Image, out: &Path, opts: &ConvertOptions) -> Result<Plan, FormatError> {
    let src = &img.layout;
    if !out
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mds"))
    {
        return Err(FormatError::Refused(format!(
            "Alcohol output must be named <name>.mds (got {})",
            out.display()
        )));
    }
    let mdf = out.with_extension("mdf");
    let layout = single_file_raw(src, &mdf, Target::Mds, true)?;
    let mut losses = Vec::new();
    let mut notes = Vec::new();
    metadata_losses(src, Target::Mds, &mut losses);
    toc_losses(src, Target::Mds, &mut losses);
    protection_losses(img, Target::Mds, opts, &mut losses, &mut notes);
    Ok(Plan {
        layout,
        shift: 0,
        sub: None,
        control: Some(out.to_path_buf()),
        trailer: None,
        prefix: None,
        losses,
        notes,
    })
}

fn plan_nrg(img: &Image, out: &Path, opts: &ConvertOptions) -> Result<Plan, FormatError> {
    let src = &img.layout;
    if src.sessions.len() > 1 {
        return Err(FormatError::NotRepresentable(
            "NRG output is written for single-session discs only (use CCD, MDS or CUE for \
             multi-session images)"
                .into(),
        ));
    }
    // NRG data starts at 00:00:00 (LBA -150): track 1's pregap is stored, so
    // it is generated here. Subchannel is not written (its NRG modes are not
    // publicly documented).
    let mut layout = single_file_raw(src, out, Target::Nrg, false)?;
    let mut losses = Vec::new();
    let mut notes = Vec::new();
    let t1 = &layout.tracks[0];
    let size = t1.format.size();
    let mut prefix = Vec::with_capacity(NRG_LEAD as usize * SECTOR_SIZE);
    for lba in -NRG_LEAD..0 {
        prefix.extend_from_slice(&gap_sector(t1.mode, lba)?);
    }
    for e in &mut layout.extents {
        if let ExtentData::Stored { offset, .. } = &mut e.data {
            *offset += prefix.len() as u64;
        }
    }
    layout.files[0].data_len += prefix.len() as u64;
    debug_assert_eq!(prefix.len() as u64, NRG_LEAD as u64 * size);
    losses.push(loss(
        LossKind::GapsGenerated,
        format!(
            "track {}'s {NRG_LEAD}-sector pregap before LBA 0 is generated ({}): an NRG \
             stores the disc from 00:00:00",
            t1.number,
            if t1.mode == TrackMode::Audio {
                "digital silence"
            } else {
                "empty data sectors"
            }
        ),
    ));
    if src.has_subchannel() {
        losses.push(loss(
            LossKind::SubchannelDropped,
            "NRG output carries no subchannel (its subchannel modes are not publicly \
             documented); use CCD, MDS or CHD to keep it",
        ));
    }
    let data_len = layout.files[0].data_len;
    let chunks = crate::nrg::chunks(&layout, data_len, NRG_LEAD as u64)?;
    metadata_losses(src, Target::Nrg, &mut losses);
    toc_losses(src, Target::Nrg, &mut losses);
    protection_losses(img, Target::Nrg, opts, &mut losses, &mut notes);
    Ok(Plan {
        layout,
        shift: 0,
        sub: None,
        control: None,
        trailer: Some(chunks),
        prefix: Some(prefix),
        losses,
        notes,
    })
}

/// Sectors of track 1's pregap an NRG stores before LBA 0.
const NRG_LEAD: i64 = 150;

fn msf_of(lba: i64) -> Result<Msf, FormatError> {
    i32::try_from(lba)
        .ok()
        .and_then(Msf::from_lba)
        .ok_or_else(|| FormatError::NotRepresentable(format!("LBA {lba} has no CD address")))
}

/// An empty sector for an unstored gap of a track of `mode`.
fn gap_sector(mode: TrackMode, lba: i64) -> Result<[u8; SECTOR_SIZE], FormatError> {
    Ok(match mode {
        TrackMode::Audio => [0u8; SECTOR_SIZE],
        TrackMode::Mode1 => build_sector(Mode::Mode1, msf_of(lba)?, &[0u8; 2048])
            .map_err(|e| FormatError::Layout(e.to_string()))?,
        TrackMode::Mode2 => build_sector(Mode::Mode2Formless, msf_of(lba)?, &[0u8; 2336])
            .map_err(|e| FormatError::Layout(e.to_string()))?,
    })
}

/// The whole 2352-byte sector, generating what the input does not hold. Returns
/// it and whether its checked content (everything the EDC/ECC cover) came from
/// the input: true for raw sectors and for 2336-byte Mode 2 bodies, whose
/// generated header is outside the Form 1/Form 2 checks.
fn to_raw(
    sec: &Sector,
    track: &Track,
    lba: i64,
    st: &mut Stats,
) -> Result<(Box<[u8; SECTOR_SIZE]>, bool), FormatError> {
    let bad = |e: drivesalvage_cdsector::BuildError| FormatError::Layout(e.to_string());
    Ok(match &sec.content {
        Content::Raw(r) => (r.clone(), true),
        Content::User2048(d) => {
            st.raw_generated += 1;
            let s = match track.mode {
                TrackMode::Mode2 => {
                    st.subheader_generated += 1;
                    build_xa_sector(msf_of(lba)?, Subheader::data(false), d, true).map_err(bad)?
                }
                _ => build_sector(Mode::Mode1, msf_of(lba)?, d).map_err(bad)?,
            };
            (Box::new(s), false)
        }
        Content::Mode2Body(b) => {
            st.raw_generated += 1;
            let mut s = Box::new([0u8; SECTOR_SIZE]);
            s[..12].copy_from_slice(&SYNC);
            s[12..15].copy_from_slice(&msf_of(lba)?.to_bcd());
            s[MODE_BYTE] = 2;
            s[16..].copy_from_slice(b);
            (s, true)
        }
        Content::Unstored => {
            st.gaps_generated += 1;
            (Box::new(gap_sector(track.mode, lba)?), false)
        }
        Content::Missing => {
            st.missing.push(sec.lba);
            (Box::new([0u8; SECTOR_SIZE]), false)
        }
    })
}

/// Checks (and with `repair`, repairs) a damaged raw data sector read from the
/// input; `src_lba` is its LBA in the input. Returns whether it was repaired.
fn check_damaged(
    raw: &mut [u8; SECTOR_SIZE],
    src_lba: i64,
    do_repair: bool,
    st: &mut Stats,
) -> bool {
    if do_repair {
        if let RepairOutcome::Repaired { .. } = repair(raw, None) {
            st.repaired.push(src_lba);
            return true;
        }
    }
    st.damaged.push(src_lba);
    false
}

/// The 2048 bytes of user data of a raw sector for an ISO.
fn iso_user(
    raw: &mut [u8; SECTOR_SIZE],
    from_input: bool,
    track: &Track,
    src_lba: i64,
    opts: &ConvertOptions,
    st: &mut Stats,
) -> Result<Vec<u8>, FormatError> {
    let info = analyze(raw);
    match info.mode {
        Some(Mode::Mode1 | Mode::Mode2Form1) => {
            let mut mode = info.mode;
            if from_input {
                if info.mode == Some(Mode::Mode1)
                    && info.msf.map(|m| m.to_lba() as i64) != Some(src_lba)
                {
                    st.address_mismatch += 1;
                }
                if info.integrity == Integrity::Damaged
                    && check_damaged(raw, src_lba, opts.repair, st)
                {
                    mode = analyze(raw).mode;
                }
            }
            let r = match mode.unwrap_or(Mode::Mode1) {
                Mode::Mode2Form1 => 24..2072,
                _ => 16..2064,
            };
            Ok(raw[r].to_vec())
        }
        Some(Mode::Mode0) => {
            st.mode0 += 1;
            Ok(vec![0u8; 2048])
        }
        Some(m @ (Mode::Mode2Form2 | Mode::Mode2Formless)) => {
            Err(FormatError::NotRepresentable(format!(
                "track {} LBA {src_lba} is a {m} sector ({} bytes of user data); an ISO holds \
                 2048-byte sectors only",
                track.number,
                m.user_len()
            )))
        }
        None => {
            if from_input {
                st.damaged.push(src_lba);
            }
            Ok(raw[16..2064].to_vec())
        }
    }
}

/// The bytes of one output sector. `track` is the sector's track in the input,
/// `lba` its output LBA (used for generated headers).
fn render(
    sec: &Sector,
    track: &Track,
    out_format: SectorFormat,
    lba: i64,
    opts: &ConvertOptions,
    st: &mut Stats,
) -> Result<Vec<u8>, FormatError> {
    match (out_format, &sec.content) {
        (SectorFormat::User2048, Content::User2048(d)) => {
            st.unverifiable += 1;
            return Ok(d.clone());
        }
        (SectorFormat::Mode2Body2336, Content::Mode2Body(b)) => return Ok(b.clone()),
        (SectorFormat::User2048, Content::Missing) => {
            st.missing.push(sec.lba);
            return Ok(vec![0u8; 2048]);
        }
        (SectorFormat::User2048, Content::Unstored) => {
            st.gaps_generated += 1;
            return Ok(vec![0u8; 2048]);
        }
        _ => {}
    }
    let (mut raw, from_input) = to_raw(sec, track, lba, st)?;
    if out_format == SectorFormat::User2048 {
        return iso_user(&mut raw, from_input, track, sec.lba, opts, st);
    }
    if from_input && opts.repair && track.mode.is_data() {
        let info = analyze(&raw);
        if info.integrity == Integrity::Damaged || info.mode.is_none() {
            check_damaged(&mut raw, sec.lba, true, st);
        }
    }
    Ok(match out_format {
        SectorFormat::Raw2448 => {
            let mut v = raw.to_vec();
            let sub = sec.sub.unwrap_or([0u8; SUB_LEN]);
            v.extend_from_slice(&subq::interleave(&sub));
            v
        }
        SectorFormat::Mode2Body2336 => raw[16..].to_vec(),
        _ => raw.to_vec(),
    })
}

/// The subchannel to write for a CCD sector.
fn sub_for(sec: &Sector, out: &DiscLayout, lba: i64, st: &mut Stats) -> [u8; SUB_LEN] {
    match sec.sub {
        Some(s) if !sec.sub_from_cdg => s,
        other => {
            st.sub_generated += 1;
            let mut g = subq::generate(out, lba).unwrap_or([0u8; SUB_LEN]);
            if let Some(cdg) = other {
                st.sub_rw_from_cdg += 1;
                g[24..].copy_from_slice(&cdg[24..]);
            }
            g
        }
    }
}

fn pad(w: &mut BufWriter<File>, pos: &mut u64, to: u64, path: &Path) -> Result<u64, FormatError> {
    let n = to.saturating_sub(*pos);
    let zeros = [0u8; 4096];
    let mut left = n;
    while left > 0 {
        let k = left.min(zeros.len() as u64) as usize;
        fsio::write_all(w, &zeros[..k], path)?;
        left -= k as u64;
    }
    *pos += n;
    Ok(n)
}

fn write_data(
    img: &Image,
    plan: &Plan,
    opts: &ConvertOptions,
    outs: &mut Outputs,
) -> Result<Stats, FormatError> {
    let mut src = img.source()?;
    let out = &plan.layout;
    let mut st = Stats::default();
    let mut writers = Vec::new();
    for f in &out.files {
        writers.push((outs.create(&f.path)?, 0u64, f.path.clone()));
    }
    if let (Some(p), Some((w, pos, path))) = (&plan.prefix, writers.first_mut()) {
        fsio::write_all(w, p, path)?;
        *pos += p.len() as u64;
    }
    let mut sub_w = match &plan.sub {
        Some(p) => Some((outs.create(p)?, 0u64, p.clone())),
        None => None,
    };
    for e in &out.extents {
        let ExtentData::Stored { file, offset } = e.data else {
            continue;
        };
        let track = &out.tracks[e.track];
        let (w, pos, path) = &mut writers[file];
        let filled = pad(w, pos, offset, path)?;
        st.zero_filled += filled / track.format.size();
        for k in 0..e.sectors {
            let lba = e.start + k as i64;
            let sec = src.read(lba + plan.shift)?;
            let src_track = &src.layout().tracks[sec.track];
            let mut bytes = render(&sec, src_track, track.format, lba, opts, &mut st)?;
            if track.format == SectorFormat::Raw2448Sub {
                bytes.truncate(SECTOR_SIZE);
                bytes.extend_from_slice(&subq::interleave(&sub_for(&sec, out, lba, &mut st)));
            }
            fsio::write_all(w, &bytes, path)?;
            *pos += bytes.len() as u64;
            st.sectors += 1;
            if let Some((sw, spos, spath)) = sub_w.as_mut() {
                let at = lba.max(0) as u64 * SUB_LEN as u64;
                pad(sw, spos, at, spath)?;
                let s = sub_for(&sec, out, lba, &mut st);
                fsio::write_all(sw, &s, spath)?;
                *spos += SUB_LEN as u64;
            }
        }
    }
    for (i, (mut w, pos, path)) in writers.into_iter().enumerate() {
        if i == 0 {
            if let Some(t) = &plan.trailer {
                if pos != out.files[0].data_len {
                    return Err(FormatError::Layout(format!(
                        "{} holds {pos} bytes of sectors, {} were planned",
                        path.display(),
                        out.files[0].data_len
                    )));
                }
                fsio::write_all(&mut w, t, &path)?;
            }
        }
        Outputs::finish(w, &path)?;
    }
    if let Some((w, _, path)) = sub_w {
        Outputs::finish(w, &path)?;
    }
    Ok(st)
}

/// Converts `img` into `out` (and, for CUE and CCD, the files beside it).
///
/// Refuses before writing anything when an output would be an input, when an
/// output exists and `force` is not set, or when the target cannot hold the data.
/// Outputs appear under their final names only when the conversion succeeds.
pub fn convert(
    img: &Image,
    out: &Path,
    opts: &ConvertOptions,
) -> Result<ConvertReport, FormatError> {
    let target = match opts.target {
        Some(t) => t,
        None => Target::from_path(out).ok_or_else(|| {
            FormatError::Refused(format!(
                "cannot tell the output format from {}; name it .cue, .iso, .ccd, .chd, .mds \
                 or .nrg or give a target",
                out.display()
            ))
        })?,
    };
    if matches!(target, Target::Chd | Target::ChdCd | Target::ChdDvd) {
        return convert_chd(img, out, opts, target);
    }
    let mut plan = match target {
        Target::Iso => plan_iso(img, out)?,
        Target::Cue => plan_cue(img, out, opts)?,
        Target::Ccd => plan_ccd(img, out)?,
        Target::Mds => plan_mds(img, out, opts)?,
        Target::Nrg => plan_nrg(img, out, opts)?,
        Target::Chd | Target::ChdCd | Target::ChdDvd => unreachable!("handled above"),
    };
    if target == Target::Cue
        && plan.layout.leadout() > MAX_CD_LBA + 1
        && plan
            .layout
            .tracks
            .iter()
            .zip(&img.layout.tracks)
            .any(|(o, i)| o.format != i.format)
    {
        return Err(FormatError::NotRepresentable(format!(
            "{} sectors do not fit the CD address range (99:59:74) needed for raw sectors",
            plan.layout.leadout()
        )));
    }
    if img.format == Format::Ccd {
        // The IMG maps LBA n to sector n: anything it holds outside the tracks
        // (inter-session areas, data after the lead-out) is not part of the layout.
        let img_sectors = (img.layout.files[0].data_len / 2352) as i64;
        let covered: i64 = img
            .layout
            .tracks
            .iter()
            .map(|t| (t.end.min(img_sectors) - t.first.max(0)).max(0))
            .sum();
        if img_sectors > covered {
            plan.losses.push(loss(
                LossKind::OutsideTracksDropped,
                format!(
                    "{} sectors of the input IMG lie outside every track (between sessions or \
                     after the lead-out) and are not kept",
                    img_sectors - covered
                ),
            ));
        }
    }
    let mut paths: Vec<PathBuf> = plan.layout.files.iter().map(|f| f.path.clone()).collect();
    paths.extend(plan.sub.clone());
    paths.extend(plan.control.clone());
    fsio::check_outputs(&paths, &img.inputs(), opts.force)?;

    let mut outs = Outputs::new(opts.force);
    let st = write_data(img, &plan, opts, &mut outs)?;

    // Control file.
    if let Some(cpath) = &plan.control {
        let bytes = match target {
            Target::Cue => {
                let names: Vec<String> = plan.layout.files.iter().map(|f| f.name.clone()).collect();
                let sheet = cue::from_layout(&plan.layout, &names)?;
                for w in &sheet.warnings {
                    plan.losses.push(loss(LossKind::MetadataDropped, w.clone()));
                }
                cue::to_text(&sheet, true).into_bytes()
            }
            Target::Mds => {
                let media = img
                    .container
                    .mds_media_type
                    .filter(|m| *m < crate::mds::media::DVD_ROM)
                    .unwrap_or(crate::mds::media::CD_ROM);
                let p = img
                    .container
                    .protection
                    .as_ref()
                    .filter(|_| opts.keep_protection_data);
                crate::mds::to_bytes(&plan.layout, media, p)?
            }
            _ => ccd::to_text(&ccd::from_layout(&plan.layout)?.0).into_bytes(),
        };
        let mut w = outs.create(cpath)?;
        fsio::write_all(&mut w, &bytes, cpath)?;
        Outputs::finish(w, cpath)?;
    }
    outs.commit()?;
    let tracks = plan.layout.tracks.len();
    Ok(report(
        img,
        target,
        plan.losses,
        plan.notes,
        st,
        opts,
        &paths,
        tracks,
    ))
}

/// The CHD target for `img`: CD unless the image is one 2048-byte data track
/// (an ISO) or too large for a CD.
fn chd_kind(img: &Image, target: Target) -> Target {
    if target != Target::Chd {
        return target;
    }
    let l = &img.layout;
    let iso_like = l.tracks.len() == 1
        && l.tracks[0].mode == TrackMode::Mode1
        && l.tracks[0].format == SectorFormat::User2048;
    let dvd_chd = img
        .container
        .chd
        .as_ref()
        .is_some_and(|c| c.medium == crate::chd::ChdMedium::Dvd);
    if iso_like || dvd_chd || l.leadout() > MAX_CD_LBA + 1 {
        Target::ChdDvd
    } else {
        Target::ChdCd
    }
}

fn convert_chd(
    img: &Image,
    out: &Path,
    opts: &ConvertOptions,
    target: Target,
) -> Result<ConvertReport, FormatError> {
    let target = chd_kind(img, target);
    let src = &img.layout;
    let paths = vec![out.to_path_buf()];
    let mut losses = Vec::new();
    let mut notes = Vec::new();
    let mut st = Stats::default();
    let mut source = img.source()?;
    let tracks = if target == Target::ChdDvd {
        let plan = plan_iso(img, out)?;
        losses = plan.losses;
        notes = plan.notes;
        protection_losses(img, target, opts, &mut losses, &mut notes);
        let count = plan.layout.leadout() as u64;
        let t = &src.tracks[src
            .tracks
            .iter()
            .position(|t| t.mode.is_data())
            .unwrap_or(0)];
        fsio::check_outputs(&paths, &img.inputs(), opts.force)?;
        let mut outs = Outputs::new(opts.force);
        let w = outs.create(out)?;
        let w = crate::chd::write_dvd(
            w,
            count,
            |k| {
                let lba = k as i64 + plan.shift;
                let sec = source.read(lba)?;
                st.sectors += 1;
                render(&sec, t, SectorFormat::User2048, lba, opts, &mut st)
            },
            out,
        )?;
        Outputs::finish(w, out)?;
        outs.commit()?;
        1
    } else {
        if src.leadout() > MAX_CD_LBA + 1 {
            return Err(FormatError::NotRepresentable(format!(
                "{} sectors do not fit a CD; use --to chd-dvd",
                src.leadout()
            )));
        }
        let plan = crate::chd::plan_cd(src)?;
        for n in &plan.notes {
            losses.push(loss(LossKind::PregapDropped, n.clone()));
        }
        if src.sessions.len() > 1 {
            losses.push(loss(
                LossKind::SessionLayoutChanged,
                format!(
                    "a CHD has no sessions: the {} sessions are stored as one, each track right \
                     after the one before it",
                    src.sessions.len()
                ),
            ));
        }
        let file = ImageFile::binary("x.chd", out.to_path_buf(), u64::MAX / 2);
        let back = crate::chd::cd_layout(&plan.tracks, file, &mut Vec::new())?;
        let moved: Vec<String> = back
            .tracks
            .iter()
            .zip(&src.tracks)
            .filter(|(b, s)| b.start() != s.start())
            .map(|(b, s)| format!("track {} from LBA {} to {}", s.number, s.start(), b.start()))
            .collect();
        if !moved.is_empty() {
            losses.push(loss(
                LossKind::SessionLayoutChanged,
                format!("tracks are re-addressed: {}", moved.join("; ")),
            ));
        }
        if src
            .sessions
            .iter()
            .any(|s| s.disc_type == crate::layout::DiscType::CdI)
        {
            losses.push(loss(
                LossKind::MetadataDropped,
                "the CD-I disc type is not stored (tracks read back as CD-ROM XA)",
            ));
        }
        metadata_losses(src, Target::ChdCd, &mut losses);
        toc_losses(src, Target::ChdCd, &mut losses);
        protection_losses(img, target, opts, &mut losses, &mut notes);
        fsio::check_outputs(&paths, &img.inputs(), opts.force)?;
        let mut outs = Outputs::new(opts.force);
        let w = outs.create(out)?;
        let w = crate::chd::write_cd(
            w,
            &plan,
            |lba, ti| {
                let sec = source.read(lba)?;
                let src_track = &src.tracks[sec.track];
                st.sectors += 1;
                let main = render(&sec, src_track, plan.formats[ti], lba, opts, &mut st)?;
                let sub = plan.sub.then(|| sub_for(&sec, src, lba, &mut st));
                Ok((main, sub))
            },
            out,
        )?;
        Outputs::finish(w, out)?;
        outs.commit()?;
        src.tracks.len()
    };
    Ok(report(img, target, losses, notes, st, opts, &paths, tracks))
}

/// The report of a finished conversion: the planned losses plus those from what
/// happened per sector.
#[allow(clippy::too_many_arguments)]
fn report(
    img: &Image,
    target: Target,
    plan_losses: Vec<Loss>,
    plan_notes: Vec<String>,
    st: Stats,
    opts: &ConvertOptions,
    paths: &[PathBuf],
    tracks: usize,
) -> ConvertReport {
    let mut losses = plan_losses;
    if st.raw_generated > 0 {
        let mut d = format!(
            "{} sectors were stored without sync/header (and EDC/ECC for 2048-byte \
             sectors); these fields were generated",
            st.raw_generated
        );
        if st.subheader_generated > 0 {
            d.push_str(&format!(
                "; {} Mode 2 subheaders were generated as plain Form 1 data",
                st.subheader_generated
            ));
        }
        losses.push(loss(LossKind::RawFieldsGenerated, d));
    }
    if st.gaps_generated > 0 && target != Target::Cue {
        losses.push(loss(
            LossKind::GapsGenerated,
            format!(
                "{} sectors of unstored pregap/postgap written as generated silence or empty \
                 data sectors",
                st.gaps_generated
            ),
        ));
    }
    if st.sub_generated > 0 {
        let mut d = format!(
            "subchannel of {} sectors generated, not read from a disc: P set in pregaps, Q \
             mode 1 positions only (no catalog/ISRC frames), R-W zero",
            st.sub_generated
        );
        if st.sub_rw_from_cdg > 0 {
            d.push_str(&format!(
                "; R-W of {} sectors kept from CD+G",
                st.sub_rw_from_cdg
            ));
        }
        losses.push(loss(LossKind::SubchannelGenerated, d));
    }
    if st.zero_filled > 0 {
        losses.push(loss(
            LossKind::ZeroFilled,
            format!(
                "{} sectors between sessions (outside every track) written as zeros",
                st.zero_filled
            ),
        ));
    }
    if st.missing.count > 0 {
        losses.push(loss(
            LossKind::MissingSectors,
            format!(
                "{} sectors are missing from the input files and were written as zeros ({})",
                st.missing.count,
                st.missing.summary()
            ),
        ));
    }
    if st.damaged.count > 0 {
        losses.push(loss(
            LossKind::DamagedSectors,
            format!(
                "{} data sectors fail their EDC/ECC check (or are not data sectors) and were \
                 copied as they are ({}){}",
                st.damaged.count,
                st.damaged.summary(),
                if opts.repair {
                    ""
                } else {
                    "; --repair may fix some"
                }
            ),
        ));
    }
    if st.repaired.count > 0 {
        losses.push(loss(
            LossKind::SectorsRepaired,
            format!(
                "{} sectors were repaired with their ECC and verified by EDC; the output \
                 differs from the input there ({})",
                st.repaired.count,
                st.repaired.summary()
            ),
        ));
    }
    let mut notes = img.notes.clone();
    notes.extend(plan_notes);
    if st.unverifiable > 0 {
        notes.push(format!(
            "{} sectors were stored as 2048-byte user data: no EDC/ECC to verify",
            st.unverifiable
        ));
    }
    if st.address_mismatch > 0 {
        notes.push(format!(
            "{} Mode 1 sectors carry a header address other than their LBA",
            st.address_mismatch
        ));
    }
    if st.mode0 > 0 {
        notes.push(format!(
            "{} Mode 0 (empty) sectors written as zeros",
            st.mode0
        ));
    }
    let mut outputs: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    outputs.dedup();
    ConvertReport {
        input: img.path.display().to_string(),
        input_format: img.format,
        target,
        outputs,
        tracks,
        sectors: st.sectors,
        lossless: losses.is_empty(),
        losses,
        notes,
        damaged: st.damaged,
        repaired: st.repaired,
        missing: st.missing,
    }
}
