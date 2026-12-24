// SPDX-License-Identifier: GPL-3.0-or-later
//! Exporting the resolved image: the raw image with its GNU ddrescue mapfile, a
//! 2048-byte user-data image (ISO-style) with its mapfile, BIN/CUE (multi-session
//! with `REM SESSION` when the gaps between sessions are the standard ones), or
//! CloneCD ([`crate::export_ccd`]).
//!
//! A multi-session BIN/CUE stores only the sectors of the tracks: readers put
//! the gap between sessions back from the session number alone (11 400 sectors
//! before session 2, 6 900 before later ones, as `drivesalvage-formats::cue`
//! does), so a disc whose gaps differ is refused (export CloneCD or the image).
//!
//! Every export copies the current resolution and checks it against the
//! manifest's chunk checksums as it goes; outputs are created new (never
//! overwritten) and removed again if anything fails. Each export lists what it
//! does not carry over ([`ExportReport::dropped`]).
//!
//! Provenance: our own design; mapfiles per the public GNU ddrescue manual 1.30
//! chapter 8; cue sheets through `drivesalvage-formats`; sector layouts per
//! ECMA-130.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use drivesalvage_cdsector::{analyze, user_data, Mode, SECTOR_SIZE};
use drivesalvage_formats::cue;
use drivesalvage_formats::{
    CdText, DiscLayout, Extent, ExtentData, Flags, ImageFile, Index, SectorFormat, Track, TrackMode,
};
use drivesalvage_image::{Block, BlockStatus, CurrentStatus, Mapfile, Phase};
use serde::Serialize;

use crate::checksum::Summer;
use crate::error::{io_err, Error, Result};
use crate::fsutil::{create_new, write_new};
use crate::manifest::{Layout, Resolved, TrackedFile};
use crate::project::Project;

/// Carries the disc codes an `optical read` kept in the layout (see the
/// `codes_read` layout fields): the media catalog number, each track's ISRC,
/// the raw CD-TEXT packs (CloneCD) and, decoded from them, TITLE, PERFORMER
/// and SONGWRITER of the disc and of each track (cue sheets). Invalid codes
/// are skipped. Returns whether CD-TEXT packs were present.
pub(crate) fn apply_codes(l: Option<&Layout>, layout: &mut DiscLayout) -> bool {
    use drivesalvage_formats::cdtext::{self, PACK_LEN, PERFORMER, SONGWRITER, TITLE};
    let Some(l) = l else { return false };
    layout.catalog = l
        .extra
        .get("catalog")
        .and_then(|v| v.as_str())
        .filter(|s| cue::valid_catalog(s))
        .map(str::to_string);
    for t in &mut layout.tracks {
        t.isrc = l
            .tracks
            .iter()
            .find(|m| m.number == t.number)
            .and_then(|m| m.extra.get("isrc"))
            .and_then(|v| v.as_str())
            .filter(|s| cue::valid_isrc(s))
            .map(str::to_string);
    }
    let packs: Vec<[u8; PACK_LEN]> = l
        .extra
        .get("cdtext_packs")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|p| unhex(p.as_str()?)?.try_into().ok())
                .take(cdtext::MAX_PACKS)
                .collect()
        })
        .unwrap_or_default();
    if packs.is_empty() {
        return false;
    }
    let text = cdtext::decode(&packs);
    if let Some(b) = text.main() {
        let get = |ty, n| b.get(ty, n).filter(|s| !s.is_empty()).map(str::to_string);
        layout.cdtext = CdText {
            title: get(TITLE, 0),
            performer: get(PERFORMER, 0),
            songwriter: get(SONGWRITER, 0),
        };
        for t in &mut layout.tracks {
            t.cdtext = CdText {
                title: get(TITLE, t.number),
                performer: get(PERFORMER, t.number),
                songwriter: get(SONGWRITER, t.number),
            };
        }
    }
    layout.cdtext_packs = packs.iter().map(|p| p.to_vec()).collect();
    true
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// What [`Project::export`] writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportKind {
    /// The resolved image as is (project sector size) and its mapfile.
    Image,
    /// 2048 bytes of user data per sector and its mapfile.
    UserData,
    /// BIN/CUE (raw 2352-byte CD projects), with a mapfile of the BIN.
    Cue,
    /// CloneCD `.ccd` + `.img` (raw 2352-byte CD projects, all sessions, the
    /// drive's raw TOC when recorded), with a mapfile of the IMG.
    Ccd,
}

