// SPDX-License-Identifier: GPL-3.0-or-later
//! Project repair of raw CD reads (`ecc repair --project`, `dsr repair` on a
//! project of 2352-byte sectors).
//!
//! ECC data made from an ISO protects the 2048-byte blocks of one data track,
//! while a raw read's resolved image holds 2352-byte sectors of the whole disc
//! (audio and data, from LBA 0). So each Mode 1 or Mode 2 Form 1 data track of
//! the project's layout (as the BIN/CUE export sees it) is presented as a
//! *view*: the 2048 bytes of user data of each resolved sector, and a mapfile
//! in 2048-byte units in which a block is good only if the resolution counts
//! the sector recovered and the sector passes the merge's `cd-edc-ecc` check
//! (EDC, ECC P/Q, header address). The ECC data (a drivesalvage augmented
//! area, dvdisaster RS02, or a drivesalvage ECC file with 2048-byte blocks) is
//! looked for in the view and repairs it. Each rebuilt block becomes a full raw
//! sector again (sync, header with the sector's own address and mode, user
//! data, EDC, ECC P/Q, from `drivesalvage-cdsector`), is checked with the same
//! `cd-edc-ecc` check, and is added as the derived `ecc-repair` pass, so every
//! later merge and export carries it.
//!
//! A Mode 2 Form 1 sector also needs its subheader, which the EDC and ECC
//! cover but the ECC data does not hold: a rebuilt Form 1 sector takes the
//! subheader its nearest readable neighbours on both sides agree on, and is
//! left out (counted, not guessed) when they differ or one side has none.
//!
//! The view is a temporary file in the project directory
//! (`.ecc-view-PID-tNN.iso`, removed afterwards and on the next run if a crash
//! left it); the project is locked meanwhile. Unreadable sectors inside the
//! ECC area itself are not rebuilt (only the protected data is).
//!
//! Provenance: original code over `drivesalvage-ecc`, `drivesalvage-dsr` and
//! `drivesalvage-cdsector`; sector layout per ECMA-130; mapfiles per the GNU
//! ddrescue manual 1.30, chapter 8.

use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};

use drivesalvage_cdsector::{analyze, build_sector, build_xa_sector, Mode, Msf, Subheader};
use drivesalvage_dsr::{Derived, Project};
use drivesalvage_ecc::{
    dvd, repair, Control, Ecc, EccSource, Error, ImageSpec, RepairOutput, RepairReport,
};
use drivesalvage_formats::{Track, TrackMode};
use drivesalvage_image::{BlockStatus, Mapfile};
use drivesalvage_merge::{CdCheck, CheckResult, SectorCheck};
use serde::Serialize;
use serde_json::{json, Value};

use crate::ecc::{e2s, hex, is_dvdisaster};

/// Bytes of a raw CD sector.
const RAW: usize = drivesalvage_cdsector::SECTOR_SIZE;
/// Bytes of a view block.
const BLOCK: usize = 2048;
/// File name prefix of the temporary views.
pub const VIEW_PREFIX: &str = ".ecc-view-";

/// What one sector of a view holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Mode1,
    Form1(Subheader),
    Bad,
}

/// Where a view came from, for reports.
#[derive(Debug, Clone, Serialize)]
pub struct ViewInfo {
    /// Track number.
    pub track: u8,
    /// Session number.
    pub session: u8,
    /// First LBA of the track (view block 0).
    pub first_lba: i64,
    /// One past its last LBA.
    pub end_lba: i64,
    /// Bytes per view block.
    pub block_size: usize,
    /// `mode1` or `mode2-form1` (by the recovered sectors).
    pub mode: &'static str,
    /// Sectors of the track.
    pub sectors: u64,
    /// Sectors the view counts unreadable.
    pub unreadable: u64,
}

