// SPDX-License-Identifier: GPL-3.0-or-later
//! Screenshot states of the wave-C pages (Burn, Error correction, Virtual
//! drives, Tape capture, Create image, Settings, About, File backup;
//! `--screenshot`), filled synchronously with the demo data: nothing is
//! opened, burned, read or written. Each page keeps its states in its own
//! section; `crate::shots::STATES` lists them.
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use slint::ComponentHandle;

use crate::app::App;
use crate::ui::{AppState, AppWindow};

/// Show page `id` over the idle Disc backup state.
#[allow(dead_code)]
fn page(app: &App, ui: &AppWindow, id: &str) {
    crate::shots::idle(app, ui);
    ui.global::<AppState>().set_page(id.into());
}

/// The time on log lines.
#[allow(dead_code)]
const T: &str = "10:15:02";

// ==== burn (begin) ====

// ---- Burn ----------------------------------------------------------------

/// The demo recorders listed and an image chosen; Writing as given.
fn burn_setup(app: &App, usb: bool, source: &str, allowed: bool) {
    app.settings.borrow_mut().allow_writing = allowed;
    let mut st = app.pages.burn.state.borrow_mut();
    st.loaded = true;
    st.set_usb(usb);
    st.set_targets(usb, crate::backend::demo_pages_c::demo_burn_targets(usb));
    st.set_source(std::path::PathBuf::from(source), false);
}

/// The dry run of the current choice (demo plan).
fn burn_checked(app: &App) {
    let mut st = app.pages.burn.state.borrow_mut();
    if let Some(r) = st.start_check() {
        let p = crate::backend::demo_pages_c::demo_burn_plan(&r);
        st.checked(r, Ok(p));
    }
}

/// A write under way (Writing on, identity typed).
fn burn_writing(app: &App) {
    burn_setup(app, false, "/home/user/Images/holiday-2025.iso", true);
    burn_checked(app);
    let mut st = app.pages.burn.state.borrow_mut();
    let id = st.identity().unwrap_or_default().to_owned();
    st.set_typed(&id);
    st.allowed = true;
    if st.start_write(T).is_some() {
        st.event(
            T,
            crate::backend::pages_c::JobEvent::Step("Calibrating the laser power".into()),
        );
        st.event(
            T,
            crate::backend::pages_c::JobEvent::Fraction(
                Some(0.42),
                "Writing: 512 of 1210 MB at 8x".into(),
            ),
        );
    }
}

pub fn burn_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "burn");
    burn_setup(app, false, "/home/user/Images/holiday-2025.iso", false);
    super::burn::render(app);
}

/// The dry run done, Writing off: only the plan is shown.
pub fn burn_plan(app: &App, ui: &AppWindow) {
    page(app, ui, "burn");
    burn_setup(app, false, "/home/user/Images/holiday-2025.iso", false);
    burn_checked(app);
    super::burn::render(app);
}

/// Writing on: the identity to type.
pub fn burn_confirm(app: &App, ui: &AppWindow) {
    page(app, ui, "burn");
    burn_setup(app, false, "/home/user/Images/holiday-2025.iso", true);
    burn_checked(app);
    app.pages.burn.state.borrow_mut().set_typed("VR1");
    super::burn::render(app);
}

/// An audio CD (CUE/BIN) with the drive database's write offset.
pub fn burn_audio(app: &App, ui: &AppWindow) {
    page(app, ui, "burn");
    burn_setup(app, false, "/home/user/Music/live-2024.cue", true);
    app.pages
        .burn
        .state
        .borrow_mut()
        .set_offset(crate::burn::Offset::Database);
    burn_checked(app);
    super::burn::render(app);
}

/// A USB stick.
pub fn burn_usb(app: &App, ui: &AppWindow) {
    page(app, ui, "burn");
    burn_setup(app, true, "/home/user/Images/rescue-live.iso", true);
    burn_checked(app);
    super::burn::render(app);
}

pub fn burn_working(app: &App, ui: &AppWindow) {
    page(app, ui, "burn");
    burn_writing(app);
    super::burn::render(app);
}

