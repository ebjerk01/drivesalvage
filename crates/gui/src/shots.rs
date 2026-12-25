// SPDX-License-Identifier: GPL-3.0-or-later
//! The screenshot harness: renders named states of the app to PNG with
//! Slint's software renderer, in this process, with demo data only. No
//! window is opened and no display is needed.
//!
//! Provenance: original code over Slint's public platform API
//! (`slint::platform::software_renderer::MinimalSoftwareWindow`,
//! `Window::take_snapshot`); PNG through the `png` crate.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, PhysicalSize, PlatformError};

use crate::app::{App, Options};
use crate::backend::demo::{
    demo_disc, demo_drives, demo_outcome, simulate, DemoBackend, DEMO_BLOCKS,
};
use crate::backend::Event;
use crate::backup::JobKind;
use crate::runner::Msg;
use crate::ui::{AppState, AppWindow, BackupState};

/// The window sizes (logical pixels) and scales of every state.
pub const SIZES: &[(u32, u32)] = &[(1280, 800), (420, 800)];
pub const SCALES: &[f32] = &[1.0, 2.0];

/// The states: name and how to reach it.
/// How to reach a state: called with the installed app and its window.
pub type Setup = fn(&App, &AppWindow);

pub const STATES: &[(&str, Setup)] = &[
    ("backup-idle", idle),
    ("backup-reading", reading),
    ("backup-cancel-confirm", cancel_confirm),
    ("backup-finished-damage", finished),
    ("backup-error-dialog", error_dialog),
    ("gallery", gallery),
    // The pages beyond Disc backup (src/pages/).
    ("worklog-idle", crate::pages::shots::worklog_idle),
    ("worklog-working", crate::pages::shots::worklog_working),
    ("worklog-problems", crate::pages::shots::worklog_problems),
    ("worklog-error", crate::pages::shots::worklog_error),
    ("drives-idle", crate::pages::shots::drives_idle),
    ("drives-working", crate::pages::shots::drives_working),
    ("drives-problems", crate::pages::shots::drives_problems),
    ("drives-error", crate::pages::shots::drives_error),
    ("audio-idle", crate::pages::shots::audio_idle),
    ("audio-working", crate::pages::shots::audio_working),
    ("audio-map", crate::pages::shots::audio_map),
    ("audio-problems", crate::pages::shots::audio_problems),
    ("audio-result", crate::pages::shots::audio_result),
    ("audio-error", crate::pages::shots::audio_error),
    ("library-idle", crate::pages::shots::library_idle),
    ("library-working", crate::pages::shots::library_working),
    ("library-problems", crate::pages::shots::library_problems),
    ("library-error", crate::pages::shots::library_error),
    ("library-catalogue", crate::pages::shots::library_catalogue),
    ("library-reports", crate::pages::shots::library_reports),
    ("library-check", crate::pages::shots::library_check),
    ("library-checking", crate::pages::shots::library_checking),
    // Wave B: Disk rescue, Files, Images, Salvage, Diagnose.
    ("rescue-idle", crate::pages::shots_b::rescue_idle),
    ("rescue-working", crate::pages::shots_b::rescue_working),
    ("rescue-problems", crate::pages::shots_b::rescue_problems),
    ("rescue-summary", crate::pages::shots_b::rescue_summary),
    ("rescue-error", crate::pages::shots_b::rescue_error),
    ("files-idle", crate::pages::shots_b::files_idle),
    ("files-working", crate::pages::shots_b::files_working),
    ("files-problems", crate::pages::shots_b::files_problems),
    ("files-zfs", crate::pages::shots_b::files_zfs),
    ("files-android", crate::pages::shots_b::files_android),
    ("files-error", crate::pages::shots_b::files_error),
    ("images-idle", crate::pages::shots_b::images_idle),
    ("images-working", crate::pages::shots_b::images_working),
    ("images-problems", crate::pages::shots_b::images_problems),
    ("images-map", crate::pages::shots_b::images_map),
    ("images-report", crate::pages::shots_b::images_report),
    ("images-error", crate::pages::shots_b::images_error),
    ("salvage-idle", crate::pages::shots_b::salvage_idle),
    ("salvage-working", crate::pages::shots_b::salvage_working),
    ("salvage-problems", crate::pages::shots_b::salvage_problems),
    ("salvage-error", crate::pages::shots_b::salvage_error),
    ("diagnose-idle", crate::pages::shots_b::diagnose_idle),
    ("diagnose-working", crate::pages::shots_b::diagnose_working),
    (
        "diagnose-problems",
        crate::pages::shots_b::diagnose_problems,
    ),
    ("diagnose-steps", crate::pages::shots_b::diagnose_steps),
    ("diagnose-error", crate::pages::shots_b::diagnose_error),
    // Wave C (src/pages/shots_c.rs); each page in its own section.
    // ==== burn (begin) ====
    ("burn-idle", crate::pages::shots_c::burn_idle),
    ("burn-plan", crate::pages::shots_c::burn_plan),
    ("burn-confirm", crate::pages::shots_c::burn_confirm),
    ("burn-audio", crate::pages::shots_c::burn_audio),
    ("burn-usb", crate::pages::shots_c::burn_usb),
    ("burn-working", crate::pages::shots_c::burn_working),
    ("burn-problems", crate::pages::shots_c::burn_problems),
    ("burn-error", crate::pages::shots_c::burn_error),
    // ==== burn (end) ====
    // ==== ecc (begin) ====
    ("ecc-idle", crate::pages::shots_c::ecc_idle),
    ("ecc-working", crate::pages::shots_c::ecc_working),
    ("ecc-problems", crate::pages::shots_c::ecc_problems),
    ("ecc-repaired", crate::pages::shots_c::ecc_repaired),
    ("ecc-error", crate::pages::shots_c::ecc_error),
    // ==== ecc (end) ====
    // ==== vdrives (begin) ====
    ("vdrives-idle", crate::pages::shots_c::vdrives_idle),
    ("vdrives-working", crate::pages::shots_c::vdrives_working),
    ("vdrives-problems", crate::pages::shots_c::vdrives_problems),
    ("vdrives-error", crate::pages::shots_c::vdrives_error),
    // ==== vdrives (end) ====
    // ==== tape (begin) ====
    ("tape-idle", crate::pages::shots_c::tape_idle),
    ("tape-working", crate::pages::shots_c::tape_working),
    ("tape-problems", crate::pages::shots_c::tape_problems),
    ("tape-repair", crate::pages::shots_c::tape_repair),
    ("tape-error", crate::pages::shots_c::tape_error),
    ("tape-nocamera", crate::pages::shots_c::tape_nocamera),
    ("tape-permission", crate::pages::shots_c::tape_permission),
    // ==== tape (end) ====
    // ==== create (begin) ====
    ("create-idle", crate::pages::shots_c::create_idle),
    ("create-empty", crate::pages::shots_c::create_empty),
    ("create-working", crate::pages::shots_c::create_working),
    ("create-problems", crate::pages::shots_c::create_problems),
    ("create-done", crate::pages::shots_c::create_done),
    ("create-error", crate::pages::shots_c::create_error),
    // ==== create (end) ====
    // ==== settings (begin) ====
    ("settings-idle", crate::pages::shots_c::settings_idle),
    ("settings-working", crate::pages::shots_c::settings_working),
    (
        "settings-problems",
        crate::pages::shots_c::settings_problems,
    ),
    ("settings-error", crate::pages::shots_c::settings_error),
    ("settings-general", crate::pages::shots_c::settings_general),
    // ==== settings (end) ====
    // ==== about (begin) ====
    ("about-idle", crate::pages::shots_c::about_idle),
    ("about-working", crate::pages::shots_c::about_working),
    ("about-problems", crate::pages::shots_c::about_problems),
    ("about-error", crate::pages::shots_c::about_error),
    // ==== about (end) ====
    // ==== fbackup (begin) ====
    ("fbackup-idle", crate::pages::shots_c::fbackup_idle),
    ("fbackup-working", crate::pages::shots_c::fbackup_working),
    ("fbackup-problems", crate::pages::shots_c::fbackup_problems),
    ("fbackup-error", crate::pages::shots_c::fbackup_error),
    ("fbackup-restore", crate::pages::shots_c::fbackup_restore),
    ("fbackup-check", crate::pages::shots_c::fbackup_check),
    ("fbackup-prune", crate::pages::shots_c::fbackup_prune),
    ("fbackup-new", crate::pages::shots_c::fbackup_new),
    ("fbackup-browse", crate::pages::shots_c::fbackup_browse),
    ("fbackup-edit", crate::pages::shots_c::fbackup_edit),
    ("fbackup-delete", crate::pages::shots_c::fbackup_delete),
    // Data tapes & archives (src/pages/shots_d.rs).
    ("archives-idle", crate::pages::shots_d::archives_idle),
    ("archives-working", crate::pages::shots_d::archives_working),
    (
        "archives-problems",
        crate::pages::shots_d::archives_problems,
    ),
    ("archives-error", crate::pages::shots_d::archives_error),
    ("archives-motion", crate::pages::shots_d::archives_motion),
    ("archives-nodrive", crate::pages::shots_d::archives_nodrive),
    ("archives-open", crate::pages::shots_d::archives_open),
    ("archives-sets", crate::pages::shots_d::archives_sets),
    ("archives-spanned", crate::pages::shots_d::archives_spanned),
    (
        "archives-extracted",
        crate::pages::shots_d::archives_extracted,
    ),
    ("archives-cannot", crate::pages::shots_d::archives_cannot),
    // Phase 4a: parity with the 1.0.0-rc2 desktop app.
    ("library-map", crate::pages::shots_p::library_map),
    ("library-presets", crate::pages::shots_p::library_presets),
    ("library-notes", crate::pages::shots_p::library_notes),
    ("library-service", crate::pages::shots_p::library_service),
    ("audio-choose", crate::pages::shots_p::audio_choose),
    ("files-marked", crate::pages::shots_p::files_marked),
    // The last parity pass.
    ("app-menu", crate::pages::shots_5::app_menu),
    ("app-shortcuts", crate::pages::shots_5::app_shortcuts),
    ("app-close-guard", crate::pages::shots_5::app_close_guard),
    ("app-stall", crate::pages::shots_5::app_stall),
    (
        "backup-files-filter",
        crate::pages::shots_5::backup_files_filter,
    ),
    (
        "backup-repair-ecc",
        crate::pages::shots_5::backup_repair_ecc,
    ),
    ("library-contents", crate::pages::shots_5::library_contents),
    (
        "library-read-again",
        crate::pages::shots_5::library_read_again,
    ),
    ("library-kind", crate::pages::shots_5::library_kind),
    (
        "library-duplicates",
        crate::pages::shots_5::library_duplicates,
    ),
    ("library-weekly", crate::pages::shots_5::library_weekly),
    ("audio-verified", crate::pages::shots_5::audio_verified),
    ("salvage-preview", crate::pages::shots_5::salvage_preview),
    ("files-zvol", crate::pages::shots_5::files_zvol),
    ("backup-light", crate::pages::shots_5::backup_light),
    ("library-light", crate::pages::shots_5::library_light),
    ("files-light", crate::pages::shots_5::files_light),
    (
        "app-stall-elsewhere",
        crate::pages::shots_5::app_stall_elsewhere,
    ),
    ("burn-usb-match", crate::pages::shots_5::burn_usb_match),
    ("burn-usb-light", crate::pages::shots_5::burn_usb_light),
    ("app-toast", crate::pages::shots_5::app_toast),
    // ==== fbackup (end) ====
];