/// A data track as 2048-byte blocks in a temporary file.
pub struct TrackView {
    /// Description.
    pub info: ViewInfo,
    /// The temporary file.
    pub path: PathBuf,
    /// Its mapfile (set once the view is complete).
    pub map: Option<Mapfile>,
    kinds: Vec<Kind>,
}

impl Drop for TrackView {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl TrackView {
    fn form1(&self) -> bool {
        self.info.mode == "mode2-form1"
    }

    /// A short description: `data track 11 (session 2, LBA a-b, Mode 1, 52 % unreadable)`.
    pub fn describe(&self) -> String {
        describe(&self.info)
    }

    /// The raw sector for rebuilt block `i`; `None` when the block is outside
    /// the track or (Form 1) its subheader is not known.
    fn sector(&self, i: u64, data: &[u8], subs: &Subheaders) -> Result<Option<Vec<u8>>, String> {
        if i >= self.kinds.len() as u64 {
            return Ok(None);
        }
        let lba = self.info.first_lba + i as i64;
        let msf = i32::try_from(lba)
            .ok()
            .and_then(Msf::from_lba)
            .ok_or_else(|| format!("LBA {lba} has no CD address"))?;
        let mut user = data.to_vec();
        user.resize(BLOCK, 0);
        let built = if self.form1() {
            let Some(sh) = subs.at(i as usize) else {
                return Ok(None);
            };
            build_xa_sector(msf, sh, &user, true)
        } else {
            build_sector(Mode::Mode1, msf, &user)
        }
        .map_err(|e| format!("cannot build the sector at LBA {lba}: {e}"))?;
        if CdCheck::new().check(lba, &built) != CheckResult::Valid {
            return Err(format!(
                "internal error: the rebuilt sector at LBA {lba} fails the cd-edc-ecc check; \
                 nothing was added to the project"
            ));
        }
        Ok(Some(built.to_vec()))
    }
}

/// Nearest Form 1 subheader on each side of every sector.
struct Subheaders {
    before: Vec<Option<Subheader>>,
    after: Vec<Option<Subheader>>,
}

impl Subheaders {
    fn of(v: &TrackView) -> Subheaders {
        if !v.form1() {
            return Subheaders {
                before: Vec::new(),
                after: Vec::new(),
            };
        }
        let mut before = Vec::with_capacity(v.kinds.len());
        let mut last = None;
        for k in &v.kinds {
            before.push(last);
            if let Kind::Form1(s) = k {
                last = Some(*s);
            }
        }
        let mut after = vec![None; v.kinds.len()];
        last = None;
        for (i, k) in v.kinds.iter().enumerate().rev() {
            after[i] = last;
            if let Kind::Form1(s) = k {
                last = Some(*s);
            }
        }
        Subheaders { before, after }
    }