/// The read-back does not match.
pub fn burn_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "burn");
    burn_writing(app);
    {
        let mut st = app.pages.burn.state.borrow_mut();
        st.event(
            T,
            crate::backend::pages_c::JobEvent::Step("Closing the disc".into()),
        );
        st.event(
            T,
            crate::backend::pages_c::JobEvent::Fraction(
                Some(0.9),
                "Reading back: 1101 of 1210 MB".into(),
            ),
        );
        st.finish(T, Ok(crate::backend::demo_pages_c::demo_burn_mismatch()));
    }
    super::burn::render(app);
}

/// The drive refused the disc (needs erasing).
pub fn burn_error(app: &App, ui: &AppWindow) {
    page(app, ui, "burn");
    burn_writing(app);
    app.pages.burn.state.borrow_mut().finish(
        T,
        Err("The drive stopped the write: the disc is write-protected or not blank (sense 05/27/00)".into()),
    );
    super::burn::render(app);
}
// ==== burn (end) ====

// ==== ecc (begin) ====

/// The holiday disc's image with its `.ecc` file, the map of its backup.
fn ecc_setup(app: &App, action: crate::ecc::Action) {
    use crate::backend::demo_pages_c::DEMO_ECC_IMAGE;
    let img = std::path::PathBuf::from(DEMO_ECC_IMAGE);
    let mut st = app.pages.ecc.state.borrow_mut();
    *st = crate::ecc::Ecc::new("normal");
    st.set_image(
        img.clone(),
        Some(drivesalvage_appcore::ecc::default_ecc_path(&img)),
    );
    st.set_map(Some(img.with_extension("map")));
    if let Some(i) = crate::ecc::Action::ALL.iter().position(|a| *a == action) {
        st.set_action(i);
    }
}

/// Run the chosen action up to `until` (none: to its end).
fn ecc_play(app: &App, until: Option<f64>) {
    use crate::backend::demo_pages_c::{demo_ecc_events, demo_ecc_report};
    let mut st = app.pages.ecc.state.borrow_mut();
    let Some(job) = st.job(&|_| false, true) else {
        return;
    };
    let job = st.start(job, T);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let _ = demo_ecc_events(
        &job,
        until.unwrap_or(1.0),
        std::time::Duration::ZERO,
        &stop,
        &mut |e| st.event(T, e),
    );
    if until.is_none() {
        st.finish(T, demo_ecc_report(&job));
    }
}

pub fn ecc_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "ecc");
    ecc_setup(app, crate::ecc::Action::Verify);
    super::ecc::render(app);
}

pub fn ecc_working(app: &App, ui: &AppWindow) {
    page(app, ui, "ecc");
    ecc_setup(app, crate::ecc::Action::Create);
    ecc_play(app, Some(0.45));
    super::ecc::render(app);
}

pub fn ecc_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "ecc");
    ecc_setup(app, crate::ecc::Action::Verify);
    ecc_play(app, None);
    super::ecc::render(app);
}

pub fn ecc_repaired(app: &App, ui: &AppWindow) {
    page(app, ui, "ecc");
    ecc_setup(app, crate::ecc::Action::Repair);
    ecc_play(app, None);
    super::ecc::render(app);
}

pub fn ecc_error(app: &App, ui: &AppWindow) {
    page(app, ui, "ecc");
    ecc_setup(app, crate::ecc::Action::Verify);
    {
        let mut st = app.pages.ecc.state.borrow_mut();
        st.set_ecc(None);
        if let Some(job) = st.job(&|_| false, false) {
            st.start(job, T);
            st.finish(
                T,
                Err("No error-correction data: the image has none built in and no .ecc file was chosen. Choose the image's .ecc file, or protect the image first.".into()),
            );
        }
    }
    super::ecc::render(app);
}
// ==== ecc (end) ====

// ==== vdrives (begin) ====

fn vdrives_setup(app: &App, status: drivesalvage_appcore::vdrives::Status) {
    use crate::backend::demo_pages_c::demo_unit;
    let mut st = app.pages.vdrives.state.borrow_mut();
    st.set_status(Ok(status), demo_unit());
    st.set_image("/home/user/Images/holiday.iso".into());
}

pub fn vdrives_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "vdrives");
    vdrives_setup(app, crate::backend::demo_pages_c::demo_vdrives());
    super::vdrives::render(app);
}

pub fn vdrives_working(app: &App, ui: &AppWindow) {
    page(app, ui, "vdrives");
    vdrives_setup(app, crate::backend::demo_pages_c::demo_vdrives());
    let _ = app.pages.vdrives.state.borrow_mut().add(false);
    super::vdrives::render(app);
}

