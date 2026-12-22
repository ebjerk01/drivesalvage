// SPDX-License-Identifier: GPL-3.0-or-later
//! Resolving: merging every observation into the current best image, with a
//! GNU ddrescue mapfile, a per-LBA confidence and provenance report and a summary,
//! as a new generation under `resolved/`.
//!
//! The new generation is written to `resolved/gen-NNNNNN/` first; the manifest is
//! then switched to it atomically and the previous generation removed. A crash
//! leaves the previous resolution in force (the unfinished directory is removed
//! on the next writable open).
//!
//! Provenance: our own design over `drivesalvage-merge`.

use std::fs;
use std::ops::Range;

use drivesalvage_merge::{
    merge_to_files, CdCheck, CookedCheck, DriveStats, DvdRawCheck, MergeConfig, MergeRun, Merger,
    NoCheck, OutputPaths, RunOptions, SampleSource, SectorCheck, Summary, DVD_RAW_SECTOR,
};
use serde_json::{json, Map};

use crate::checksum;
use crate::error::{io_err, Error, Result};
use crate::manifest::{LogState, Resolved, TrackedFile, DEFAULT_CHUNK_SIZE};
use crate::project::{now, Project, RESOLVED_DIR};

/// Merge options.
#[derive(Debug, Clone, Default)]
pub struct MergeOptions {
    /// LBAs to resolve; default the medium's LBA range if known, else the LBAs
    /// with observations.
    pub range: Option<Range<i64>>,
    /// Raw CD: do not require the sector header address to match the LBA.
    pub no_address_check: bool,
    /// Identical reads without C2 errors that confirm an audio sector;
    /// `None` is [`drivesalvage_merge::DEFAULT_AGREE_READS`], 0 turns it off.
    pub agree_reads: Option<u32>,
}

/// What a merge produced.
#[derive(Debug, Clone)]
pub struct MergeOutcome {
    /// The new resolution as recorded in the manifest.
    pub resolved: Resolved,
    /// Merge statistics.
    pub summary: Summary,
    /// Recovered sectors after each pass: `(pass, cumulative)`.
    pub rescue_curve: Vec<(u32, u64)>,
    /// What each drive contributed (samples, and recovered sectors whose
    /// result rests on its data).
    pub drives: Vec<DriveStats>,
}

/// File names inside a resolved generation.
pub const IMAGE: &str = "image";
/// The ddrescue mapfile of `image`.
pub const MAPFILE: &str = "image.map";
/// Per-LBA JSON Lines report.
pub const REPORT: &str = "report.jsonl";
/// Summary JSON.
pub const SUMMARY: &str = "summary.json";

fn run<C: SectorCheck>(
    src: &mut dyn SampleSource,
    ss: usize,
    c: C,
    opts: &RunOptions,
    paths: &OutputPaths,
    agree: u32,
) -> Result<MergeRun> {
    // Several drives, speeds and methods feed one project: each source gets one
    // equal share of the vote, so a drive that was read more often does not
    // outvote the others by repetition.
    let cfg = MergeConfig {
        balance_sources: true,
        agree_reads: agree,
        ..MergeConfig::default()
    };
    let merger = Merger::new(ss, c, cfg);
    Ok(merge_to_files(src, &merger, opts, paths, false)?)
}