    fn at(&self, i: usize) -> Option<Subheader> {
        match (self.before.get(i)?, self.after.get(i)?) {
            (Some(a), Some(b)) if a == b => Some(*a),
            _ => None,
        }
    }
}

fn describe(v: &ViewInfo) -> String {
    let pct = if v.sectors == 0 {
        0.0
    } else {
        v.unreadable as f64 * 100.0 / v.sectors as f64
    };
    format!(
        "data track {} (session {}, LBA {}-{}, {}, {} of {} sectors unreadable, {pct:.0} %)",
        v.track,
        v.session,
        v.first_lba,
        v.end_lba - 1,
        if v.mode == "mode2-form1" {
            "Mode 2 Form 1"
        } else {
            "Mode 1"
        },
        v.unreadable,
        v.sectors
    )
}

/// Per-sector mapfile statuses of `sectors` sectors of `ss` bytes.
fn statuses_of(map: &Mapfile, ss: u64, sectors: u64) -> Vec<BlockStatus> {
    let mut out = Vec::with_capacity(sectors as usize);
    let mut bi = 0;
    for i in 0..sectors {
        let a = i * ss;
        while bi < map.blocks.len() && map.blocks[bi].end() <= a {
            bi += 1;
        }
        // A sector is finished only if the block holding its first byte is
        // and that block covers the whole sector.
        let st = match map.blocks.get(bi) {
            Some(b) if b.pos <= a && b.end() >= a + ss => b.status,
            Some(b) if b.pos <= a && b.status != BlockStatus::Finished => b.status,
            Some(_) => BlockStatus::BadSector,
            None => BlockStatus::NonTried,
        };
        out.push(st);
    }
    out
}

/// Removes views a crashed run left behind (the caller holds the project lock).
fn clean_stale_views(root: &Path) {
    if let Ok(rd) = fs::read_dir(root) {
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(VIEW_PREFIX) && name.ends_with(".iso") {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

/// Builds the 2048-byte view of track `t` of the resolved `image` (first LBA
/// `first_lba`, per-sector `statuses`).
fn build_view(
    root: &Path,
    image: &Path,
    first_lba: i64,
    statuses: &[BlockStatus],
    t: &Track,
    ctl: &Control,
) -> Result<TrackView, String> {
    let path = root.join(format!(
        "{VIEW_PREFIX}{}-t{:02}.iso",
        std::process::id(),
        t.number
    ));
    let _ = fs::remove_file(&path);
    let f = File::options()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    let sectors = (t.end - t.first).max(0) as u64;
    let mut view = TrackView {
        info: ViewInfo {
            track: t.number,
            session: t.session,
            first_lba: t.first,
            end_lba: t.end,
            block_size: BLOCK,
            mode: "mode1",
            sectors,
            unreadable: 0,
        },
        path,
        map: None,
        kinds: Vec::with_capacity(sectors as usize),
    };
    let src = File::open(image).map_err(|e| format!("cannot open {}: {e}", image.display()))?;
    let mut w = BufWriter::with_capacity(1 << 20, f);
    const CHUNK: u64 = 256;
    let mut buf = vec![0u8; RAW * CHUNK as usize];
    let check = CdCheck::new();
    let zero = [0u8; BLOCK];
    let mut vs: Vec<BlockStatus> = Vec::with_capacity(sectors as usize);
    let (mut m1, mut f1) = (0u64, 0u64);
    let mut done = 0u64;
    ctl.report("view", 0, sectors, "sectors");
    while done < sectors {
        ctl.check().map_err(e2s)?;
        let n = (sectors - done).min(CHUNK);
        let lba0 = t.first + done as i64;
        let off = (lba0 - first_lba) as u64 * RAW as u64;
        let got = drivesalvage_ecc::io::read_full_at(&src, &mut buf[..n as usize * RAW], off)
            .map_err(|e| format!("cannot read {}: {e}", image.display()))?;
        for j in 0..n as usize {
            let lba = lba0 + j as i64;
            let raw = &buf[j * RAW..(j + 1) * RAW];
            let st = statuses
                .get((lba - first_lba) as usize)
                .copied()
                .unwrap_or(BlockStatus::NonTried);
            let present = (j + 1) * RAW <= got;
            let mut kind = Kind::Bad;
            if present && st == BlockStatus::Finished && check.check(lba, raw) == CheckResult::Valid
            {
                let a = analyze(raw.try_into().expect("raw sector"));
                kind = match (a.mode, a.subheader) {
                    (Some(Mode::Mode1), _) => Kind::Mode1,
                    (Some(Mode::Mode2Form1), Some(s)) => Kind::Form1(s),
                    _ => Kind::Bad,
                };
            }
            let data: &[u8] = match kind {
                Kind::Mode1 => {
                    m1 += 1;
                    &raw[Mode::Mode1.user_range()]
                }
                Kind::Form1(_) => {
                    f1 += 1;
                    &raw[Mode::Mode2Form1.user_range()]
                }
                Kind::Bad => &zero,
            };
            w.write_all(data)
                .map_err(|e| format!("cannot write {}: {e}", view.path.display()))?;
            vs.push(match (kind, st) {
                (Kind::Bad, BlockStatus::NonTried) => BlockStatus::NonTried,
                (Kind::Bad, _) => BlockStatus::BadSector,
                _ => BlockStatus::Finished,
            });
            view.kinds.push(kind);
        }
        done += n;
        ctl.report("view", done, sectors, "sectors");
    }
    w.flush()
        .map_err(|e| format!("cannot write {}: {e}", view.path.display()))?;
    if f1 > m1 {
        view.info.mode = "mode2-form1";
    }
    view.info.unreadable = sectors - m1 - f1;
    view.map = Some(drivesalvage_dsr::export::mapfile_of(
        &vs,
        BLOCK as u64,
        t.first,
        "2048-byte view of a raw CD data track",
    ));
    Ok(view)
}

/// Whether project repair goes through the track views: a project of raw
/// 2352-byte CD sectors, with the ECC data in the image (augmented, RS02) or
/// in a drivesalvage ECC file of 2048-byte blocks (made from an ISO).
pub fn applies(dir: &Path, ecc: Option<&Path>) -> bool {
    let Ok(p) = Project::open_read_only(dir) else {
        return false;
    };
    if p.sector_size() != RAW {
        return false;
    }
    match ecc {
        None => true,
        Some(e) => {
            !is_dvdisaster(e)
                && Ecc::open_sidecar(e).is_ok_and(|x| x.header.params.block_size as usize == BLOCK)
        }
    }
}

/// The result of a track repair.
pub enum Outcome {
    /// With drivesalvage ECC data.
    Ds(Box<RepairReport>),
    /// With dvdisaster RS02 data.
    Rs02(Box<dvd::DvdRepairReport>),
}

impl Outcome {
    /// `repaired`, `partly-repaired`, `nothing-to-do` or `failed`.
    pub fn status(&self) -> &'static str {
        match self {
            Outcome::Ds(r) => r.status,
            Outcome::Rs02(r) => r.status,
        }
    }
}

fn tracks_list(v: &[u8]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < v.len() {
        let mut j = i;
        while j + 1 < v.len() && v[j + 1] == v[j] + 1 {
            j += 1;
        }
        out.push(if i == j {
            v[i].to_string()
        } else {
            format!("{}-{}", v[i], v[j])
        });
        i = j + 1;
    }
    out.join(", ")
}

/// Repairs a raw CD project through the views of its data tracks: the ECC
/// data is looked for in each (or in `track`), the first one holding it is
/// repaired, and the rebuilt sectors become the `ecc-repair` pass.
pub fn repair_project(
    dir: &Path,
    ecc: Option<&Path>,
    scan: bool,
    track: Option<u8>,
    ctl: &Control,
) -> Result<(Outcome, Value), String> {
    let mut p = Project::open(dir).map_err(|e| e.to_string())?;
    let resolved = p.manifest().resolved.clone().ok_or_else(|| {
        format!(
            "{}: the project has no resolved image yet; run dsr merge first",
            dir.display()
        )
    })?;
    let file = |role: &str| -> Result<PathBuf, String> {
        let f = resolved
            .file(role)
            .ok_or_else(|| format!("the resolution lists no {role} file"))?;
        p.path_of(&f.path).map_err(|e| e.to_string())
    };
    let image = file("image")?;
    let map = Mapfile::load(&file("mapfile")?).map_err(|e| format!("resolved mapfile: {e}"))?;
    let (first, end) = (resolved.first_lba, resolved.end_lba);
    let statuses = statuses_of(&map, RAW as u64, (end - first).max(0) as u64);
    let tracks = p.resolved_tracks().map_err(|e| e.to_string())?;
    let audio: Vec<u8> = tracks
        .iter()
        .filter(|t| t.mode == TrackMode::Audio)
        .map(|t| t.number)
        .collect();
    let clip = |t: &Track| {
        let mut c = t.clone();
        c.first = c.first.max(first);
        c.end = c.end.min(end);
        c
    };
    let mut cands: Vec<Track> = tracks
        .iter()
        .filter(|t| t.mode != TrackMode::Audio)
        .map(clip)
        .filter(|t| t.first < t.end)
        .collect();
    if let Some(n) = track {
        let all: Vec<u8> = tracks.iter().map(|t| t.number).collect();
        let t = tracks.iter().find(|t| t.number == n).ok_or_else(|| {
            format!(
                "the project has no track {n} (its tracks: {})",
                tracks_list(&all)
            )
        })?;
        if t.mode == TrackMode::Audio {
            return Err(format!(
                "track {n} is an audio track; ECC data protects a data track"
            ));
        }
        cands.retain(|c| c.number == n);
        if cands.is_empty() {
            return Err(format!(
                "track {n} (LBA {}-{}) is outside the resolved image (LBA {first}-{}); merge \
                 with a range that covers it",
                t.first,
                t.end - 1,
                end - 1
            ));
        }
    }
    if cands.is_empty() {
        return Err(format!(
            "the project has no data track in its resolved image{}; ECC data made from an ISO \
             protects a data track",
            if audio.is_empty() {
                String::new()
            } else {
                format!(" (tracks {} are audio)", tracks_list(&audio))
            }
        ));
    }
    let sidecar = match ecc {
        Some(e) => Some(Ecc::open_sidecar(e).map_err(e2s)?.header),
        None => None,
    };
    if let Some(h) = &sidecar {
        if cands.len() > 1 {
            let need = h.params.data_blocks as i64;
            let fit: Vec<Track> = cands
                .iter()
                .filter(|t| t.end - t.first >= need)
                .cloned()
                .collect();
            if fit.len() != 1 {
                let n: Vec<u8> = cands.iter().map(|t| t.number).collect();
                return Err(format!(
                    "data tracks {} could each hold the {need} blocks the ECC file protects; \
                     name one with --track N",
                    tracks_list(&n)
                ));
            }
            cands = fit;
        }
    }
    let stale = !p.resolved_is_current();
    clean_stale_views(p.root());
    let mut looked: Vec<ViewInfo> = Vec::new();
    for t in &cands {
        let view = build_view(p.root(), &image, first, &statuses, t, ctl)?;
        enum Found {
            Ds(EccSource),
            Rs02,
        }
        let found = match ecc {
            Some(e) => Some(Found::Ds(EccSource::Sidecar(e.to_path_buf()))),
            None => match Ecc::open_augmented(&view.path, scan) {
                Ok(_) => Some(Found::Ds(EccSource::Augmented { scan })),
                Err(Error::NotFound(_)) => drivesalvage_ecc::rs02::detect(&view.path, scan)
                    .is_ok()
                    .then_some(Found::Rs02),
                Err(e) => {
                    return Err(format!(
                        "{}: {}",
                        view.describe(),
                        e2s(e).replace(&view.path.display().to_string(), "the track")
                    ))
                }
            },
        };
        let Some(found) = found else {
            looked.push(view.info.clone());
            continue;
        };
        let what = format!(
            "{}, track {} (2048-byte user data)",
            dir.display(),
            view.info.track
        );
        let vpath = view.path.display().to_string();
        let fix = |s: &mut String| *s = s.replace(&vpath, &what);
        return match found {
            Found::Ds(src) => {
                let header = drivesalvage_ecc::check::open(&view.path, &src)
                    .map_err(e2s)?
                    .header;
                let spec = ImageSpec {
                    path: view.path.clone(),
                    first_block: 0,
                    map: view.map.clone(),
                };
                let mut r = repair(&spec, &src, &RepairOutput::Collect, ctl).map_err(e2s)?;
                fix(&mut r.before.image);
                fix(&mut r.before.ecc);
                let name = match ecc {
                    Some(e) => e
                        .file_name()
                        .map_or("ecc".into(), |n| n.to_string_lossy().into_owned()),
                    None => "augmented".into(),
                };
                let source = json!({
                    "ecc": ecc.map(|e| e.display().to_string()),
                    "kind": header.kind,
                    "digest": hex(&header.digest),
                    "params": header.params,
                    "track": view.info,
                });
                let blocks = std::mem::take(&mut r.blocks);
                let id = format!("ecc:{name}");
                let extra = finish(&mut p, &view, &blocks, &id, source, stale)?;
                Ok((Outcome::Ds(Box::new(r)), extra))
            }
            Found::Rs02 => {
                let found = drivesalvage_ecc::rs02::detect(&view.path, scan).map_err(e2s)?;
                let mut r = drivesalvage_ecc::rs02::repair(
                    &view.path,
                    view.map.as_ref(),
                    &RepairOutput::Collect,
                    scan,
                    ctl,
                )
                .map_err(e2s)?;
                fix(&mut r.before.image);
                let source = json!({
                    "ecc": null,
                    "kind": "dvdisaster-rs02",
                    "medium_md5": found.header.medium_sum,
                    "layout": found.layout,
                    "track": view.info,
                });
                let blocks = std::mem::take(&mut r.blocks);
                let id = "ecc:dvdisaster-rs02";
                let extra = finish(&mut p, &view, &blocks, id, source, stale)?;
                Ok((Outcome::Rs02(Box::new(r)), extra))
            }
        };
    }
    let mut msg = format!(
        "no ECC data found: looked for a drivesalvage ECC area and dvdisaster RS02 data in the \
         2048-byte user data of {}",
        looked.iter().map(describe).collect::<Vec<_>>().join("; ")
    );
    if !audio.is_empty() {
        msg.push_str(&format!(" (tracks {} are audio)", tracks_list(&audio)));
    }
    let unreadable = looked.iter().any(|v| v.unreadable > 0);
    msg.push_str(match (scan, unreadable) {
        (false, true) => ". The ECC data may be in an unreadable area; try --scan (searches every sector)",
        (false, false) => ". Try --scan to search every sector",
        (true, true) => ". A search of every sector found no ECC header either; both header copies may be in the unreadable areas",
        (true, false) => ". A search of every sector found no ECC header either",
    });
    Err(msg)
}

/// Turns the rebuilt blocks into raw sectors and adds them as the
/// `ecc-repair` pass; the project's `extra` report.
fn finish(
    p: &mut Project,
    view: &TrackView,
    blocks: &[(u64, Vec<u8>)],
    identity: &str,
    source: Value,
    stale: bool,
) -> Result<Value, String> {
    let subs = Subheaders::of(view);
    let mut sectors = Vec::with_capacity(blocks.len());
    let mut skipped = 0u64;
    for (i, d) in blocks {
        match view.sector(*i, d, &subs)? {
            Some(s) => sectors.push((view.info.first_lba + *i as i64, s)),
            None => skipped += 1,
        }
    }
    let mut extra = json!({ "track": view.info });
    if stale {
        extra["note"] = json!(if sectors.is_empty() {
            "the resolution is older than the observations; run dsr merge and repair again"
        } else {
            "the resolution was older than the observations; the merge after the repair updated it"
        });
    }
    if !sectors.is_empty() {
        let d = Derived {
            kind: "ecc-repair".into(),
            identity: identity.into(),
            method: "ecc-rs".into(),
            source,
            mark: "ecc_recovered".into(),
            sectors,
        };
        let dr = p.add_derived(&d).map_err(|e| e.to_string())?;
        extra["derived"] = serde_json::to_value(&dr).unwrap_or(Value::Null);
    }
    if skipped > 0 {
        extra["not_reencoded"] = json!(skipped);
        extra["note"] = json!(format!(
            "{skipped} rebuilt blocks were not added: their Mode 2 subheader is not known (the \
             readable sectors around them differ) or they lie outside the track"
        ));
    }
    Ok(extra)
}

#[cfg(test)]
#[path = "ecc_track_tests.rs"]
mod tests;
