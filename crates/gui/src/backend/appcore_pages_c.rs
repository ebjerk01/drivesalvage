// SPDX-License-Identifier: GPL-3.0-or-later
//! The wave-C pages' backend over appcore (the real one): Burn, Error
//! correction, Virtual drives, Tape capture, Create image, Settings, About
//! and File backup. Devices are limited by the app's drive filter, as on
//! the other pages.
//!
//! Provenance: original code over appcore's public API.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::atomic::AtomicBool;

#[allow(unused_imports)]
use super::appcore::AppcoreBackend;
#[allow(unused_imports)]
use super::appcore_pages_b::feed;
#[allow(unused_imports)]
use super::pages_c::{JobEvent, PagesC};

impl PagesC for AppcoreBackend {
    // ==== burn (begin) ====
    fn burn_targets(&self, usb: bool) -> Vec<crate::burn::Target> {
        burn_targets_of(self, usb)
    }

    fn burn_dry_run(
        &self,
        r: &drivesalvage_appcore::burn::Request,
    ) -> Result<drivesalvage_appcore::burn::Plan, String> {
        burn_allowed(self, r)?;
        drivesalvage_appcore::burn::dry_run(r)
    }

    fn burn_write(
        &self,
        r: &drivesalvage_appcore::burn::Request,
        identity: &str,
        typed: &str,
        allowed: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::burn::Written, String> {
        burn_allowed(self, r)?;
        let mut f = feed(ev);
        drivesalvage_appcore::burn::write(r, identity, typed, allowed, stop, &mut f)
    }
    // ==== burn (end) ====

    // ==== ecc (begin) ====
    fn ecc_find(&self, image: &Path) -> Option<PathBuf> {
        drivesalvage_appcore::ecc::find_ecc(image)
    }

    fn ecc_exists(&self, p: &Path) -> bool {
        p.exists()
    }

    fn ecc_run(
        &self,
        job: &crate::ecc::EccJob,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::ecc::Report, String> {
        ecc_job(job, stop, ev)
    }
    // ==== ecc (end) ====

    // ==== vdrives (begin) ====
    fn vdrives_status(
        &self,
    ) -> (
        Result<drivesalvage_appcore::vdrives::Status, String>,
        drivesalvage_appcore::vdrives::Unit,
    ) {
        use drivesalvage_appcore::vdrives;
        (vdrives::status(), vdrives::unit_status())
    }

    fn vdrives_act(&self, a: &crate::vdrives::VdAction) -> Result<String, String> {
        vdrive_act(a)
    }
    // ==== vdrives (end) ====

    // ==== tape (begin) ====
    fn tape_camera(
        &self,
    ) -> (
        drivesalvage_appcore::tape::Camera,
        Option<Result<String, String>>,
    ) {
        use drivesalvage_appcore::tape::{self, Camera};
        let src = tape::Source::from_env();
        let c = tape::list(&src);
        let status = match &c {
            Camera::Found(f) => {
                let mut s = src.clone();
                if s.sim.is_none() {
                    s.device = Some(f.path.clone());
                }
                Some(
                    tape::status(&s)
                        .map(|t| tape::status_line(&t))
                        .map_err(|e| drivesalvage_appcore::human::error(&e)),
                )
            }
            _ => None,
        };
        (c, status)
    }

    fn tape_control(
        &self,
        what: drivesalvage_appcore::tape::Transport,
        device: Option<&str>,
    ) -> Result<String, String> {
        drivesalvage_appcore::tape::control(what, &tape_source(device))
    }

    fn tape_sim(&self) -> Option<String> {
        drivesalvage_appcore::tape::sim_preset()
    }

    fn tape_parent(&self) -> PathBuf {
        drivesalvage_appcore::tape::default_parent()
    }

    fn tape_next_name(&self, parent: &Path) -> String {
        drivesalvage_appcore::tape::next_name(parent)
    }

    fn tape_ffmpeg(&self) -> bool {
        drivesalvage_appcore::tape::ffmpeg_installed()
    }

    fn tape_open(&self, dir: &Path) -> Result<drivesalvage_appcore::tape::Project, String> {
        drivesalvage_appcore::tape::open_project(dir)
    }

    fn tape_capture(
        &self,
        o: &drivesalvage_appcore::tape::CaptureSettings,
        device: Option<&str>,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(crate::tape::TapeEvent),
    ) -> Result<drivesalvage_appcore::tape::Outcome, String> {
        let ev = std::cell::RefCell::new(ev);
        drivesalvage_appcore::tape::run_capture(
            o,
            &tape_source(device),
            stop,
            &mut |u| tape_update(&mut *ev.borrow_mut(), u),
            &mut |l| (*ev.borrow_mut())(crate::tape::TapeEvent::Live(l)),
        )
    }

    fn tape_recover(
        &self,
        dir: &Path,
        passes: u32,
        device: Option<&str>,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(crate::tape::TapeEvent),
    ) -> Result<drivesalvage_appcore::tape::Outcome, String> {
        let ev = std::cell::RefCell::new(ev);
        drivesalvage_appcore::tape::run_recover(
            dir,
            passes,
            &tape_source(device),
            stop,
            &mut |u| tape_update(&mut *ev.borrow_mut(), u),
            &mut |l| (*ev.borrow_mut())(crate::tape::TapeEvent::Live(l)),
        )
    }

    fn tape_convert(
        &self,
        dir: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(crate::tape::TapeEvent),
    ) -> Result<drivesalvage_appcore::tape::Outcome, String> {
        let ev = std::cell::RefCell::new(ev);
        drivesalvage_appcore::tape::run_convert(
            dir,
            stop,
            &mut |u| tape_update(&mut *ev.borrow_mut(), u),
            &mut |l| (*ev.borrow_mut())(crate::tape::TapeEvent::Live(l)),
        )
    }

    // ==== tape (end) ====

    // ==== create (begin) ====
    fn create_preview(
        &self,
        o: &drivesalvage_appcore::images::MasterOptions,
    ) -> Result<String, String> {
        drivesalvage_appcore::images::master_preview(o)
    }

    fn create_run(
        &self,
        o: &drivesalvage_appcore::images::MasterOptions,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::images::Report, String> {
        if o.output.exists() {
            return Err(format!(
                "{} exists already: choose another name",
                o.output.display()
            ));
        }
        let mut f = feed(ev);
        drivesalvage_appcore::images::master(o, stop, &mut f)
    }
    // ==== create (end) ====

    // ==== settings (begin) ====
    fn alerts_load(&self) -> Result<drivesalvage_appcore::alerts::Form, String> {
        drivesalvage_appcore::alerts::load(&drivesalvage_appcore::alerts::dir())
    }

    fn alerts_set(&self, key: &str, value: &str) -> Result<(), String> {
        drivesalvage_appcore::alerts::set(&drivesalvage_appcore::alerts::dir(), key, value)
    }

    fn alerts_secret(&self, name: &str, value: &str) -> Result<(), String> {
        drivesalvage_appcore::alerts::set_secret(&drivesalvage_appcore::alerts::dir(), name, value)
    }

    fn alerts_test(&self) -> Result<(bool, String), String> {
        let out = drivesalvage_appcore::alerts::test(&drivesalvage_appcore::alerts::dir())?;
        Ok(drivesalvage_appcore::alerts::test_summary(&out))
    }

    fn service_state(&self) -> (bool, bool) {
        use drivesalvage_appcore::service_client as sc;
        (sc::running(), sc::background_on())
    }

    fn service_set(&self, on: bool, library: Option<&Path>, names: bool) -> Result<(), String> {
        drivesalvage_appcore::service_client::set_background(on, library, names)
    }

    // ==== settings (end) ====

    // ==== about (begin) ====
    fn about_bundle(
        &self,
        parent: &Path,
        stamp: &str,
        version: &str,
        settings: Option<&Path>,
        drives: &[String],
    ) -> Result<(PathBuf, Vec<String>), String> {
        use drivesalvage_appcore::diagnostics as d;
        let settings = settings
            .map(Path::to_owned)
            .unwrap_or_else(crate::settings::path);
        let files = d::collect(
            version,
            &settings,
            &drivesalvage_appcore::alerts::dir(),
            &drivesalvage_appcore::worklog::index_path(),
            drives,
        );
        let names = files.iter().map(|(n, _)| n.clone()).collect();
        d::write(parent, stamp, &files).map(|dir| (dir, names))
    }

    // ==== about (end) ====

    // ==== fbackup (begin) ====
    fn fb_jobs(&self) -> Vec<fb::JobRow> {
        fb::rows()
    }

    fn fb_snapshots(
        &self,
        repo: &Path,
        job: &str,
    ) -> Result<(Vec<fb::SnapshotRow>, Vec<String>), String> {
        fb::snapshots(repo, Some(job))
    }

    fn fb_run(
        &self,
        job: &str,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<fb::Ran, String> {
        fb::run_now(job, stop, &mut feed(ev))
    }

    fn fb_restore(
        &self,
        repo: &Path,
        snapshot: &str,
        paths: &[String],
        target: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<fb::Restored, String> {
        fb::restore(repo, snapshot, paths, target, stop, &mut feed(ev))
    }

    fn fb_check(
        &self,
        repo: &Path,
        full: bool,
        repair: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<fb::Verified, String> {
        fb::check(repo, full, repair, stop, &mut feed(ev))
    }

    fn fb_prune(
        &self,
        repo: &Path,
        job: &str,
        policy: fb::Policy,
        dry_run: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<fb::Pruned, String> {
        fb::prune(repo, Some(job), policy, dry_run, stop, &mut feed(ev))
    }

    fn fb_schedule(&self, job: &str, on: bool) -> Result<Option<fb::JobRow>, String> {
        fb::switch_schedule(job, on)?;
        Ok(fb::rows().into_iter().find(|r| r.name == job))
    }

    fn fb_add_job(&self, n: &fb::NewJob) -> Result<fb::JobRow, String> {
        fb::add_job(n)?;
        fb::rows()
            .into_iter()
            .find(|r| r.name == n.name.trim())
            .ok_or_else(|| format!("The job '{}' was saved but cannot be read back", n.name))
    }

    fn fb_ls(&self, repo: &Path, snapshot: &str, path: &str) -> Result<Vec<fb::SnapEntry>, String> {
        fb::snapshot_ls(repo, snapshot, path)
    }

    fn fb_edit_job(&self, f: &fb::JobForm) -> Result<fb::JobRow, String> {
        fb::save_job_form(f)?;
        fb_row(&f.name)
    }

    fn fb_set_keep(&self, job: &str, keep: Option<fb::Policy>) -> Result<fb::JobRow, String> {
        fb::set_keep(job, keep)?;
        fb_row(job)
    }

    fn fb_delete_job(&self, job: &str) -> Result<fb::Deleted, String> {
        fb::delete_job(job)
    }

    // ==== fbackup (end) ====
}

// Helpers of the pages' sections (free functions, demo data).

// ==== burn helpers (begin) ====
/// The drives and sticks the Burn page may use: the app's drive list (the
/// vendor/device filter applies) or the filtered disks that are removable
/// or on USB and hold no system file system.
fn burn_targets_of(b: &AppcoreBackend, usb: bool) -> Vec<crate::burn::Target> {
    use super::pages_b::PagesB;
    use drivesalvage_appcore::disks::Bus;
    if usb {
        b.rescue_disks()
            .into_iter()
            .filter(|d| (d.removable || d.bus == Bus::Usb) && !d.system)
            .map(|d| crate::burn::Target {
                title: d.title(),
                node: d.node,
                db_offset: None,
            })
            .collect()
    } else {
        super::Backend::drives(b)
            .into_iter()
            .map(|d| crate::burn::Target {
                title: format!("{} ({})", d.name(), d.device.display()),
                db_offset: drivesalvage_appcore::burn::db_write_offset(&d.vendor, &d.model),
                node: d.device,
            })
            .collect()
    }
}

/// A dry run or write only to a drive or stick of the page's list.
fn burn_allowed(b: &AppcoreBackend, r: &drivesalvage_appcore::burn::Request) -> Result<(), String> {
    use drivesalvage_appcore::burn::Request;
    let (usb, node) = match r {
        Request::Disc { device, .. } => (false, device),
        Request::Usb { target, .. } => (true, target),
    };
    if burn_targets_of(b, usb).iter().any(|t| &t.node == node) {
        Ok(())
    } else {
        Err(format!(
            "{} is not an allowed {}",
            node.display(),
            if usb { "USB stick" } else { "optical drive" }
        ))
    }
}
// ==== burn helpers (end) ====

// ==== ecc helpers (begin) ====

/// An ECC job over appcore. Every file is checked first: the page only
/// reads images (a device is refused) and writes new files.
fn ecc_job(
    job: &crate::ecc::EccJob,
    stop: &AtomicBool,
    ev: &mut dyn FnMut(JobEvent),
) -> Result<drivesalvage_appcore::ecc::Report, String> {
    use crate::ecc::EccJob;
    use drivesalvage_appcore::ecc;
    fn file_only(p: &Path) -> Result<(), String> {
        use std::os::unix::fs::FileTypeExt;
        match std::fs::metadata(p) {
            Ok(m) if m.file_type().is_block_device() || m.file_type().is_char_device() => {
                Err(format!(
                    "{} is a device: back it up into an image first",
                    p.display()
                ))
            }
            _ => Ok(()),
        }
    }
    let mut up = feed(ev);
    match job {
        EccJob::Create {
            image,
            out,
            redundancy,
            force,
        } => {
            file_only(image)?;
            ecc::create(image, out, redundancy, *force, stop, &mut up)
        }
        EccJob::Augment { image, out, medium } => {
            file_only(image)?;
            ecc::augment(image, out, medium, stop, &mut up)
        }
        EccJob::Verify { image, ecc: e, map } => {
            file_only(image)?;
            ecc::verify(image, e.as_deref(), map.as_deref(), stop, &mut up)
        }
        EccJob::Repair {
            image,
            ecc: e,
            map,
            out,
        } => {
            file_only(image)?;
            if out == image {
                return Err("The repaired copy needs a new name".into());
            }
            ecc::repair(image, e.as_deref(), map.as_deref(), out, stop, &mut up)
        }
        EccJob::Project { project, ecc: e } => {
            ecc::repair_project(project, e.as_deref(), stop, &mut up)
        }
    }
}
// ==== ecc helpers (end) ====

// ==== vdrives helpers (begin) ====

/// A Virtual drives action over appcore (the vdrive commands).
fn vdrive_act(a: &crate::vdrives::VdAction) -> Result<String, String> {
    use crate::vdrives::VdAction;
    use drivesalvage_appcore::vdrives;
    match a {
        VdAction::Mount(s) => vdrives::mount(s),
        VdAction::DataMount(s) => vdrives::data_mount(s, None).map(|m| data_words(&m)),
        VdAction::Load(n, s) => vdrives::load(*n, s.as_ref()),
        VdAction::Eject(n) => vdrives::eject(*n),
        VdAction::Unmount(n) => vdrives::unmount(*n),
        VdAction::DataUnmount(n) => vdrives::data_unmount(*n),
        VdAction::DaemonStart => vdrives::daemon_start(),
        VdAction::DaemonStop => vdrives::daemon_stop(),
        VdAction::SetUnit(on) => vdrives::set_unit(*on).map(|_| {
            if *on {
                "Virtual drives now start at login".to_owned()
            } else {
                "Virtual drives no longer start at login".to_owned()
            }
        }),
    }
}

/// A data mount's outcome in words.
pub(crate) fn data_words(m: &drivesalvage_appcore::vdrives::DataMounted) -> String {
    match (&m.refused, m.mounted_at.first()) {
        (Some(why), _) => format!("The data track is the file {}. {why}", m.file),
        (None, Some(at)) => format!("The files are at {at} (read-only)"),
        (None, None) => format!("The data track is the file {}", m.file),
    }
}
// ==== vdrives helpers (end) ====

// ==== tape helpers (begin) ====

/// The camera the `dv` commands use: the simulator from the environment,
/// else the camera at `device` (or the only one).
fn tape_source(device: Option<&str>) -> drivesalvage_appcore::tape::Source {
    let mut s = drivesalvage_appcore::tape::Source::from_env();
    if s.sim.is_none() {
        s.device = device.map(str::to_owned);
    }
    s
}

/// A step of a tape job's work log as a page event.
fn tape_update(ev: &mut dyn FnMut(crate::tape::TapeEvent), u: drivesalvage_appcore::Update) {
    if let drivesalvage_appcore::Update::Step(s) = u {
        ev(crate::tape::TapeEvent::Step(s));
    }
}

// ==== tape helpers (end) ====

// ==== create helpers (begin) ====

// ==== create helpers (end) ====

// ==== settings helpers (begin) ====

// ==== settings helpers (end) ====

// ==== about helpers (begin) ====

// ==== about helpers (end) ====

// ==== fbackup helpers (begin) ====
use drivesalvage_appcore::filebackup as fb;

// ==== fbackup helpers (end) ====

/// A job's row after a change.
fn fb_row(job: &str) -> Result<fb::JobRow, String> {
    fb::rows()
        .into_iter()
        .find(|r| r.name == job)
        .ok_or_else(|| format!("The job '{job}' was saved but cannot be read back"))
}