/// Where an export writes. `image` is the image (or the `.cue` for
/// [`ExportKind::Cue`]; the BIN is written next to it with extension `bin`).
#[derive(Debug, Clone)]
pub struct ExportPaths {
    /// Image, or cue sheet.
    pub image: PathBuf,
    /// Mapfile of the image (or of the BIN).
    pub mapfile: PathBuf,
}

/// What an export did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportReport {
    /// What was exported.
    pub kind: ExportKind,
    /// Files written.
    pub outputs: Vec<String>,
    /// Bytes per sector of the output image.
    pub sector_size: usize,
    /// LBA at output byte 0.
    pub first_lba: i64,
    /// Sectors written.
    pub sectors: u64,
    /// Sectors not recovered (best guess or zeros; marked in the mapfile).
    pub not_recovered: u64,
    /// User data / cue: recovered sectors that have no 2048 bytes of user data.
    pub not_user_data: u64,
    /// The resolution exported.
    pub generation: u64,
    /// Whether newer observations exist than this resolution (run merge).
    pub stale: bool,
    /// What the export does not carry (lossy steps).
    pub dropped: Vec<String>,
}

/// A GNU ddrescue mapfile with one block per run of equal statuses.
pub fn mapfile_of(
    statuses: &[BlockStatus],
    sector_size: u64,
    first_lba: i64,
    what: &str,
) -> Mapfile {
    let mut blocks: Vec<Block> = Vec::new();
    for (i, &status) in statuses.iter().enumerate() {
        match blocks.last_mut() {
            Some(b) if b.status == status => b.size += sector_size,
            _ => blocks.push(Block {
                pos: i as u64 * sector_size,
                size: sector_size,
                status,
            }),
        }
    }
    let all_done = blocks.iter().all(|b| b.status == BlockStatus::Finished);
    let current = CurrentStatus {
        pos: 0,
        phase: if all_done {
            Phase::Finished
        } else {
            Phase::Retrying
        },
        pass: None,
    };
    let mut map = Mapfile::from_blocks(current, blocks).expect("contiguous by construction");
    map.comments = vec![
        format!("# Mapfile. Created by drivesalvage dsr export ({what})"),
        format!("# sector size {sector_size} bytes; position 0 = LBA {first_lba}"),
        "# + recovered (verified), - not recovered, ? never read".into(),
    ];
    map
}

/// Per-sector statuses of a mapfile over `sectors` sectors of `ss` bytes.
fn sector_statuses(map: &Mapfile, ss: u64, sectors: u64) -> Vec<BlockStatus> {
    let mut out = Vec::with_capacity(sectors as usize);
    let mut bi = 0;
    for i in 0..sectors {
        let a = i * ss;
        while bi < map.blocks.len() && map.blocks[bi].end() <= a {
            bi += 1;
        }
        out.push(
            map.blocks
                .get(bi)
                .map_or(BlockStatus::NonTried, |b| b.status),
        );
    }
    out
}

/// Removes the files created so far when dropped without `keep`.
pub(crate) struct Created(pub(crate) Vec<PathBuf>, pub(crate) bool);

impl Drop for Created {
    fn drop(&mut self) {
        if !self.1 {
            for p in &self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }
}

pub(crate) fn file_of<'a>(r: &'a Resolved, role: &str) -> Result<&'a TrackedFile> {
    r.file(role)
        .ok_or_else(|| Error::Damaged(format!("the resolution has no {role} file")))
}

/// The data mode of a raw sector, if it has a sync pattern and a known mode.
pub(crate) fn raw_mode(raw: &[u8; SECTOR_SIZE]) -> Option<TrackMode> {
    match analyze(raw).mode? {
        Mode::Mode0 => None,
        Mode::Mode1 => Some(TrackMode::Mode1),
        Mode::Mode2Formless | Mode::Mode2Form1 | Mode::Mode2Form2 => Some(TrackMode::Mode2),
    }
}