pub fn vdrives_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "vdrives");
    vdrives_setup(app, crate::backend::demo_pages_c::demo_vdrives_broken());
    app.pages.vdrives.state.borrow_mut().drive = 2;
    super::vdrives::render(app);
}

pub fn vdrives_error(app: &App, ui: &AppWindow) {
    page(app, ui, "vdrives");
    vdrives_setup(app, drivesalvage_appcore::vdrives::Status::default());
    {
        let mut st = app.pages.vdrives.state.borrow_mut();
        st.set_image("/home/user/Images/broken.iso".into());
        if st.add(false).is_some() {
            let r = crate::backend::demo_pages_c::demo_vdrive_act(
                &crate::vdrives::VdAction::Mount(drivesalvage_appcore::vdrives::Source::for_app(
                    "/home/user/Images/broken.iso".into(),
                    false,
                    None,
                )),
            );
            st.done(r);
        }
    }
    super::vdrives::render(app);
}
// ==== vdrives (end) ====

// ==== tape (begin) ====

/// The demo camcorder found, its tape stopped.
fn tape_camera(app: &App) {
    use crate::backend::demo_pages_c::demo_tape_camera;
    app.pages.tape.state.borrow_mut().set_camera(
        demo_tape_camera(),
        Some(Ok("Cassette inserted · stopped · 00:00:00:00".into())),
    );
    app.pages.tape.state.borrow_mut().ffmpeg = Some(true);
}

/// A capture played up to `until` of the tape.
fn tape_capture(app: &App, until: f64) {
    let mut st = app.pages.tape.state.borrow_mut();
    if st.start_capture().is_none() {
        return;
    }
    st.event(T, crate::tape::TapeEvent::Step("Capture the tape".into()));
    crate::backend::demo_pages_c::demo_tape_events(until, &mut |e| {
        st.event(T, e);
        true
    });
}

pub fn tape_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "tape");
    tape_camera(app);
    super::tape::render(app);
}

pub fn tape_working(app: &App, ui: &AppWindow) {
    page(app, ui, "tape");
    tape_camera(app);
    tape_capture(app, 0.62);
    super::tape::render(app);
}

pub fn tape_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "tape");
    tape_camera(app);
    tape_capture(app, 1.0);
    {
        let mut st = app.pages.tape.state.borrow_mut();
        let dir = st.target().unwrap_or_default();
        st.finish(Ok(crate::backend::demo_pages_c::demo_tape_outcome(
            &dir, false,
        )));
        st.next_name("tape04".into());
    }
    super::tape::render(app);
}

pub fn tape_repair(app: &App, ui: &AppWindow) {
    tape_problems(app, ui);
    ui.global::<crate::ui::TapeState>().set_tab(2);
}

pub fn tape_error(app: &App, ui: &AppWindow) {
    use crate::backend::demo_pages_c::demo_no_firewire;
    page(app, ui, "tape");
    super::tape::set_camera(app, demo_no_firewire(), None);
}

pub fn tape_nocamera(app: &App, ui: &AppWindow) {
    use crate::backend::demo_pages_c::demo_no_camera;
    page(app, ui, "tape");
    super::tape::set_camera(app, demo_no_camera(), None);
}

pub fn tape_permission(app: &App, ui: &AppWindow) {
    page(app, ui, "tape");
    super::tape::set_camera(
        app,
        drivesalvage_appcore::tape::Camera::NoPermission {
            hints: vec!["/dev/fw1 belongs to root:root with mode 0600.".into()],
            udev_rule: "SUBSYSTEM==\"firewire\", ATTR{units}==\"*0x00a02d:0x010001*\", GROUP=\"video\", MODE=\"0660\"".into(),
        },
        None,
    );
}
// ==== tape (end) ====

// ==== create (begin) ====

// ---- Create image --------------------------------------------------------

const CREATE_FOLDER: &str = "/home/user/Pictures/holiday-2025";

/// A folder chosen (no output exists), its preview made.
fn create_setup(app: &App, folder: &str) {
    let mut st = app.pages.create.state.borrow_mut();
    st.set_folder(std::path::PathBuf::from(folder), &|_| false);
    st.set_text("date", "2025-08-01T00:00:00Z");
    st.set_choice("udf", 3);
    st.set_flag("bridge", true);
    if let Some((g, o)) = st.want_preview() {
        let p = crate::backend::demo_pages_c::demo_create_preview(&o);
        st.previewed(g, p);
    }
}

