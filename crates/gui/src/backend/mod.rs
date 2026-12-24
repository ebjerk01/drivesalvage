// SPDX-License-Identifier: GPL-3.0-or-later
//! The thin adapter between the Slint app and the engine. The pages talk to
//! a [`Backend`]: the real one ([`appcore::AppcoreBackend`]) runs jobs
//! through `drivesalvage-appcore`'s Disc backup drive worker (the one the
//! command line's jobs share); the demo one ([`demo::DemoBackend`]) plays made-up drives
//! and discs for screenshots and tests and never opens a device.
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

pub mod appcore;
pub mod demo;
pub mod sysfs;
// The pages beyond Disc backup (Disc library, Audio CD, Drives, Work log).
pub mod appcore_pages;
pub mod demo_audio;
pub mod demo_library;
pub mod demo_pages;
pub mod pages;
// The pages of wave B (Disk rescue, Files, Images, Salvage, Diagnose).
pub mod appcore_pages_b;
pub mod demo_pages_b;
pub mod pages_b;
// The pages of wave C (Burn, Error correction, Virtual drives, Tape
// capture, Create image, Settings, About, File backup).
pub mod appcore_pages_c;
pub mod demo_pages_c;
pub mod pages_c;
// The Data tapes & archives page.
pub mod appcore_pages_d;
pub mod demo_pages_d;
pub mod pages_d;

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::map::{Cell, SectorMap};

/// An optical drive as the kernel lists it (no device I/O).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    pub device: PathBuf,
    pub vendor: String,
    pub model: String,
}

impl DriveInfo {
    /// "ASUS BW-16D1HT".
    pub fn name(&self) -> String {
        let s = format!("{} {}", self.vendor.trim(), self.model.trim());
        let s = s.trim();
        if s.is_empty() {
            "Optical drive".into()
        } else {
            s.to_owned()
        }
    }
}

/// The disc in a drive, as the probe found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscInfo {
    pub device: PathBuf,
    /// Volume label (may be empty).
    pub label: String,
    /// "cd", "dvd" or "bd".
    pub kind: &'static str,
    /// The drive's name for the medium ("DVD-ROM", "CD-R").
    pub profile: String,
    pub blocks: u64,
    /// Bytes per sector of the backup: 2352 for CDs (read raw), else 2048.
    pub sector_size: u32,
    pub sessions: u32,
    /// "finalized", "incomplete" ...
    pub status: String,
}

impl DiscInfo {
    pub fn bytes(&self) -> u64 {
        self.blocks * 2048
    }

    pub fn title(&self) -> String {
        if self.label.is_empty() {
            "Unnamed disc".into()
        } else {
            self.label.clone()
        }
    }
}

/// What to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRequest {
    /// The `.dsr` project inside the job folder.
    pub project: PathBuf,
    pub label: String,
    pub device: PathBuf,
    /// Read the disc (a backup or a retry); false re-exports without a disc.
    pub read: bool,
    pub extract: bool,
    pub passes: u32,
}

/// Progress of a disc read.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Progress {
    pub pass: u32,
    pub passes: u32,
    pub done: u64,
    pub total: u64,
    pub failed: u64,
    pub bytes_per_s: f64,
    pub eta_s: f64,
    /// The LBA being read.
    pub lba: Option<u64>,
}

/// The result of a backup.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// Unreadable sectors.
    pub failed: u64,
    /// Sectors on the disc.
    pub sectors: u64,
    /// Every file intact (or every sector read): safe to eject.
    pub clean: bool,
    pub verdict: String,
    /// Where the image and reports are.
    pub folder: PathBuf,
    pub image: Option<PathBuf>,
    /// The `disc files --json` output.
    pub report: Option<serde_json::Value>,
    /// The final map, from the image's mapfile.
    pub map: Option<SectorMap>,
    pub seconds: f64,
    /// The image's mapfile (for saving damaged files).
    pub map_file: Option<PathBuf>,
    /// `--session-start` of the last session (multi-session CDs) and the
    /// first LBA of a raw image, for reading its files.
    pub session_start: Option<i64>,
    pub raw_first_lba: Option<i64>,
    /// Where the intact files were extracted (`FOLDER/files`), if they were.
    pub extracted: Option<PathBuf>,
}

/// What a running job reports. `Finished` is sent once per job, so its
/// size does not matter.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Event {
    /// A new step started.
    Step(String),
    /// A line for the work log console.
    Log(String),
    Progress(Progress),
    /// A new map of the whole medium.
    MapReset(SectorMap),
    /// Changes to the map.
    Map(Vec<(Range<u64>, Cell)>),
    Finished(Result<Outcome, String>),
}

/// The engine as the pages see it. Methods block; the app calls them on a
/// worker thread.
pub trait Backend:
    pages::Pages + pages_b::PagesB + pages_c::PagesC + pages_d::PagesD + Send + Sync
{
    /// The optical drives (no device I/O).
    fn drives(&self) -> Vec<DriveInfo>;
    /// Ask the drive what disc it holds.
    fn probe(&self, device: &Path) -> Result<DiscInfo, String>;
    /// Run a backup, retry or re-export; ends with [`Event::Finished`].
    fn run(&self, req: &BackupRequest, stop: &Arc<AtomicBool>, emit: &mut dyn FnMut(Event));
    /// Open the tray.
    fn eject(&self, device: &Path) -> Result<String, String>;
}

/// A file-name-safe version of a disc label (for job folder names).
pub fn safe_label(label: &str) -> String {
    let s: String = label
        .chars()
        .take(100)
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "disc".into()
    } else {
        s
    }
}

/// A new job folder `LABEL-YYYYMMDD-HHMMSS` under `base` (appcore's, so
/// the job index and every job agree on names).
pub fn make_job(base: &Path, label: &str) -> Result<PathBuf, String> {
    drivesalvage_appcore::make_job(base, label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_safe_file_names() {
        assert_eq!(safe_label("HOLIDAY 2024/../x"), "HOLIDAY_2024____x");
        assert_eq!(safe_label(""), "disc");
        assert_eq!(safe_label(&"a".repeat(300)).len(), 100);
    }

    #[test]
    fn job_folders_are_new() {
        let base = std::env::temp_dir().join(format!("ds-gui-job-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let a = make_job(&base, "My Disc").unwrap();
        assert!(a.is_dir());
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("My_Disc-"), "{name}");
        assert_eq!(name.len(), "My_Disc-".len() + "YYYYMMDD-HHMMSS".len());
        // Never reuses a folder: a second job in the same second is an error
        // or a new folder, never the old one.
        if let Ok(b) = make_job(&base, "My Disc") {
            assert_ne!(a, b);
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
}