impl Project {
    fn resolved_checked(&self) -> Result<Resolved> {
        let r = self.manifest().resolved.clone().ok_or_else(|| {
            Error::Invalid("the project has no resolved image yet; run dsr merge first".into())
        })?;
        if r.sector_size as usize != self.sector_size() {
            return Err(Error::Damaged(
                "the resolution's sector size differs".into(),
            ));
        }
        Ok(r)
    }

    /// Reads the resolved image sector by sector, checking its size and chunk
    /// checksums, and calls `f` with each sector's index and bytes.
    pub(crate) fn each_resolved_sector(
        &self,
        r: &Resolved,
        mut f: impl FnMut(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let tf = file_of(r, "image")?;
        let path = self.path_of(&tf.path)?;
        crate::fsutil::require_regular(&path)?;
        let ss = r.sector_size as usize;
        let mut rd = BufReader::with_capacity(
            1 << 20,
            File::open(&path).map_err(io_err(format!("cannot open {}", path.display())))?,
        );
        let mut sum = Summer::new(tf.checksums.chunk_size);
        let mut buf = vec![0u8; ss];
        let sectors = tf.size / ss as u64;
        for i in 0..sectors {
            rd.read_exact(&mut buf)
                .map_err(io_err(format!("cannot read {}", path.display())))?;
            sum.update(&buf);
            f(i, &buf)?;
        }
        let mut rest = Vec::new();
        rd.read_to_end(&mut rest)
            .map_err(io_err(format!("cannot read {}", path.display())))?;
        sum.update(&rest);
        if sum.total() != tf.size || sum.finish().sums != tf.checksums.sums {
            return Err(Error::Damaged(format!(
                "{} does not match its checksums; run dsr verify, then dsr merge to rebuild it",
                tf.path
            )));
        }
        Ok(())
    }

    pub(crate) fn resolved_statuses(&self, r: &Resolved) -> Result<Vec<BlockStatus>> {
        let tf = file_of(r, "mapfile")?;
        let path = self.path_of(&tf.path)?;
        let map = Mapfile::load(&path).map_err(|e| Error::Damaged(format!("{}: {e}", tf.path)))?;
        let sectors = (r.end_lba - r.first_lba).max(0) as u64;
        Ok(sector_statuses(&map, u64::from(r.sector_size), sectors))
    }

    pub(crate) fn base_report(&self, kind: ExportKind, r: &Resolved) -> ExportReport {
        let mut dropped = vec![
            format!(
                "the {} individual reads (conflicting reads, C2 pointers, sense data): only the \
                 resolved sector is exported",
                self.total_records()
            ),
            "per-sector confidence and provenance (kept in the project's report.jsonl)".into(),
        ];
        if self.manifest().options.preserve_subchannel {
            dropped.push("subchannel data".into());
        }
        if self.manifest().options.preserve_timing {
            dropped.push("timing data".into());
        }
        ExportReport {
            kind,
            outputs: Vec::new(),
            sector_size: r.sector_size as usize,
            first_lba: r.first_lba,
            sectors: 0,
            not_recovered: 0,
            not_user_data: 0,
            generation: r.generation,
            stale: !self.resolved_is_current(),
            dropped,
        }
    }

    /// Exports the current resolution. Outputs must not exist.
    pub fn export(&self, kind: ExportKind, paths: &ExportPaths) -> Result<ExportReport> {
        let r = self.resolved_checked()?;
        let rep = match kind {
            ExportKind::Image => self.export_image(&r, paths)?,
            ExportKind::UserData => self.export_user_data(&r, paths)?,
            ExportKind::Cue => self.export_cue(&r, paths)?,
            ExportKind::Ccd => self.export_ccd(&r, paths)?,
        };
        Ok(rep)
    }

    fn export_image(&self, r: &Resolved, paths: &ExportPaths) -> Result<ExportReport> {
        let statuses = self.resolved_statuses(r)?;
        let mut created = Created(Vec::new(), false);
        let f = create_new(&paths.image)?;
        created.0.push(paths.image.clone());
        let mut w = BufWriter::with_capacity(1 << 20, f);
        self.each_resolved_sector(r, |_, s| {
            w.write_all(s)
                .map_err(io_err(format!("cannot write {}", paths.image.display())))
        })?;
        finish(w, &paths.image)?;
        let map = mapfile_of(
            &statuses,
            u64::from(r.sector_size),
            r.first_lba,
            "resolved sectors",
        );
        write_new(&paths.mapfile, map.to_canonical_string().as_bytes())?;
        created.0.push(paths.mapfile.clone());
        let mut rep = self.base_report(ExportKind::Image, r);
        rep.sectors = statuses.len() as u64;
        rep.not_recovered = statuses
            .iter()
            .filter(|s| **s != BlockStatus::Finished)
            .count() as u64;
        rep.outputs = vec![
            paths.image.display().to_string(),
            paths.mapfile.display().to_string(),
        ];
        created.1 = true;
        Ok(rep)
    }

    fn export_user_data(&self, r: &Resolved, paths: &ExportPaths) -> Result<ExportReport> {
        let ss = r.sector_size as usize;
        if ss == 2048 {
            let mut rep = self.export_image(r, paths)?;
            rep.kind = ExportKind::UserData;
            return Ok(rep);
        }
        if ss == drivesalvage_merge::DVD_RAW_SECTOR {
            return self.export_dvd_user_data(r, paths);
        }
        if ss != SECTOR_SIZE {
            return Err(Error::Invalid(format!(
                "user data needs 2352-, 2064- or 2048-byte sectors; the project has {ss}"
            )));
        }
        let mut statuses = self.resolved_statuses(r)?;
        let mut created = Created(Vec::new(), false);
        let f = create_new(&paths.image)?;
        created.0.push(paths.image.clone());
        let mut w = BufWriter::with_capacity(1 << 20, f);
        let mut not_user = 0u64;
        self.each_resolved_sector(r, |i, s| {
            let raw: &[u8; SECTOR_SIZE] = s.try_into().expect("sector size checked");
            let u = user_data(raw);
            let ok = u.len() == 2048;
            let out: &[u8] = if ok { u } else { &[0u8; 2048] };
            if let Some(st) = statuses.get_mut(i as usize) {
                if *st == BlockStatus::Finished && !ok {
                    *st = BlockStatus::BadSector;
                    not_user += 1;
                }
            }
            w.write_all(out)
                .map_err(io_err(format!("cannot write {}", paths.image.display())))
        })?;
        finish(w, &paths.image)?;
        let map = mapfile_of(&statuses, 2048, r.first_lba, "user data of raw CD sectors");
        write_new(&paths.mapfile, map.to_canonical_string().as_bytes())?;
        created.0.push(paths.mapfile.clone());
        let mut rep = self.base_report(ExportKind::UserData, r);
        rep.sector_size = 2048;
        rep.sectors = statuses.len() as u64;
        rep.not_user_data = not_user;
        rep.not_recovered = statuses
            .iter()
            .filter(|s| **s != BlockStatus::Finished)
            .count() as u64
            - not_user;
        rep.dropped.push(
            "sync, header, subheader, EDC and ECC of every sector; sectors without 2048 bytes of \
             user data (Mode 2 Form 2, audio) are zeroed and marked bad"
                .into(),
        );
        rep.outputs = vec![
            paths.image.display().to_string(),
            paths.mapfile.display().to_string(),
        ];
        created.1 = true;
        Ok(rep)
    }

    /// 2048 bytes of main data of each 2064-byte raw DVD sector (ECMA-267
    /// 16: bytes 12..2060).
    fn export_dvd_user_data(&self, r: &Resolved, paths: &ExportPaths) -> Result<ExportReport> {
        let statuses = self.resolved_statuses(r)?;
        let mut created = Created(Vec::new(), false);
        let f = create_new(&paths.image)?;
        created.0.push(paths.image.clone());
        let mut w = BufWriter::with_capacity(1 << 20, f);
        self.each_resolved_sector(r, |_, s| {
            w.write_all(&s[12..2060])
                .map_err(io_err(format!("cannot write {}", paths.image.display())))
        })?;
        finish(w, &paths.image)?;
        let map = mapfile_of(&statuses, 2048, r.first_lba, "main data of raw DVD sectors");
        write_new(&paths.mapfile, map.to_canonical_string().as_bytes())?;
        created.0.push(paths.mapfile.clone());
        let mut rep = self.base_report(ExportKind::UserData, r);
        rep.sector_size = 2048;
        rep.sectors = statuses.len() as u64;
        rep.not_recovered = statuses
            .iter()
            .filter(|s| **s != BlockStatus::Finished)
            .count() as u64;
        rep.dropped
            .push("ID, IED, CPR_MAI and EDC of every DVD sector".into());
        rep.outputs = vec![
            paths.image.display().to_string(),
            paths.mapfile.display().to_string(),
        ];
        created.1 = true;
        Ok(rep)
    }

    /// The mode of the first recovered data sector among the first 1000, which
    /// decides a track of unknown mode. Reading it does not need the checksums;
    /// the copies check them.
    pub(crate) fn first_data_mode(
        &self,
        r: &Resolved,
        statuses: &[BlockStatus],
    ) -> Result<Option<TrackMode>> {
        let tf = file_of(r, "image")?;
        let path = self.path_of(&tf.path)?;
        let mut f = File::open(&path).map_err(io_err(format!("cannot open {}", path.display())))?;
        let mut raw = [0u8; SECTOR_SIZE];
        for (i, st) in statuses.iter().enumerate().take(1000) {
            if *st == BlockStatus::Finished {
                use std::io::{Seek, SeekFrom};
                f.seek(SeekFrom::Start(i as u64 * SECTOR_SIZE as u64))
                    .and_then(|_| f.read_exact(&mut raw))
                    .map_err(io_err(format!("cannot read {}", path.display())))?;
                return Ok(raw_mode(&raw));
            }
        }
        Ok(None)
    }

    /// The tracks to write, with their sessions: the manifest layout, or one
    /// data track over the resolved range.
    pub(crate) fn cue_tracks(
        &self,
        r: &Resolved,
        first_raw: Option<TrackMode>,
    ) -> Result<Vec<Track>> {
        let data_mode = first_raw.unwrap_or(TrackMode::Mode1);
        let mut tracks = Vec::new();
        match &self.manifest().layout {
            Some(l) if !l.tracks.is_empty() => {
                for t in &l.tracks {
                    let mode = match t.mode.as_str() {
                        "audio" => TrackMode::Audio,
                        "mode1" => TrackMode::Mode1,
                        "mode2" => TrackMode::Mode2,
                        "data" => data_mode,
                        m => {
                            return Err(Error::Invalid(format!(
                                "track {} has unknown mode {m:?}",
                                t.number
                            )))
                        }
                    };
                    tracks.push((t.number, t.session, mode, t.control, t.start, t.end));
                }
                // Older projects ran each session's last track on to the next
                // session's start (the format 0 TOC has no session lead-outs).
                let leadouts = session_leadouts(l);
                for i in 0..tracks.len() {
                    let (_, session, _, _, start, end) = tracks[i];
                    let next = tracks.get(i + 1).map(|t| (t.1, t.4));
                    if next.is_some_and(|(s, _)| s == session) {
                        continue;
                    }
                    let mut new_end = leadouts
                        .iter()
                        .find(|&&(s, lo)| s == session && start < lo && lo < end)
                        .map(|&(_, lo)| lo);
                    // No recorded lead-out: a session that runs straight into
                    // the next ends where the standard gap before it begins.
                    if let (None, Some((ns, nstart))) = (new_end, next) {
                        let lo = nstart - i64::from(cue::session_gap(ns));
                        if ns > session && end == nstart && start < lo {
                            new_end = Some(lo);
                        }
                    }
                    if let Some(lo) = new_end {
                        tracks[i].5 = lo;
                    }
                }
            }
            _ => {
                let start = r.first_lba.max(0);
                tracks.push((1, 1, data_mode, None, start, r.end_lba));
            }
        }
        Ok(tracks
            .into_iter()
            .map(|(number, session, mode, control, start, end)| Track {
                number,
                session,
                mode,
                format: SectorFormat::Raw2352,
                flags: control.map(Flags::from_control).unwrap_or_default(),
                isrc: None,
                cdtext: CdText::default(),
                indexes: vec![Index {
                    number: 1,
                    lba: start,
                }],
                pregap_unstored: 0,
                postgap_unstored: 0,
                first: start,
                end,
                rems: Vec::new(),
            })
            .collect())
    }

    /// The tracks of the current resolution as the BIN/CUE export sees them:
    /// the manifest layout (each session's last track ending at its lead-out),
    /// or one data track over the resolved range. A data track of unknown mode
    /// takes the mode of the first recovered data sector (raw CD projects).
    pub fn resolved_tracks(&self) -> Result<Vec<Track>> {
        let r = self.resolved_checked()?;
        let first = if r.sector_size as usize == SECTOR_SIZE {
            let statuses = self.resolved_statuses(&r)?;
            self.first_data_mode(&r, &statuses)?
        } else {
            None
        };
        self.cue_tracks(&r, first)
    }

    fn export_cue(&self, r: &Resolved, paths: &ExportPaths) -> Result<ExportReport> {
        if r.sector_size as usize != SECTOR_SIZE {
            return Err(Error::Invalid(format!(
                "BIN/CUE needs raw 2352-byte sectors; the project has {}-byte sectors (export \
                 --format image or user-data instead)",
                r.sector_size
            )));
        }
        let statuses = self.resolved_statuses(r)?;
        let first_mode = self.first_data_mode(r, &statuses)?;
        let tracks = self.cue_tracks(r, first_mode)?;
        let (lo, hi) = (tracks[0].first, tracks[tracks.len() - 1].end);
        if lo < r.first_lba || hi > r.end_lba || lo >= hi {
            return Err(Error::Invalid(format!(
                "the tracks span LBA {lo}..{hi} but the resolved image covers {}..{}; merge with \
                 a range that covers the tracks",
                r.first_lba, r.end_lba
            )));
        }
        // Between sessions, a cue sheet implies the standard gap; anything else
        // cannot be described.
        for w in tracks.windows(2) {
            let gap = w[1].first - w[0].end;
            if w[1].session != w[0].session {
                let want = i64::from(cue::session_gap(w[1].session));
                if gap != want {
                    return Err(Error::Invalid(format!(
                        "session {} starts {gap} sectors after session {} ends; a cue sheet \
                         implies {want}. Export --format ccd (CloneCD keeps every LBA) or \
                         --format image instead",
                        w[1].session, w[0].session
                    )));
                }
            } else if gap != 0 {
                return Err(Error::Invalid(format!(
                    "tracks {} and {} are not adjacent (LBA {}..{}); export --format ccd or \
                     image instead",
                    w[0].number, w[1].number, w[0].end, w[1].first
                )));
            }
        }
        let multi = tracks.iter().any(|t| t.session != tracks[0].session);
        let bin = paths.image.with_extension("bin");
        let bin_name = bin
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| Error::Invalid("the cue path has no file name".into()))?;
        let mut offset = 0u64;
        let extents = tracks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let e = Extent {
                    start: t.first,
                    sectors: (t.end - t.first) as u64,
                    track: i,
                    data: ExtentData::Stored { file: 0, offset },
                };
                offset += e.sectors * SECTOR_SIZE as u64;
                e
            })
            .collect();
        let n = offset / SECTOR_SIZE as u64;
        let spans: Vec<(i64, i64)> = tracks.iter().map(|t| (t.first, t.end)).collect();
        let in_track = |lba: i64| spans.iter().any(|&(a, b)| a <= lba && lba < b);
        let mut layout = DiscLayout {
            files: vec![ImageFile::binary(
                &bin_name,
                bin.clone(),
                n * SECTOR_SIZE as u64,
            )],
            tracks,
            extents,
            ..DiscLayout::default()
        };
        let cdtext = apply_codes(self.manifest().layout.as_ref(), &mut layout);
        layout.rebuild_sessions(&[]);
        layout
            .validate()
            .map_err(|e| Error::Invalid(format!("cannot describe the layout: {e}")))?;
        let sheet = cue::from_layout(&layout, std::slice::from_ref(&bin_name))
            .map_err(|e| Error::Invalid(format!("cannot write a cue sheet: {e}")))?;
        let text = cue::to_text(&sheet, false);

        let mut created = Created(Vec::new(), false);
        if bin == paths.image || bin == paths.mapfile {
            return Err(Error::Invalid(
                "the cue, BIN and mapfile paths must differ".into(),
            ));
        }
        let f = create_new(&bin)?;
        created.0.push(bin.clone());
        let mut w = BufWriter::with_capacity(1 << 20, f);
        let mut bin_status = Vec::with_capacity(n as usize);
        self.each_resolved_sector(r, |i, s| {
            if in_track(r.first_lba + i as i64) {
                bin_status.push(
                    statuses
                        .get(i as usize)
                        .copied()
                        .unwrap_or(BlockStatus::NonTried),
                );
                w.write_all(s)
                    .map_err(io_err(format!("cannot write {}", bin.display())))?;
            }
            Ok(())
        })?;
        finish(w, &bin)?;
        write_new(&paths.image, text.as_bytes())?;
        created.0.push(paths.image.clone());
        let bin_status = &bin_status[..];
        let map = mapfile_of(bin_status, SECTOR_SIZE as u64, lo, "BIN of the cue sheet");
        write_new(&paths.mapfile, map.to_canonical_string().as_bytes())?;
        created.0.push(paths.mapfile.clone());
        let mut rep = self.base_report(ExportKind::Cue, r);
        rep.first_lba = lo;
        rep.sectors = n;
        rep.not_recovered = bin_status
            .iter()
            .filter(|s| **s != BlockStatus::Finished)
            .count() as u64;
        if lo > r.first_lba || hi < r.end_lba {
            rep.dropped.push(format!(
                "resolved sectors outside the tracks (LBA {}..{lo} and {hi}..{})",
                r.first_lba, r.end_lba
            ));
        }
        rep.dropped.push(
            "which sectors are unrecovered is only in the mapfile; the cue sheet cannot say it"
                .into(),
        );
        if cdtext {
            rep.dropped.push(
                "CD-TEXT other than TITLE, PERFORMER and SONGWRITER (a cue sheet holds only                  those; the CloneCD export keeps every pack)"
                    .into(),
            );
        }
        if multi {
            rep.dropped.push(
                "the gaps between sessions (not stored; the mapfile counts BIN sectors, so its \
                 positions past session 1 are not LBA - first LBA)"
                    .into(),
            );
        }
        if self.manifest().layout.is_none() {
            rep.dropped
                .push("track structure (no TOC recorded: one data track assumed)".into());
        }
        rep.outputs = vec![
            paths.image.display().to_string(),
            bin.display().to_string(),
            paths.mapfile.display().to_string(),
        ];
        created.1 = true;
        Ok(rep)
    }
}

