// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end: the File backup page with the real backend (appcore's
//! filebackup over the backup engine) on a scratch folder: save a new job
//! with a new repository, run it, check the repository, then restore its
//! snapshot into a new folder. Driven through Slint's testing backend. Run
//! by scripts/vtest/guitest.sh, which makes the folder, compares the
//! restore with `diff -r` and sets:
//!
//!   DS_GUI_E2E_FB_SRC      the folder to back up
//!   DS_GUI_E2E_FB_REPO     a new folder for the repository
//!   DS_GUI_E2E_FB_RESTORE  a new folder to restore into
//!   XDG_CONFIG_HOME, XDG_STATE_HOME  scratch folders (the job file and
//!                          its log go there, never the user's own)
//!
//! No schedule is switched on (no timer is installed). Without
//! DS_GUI_E2E_FB_SRC the test does nothing.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::appcore::AppcoreBackend;
use drivesalvage_gui::pages;
use drivesalvage_gui::ui::{AppState, AppWindow, FbackupState, PagePhase};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Model, SharedString};

fn press(ui: &AppWindow, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn ctrl(ui: &AppWindow, text: impl Into<SharedString>) {
    let c: SharedString = Key::Control.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: c.clone() });
    press(ui, text);
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: c });
}

fn wait(what: &str, secs: u64, done: impl Fn() -> bool) {
    let t = Instant::now();
    while !done() {
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
        app::pump();
    }
}

fn env(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set")))
}

#[test]
fn back_up_a_folder_then_restore_it() {
    let Some(src) = std::env::var_os("DS_GUI_E2E_FB_SRC").map(PathBuf::from) else {
        eprintln!("DS_GUI_E2E_FB_SRC not set: skipped (see scripts/vtest/guitest.sh)");
        return;
    };
    let repo = env("DS_GUI_E2E_FB_REPO");
    let restore = env("DS_GUI_E2E_FB_RESTORE");
    // Safety: the job file and the log go to scratch folders only.
    let config = env("XDG_CONFIG_HOME");
    env("XDG_STATE_HOME");
    assert!(src.is_dir());
    assert!(!restore.exists(), "{} must be new", restore.display());

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    ui.show().unwrap();
    let app = App::install(
        &ui,
        Arc::new(AppcoreBackend {
            settings: None,
            ..AppcoreBackend::default()
        }),
        Options {
            probe: false,
            desktop: false,
            gallery: false,
            settings: None,
        },
    );
    ui.invoke_focus_start();
    ui.global::<AppState>().invoke_navigate("fbackup".into());
    let s = ui.global::<FbackupState>();
    wait("the jobs", 30, || ui.global::<FbackupState>().get_loaded());
    assert_eq!(s.get_job_total(), 0, "the scratch config has no jobs");
    assert!(!s.get_can_run());

    // A new job: name, a new repository, the folder.
    s.invoke_open_new(true);
    s.invoke_set_new_name("e2e".into());
    pages::fbackup::set_new_repo(&app, repo.clone());
    pages::fbackup::add_new_paths(&app, vec![src.clone()]);
    assert!(s.get_can_add(), "{}", s.get_add_hint());
    s.invoke_add_job();
    wait("the new job", 30, || {
        let s = ui.global::<FbackupState>();
        s.get_job_total() == 1 && !s.get_new_busy()
    });
    assert_eq!(s.get_job_name(), "e2e");
    assert!(!s.get_schedule_on(), "a new job has no schedule");
    assert!(config.join("drivesalvage/backup-jobs").is_dir());
    eprintln!("job saved; repository {}", repo.display());

    // Run now (Ctrl+Return).
    ctrl(&ui, Key::Return);
    assert!(s.get_busy());
    wait("the backup", 300, || {
        let s = ui.global::<FbackupState>();
        !s.get_busy() && s.get_word() != "READY"
    });
    eprintln!("backup: {}", s.get_headline());
    assert_eq!(s.get_phase(), PagePhase::Done, "{}", s.get_headline());
    wait("the snapshot", 60, || {
        let s = ui.global::<FbackupState>();
        s.get_snapshot_total() == 1 && s.get_job_total() == 1
    });
    assert!(s.get_jobs().row_data(0).is_some());

    // A full check of the repository.
    s.invoke_set_full(true);
    s.invoke_check();
    wait("the check", 300, || !ui.global::<FbackupState>().get_busy());
    eprintln!("check: {}", s.get_headline());
    assert_eq!(s.get_phase(), PagePhase::Done, "{}", s.get_headline());

    // The source folder is refused as a restore target (it has files).
    pages::fbackup::set_target(&app, src.clone());
    assert!(!s.get_can_restore());
    // Restore into a new folder.
    pages::fbackup::set_target(&app, restore.clone());
    assert!(s.get_can_restore(), "{}", s.get_restore_hint());
    s.invoke_restore();
    wait("the restore", 300, || {
        let s = ui.global::<FbackupState>();
        !s.get_busy() && s.get_has_restored()
    });
    eprintln!("restore: {}", s.get_headline());
    assert_eq!(s.get_phase(), PagePhase::Done, "{}", s.get_headline());
    let name = src.file_name().unwrap();
    assert!(restore.join(name).is_dir());
    eprintln!("restored into {}", restore.join(name).display());
}