pub fn create_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "create");
    create_setup(app, CREATE_FOLDER);
    super::create::render(app);
}

/// Nothing chosen yet.
pub fn create_empty(app: &App, ui: &AppWindow) {
    page(app, ui, "create");
    super::create::render(app);
}

pub fn create_working(app: &App, ui: &AppWindow) {
    page(app, ui, "create");
    create_setup(app, CREATE_FOLDER);
    {
        let mut st = app.pages.create.state.borrow_mut();
        if st.start(T).is_some() {
            st.event(
                T,
                crate::backend::pages_c::JobEvent::Fraction(
                    Some(0.25),
                    "Reading the folder: 214 files in 18 folders".into(),
                ),
            );
            st.event(
                T,
                crate::backend::pages_c::JobEvent::Fraction(
                    Some(0.5),
                    "Writing the file data".into(),
                ),
            );
        }
    }
    super::create::render(app);
}

/// The name is taken, and the preview found a problem.
pub fn create_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "create");
    {
        let mut st = app.pages.create.state.borrow_mut();
        st.set_folder(std::path::PathBuf::from(CREATE_FOLDER), &|_| false);
        st.set_name("holiday", &|_| true);
        st.set_text("volid", "HOLIDAY_2025_PICTURES_FROM_THE_COAST");
        if let Some((g, o)) = st.want_preview() {
            let p = crate::backend::demo_pages_c::demo_create_preview(&o);
            st.previewed(g, p);
        }
    }
    super::create::render(app);
}

/// The image was made: burn it or open its folder.
pub fn create_done(app: &App, ui: &AppWindow) {
    page(app, ui, "create");
    create_setup(app, CREATE_FOLDER);
    {
        let mut st = app.pages.create.state.borrow_mut();
        if let Some(o) = st.start(T) {
            let text = crate::backend::demo_pages_c::demo_create_preview(&o).unwrap_or_default();
            st.event(
                T,
                crate::backend::pages_c::JobEvent::Step("Writing the file data".into()),
            );
            st.finish(
                T,
                Ok(drivesalvage_appcore::images::Report {
                    ok: true,
                    verdict: format!("Created {}", o.output.display()),
                    text,
                }),
            );
        }
    }
    super::create::render(app);
}

pub fn create_error(app: &App, ui: &AppWindow) {
    page(app, ui, "create");
    create_setup(app, CREATE_FOLDER);
    {
        let mut st = app.pages.create.state.borrow_mut();
        if st.start(T).is_some() {
            st.finish(
                T,
                Err(
                    "No space left on the device: /home/user/Pictures needs 1.21 GB, 0.4 GB free"
                        .into(),
                ),
            );
        }
    }
    super::create::render(app);
}
// ==== create (end) ====

// ==== settings (begin) ====

/// Settings with the demo alert settings read and the service off.
fn settings_page(app: &App, ui: &AppWindow, tab: i32) {
    use crate::backend::demo_pages_c::demo_alerts;
    page(app, ui, "settings");
    {
        let mut s = app.settings.borrow_mut();
        s.backup_folder = Some("/home/user/Backups".into());
        s.rescue_folder = Some("/home/user/Rescue".into());
        s.archive_library = Some("/home/user/Library".into());
    }
    {
        let mut st = app.pages.settings.state.borrow_mut();
        st.set_alerts(Ok(demo_alerts()));
        st.set_service(crate::prefs::Service::default());
    }
    ui.global::<crate::ui::SettingsState>().set_tab(tab);
    super::settings::render(app);
}

/// The Jobs tab.
pub fn settings_idle(app: &App, ui: &AppWindow) {
    settings_page(app, ui, 1);
}

pub fn settings_general(app: &App, ui: &AppWindow) {
    settings_page(app, ui, 0);
}

/// Alerts: a change typed, a test alert on its way.
pub fn settings_working(app: &App, ui: &AppWindow) {
    settings_page(app, ui, 2);
    {
        let mut st = app.pages.settings.state.borrow_mut();
        st.alert_edit("email.enabled", "true");
        st.alert_edit("email.server", "smtp.example.org");
        st.start_test();
    }
    super::settings::render(app);
}