/// Session lead-outs a layout records: `raw.raw_toc_sessions` (READ TOC
/// format 2 A2h points), then `raw.raw_toc` entries, then `sessions[].leadout`.
/// Values of the wrong type or range are skipped.
fn session_leadouts(l: &crate::manifest::Layout) -> Vec<(u8, i64)> {
    let mut out = Vec::new();
    let raw = l.raw.as_ref();
    let sessions = raw.and_then(|r| r.get("raw_toc_sessions")?.as_array());
    for s in sessions.into_iter().flatten() {
        let n = s.get("number").and_then(|v| u8::try_from(v.as_u64()?).ok());
        let lo = s.get("lead_out_lba").and_then(|v| v.as_i64());
        if let (Some(n), Some(lo)) = (n, lo) {
            out.push((n, lo));
        }
    }
    for e in crate::export_ccd::toc_from_raw(raw).into_iter().flatten() {
        if e.point == 0xa2 && e.adr == 1 {
            let msf = (i64::from(e.pmin) * 60 + i64::from(e.psec)) * 75 + i64::from(e.pframe);
            out.push((e.session, msf - 150));
        }
    }
    out.extend(
        l.sessions
            .iter()
            .filter_map(|s| Some((s.number, s.leadout?))),
    );
    out
}

pub(crate) fn finish(w: BufWriter<File>, path: &Path) -> Result<()> {
    let f = w.into_inner().map_err(|e| Error::Io {
        context: format!("cannot write {}", path.display()),
        source: e.into_error(),
    })?;
    f.sync_all()
        .map_err(io_err(format!("cannot sync {}", path.display())))
}