/// A demo folder name (no real path of anyone's machine).
const DEMO_FOLDER: &str = "/home/user/Backups";

pub(crate) fn idle(app: &App, _ui: &AppWindow) {
    app.handle(Msg::Drives(
        demo_drives(),
        Some(("/dev/sr1".into(), Ok(demo_disc()))),
    ));
    app.set_folder(PathBuf::from(DEMO_FOLDER));
}

fn begin(app: &App) {
    let r = app
        .backup
        .borrow_mut()
        .begin(JobKind::New, &mut |base, label| {
            Ok(base.join(format!(
                "{}-20261222-101500",
                crate::backend::safe_label(label)
            )))
        });
    if let Err(e) = r {
        app.error_dialog("Demo", &e);
    }
}

fn play(app: &App, until: f64) -> Option<crate::map::SectorMap> {
    let stop = AtomicBool::new(false);
    simulate(
        3,
        until,
        DEMO_BLOCKS / 600,
        Duration::ZERO,
        &stop,
        &mut |e| {
            app.handle(Msg::Job(e));
        },
    )
}

fn reading(app: &App, ui: &AppWindow) {
    idle(app, ui);
    begin(app);
    play(app, 0.46);
}

fn cancel_confirm(app: &App, ui: &AppWindow) {
    reading(app, ui);
    app.render();
    app.ask_cancel();
}

