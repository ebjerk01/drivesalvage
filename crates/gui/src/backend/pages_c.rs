// SPDX-License-Identifier: GPL-3.0-or-later
//! What the pages of wave C need of the engine: Burn, Error correction,
//! Virtual drives, Tape capture, Create image, Settings, About and File
//! backup. Implemented over appcore ([`super::appcore_pages_c`]) and with
//! made-up data ([`super::demo_pages_c`]). Methods block; the pages call
//! them on worker threads. Long jobs report [`JobEvent`]s, as the wave-B
//! pages' jobs do.
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::atomic::AtomicBool;

#[allow(unused_imports)]
pub use super::pages_b::JobEvent;

/// The engine as the wave-C pages see it. Each page keeps its methods in
/// its own section.
pub trait PagesC: Send + Sync {
    // ==== burn (begin) ====
    /// The optical drives that may write (the app's drive filter applies),
    /// or the USB sticks and memory cards that hold no system file system
    /// (sysfs only, nothing is opened).
    fn burn_targets(&self, usb: bool) -> Vec<crate::burn::Target>;
    /// The dry run: the drive is opened read-only (a stick not at all);
    /// nothing is written.
    fn burn_dry_run(
        &self,
        r: &drivesalvage_appcore::burn::Request,
    ) -> Result<drivesalvage_appcore::burn::Plan, String>;
    /// The confirmed write, as a logged job: only with `allowed` (the
    /// Writing setting) and the typed identity; `stop` stops it between
    /// writes.
    #[allow(clippy::too_many_arguments)]
    fn burn_write(
        &self,
        r: &drivesalvage_appcore::burn::Request,
        identity: &str,
        typed: &str,
        allowed: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::burn::Written, String>;
    // ==== burn (end) ====

    // ==== ecc (begin) ====
    /// The error-correction data next to an image (`IMAGE.ecc`), if any.
    fn ecc_find(&self, image: &Path) -> Option<PathBuf>;
    /// Whether a file exists (new files never replace old ones unasked).
    fn ecc_exists(&self, p: &Path) -> bool;
    /// Create, augment, verify or repair (a logged job; `stop` ends it,
    /// no partial file is kept).
    fn ecc_run(
        &self,
        job: &crate::ecc::EccJob,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::ecc::Report, String>;
    // ==== ecc (end) ====

    // ==== vdrives (begin) ====
    /// The vdrive service's drives and data views (the service is not
    /// started for this), and whether it starts at login.
    fn vdrives_status(
        &self,
    ) -> (
        Result<drivesalvage_appcore::vdrives::Status, String>,
        drivesalvage_appcore::vdrives::Unit,
    );
    /// Ask the service to do something; the answer in words.
    fn vdrives_act(&self, a: &crate::vdrives::VdAction) -> Result<String, String>;
    // ==== vdrives (end) ====

    // ==== tape (begin) ====
    /// The camera on the FireWire bus (`dv list`) and, when there is one,
    /// the tape's state line or why the camera does not answer.
    fn tape_camera(
        &self,
    ) -> (
        drivesalvage_appcore::tape::Camera,
        Option<Result<String, String>>,
    );
    /// Press a transport button of the camera at `device` (none: the
    /// simulator or the only camera); the tape's state afterwards.
    fn tape_control(
        &self,
        what: drivesalvage_appcore::tape::Transport,
        device: Option<&str>,
    ) -> Result<String, String>;
    /// The simulated camcorder in use, if any (for a note on the page).
    fn tape_sim(&self) -> Option<String>;
    /// Where new tape projects go by default, and the next free name there.
    fn tape_parent(&self) -> PathBuf;
    fn tape_next_name(&self, parent: &Path) -> String;
    /// Whether ffmpeg is installed (MP4 copies).
    fn tape_ffmpeg(&self) -> bool;
    /// Open a capture project folder.
    fn tape_open(&self, dir: &Path) -> Result<drivesalvage_appcore::tape::Project, String>;
    /// Capture a tape into a new project folder (a logged job; `stop`
    /// ends it and keeps the scenes so far).
    fn tape_capture(
        &self,
        o: &drivesalvage_appcore::tape::CaptureSettings,
        device: Option<&str>,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(crate::tape::TapeEvent),
    ) -> Result<drivesalvage_appcore::tape::Outcome, String>;
    /// Play the damaged stretches of a project again (a logged job).
    fn tape_recover(
        &self,
        dir: &Path,
        passes: u32,
        device: Option<&str>,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(crate::tape::TapeEvent),
    ) -> Result<drivesalvage_appcore::tape::Outcome, String>;
    /// MP4 copies of every scene (a logged job; needs ffmpeg).
    fn tape_convert(
        &self,
        dir: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(crate::tape::TapeEvent),
    ) -> Result<drivesalvage_appcore::tape::Outcome, String>;

    // ==== tape (end) ====

    // ==== create (begin) ====
    /// The layout `master --dry-run` shows (reads the folder, writes
    /// nothing), or why it cannot be made.
    fn create_preview(
        &self,
        o: &drivesalvage_appcore::images::MasterOptions,
    ) -> Result<String, String>;
    /// Master the folder into a new image file (a logged job).
    fn create_run(
        &self,
        o: &drivesalvage_appcore::images::MasterOptions,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::images::Report, String>;
    // ==== create (end) ====

    // ==== settings (begin) ====
    /// The alert settings (appcore `alerts`).
    fn alerts_load(&self) -> Result<drivesalvage_appcore::alerts::Form, String>;
    /// Save one alert setting by its `alert config set` key.
    fn alerts_set(&self, key: &str, value: &str) -> Result<(), String>;
    /// Save a password or token (empty: clear it).
    fn alerts_secret(&self, name: &str, value: &str) -> Result<(), String>;
    /// Send a test alert through every channel that is on: all worked, and
    /// one line per channel.
    fn alerts_test(&self) -> Result<(bool, String), String>;
    /// The background service: (running, switched on).
    fn service_state(&self) -> (bool, bool);
    /// Switch the background service on (archiving into `library`) or off.
    fn service_set(&self, on: bool, library: Option<&Path>, names: bool) -> Result<(), String>;

    // ==== settings (end) ====

    // ==== about (begin) ====
    /// Write the diagnostics bundle into a new folder under `parent`:
    /// the folder and the names of its files.
    fn about_bundle(
        &self,
        parent: &Path,
        stamp: &str,
        version: &str,
        settings: Option<&Path>,
        drives: &[String],
    ) -> Result<(PathBuf, Vec<String>), String>;

    // ==== about (end) ====

    // ==== fbackup (begin) ====
    /// File backup: the saved jobs with their health (reads the job files
    /// and asks systemd about their timers).
    fn fb_jobs(&self) -> Vec<drivesalvage_appcore::filebackup::JobRow>;
    /// A job's snapshots in its repository, newest first, and problems.
    #[allow(clippy::type_complexity)]
    fn fb_snapshots(
        &self,
        repo: &Path,
        job: &str,
    ) -> Result<
        (
            Vec<drivesalvage_appcore::filebackup::SnapshotRow>,
            Vec<String>,
        ),
        String,
    >;
    /// Run a job now (a logged job; `stop` ends it cleanly, no snapshot).
    fn fb_run(
        &self,
        job: &str,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::filebackup::Ran, String>;
    /// Restore a snapshot (all of it, or `paths` inside it) into a new or
    /// empty folder (never overwrites).
    #[allow(clippy::too_many_arguments)]
    fn fb_restore(
        &self,
        repo: &Path,
        snapshot: &str,
        paths: &[String],
        target: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::filebackup::Restored, String>;
    /// Check a repository (quick or full), repairing with `repair`.
    fn fb_check(
        &self,
        repo: &Path,
        full: bool,
        repair: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::filebackup::Verified, String>;
    /// Retention for a job's snapshots; a dry run changes nothing.
    fn fb_prune(
        &self,
        repo: &Path,
        job: &str,
        policy: drivesalvage_appcore::filebackup::Policy,
        dry_run: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::filebackup::Pruned, String>;
    /// Switch a job's schedule (systemd user timer) on or off; the job's
    /// row afterwards.
    fn fb_schedule(
        &self,
        job: &str,
        on: bool,
    ) -> Result<Option<drivesalvage_appcore::filebackup::JobRow>, String>;
    /// Save a new job (and a new repository in an empty folder); its row.
    fn fb_add_job(
        &self,
        n: &drivesalvage_appcore::filebackup::NewJob,
    ) -> Result<drivesalvage_appcore::filebackup::JobRow, String>;
    /// One folder of a snapshot ("" is the top), folders first.
    fn fb_ls(
        &self,
        repo: &Path,
        snapshot: &str,
        path: &str,
    ) -> Result<Vec<drivesalvage_appcore::filebackup::SnapEntry>, String>;
    /// Save an edited job over the saved one; its row.
    fn fb_edit_job(
        &self,
        f: &drivesalvage_appcore::filebackup::JobForm,
    ) -> Result<drivesalvage_appcore::filebackup::JobRow, String>;
    /// Store a job's keep rules (applied after each run); its row.
    fn fb_set_keep(
        &self,
        job: &str,
        keep: Option<drivesalvage_appcore::filebackup::Policy>,
    ) -> Result<drivesalvage_appcore::filebackup::JobRow, String>;
    /// Delete a job and its timer; never its repository.
    fn fb_delete_job(&self, job: &str)
        -> Result<drivesalvage_appcore::filebackup::Deleted, String>;

    // ==== fbackup (end) ====
}
