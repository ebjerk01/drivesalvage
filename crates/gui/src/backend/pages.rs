// SPDX-License-Identifier: GPL-3.0-or-later
//! What the pages beyond Disc backup need of the engine (Disc library,
//! Audio CD, Drives, Work log). Implemented over appcore
//! ([`super::appcore_pages`]) and with made-up data ([`super::demo_pages`]).
//! Methods block; the pages call them on worker threads.
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::atomic::AtomicBool;

use drivesalvage::archive::BatchEvent;
use drivesalvage_appcore::audio::{Disc, RipOptions, Ripped};
use drivesalvage_appcore::audio_names::Found;
use drivesalvage_appcore::library::{BatchOptions, ReportView};
use drivesalvage_appcore::library_check::Choice;
use drivesalvage_appcore::service_client::Status;
use drivesalvage_appcore::worklog::{JobEntry, LogLine};
use drivesalvage_appcore::Update;

/// The engine as the pages beyond Disc backup see it.
pub trait Pages: Send + Sync {
    /// The app's job index, newest first (a missing index is empty).
    fn job_index(&self) -> Result<Vec<JobEntry>, String>;
    /// A job folder's work log.
    fn job_log(&self, folder: &Path) -> Result<Vec<LogLine>, String>;

    /// Every optical drive and disk (sysfs, no device I/O).
    fn devices(&self) -> Vec<crate::drives::Device>;
    /// What a device says about itself (read-only identify and log
    /// commands), its database entry and its connection.
    fn device_details(&self, d: &crate::drives::Device) -> Result<crate::drives::Details, String>;

    /// The audio CD in an optical drive: TOC, CD-TEXT, the drive database's
    /// read offset (read-only commands).
    fn audio_info(&self, device: &Path) -> Result<Disc, String>;
    /// Album and track names from MusicBrainz (online: sends the disc ID
    /// and track offsets). Only called when the user asks; `release`
    /// chooses one of several matches (its number, from 1).
    fn audio_names(&self, device: &Path, release: Option<&str>) -> Result<Found, String>;
    /// A secure rip, as a job with a work log; `stop` ends it (nothing is
    /// kept).
    fn audio_rip(
        &self,
        o: &RipOptions,
        disc: &Disc,
        stop: &AtomicBool,
        update: &mut dyn FnMut(Update),
    ) -> Result<Ripped, String>;
    /// Check a finished rip's files against its report: (all good, text).
    fn audio_verify(&self, report: &Path, accuraterip: bool) -> Result<(bool, String), String>;

    /// A disc library: its catalogue, last checks, batch reports and
    /// presets (a new, empty folder is an empty library).
    fn library_open(&self, root: &Path) -> Result<crate::library::LibraryData, String>;
    /// One batch report of the library.
    fn library_report(&self, root: &Path, id: &str) -> Result<ReportView, String>;
    /// A batch on the options' drives until `stop`, its limits or the end;
    /// `map` gets the live sector map of a one-drive batch, `events` its
    /// events. Returns why it ended.
    fn library_batch(
        &self,
        o: &BatchOptions,
        stop: &AtomicBool,
        map: &mut dyn FnMut(super::pages_b::JobEvent),
        events: &mut dyn FnMut(Option<usize>, &BatchEvent),
    ) -> Result<String, String>;
    /// Save the batch settings as a preset of the library (`replace` one of
    /// that name); its name.
    fn library_save_preset(
        &self,
        o: &BatchOptions,
        name: &str,
        replace: bool,
    ) -> Result<String, String>;
    /// Delete a preset of the library; its name.
    fn library_delete_preset(&self, root: &Path, name: &str) -> Result<String, String>;
    /// A disc's title and notes (empty clears them); its new entry.
    fn library_save_note(
        &self,
        root: &Path,
        id: &str,
        title: &str,
        notes: &str,
    ) -> Result<drivesalvage_archive::Entry, String>;
    /// The offline HTML catalogue into a new or empty folder; a verdict.
    fn library_export(&self, root: &Path, dir: &Path) -> Result<String, String>;
    /// Rebuild the catalogue from the disc folders; a verdict.
    fn library_rebuild(&self, root: &Path, stop: &AtomicBool) -> Result<String, String>;
    /// Hand a batch to the background service; a verdict.
    fn service_start(&self, o: &BatchOptions) -> Result<String, String>;
    /// Pause intake, stop the batch or a drive, eject a drive; a verdict.
    fn service_control(&self, c: &crate::library::ServiceCtl) -> Result<String, String>;
    /// The library check (bit rot): (all good, verdict, details).
    fn library_check(
        &self,
        root: &Path,
        choice: Choice,
        stop: &AtomicBool,
        update: &mut dyn FnMut(Update),
    ) -> Result<(bool, String, String), String>;
    /// The background service's status; `None` when it does not run.
    fn service_status(&self) -> Option<Result<Status, String>>;
    /// A catalogue thumbnail (PNG) of the library at `root`: `image` is
    /// relative to its `catalogue` folder.
    fn library_thumb(&self, root: &Path, image: &str) -> Result<Vec<u8>, String>;
    /// Whether the weekly library check (a systemd user timer) is on.
    fn library_check_timer(&self, root: &Path) -> bool;
    /// Switch the weekly library check on or off.
    fn set_library_check_timer(&self, root: &Path, on: bool) -> Result<(), String>;
    /// A salvage preview (PNG) the salvage wrote at `path`.
    fn salvage_preview(&self, path: &Path) -> Result<Vec<u8>, String>;
}

/// The job index text at `path`: missing is empty, unreadable an error.
pub fn read_index(path: &Path) -> Result<Vec<JobEntry>, String> {
    match std::fs::read(path) {
        Ok(b) => Ok(drivesalvage_appcore::worklog::parse_index(
            &String::from_utf8_lossy(&b),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("Cannot read the job index {}: {e}", path.display())),
    }
}

/// A job folder's work log: a missing log is empty, unreadable an error.
pub fn read_worklog(folder: &Path) -> Result<Vec<LogLine>, String> {
    let p = folder.join("worklog.jsonl");
    match std::fs::read(&p) {
        Ok(b) => Ok(drivesalvage_appcore::worklog::parse_worklog(
            &String::from_utf8_lossy(&b),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if folder.is_dir() {
                Ok(Vec::new())
            } else {
                Err(format!("The job folder {} is gone", folder.display()))
            }
        }
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_files_are_empty_or_explained() {
        let dir = std::env::temp_dir().join(format!("ds-gui-pages-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_index(&dir.join("none.jsonl")).unwrap().is_empty());
        assert!(read_worklog(&dir).unwrap().is_empty());
        assert!(read_worklog(&dir.join("gone"))
            .unwrap_err()
            .contains("gone"));
        // A folder where a file is expected is an error, not a panic.
        assert!(read_index(&dir).is_err());
        std::fs::write(dir.join("worklog.jsonl"), b"\xff\xfe not json\n{}\n").unwrap();
        let _ = read_worklog(&dir).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