fn finished(app: &App, ui: &AppWindow) {
    idle(app, ui);
    begin(app);
    if let Some(map) = play(app, 1.0) {
        let folder = PathBuf::from(DEMO_FOLDER).join("HOLIDAY_2024-20261222-101500");
        app.handle(Msg::Job(Event::Finished(Ok(demo_outcome(map, &folder)))));
    }
    app.handle(Msg::Drives(
        demo_drives(),
        Some(("/dev/sr1".into(), Ok(demo_disc()))),
    ));
    ui.global::<BackupState>().set_bottom_tab(1);
}

fn error_dialog(app: &App, ui: &AppWindow) {
    idle(app, ui);
    app.error_dialog(
        "Cannot start the backup",
        "Cannot create /home/user/Backups/HOLIDAY_2024-20261222-101500: Permission denied (os error 13). Choose a folder you can write to under Backup folder.",
    );
}

fn gallery(app: &App, ui: &AppWindow) {
    idle(app, ui);
    ui.global::<AppState>().set_page("gallery".into());
}

/// A platform whose windows are software-rendered buffers.
struct ShotPlatform {
    window: Rc<RefCell<Option<Rc<MinimalSoftwareWindow>>>>,
}

impl Platform for ShotPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        self.window
            .borrow()
            .clone()
            .map(|w| w as Rc<dyn WindowAdapter>)
            .ok_or_else(|| PlatformError::Other("no screenshot window prepared".into()))
    }
}

