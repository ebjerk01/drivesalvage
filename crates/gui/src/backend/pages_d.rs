// SPDX-License-Identifier: GPL-3.0-or-later
//! What the "Data tapes & archives" page needs of the engine: SCSI tape
//! drives (list, identify, read, tape motion behind its opt-in) and damaged
//! archives (open, extract). Implemented over appcore
//! ([`super::appcore_pages_d`]) and with made-up data
//! ([`super::demo_pages_d`]). Methods block; the page calls them on worker
//! threads.
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use drivesalvage_appcore::archives::{ExtractRequest, Extracted, Opened, Source, What};
use drivesalvage_appcore::datatape::{
    Drive, DriveView, Motion, ReadOptions, ReadOutcome, TapeEvent,
};

pub use super::pages_b::JobEvent;

/// The engine as the "Data tapes & archives" page sees it.
pub trait PagesD: Send + Sync {
    /// The SCSI tape drives (sysfs, nothing is opened; the app's drive
    /// filter applies).
    fn dt_drives(&self) -> Vec<Drive>;
    /// A drive's identity, cartridge and TapeAlert flags (read-only
    /// commands; never log page 2Eh). Refused for a node not in the list.
    fn dt_identify(&self, node: &Path) -> Result<DriveView, String>;
    /// Rewind, load or unload: only with `allowed` (the page's tape-motion
    /// switch, off by default).
    fn dt_motion(&self, node: &Path, m: Motion, allowed: bool) -> Result<String, String>;
    /// Read the tape into a new or empty folder (a logged job; `stop` ends
    /// it after the current command, keeping what was read).
    fn dt_read(
        &self,
        node: &Path,
        o: &ReadOptions,
        stop: &Arc<AtomicBool>,
        ev: &mut dyn FnMut(TapeEvent),
    ) -> Result<ReadOutcome, String>;
    /// Where new tape reads go by default.
    fn dt_parent(&self) -> PathBuf;
    /// Whether a path exists (new folders get free names).
    fn dt_exists(&self, p: &Path) -> bool;

    /// What a path is (reads a few header bytes).
    fn arch_what(&self, p: &Path) -> What;
    /// List an archive's members (nothing is written; `stop` ends the read
    /// early).
    fn arch_open(
        &self,
        src: &Source,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Opened, String>;
    /// Extract members into a new or empty folder (a logged job).
    fn arch_extract(
        &self,
        req: &ExtractRequest,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Extracted, String>;
}