/// Opt-in: drive state on with a speed that does not check out, writing
/// on.
pub fn settings_problems(app: &App, ui: &AppWindow) {
    settings_page(app, ui, 3);
    {
        let mut s = app.settings.borrow_mut();
        crate::prefs::set_flag(&mut s, "allow_drive_state", true);
        crate::prefs::set_text(&mut s, "read_speed", "fastest");
        crate::prefs::set_flag(&mut s, "set_drive_retries", true);
        crate::prefs::set_flag(&mut s, "allow_writing", true);
    }
    super::settings::render(app);
}

/// Alerts that cannot be read, and a settings file that cannot be saved.
pub fn settings_error(app: &App, ui: &AppWindow) {
    settings_page(app, ui, 2);
    {
        let mut st = app.pages.settings.state.borrow_mut();
        st.set_alerts(Err("alerts.json: expected value at line 3 column 9".into()));
        st.save_error = Some(
            "Settings not saved: /home/user/.config/drivesalvage/settings.json: Permission denied (os error 13)"
                .into(),
        );
    }
    super::settings::render(app);
}

// ==== settings (end) ====

// ==== about (begin) ====

fn about_page(app: &App, ui: &AppWindow) {
    page(app, ui, "about");
    super::about::render(app);
}

/// The licence list with the first crate's text.
pub fn about_idle(app: &App, ui: &AppWindow) {
    about_page(app, ui);
}

/// The bundle being collected; the list searched.
pub fn about_working(app: &App, ui: &AppWindow) {
    {
        let mut st = app.pages.about.state.borrow_mut();
        st.set_query("slint");
        st.start_bundle();
    }
    about_page(app, ui);
}

/// A bundle written; a search with no match.
pub fn about_problems(app: &App, ui: &AppWindow) {
    {
        let mut st = app.pages.about.state.borrow_mut();
        st.set_query("no-such-crate");
        st.start_bundle();
        st.bundled(Ok(crate::about::Bundle {
            folder: "/home/user/drivesalvage-diagnostics-20261223-101502".into(),
            files: vec!["version.txt".into(), "settings.json".into()],
        }));
    }
    about_page(app, ui);
}

/// The bundle could not be written.
pub fn about_error(app: &App, ui: &AppWindow) {
    {
        let mut st = app.pages.about.state.borrow_mut();
        st.start_bundle();
        st.bundled(Err(
            "/media/usb is not writable: Read-only file system (os error 30)".into(),
        ));
    }
    about_page(app, ui);
}

// ==== about (end) ====

// ==== fbackup (begin) ====
mod fb_shots {
    use std::path::{Path, PathBuf};

    use slint::ComponentHandle;

    use crate::app::App;
    use crate::backend::demo_pages_c::{
        demo_fb_jobs, demo_fb_ls, demo_fb_pruned, demo_fb_ran, demo_fb_restored, demo_fb_snapshots,
        demo_fb_verified, DEMO_FB_REPO,
    };
    use crate::backend::pages_c::JobEvent;
    use crate::fbackup::{Op, Outcome};
    use crate::pages::fbackup::render;
    use crate::ui::{AppWindow, FbackupState};

    /// The demo jobs with `job` selected and its snapshots read.
    fn setup(app: &App, ui: &AppWindow, job: &str) {
        super::page(app, ui, "fbackup");
        let mut st = app.pages.fbackup.state.borrow_mut();
        st.set_jobs(demo_fb_jobs());
        if let Some(i) = st.jobs.iter().position(|j| j.name == job) {
            st.select(i);
        }
        if let Some((repo, name)) = st.want_snapshots() {
            let r = demo_fb_snapshots(&repo, &name);
            st.set_snapshots(&name, r);
        }
    }

    fn show(app: &App, ui: &AppWindow, tab: i32) {
        render(app);
        ui.global::<FbackupState>().set_tab(tab);
    }

    pub fn idle(app: &App, ui: &AppWindow) {
        setup(app, ui, "photos");
        show(app, ui, 0);
    }

    pub fn working(app: &App, ui: &AppWindow) {
        setup(app, ui, "documents");
        {
            let mut st = app.pages.fbackup.state.borrow_mut();
            st.start(Op::Run);
            st.event(JobEvent::Fraction(
                Some(0.42),
                "Backing up: 1 284 of 3 051 files, 4.1 GB of 9.8 GB (312 MB new) · /home/user/Documents/Taxes/2026".into(),
            ));
        }
        show(app, ui, 0);
    }