// The current window of the harness on this thread.
thread_local! {
    static WINDOW: Rc<RefCell<Option<Rc<MinimalSoftwareWindow>>>> = Rc::new(RefCell::new(None));
}

/// Install the software platform on this thread (once).
pub fn init() -> Result<(), String> {
    let window = WINDOW.with(Rc::clone);
    match slint::platform::set_platform(Box::new(ShotPlatform { window })) {
        Ok(()) | Err(slint::platform::SetPlatformError::AlreadySet) => Ok(()),
        Err(e) => Err(format!("cannot set up the software renderer: {e}")),
    }
}

/// Render one state to RGBA pixels: (width, height, bytes).
pub fn render(state: Setup, size: (u32, u32), scale: f32) -> Result<(u32, u32, Vec<u8>), String> {
    init()?;
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    WINDOW.with(|w| *w.borrow_mut() = Some(window.clone()));
    let ui = AppWindow::new().map_err(|e| e.to_string())?;
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    let phys = PhysicalSize::new(
        (size.0 as f32 * scale) as u32,
        (size.1 as f32 * scale) as u32,
    );
    window.set_size(phys);
    ui.show().map_err(|e| e.to_string())?;
    let app = App::install(
        &ui,
        Arc::new(DemoBackend::default()),
        Options {
            probe: false,
            desktop: false,
            gallery: true,
            settings: None,
        },
    );
    state(&app, &ui);
    app.render();
    // Layout, `changed` handlers (the map's grid size) and the models they
    // fill settle over a few rounds.
    let mut shot = None;
    for _ in 0..4 {
        slint::platform::update_timers_and_animations();
        app.render();
        shot = Some(window.take_snapshot().map_err(|e| e.to_string())?);
    }
    let shot = shot.ok_or("nothing rendered")?;
    let _ = ui.hide();
    WINDOW.with(|w| *w.borrow_mut() = None);
    Ok((shot.width(), shot.height(), shot.as_bytes().to_vec()))
}

fn write_png(path: &Path, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    let f = File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut enc = png::Encoder::new(BufWriter::new(f), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::High);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(rgba).map_err(|e| e.to_string())
}

/// Render every state (or those whose name contains `only`) at every size
/// and scale into `out`. Returns the files written.
pub fn run(out: &Path, only: Option<&str>) -> Result<Vec<PathBuf>, String> {
    run_sized(out, only, SIZES)
}

/// [`run`] at the window sizes `sizes` (logical pixels) in place of
/// [`SIZES`] (`--size WxH`).
pub fn run_sized(
    out: &Path,
    only: Option<&str>,
    sizes: &[(u32, u32)],
) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let mut files = Vec::new();
    for (name, state) in STATES {
        if only.is_some_and(|o| !name.contains(o)) {
            continue;
        }
        for &size in sizes {
            for &scale in SCALES {
                let (w, h, px) = render(*state, size, scale)?;
                let path = out.join(format!(
                    "{name}-{}x{}@{}x.png",
                    size.0, size.1, scale as u32
                ));
                write_png(&path, w, h, &px)?;
                files.push(path);
            }
        }
    }
    if files.is_empty() {
        return Err("no state matches --only".into());
    }
    Ok(files)
}

/// `--size WxH`: a window size in logical pixels, 200 to 8000 each way.
pub fn parse_size(v: &str) -> Result<(u32, u32), String> {
    let bad = || format!("--size takes WIDTHxHEIGHT (e.g. 1920x1200), not '{v}'");
    let (w, h) = v.split_once(['x', 'X']).ok_or_else(bad)?;
    let n = |t: &str| {
        t.parse::<u32>()
            .ok()
            .filter(|n| (200..=8000).contains(n))
            .ok_or_else(bad)
    };
    Ok((n(w)?, n(h)?))
}