impl Project {
    /// Merges every committed observation (committing pending ones first) into a
    /// new resolved generation and records it in the manifest. The checker
    /// follows the sector size: ECMA-130 EDC/ECC for 2352-byte raw CD sectors, the
    /// drive's own ECC for 2048-byte cooked sectors, ECMA-267 ID/IED/EDC for
    /// 2064-byte raw DVD sectors, none otherwise (voting only). Every source
    /// (drive, speed, method) gets an equal share of the vote.
    pub fn merge(&mut self, opts: &MergeOptions) -> Result<MergeOutcome> {
        self.require_writable()?;
        self.commit()?;
        if self.total_records() == 0 {
            return Err(Error::Invalid(
                "the project holds no observations yet".into(),
            ));
        }
        let generation = self
            .manifest()
            .resolved
            .as_ref()
            .map_or(1, |r| r.generation + 1);
        let rel = format!("{RESOLVED_DIR}/gen-{generation:06}");
        let dir = self.path_of(&rel)?;
        if fs::symlink_metadata(&dir).is_ok() {
            fs::remove_dir_all(&dir).map_err(io_err(format!("cannot remove {}", dir.display())))?;
        }
        fs::create_dir_all(&dir).map_err(io_err(format!("cannot create {}", dir.display())))?;
        let paths = OutputPaths {
            image: dir.join(IMAGE),
            mapfile: dir.join(MAPFILE),
            report: dir.join(REPORT),
            summary: dir.join(SUMMARY),
        };
        let range = opts
            .range
            .clone()
            .or_else(|| self.manifest().medium.lba_range.map(|r| r[0]..r[1]));
        let run_opts = RunOptions {
            range,
            rescue_stats: true,
        };
        let ss = self.sector_size();
        let agree = opts
            .agree_reads
            .unwrap_or(drivesalvage_merge::DEFAULT_AGREE_READS);
        let inputs: Vec<LogState> = self
            .manifest()
            .observations
            .iter()
            .map(|o| LogState {
                path: o.path.clone(),
                records: o.records,
                committed_bytes: o.committed_bytes,
                extra: Map::new(),
            })
            .collect();
        let (result, checker) = {
            let mut src = self.sample_source()?;
            match ss {
                2352 if opts.no_address_check => (
                    run(
                        &mut src,
                        ss,
                        CdCheck::without_address_check(),
                        &run_opts,
                        &paths,
                        agree,
                    ),
                    "cd-edc-ecc-no-address",
                ),
                2352 => (
                    run(&mut src, ss, CdCheck::new(), &run_opts, &paths, agree),
                    "cd-edc-ecc",
                ),
                2048 => (
                    run(&mut src, ss, CookedCheck, &run_opts, &paths, agree),
                    "cooked",
                ),
                DVD_RAW_SECTOR => (
                    run(
                        &mut src,
                        ss,
                        DvdRawCheck::default(),
                        &run_opts,
                        &paths,
                        agree,
                    ),
                    "dvd-ied-edc",
                ),
                _ => (run(&mut src, ss, NoCheck, &run_opts, &paths, agree), "none"),
            }
        };
        let mr = match result {
            Ok(r) => r,
            Err(e) => {
                let _ = fs::remove_dir_all(&dir);
                return Err(e);
            }
        };
        let mut files = Vec::new();
        for (role, name) in [
            ("image", IMAGE),
            ("mapfile", MAPFILE),
            ("report", REPORT),
            ("summary", SUMMARY),
        ] {
            let p = dir.join(name);
            let size = fs::metadata(&p)
                .map_err(io_err(format!("cannot stat {}", p.display())))?
                .len();
            let checksums = checksum::of_file(&p, size, DEFAULT_CHUNK_SIZE)
                .map_err(io_err(format!("cannot read {}", p.display())))?;
            files.push(TrackedFile {
                path: format!("{rel}/{name}"),
                role: role.into(),
                size,
                checksums,
                extra: Map::new(),
            });
        }
        crate::fsutil::sync_dir(&dir);
        let drives = mr.drive_stats();
        let s = &mr.summary;
        let resolved = Resolved {
            path: rel.clone(),
            generation,
            computed: now(),
            checker: checker.into(),
            sector_size: ss as u32,
            first_lba: mr.first_lba,
            end_lba: mr.end_lba,
            summary: json!({
                "sectors": s.sectors,
                "recovered": s.recovered(),
                "verified": s.verified,
                "repaired": s.repaired,
                "searched": s.searched,
                "agreed": s.agreed,
                "best_guess": s.best_guess,
                "no_data": s.no_data,
                "untried": s.untried,
                "samples": s.samples,
                "data_samples": s.data_samples,
                "failed_samples": s.failed_samples,
                "drives": drives,
            }),
            inputs,
            files,
            extra: Map::new(),
        };
        let old = self.manifest_mut().resolved.replace(resolved.clone());
        self.save()?;
        if let Some(old) = old {
            if old.path != rel {
                if let Ok(p) = self.path_of(&old.path) {
                    let _ = fs::remove_dir_all(p);
                }
            }
        }
        self.record_event(
            "merged",
            &json!({
                "generation": generation,
                "path": rel,
                "checker": checker,
                "first_lba": mr.first_lba,
                "end_lba": mr.end_lba,
                "summary": resolved.summary,
            }),
        )?;
        Ok(MergeOutcome {
            drives,
            rescue_curve: mr.rescue_curve(),
            summary: mr.summary,
            resolved,
        })
    }

    /// Whether the resolution was computed from the observations as they are now.
    pub fn resolved_is_current(&self) -> bool {
        let Some(r) = &self.manifest().resolved else {
            return false;
        };
        r.inputs.len() == self.manifest().observations.len()
            && r.inputs
                .iter()
                .zip(&self.manifest().observations)
                .all(|(i, o)| i.path == o.path && i.committed_bytes == o.committed_bytes)
    }
}