    pub fn problems(app: &App, ui: &AppWindow) {
        setup(app, ui, "documents");
        {
            let mut st = app.pages.fbackup.state.borrow_mut();
            st.start(Op::Run);
            st.finish(Ok(Outcome::Ran(demo_fb_ran("documents", true))));
            let r = demo_fb_snapshots(Path::new(DEMO_FB_REPO), "documents");
            st.set_snapshots("documents", r);
        }
        show(app, ui, 0);
    }

    pub fn error(app: &App, ui: &AppWindow) {
        setup(app, ui, "music");
        {
            let mut st = app.pages.fbackup.state.borrow_mut();
            st.start(Op::Run);
            st.finish(Ok(Outcome::Ran(demo_fb_ran("music", true))));
        }
        show(app, ui, 0);
    }

    pub fn restore(app: &App, ui: &AppWindow) {
        setup(app, ui, "photos");
        {
            let mut st = app.pages.fbackup.state.borrow_mut();
            st.select_snapshot(1);
            let target = PathBuf::from("/home/user/Restored/photos-2026-12-22");
            st.set_target(target.clone(), None);
            let id = st.snapshot().map(|s| s.id.clone()).unwrap_or_default();
            st.start(Op::Restore);
            st.finish(Ok(Outcome::Restored(demo_fb_restored(
                Path::new(DEMO_FB_REPO),
                &id,
                &[],
                &target,
            ))));
        }
        show(app, ui, 0);
    }

    pub fn check(app: &App, ui: &AppWindow) {
        setup(app, ui, "photos");
        {
            let mut st = app.pages.fbackup.state.borrow_mut();
            st.full = true;
            st.start(Op::Check);
            st.finish(Ok(Outcome::Checked(demo_fb_verified(true, false))));
        }
        show(app, ui, 1);
    }

    pub fn prune(app: &App, ui: &AppWindow) {
        setup(app, ui, "photos");
        {
            let mut st = app.pages.fbackup.state.borrow_mut();
            let policy = st.policy;
            st.start(Op::DryRun);
            st.finish(Ok(Outcome::Pruned(demo_fb_pruned(
                Path::new(DEMO_FB_REPO),
                "photos",
                policy,
                true,
            ))));
        }
        show(app, ui, 2);
    }

    /// The browser of the incomplete snapshot, in a folder with damaged
    /// files, one chosen to restore alone.
    pub fn browse(app: &App, ui: &AppWindow) {
        setup(app, ui, "photos");
        {
            let mut st = app.pages.fbackup.state.borrow_mut();
            st.select_snapshot(1);
            let id = st.snapshot().map(|s| s.id.clone()).unwrap_or_default();
            st.open_browser();
            let p = "Pictures/2025";
            st.set_listing(&id, p, demo_fb_ls(&id, p));
            st.select_entry(3);
            st.set_target(PathBuf::from("/home/user/Restored/beach-04"), None);
        }
        show(app, ui, 0);
    }

    /// A saved job in the form, and the keep rules not stored yet.
    pub fn edit(app: &App, ui: &AppWindow) {
        setup(app, ui, "documents");
        {
            let mut st = app.pages.fbackup.state.borrow_mut();
            st.open_edit();
            st.set_new_exclude("*.tmp, ~$*, .cache/");
        }
        show(app, ui, 2);
    }

    /// The question before a job is deleted.
    pub fn delete(app: &App, ui: &AppWindow) {
        setup(app, ui, "music");
        show(app, ui, 0);
        crate::pages::fbackup::ask_delete(app);
    }

    pub fn new_job(app: &App, ui: &AppWindow) {
        setup(app, ui, "photos");
        {
            let mut st = app.pages.fbackup.state.borrow_mut();
            st.open_new(true);
            st.set_new_name("letters");
            st.set_new_repo(PathBuf::from(DEMO_FB_REPO));
            st.add_new_paths(vec![PathBuf::from("/home/user/Letters")]);
        }
        show(app, ui, 0);
    }
}
pub use fb_shots::{
    browse as fbackup_browse, check as fbackup_check, delete as fbackup_delete,
    edit as fbackup_edit, error as fbackup_error, idle as fbackup_idle, new_job as fbackup_new,
    problems as fbackup_problems, prune as fbackup_prune, restore as fbackup_restore,
    working as fbackup_working,
};

// ==== fbackup (end) ====
