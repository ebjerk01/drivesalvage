// SPDX-License-Identifier: GPL-3.0-or-later
//! What the pages of wave B need of the engine: Disk rescue, Files, Images,
//! Salvage and Diagnose. Implemented over appcore
//! ([`super::appcore_pages_b`]) and with made-up data
//! ([`super::demo_pages_b`]). Methods block; the pages call them on worker
//! threads.
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use drivesalvage_appcore::diagnose::View as Diagnosis;
use drivesalvage_appcore::diskfiles::{Copied, Pick, Scanned};
use drivesalvage_appcore::disks::{Disk, Level};
use drivesalvage_appcore::images::Opened;
use drivesalvage_appcore::rescue::{self, Outcome, Preflight};
use drivesalvage_appcore::salvage::{self, Salvaged};
use drivesalvage_appcore::sources::{Detected, PoolView, Source, VolumeCopied, ZfsTarget};

use crate::images::{ImageDone, ImageJob};
use crate::map::{Cell, SectorMap};

/// What a running job of these pages reports.
#[derive(Debug, Clone, PartialEq)]
pub enum JobEvent {
    /// A new step, or an event of the engine, for the job's log.
    Step(String),
    /// Fraction done (when known) and a status line.
    Fraction(Option<f64>, String),
    /// A new map of the whole medium.
    MapReset(SectorMap),
    /// Changes to the map.
    Map(Vec<(Range<u64>, Cell)>),
}

/// The engine as the wave-B pages see it.
pub trait PagesB: Send + Sync {
    /// The disks a rescue may read (sysfs, no device I/O; the app's device
    /// filter applies).
    fn rescue_disks(&self) -> Vec<Disk>;
    /// A disk's SMART verdict and its reasons (read-only log commands).
    fn disk_health(&self, node: &Path) -> Result<(Level, String), String>;
    /// The name (file stem) of the rescue map in an earlier rescue's folder.
    fn rescue_map_in(&self, folder: &Path) -> Result<String, String>;
    /// The rescue's safety checks, without reading or writing anything.
    fn rescue_preflight(&self, o: &rescue::Options) -> Result<Preflight, String>;
    /// The rescue, as a logged job; `stop` saves the map (start again to
    /// resume).
    fn rescue_run(
        &self,
        o: &rescue::Options,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Outcome, String>;

    /// What a file is (to choose the entry point) and its mapfile.
    fn files_detect(&self, p: &Path) -> (Detected, Option<PathBuf>);
    /// A ZFS pool from member images at a txg: txgs, datasets, snapshots.
    fn files_pool(&self, members: &[PathBuf], txg: Option<u64>) -> Result<PoolView, String>;
    /// List the files (a logged job).
    fn files_scan(
        &self,
        src: &Source,
        search: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Scanned, String>;
    /// Copy chosen files into a new or empty folder (a logged job).
    #[allow(clippy::too_many_arguments)]
    fn files_copy(
        &self,
        src: &Source,
        scanned: &Scanned,
        picks: &[Pick],
        deleted: bool,
        out: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Copied, String>;
    /// Copy a ZFS volume (zvol) out as a disk image into a new or empty
    /// folder (a logged job).
    fn files_copy_volume(
        &self,
        t: &ZfsTarget,
        out: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<VolumeCopied, String>;
    /// A PNG preview of the photo at tree node `node` (intact photos of a
    /// disk image only).
    fn files_preview(
        &self,
        src: &Source,
        scanned: &Scanned,
        node: usize,
    ) -> Result<Vec<u8>, String>;

    /// Open a disc image: layout, map, file report.
    fn image_open(&self, p: &Path) -> Result<Opened, String>;
    /// Extract, convert, verify, hash, check against a DAT or import a
    /// dump.
    fn image_job(
        &self,
        job: &ImageJob,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<ImageDone, String>;

    /// Whether PhotoRec (testdisk) is installed.
    fn photorec(&self) -> bool;
    /// Partial-file salvage (a logged job; `stop` keeps what was saved).
    fn salvage_run(
        &self,
        o: &salvage::Options,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Salvaged, String>;

    /// Diagnose a drive or disk (read-only commands).
    fn diagnose(&self, device: &Path) -> Result<Diagnosis, String>;
    /// Diagnose from saved identify / log / smartctl reports.
    fn diagnose_files(&self, paths: &[PathBuf]) -> Result<Diagnosis, String>;
}
