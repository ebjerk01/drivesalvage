// SPDX-License-Identifier: GPL-3.0-or-later
//! UI tests of the wave-C pages (Burn, Error correction, Virtual drives,
//! Tape capture, Create image, Settings, About, File backup) with Slint's
//! testing backend (no window, no display) and the demo backend: each page
//! driven from the keyboard, its safety gates and the worker threads'
//! answers. Nothing is burned, read or written and no timer is installed:
//! the demo backend makes everything up. Each page keeps its tests in its
//! own section.
#![allow(dead_code, unused_imports)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::demo::{DemoBackend, DEMO_BLOCKS};
use drivesalvage_gui::pages;
use drivesalvage_gui::ui::*;
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Model, SharedString};

fn setup(page: &str) -> (AppWindow, Rc<App>) {
    setup_with(page, Duration::ZERO)
}

fn setup_with(page: &str, delay: Duration) -> (AppWindow, Rc<App>) {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    ui.show().unwrap();
    let app = App::install(
        &ui,
        Arc::new(DemoBackend {
            delay,
            chunk: DEMO_BLOCKS / 40,
        }),
        Options {
            probe: false,
            desktop: false,
            gallery: false,
            settings: None,
        },
    );
    ui.invoke_focus_start();
    ui.global::<AppState>().invoke_navigate(page.into());
    (ui, app)
}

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

fn focused(ui: &AppWindow) -> String {
    ui.global::<FocusTrace>().get_current().to_string()
}

/// Tab until the focused element's label starts with `label`; returns the
/// labels passed on the way.
fn tab_to(ui: &AppWindow, label: &str) -> Vec<String> {
    let mut seen = Vec::new();
    for _ in 0..120 {
        press(ui, Key::Tab);
        let f = focused(ui);
        if f.starts_with(label) {
            return seen;
        }
        seen.push(f);
    }
    panic!("Tab never reached {label:?}; focus went {seen:?}");
}

/// Pump the workers' answers until `done` or a timeout.
fn wait(ui: &AppWindow, what: &str, done: impl Fn(&AppWindow) -> bool) {
    let t = Instant::now();
    while !done(ui) {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
        app::pump();
    }
}

// ==== burn (begin) ====

/// The Burn page with Writing on (a settings file of its own).
fn burn_writing_on(delay: Duration) -> (AppWindow, Rc<App>) {
    let dir = std::env::temp_dir().join(format!("ds-burn-test-{}-{:?}", std::process::id(), delay));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("settings.json");
    std::fs::write(&f, "{\"allow_writing\": true}").unwrap();
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    ui.show().unwrap();
    let app = App::install(
        &ui,
        Arc::new(DemoBackend {
            delay,
            chunk: DEMO_BLOCKS / 40,
        }),
        Options {
            probe: false,
            desktop: false,
            gallery: false,
            settings: Some(f),
        },
    );
    ui.invoke_focus_start();
    ui.global::<AppState>().invoke_navigate("burn".into());
    (ui, app)
}

/// The recorders listed, an image chosen and the dry run done.
fn burn_dry_run(ui: &AppWindow, app: &App) {
    wait(ui, "the recorders", |ui| {
        ui.global::<BurnState>().get_targets().row_count() > 0
    });
    pages::burn::set_source(
        app,
        PathBuf::from("/home/user/Images/holiday-2025.iso"),
        false,
    );
    let s = ui.global::<BurnState>();
    assert!(s.get_can_check());
    assert!(!s.get_can_write(), "no write before the dry run");
    ctrl(ui, Key::Return);
    wait(ui, "the dry run", |ui| {
        let s = ui.global::<BurnState>();
        s.get_has_plan() && !s.get_checking()
    });
}

#[test]
fn burn_dry_run_from_the_keyboard_and_writing_off() {
    let (ui, app) = setup("burn");
    let s = ui.global::<BurnState>();
    burn_dry_run(&ui, &app);
    // Every control is reached with Tab.
    for label in [
        "Dry run",
        "Write to",
        "Drive",
        "Refresh",
        "Image…",
        "Folder…",
        "Speed",
        "Test write",
        "Read back and compare",
        "Write offset",
    ] {
        tab_to(&ui, label);
    }
    assert!(!s.get_identity().is_empty());
    assert!(!s.get_allowed(), "Writing is off by default");
    assert!(!s.get_can_write());
    assert!(
        s.get_write_hint().contains("Writing is off"),
        "{}",
        s.get_write_hint()
    );
    // The write cannot be asked for: no dialog.
    s.invoke_write();
    assert!(!ui.global::<AppState>().get_dialog_shown());
    // Settings is one button away.
    tab_to(&ui, "Turn on writing…");
    press(&ui, Key::Return);
    assert_eq!(ui.global::<AppState>().get_page(), "settings");
    assert_eq!(
        ui.global::<SettingsState>().get_tab(),
        3,
        "straight to Opt-in, where Writing is"
    );
}

#[test]
fn burn_typed_identity_question_and_result() {
    let (ui, app) = burn_writing_on(Duration::ZERO);
    let s = ui.global::<BurnState>();
    burn_dry_run(&ui, &app);
    assert!(s.get_allowed());
    let id = s.get_identity().to_string();
    assert!(!id.is_empty());
    assert!(!s.get_can_write());
    assert!(
        s.get_write_hint().starts_with("Type"),
        "{}",
        s.get_write_hint()
    );
    assert_eq!(s.get_word(), "NEEDS INPUT", "not ready until it matches");
    assert_eq!(s.get_typed_match(), 0);
    // A wrong identity keeps the gate shut, and says so as it is typed.
    s.invoke_set_typed("VR9:WRONG".into());
    assert!(!s.get_can_write());
    assert_eq!(s.get_typed_match(), 2);
    s.invoke_write();
    assert!(!ui.global::<AppState>().get_dialog_shown());
    s.invoke_set_typed("".into());
    // Typed from the keyboard.
    tab_to(&ui, "Type the identity");
    for c in id.chars() {
        press(&ui, c.to_string());
    }
    assert_eq!(s.get_typed().as_str(), id);
    assert!(s.get_can_write(), "{}", s.get_write_hint());
    // Ctrl+Return only runs the dry run again; the write needs its button.
    assert_eq!(s.get_typed_match(), 1);
    assert_eq!(s.get_word(), "READY");
    let label = s.get_write_label().to_string();
    assert!(
        label.contains("/dev/sr"),
        "the button names the device: {label}"
    );
    tab_to(&ui, &label);
    press(&ui, Key::Return);
    let a = ui.global::<AppState>();
    assert!(a.get_dialog_shown());
    a.invoke_dialog_confirmed();
    wait(&ui, "the write", |ui| {
        let s = ui.global::<BurnState>();
        !s.get_busy() && s.get_has_result()
    });
    assert_eq!(s.get_phase(), PagePhase::Done, "{}", s.get_headline());
    assert!(s.get_events().row_count() > 2);
    // The disc changed: the next write needs a new dry run.
    assert!(!s.get_has_plan());
    assert!(!s.get_can_write());
}

#[test]
fn burn_stop_asks_first() {
    let (ui, app) = burn_writing_on(Duration::from_millis(20));
    let s = ui.global::<BurnState>();
    burn_dry_run(&ui, &app);
    s.invoke_set_typed(s.get_identity());
    assert!(s.get_can_write());
    s.invoke_write();
    let a = ui.global::<AppState>();
    assert!(a.get_dialog_shown());
    a.invoke_dialog_confirmed();
    assert!(s.get_busy());
    ctrl(&ui, ".");
    assert!(a.get_dialog_shown());
    assert_eq!(a.get_dialog_confirm(), "Stop writing");
    a.invoke_dialog_confirmed();
    wait(&ui, "the stop", |ui| !ui.global::<BurnState>().get_busy());
    assert_eq!(s.get_phase(), PagePhase::Problems, "{}", s.get_headline());
    assert_eq!(s.get_word().as_str(), "STOPPED", "{}", s.get_headline());
}

#[test]
fn burn_usb_stick_target() {
    let (ui, app) = burn_writing_on(Duration::ZERO);
    let s = ui.global::<BurnState>();
    s.invoke_set_kind(1);
    wait(&ui, "the sticks", |ui| {
        let s = ui.global::<BurnState>();
        s.get_kind() == 1 && !s.get_loading() && s.get_targets().row_count() > 0
    });
    assert!(s.get_targets().row_data(0).unwrap().contains("USB"));
    pages::burn::set_source(
        &app,
        PathBuf::from("/home/user/Images/rescue-live.iso"),
        false,
    );
    ctrl(&ui, Key::Return);
    wait(&ui, "the dry run", |ui| {
        let s = ui.global::<BurnState>();
        s.get_has_plan() && !s.get_checking()
    });
    assert!(s.get_plan_rows().row_count() >= 3);
    s.invoke_set_typed(s.get_identity());
    s.invoke_write();
    ui.global::<AppState>().invoke_dialog_confirmed();
    wait(&ui, "the write", |ui| {
        let s = ui.global::<BurnState>();
        !s.get_busy() && s.get_has_result()
    });
    assert_eq!(s.get_phase(), PagePhase::Done, "{}", s.get_headline());
}
// ==== burn (end) ====

// ==== ecc (begin) ====

fn ecc_idle(ui: &AppWindow) -> bool {
    let s = ui.global::<EccState>();
    !s.get_busy() && s.get_has_result()
}

#[test]
fn ecc_verify_repair_and_protect_from_the_keyboard() {
    use drivesalvage_gui::backend::demo_pages_c::DEMO_ECC_IMAGE;
    let (ui, app) = setup("ecc");
    let s = ui.global::<EccState>();
    assert!(!s.get_can_start());
    assert_eq!(s.get_start_hint(), "Choose an image");
    pages::ecc::set_image(&app, PathBuf::from(DEMO_ECC_IMAGE));
    assert!(s.get_has_ecc(), "the .ecc next to the image is found");
    assert!(s.get_can_start());
    assert_eq!(s.get_button(), "Verify");
    // Verify (Ctrl+Return): the demo image has repairable damage.
    ctrl(&ui, Key::Return);
    assert!(s.get_busy());
    wait(&ui, "the verify", ecc_idle);
    assert_eq!(s.get_word(), "DAMAGED");
    assert!(s.get_headline().contains("can be repaired"));
    assert!(s.get_log().row_count() >= 2);
    // The action chooser is reachable; Right picks Repair.
    tab_to(&ui, "Action");
    press(&ui, Key::RightArrow);
    assert_eq!(s.get_action(), 1);
    assert_eq!(s.get_button(), "Repair");
    assert!(
        s.get_output().ends_with("holiday-repaired.iso"),
        "{}",
        s.get_output()
    );
    ctrl(&ui, Key::Return);
    wait(&ui, "the repair", ecc_idle);
    assert_eq!(s.get_word(), "COMPLETE");
    assert!(s.get_has_folder());
    // Protect over the existing .ecc asks first.
    press(&ui, Key::RightArrow);
    assert_eq!(s.get_button(), "Create ECC data");
    ctrl(&ui, Key::Return);
    let a = ui.global::<AppState>();
    assert!(a.get_dialog_shown());
    assert_eq!(a.get_dialog_confirm(), "Replace");
    assert!(!s.get_busy());
    a.invoke_dialog_confirmed();
    wait(&ui, "the new data", ecc_idle);
    assert_eq!(s.get_word(), "COMPLETE");
    // Project needs a disc.dsr folder.
    pages::ecc::set_action(&app, drivesalvage_gui::ecc::Action::Project);
    assert!(!s.get_can_start());
    pages::ecc::set_project(&app, PathBuf::from("/home/user/Backups/job/disc.dsr"));
    assert!(s.get_can_start());
}

#[test]
fn ecc_stop_asks_first() {
    use drivesalvage_gui::backend::demo_pages_c::DEMO_ECC_IMAGE;
    let (ui, app) = setup_with("ecc", Duration::from_millis(30));
    let s = ui.global::<EccState>();
    pages::ecc::set_image(&app, PathBuf::from(DEMO_ECC_IMAGE));
    ctrl(&ui, Key::Return);
    assert!(s.get_busy());
    ctrl(&ui, ".");
    let a = ui.global::<AppState>();
    assert!(a.get_dialog_shown());
    assert_eq!(a.get_dialog_confirm(), "Stop");
    a.invoke_dialog_confirmed();
    wait(&ui, "the stop", |ui| !ui.global::<EccState>().get_busy());
    assert_eq!(s.get_word(), "STOPPED");
}
// ==== ecc (end) ====

// ==== vdrives (begin) ====

#[test]
fn vdrives_list_add_and_remove_from_the_keyboard() {
    let (ui, app) = setup("vdrives");
    let s = ui.global::<VdrivesState>();
    wait(&ui, "the service", |ui| {
        ui.global::<VdrivesState>().get_loaded()
    });
    assert_eq!(s.get_drives().row_count(), 3);
    assert_eq!(s.get_views().row_count(), 1);
    assert!(s.get_daemon());
    assert!(s.get_login_available());
    assert!(!s.get_login());
    assert!(!s.get_can_add());
    // The drive list from the keyboard; Return on a drive is its tray.
    tab_to(&ui, "Virtual drives");
    press(&ui, Key::DownArrow);
    assert_eq!(s.get_drive_current(), 1);
    press(&ui, Key::DownArrow);
    assert_eq!(s.get_drive_current(), 2);
    assert!(s.get_tray_open());
    press(&ui, Key::Return);
    wait(&ui, "the tray", |ui| {
        ui.global::<VdrivesState>()
            .get_headline()
            .contains("tray closed")
    });
    // Add an image (replay is off by default) with Ctrl+Return.
    pages::vdrives::set_image(&app, PathBuf::from("/home/user/Images/holiday.iso"));
    assert!(!s.get_replay_damage());
    assert!(s.get_can_add());
    ctrl(&ui, Key::Return);
    wait(&ui, "the new drive", |ui| {
        ui.global::<VdrivesState>()
            .get_headline()
            .contains("/dev/sr7")
    });
    // Replay without a map is held back.
    s.invoke_set_replay_damage(true);
    assert!(!s.get_can_add());
    assert!(s.get_add_hint().contains("map"));
    s.invoke_set_replay_damage(false);
    // Remove asks first.
    tab_to(&ui, "Remove");
    press(&ui, Key::Return);
    let a = ui.global::<AppState>();
    assert!(a.get_dialog_shown());
    a.invoke_dialog_confirmed();
    wait(&ui, "the removal", |ui| {
        ui.global::<VdrivesState>()
            .get_headline()
            .contains("removed")
    });
    // Start at login.
    s.invoke_set_login(true);
    wait(&ui, "the login setting", |ui| {
        ui.global::<VdrivesState>()
            .get_headline()
            .contains("start at login")
    });
    // A missing vhba module reads as advice.
    pages::vdrives::set_image(&app, PathBuf::from("/home/user/Images/broken.iso"));
    ctrl(&ui, Key::Return);
    wait(&ui, "the error", |ui| {
        ui.global::<VdrivesState>().get_word() == "FAILED"
    });
    assert!(
        s.get_headline().contains("modprobe vhba"),
        "{}",
        s.get_headline()
    );
}
// ==== vdrives (end) ====

// ==== tape (begin) ====

fn tape_found(ui: &AppWindow) {
    wait(ui, "the camera", |ui| ui.global::<TapeState>().get_found());
}

#[test]
fn tape_capture_from_the_keyboard() {
    let (ui, _app) = setup("tape");
    let s = ui.global::<TapeState>();
    tape_found(&ui);
    assert!(s.get_can_start(), "{}", s.get_start_hint());
    assert!(s.get_can_control());
    assert_eq!(s.get_name(), "tape03");
    // The camera's buttons come before the capture settings.
    let seen = tab_to(&ui, "Tape name");
    assert!(seen.iter().any(|l| l == "Rewind"), "{seen:?}");
    assert!(seen.iter().any(|l| l == "Look again"), "{seen:?}");
    // A transport button answers with the tape's state.
    s.invoke_control(1);
    wait(&ui, "the tape playing", |ui| {
        ui.global::<TapeState>().get_tape_line().contains("playing")
    });
    tab_to(&ui, "Also save AVI files");
    press(&ui, " ");
    assert!(s.get_avi());
    // Ctrl+Return captures; the demo tape ends with a damaged scene.
    ctrl(&ui, Key::Return);
    wait(&ui, "the capture", |ui| {
        ui.global::<TapeState>().get_phase() == PagePhase::Problems
    });
    assert_eq!(s.get_row_total(), 4);
    assert_eq!(s.get_word(), "DAMAGED");
    assert!(s.get_headline().contains("damaged"), "{}", s.get_headline());
    assert!(s.get_has_project());
    assert!(s.get_events().row_count() > 4);
    // The next tape gets a new name.
    assert_eq!(s.get_name(), "tape03");
    // Recover the damaged frames, then make MP4 copies.
    assert!(s.get_can_recover());
    s.invoke_recover();
    wait(&ui, "the recovery", |ui| {
        !ui.global::<TapeState>().get_busy()
    });
    assert_eq!(s.get_word(), "DAMAGED");
    assert!(
        s.get_recover_text().contains("4 frames"),
        "{}",
        s.get_recover_text()
    );
    assert!(s.get_can_convert(), "{}", s.get_convert_hint());
    s.invoke_convert();
    wait(&ui, "the MP4 copies", |ui| {
        !ui.global::<TapeState>().get_busy()
    });
    assert_eq!(s.get_word(), "COMPLETE", "{}", s.get_headline());
}

#[test]
fn tape_stop_asks_first_and_keeps_the_scenes() {
    let (ui, _app) = setup_with("tape", Duration::from_millis(30));
    let s = ui.global::<TapeState>();
    tape_found(&ui);
    ctrl(&ui, Key::Return);
    assert!(s.get_busy());
    assert!(!s.get_can_control());
    ctrl(&ui, ".");
    let a = ui.global::<AppState>();
    assert!(a.get_dialog_shown());
    assert_eq!(a.get_dialog_title(), "Stop the capture?");
    a.invoke_dialog_confirmed();
    wait(&ui, "the stop", |ui| !ui.global::<TapeState>().get_busy());
    assert_eq!(s.get_word(), "STOPPED");
    assert_eq!(s.get_row_total(), 2);
}

#[test]
fn tape_without_firewire_cannot_capture() {
    let (ui, app) = setup("tape");
    let s = ui.global::<TapeState>();
    tape_found(&ui);
    pages::tape::set_camera(
        &app,
        drivesalvage_appcore::tape::Camera::NoController {
            hints: vec!["No /dev/fw* device".into()],
        },
        None,
    );
    assert!(!s.get_found());
    assert_eq!(s.get_camera_word(), "NO FIREWIRE");
    assert_eq!(s.get_camera_title(), "No FireWire card found");
    assert!(!s.get_can_start());
    assert!(s.get_start_hint().contains("FireWire card"));
    ctrl(&ui, Key::Return);
    assert!(!s.get_busy());
    // F5 looks again (the demo bus has a camera).
    press(&ui, Key::F5);
    tape_found(&ui);
    assert!(s.get_can_start());
}

#[test]
fn tape_permission_commands_copy() {
    let (ui, app) = setup("tape");
    let s = ui.global::<TapeState>();
    tape_found(&ui);
    pages::tape::set_camera(
        &app,
        drivesalvage_appcore::tape::Camera::NoPermission {
            hints: vec!["/dev/fw1 belongs to root:root with mode 0600.".into()],
            udev_rule: "SUBSYSTEM==\"firewire\", GROUP=\"video\", MODE=\"0660\"".into(),
        },
        None,
    );
    assert!(s.get_fix().contains("usermod"));
    tab_to(&ui, "Copy commands");
    press(&ui, Key::Return);
    assert_eq!(ui.global::<AppState>().get_toast_text(), "Commands copied");
}

// ==== tape (end) ====

// ==== create (begin) ====

#[test]
fn create_from_the_keyboard_never_overwrites_and_hands_to_burn() {
    let (ui, app) = setup("create");
    let s = ui.global::<CreateState>();
    let base = std::env::temp_dir().join(format!("ds-create-test-{}", std::process::id()));
    let folder = base.join("holiday");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(base.join("taken.iso"), b"").unwrap();
    assert!(!s.get_can_start());
    pages::create::set_folder(&app, folder.clone());
    assert_eq!(s.get_name().as_str(), "holiday");
    assert!(s.get_output().ends_with("holiday.iso"));
    wait(&ui, "the preview", |ui| {
        ui.global::<CreateState>().get_can_start()
    });
    assert!(s.get_preview().contains("ISO 9660"));
    // An existing file is never overwritten.
    s.invoke_set_name("taken".into());
    assert!(!s.get_can_start());
    assert!(
        s.get_start_hint().contains("exists already"),
        "{}",
        s.get_start_hint()
    );
    ctrl(&ui, Key::Return);
    assert!(!s.get_busy());
    s.invoke_set_name("holiday".into());
    wait(&ui, "the preview", |ui| {
        ui.global::<CreateState>().get_can_start()
    });
    ctrl(&ui, Key::Return);
    wait(&ui, "the image", |ui| {
        let s = ui.global::<CreateState>();
        !s.get_busy() && !s.get_made().is_empty()
    });
    assert_eq!(s.get_phase(), PagePhase::Done, "{}", s.get_headline());
    // The made image's name is now taken.
    assert!(!s.get_can_start());
    // Every control is reached with Tab.
    for label in [
        "Burn this image",
        "Open folder",
        "Folder…",
        "Save in…",
        "Image name",
        "Image format",
        "Volume label",
        "ISO 9660 level",
        "Joliet",
        "Rock Ridge",
        "UDF",
        "BIOS image…",
        "UEFI image…",
        "Hybrid partition table",
        "Fixed date",
    ] {
        tab_to(&ui, label);
    }
    tab_to(&ui, "Burn this image");
    press(&ui, Key::Return);
    assert_eq!(ui.global::<AppState>().get_page(), "burn");
    assert!(ui
        .global::<BurnState>()
        .get_source()
        .ends_with("holiday.iso"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn create_bad_volume_label_blocks() {
    let (ui, app) = setup("create");
    let s = ui.global::<CreateState>();
    let base = std::env::temp_dir().join(format!("ds-create-test2-{}", std::process::id()));
    let folder = base.join("docs");
    std::fs::create_dir_all(&folder).unwrap();
    pages::create::set_folder(&app, folder);
    wait(&ui, "the preview", |ui| {
        ui.global::<CreateState>().get_can_start()
    });
    s.invoke_set_text(
        "volid".into(),
        "A_VOLUME_LABEL_FAR_LONGER_THAN_32_CHARS".into(),
    );
    wait(&ui, "the preview", |ui| {
        ui.global::<CreateState>().get_preview_tone() == Tone::Bad
    });
    assert!(!s.get_can_start());
    let _ = std::fs::remove_dir_all(&base);
}
// ==== create (end) ====

// ==== settings (begin) ====

#[test]
fn settings_from_the_keyboard() {
    let (ui, app) = setup("settings");
    let s = ui.global::<SettingsState>();
    wait(&ui, "the alert settings", |ui| {
        ui.global::<SettingsState>().get_alerts_readable()
    });
    // General: reduce motion, saved into the app's settings.
    tab_to(&ui, "Reduce motion");
    press(&ui, " ");
    assert!(ui.global::<Theme>().get_reduced_motion());
    assert!(app.settings().reduced_motion);
    // Jobs: the read passes.
    s.set_tab(1);
    tab_to(&ui, "Read passes");
    press(&ui, Key::UpArrow);
    assert_eq!(app.settings().passes, 4);
    assert_eq!(app.backup.borrow().passes, 4);
    // Opt-in: everything off by default; writing switched on.
    s.set_tab(3);
    assert_eq!(s.get_opt_ins_on(), 0);
    tab_to(&ui, "Allow burning");
    press(&ui, " ");
    assert!(app.settings().allow_writing);
    assert_eq!(s.get_opt_ins_on(), 1);
    // A speed that does not check out is named.
    s.invoke_set_flag("allow_drive_state".into(), true);
    s.invoke_set_text("read_speed".into(), "fastest".into());
    assert!(!s.get_drive_state_errors().is_empty());
    // Alerts: nothing to save until something changed; a channel that
    // cannot be switched on stays pending with the error.
    s.set_tab(2);
    assert!(!s.get_can_save_alerts());
    s.invoke_alert_edit("webhook.enabled".into(), "true".into());
    s.invoke_alert_edit("ntfy.topic".into(), "new-topic".into());
    assert!(s.get_webhook());
    tab_to(&ui, "Save alerts");
    press(&ui, Key::Return);
    wait(&ui, "the save", |ui| {
        !ui.global::<SettingsState>().get_alerts_busy()
    });
    assert_eq!(s.get_alert_tone(), Tone::Bad);
    assert!(
        s.get_alert_text().contains("webhook"),
        "{}",
        s.get_alert_text()
    );
    assert!(app.pages.settings.state.borrow().alerts_dirty());
    // The test alert.
    tab_to(&ui, "Send a test alert");
    press(&ui, Key::Return);
    wait(&ui, "the test alert", |ui| {
        ui.global::<SettingsState>().get_alert_tone() == Tone::Good
    });
    // The background service needs the library folder.
    s.set_tab(1);
    s.invoke_set_service(true);
    wait(&ui, "the service", |ui| {
        !ui.global::<SettingsState>().get_service_busy()
    });
    assert_eq!(s.get_service_tone(), Tone::Bad);
    pages::settings::set_folder(&app, "archive_library", Some("/home/user/Library".into()));
    assert_eq!(s.get_library_folder(), "/home/user/Library");
    assert_eq!(
        app.pages.library.state.borrow().root.as_deref(),
        Some(std::path::Path::new("/home/user/Library"))
    );
}

// ==== settings (end) ====

// ==== about (begin) ====

#[test]
fn about_lists_the_licences_and_makes_a_bundle() {
    let (ui, app) = setup("about");
    let s = ui.global::<AboutState>();
    assert!(s.get_version().len() > 3);
    assert!(s.get_crate_total() > 100);
    assert!(
        s.get_licence_text().contains("License"),
        "{}",
        s.get_licence_text()
    );
    // The search field, then the list from the keyboard.
    tab_to(&ui, "Search the crates");
    for c in "slint".chars() {
        press(&ui, c.to_string());
    }
    wait(&ui, "the filter", |ui| {
        ui.global::<AboutState>().get_query() == "slint"
    });
    assert!(s.get_crate_total() > 0);
    assert!(s.get_crate_total() < 40);
    assert!(s.get_licence_text().to_lowercase().contains("slint"));
    // The bundle (the demo backend writes nothing).
    pages::about::bundle_into(&app, PathBuf::from("/home/user"));
    assert!(s.get_bundling());
    wait(&ui, "the bundle", |ui| {
        ui.global::<AboutState>().get_has_bundle()
    });
    assert!(
        s.get_bundle_text().contains("5 files"),
        "{}",
        s.get_bundle_text()
    );
    pages::about::bundle_into(&app, PathBuf::from("/proc"));
    wait(&ui, "the refusal", |ui| {
        ui.global::<AboutState>().get_bundle_tone() == Tone::Bad
    });
}

// ==== about (end) ====

// ==== fbackup (begin) ====
// The demo backend's jobs, sorted: documents (partial), music (failed,
// its disk is not there), new-camera (never), old-laptop (stopped), photos
// (ok), projects (missed), videos (running). Nothing is backed up,
// restored or removed and no timer is touched.

fn fb_ready(page_delay: Duration) -> (AppWindow, Rc<App>) {
    let (ui, app) = setup_with("fbackup", page_delay);
    wait(&ui, "the jobs and snapshots", |ui| {
        let s = ui.global::<FbackupState>();
        s.get_job_total() == 7 && s.get_snapshot_total() > 0
    });
    // The lists show these rows (no renderer asks for them here).
    let s = ui.global::<FbackupState>();
    s.invoke_jobs_window(0, 50);
    s.invoke_snapshots_window(0, 50);
    s.invoke_results_window(0, 50);
    s.invoke_decisions_window(0, 50);
    (ui, app)
}

fn fb_job(name: &str) -> i32 {
    let jobs = [
        "documents",
        "music",
        "new-camera",
        "old-laptop",
        "photos",
        "projects",
        "videos",
    ];
    jobs.iter().position(|j| *j == name).expect("the demo job") as i32
}

#[test]
fn fbackup_from_the_keyboard() {
    let (ui, _app) = fb_ready(Duration::ZERO);
    let s = ui.global::<FbackupState>();
    assert_eq!(s.get_job_name(), "documents");
    assert!(s.get_jobs().row_data(0).unwrap().badge == "PARTIAL");
    // Every health state shows.
    let badges: Vec<String> = (0..s.get_jobs().row_count())
        .map(|i| s.get_jobs().row_data(i).unwrap().badge.to_string())
        .collect();
    for b in [
        "OK",
        "PARTIAL",
        "FAILED",
        "STOPPED",
        "MISSED",
        "NEVER RUN",
        "RUNNING",
    ] {
        assert!(badges.iter().any(|x| x == b), "{b} in {badges:?}");
    }
    // Tab reaches the controls.
    tab_to(&ui, "Run now");
    tab_to(&ui, "Backup jobs");
    press(&ui, Key::DownArrow);
    wait(&ui, "the other job", |ui| {
        ui.global::<FbackupState>().get_job_name() == "music"
    });
    wait(&ui, "its snapshots", |ui| {
        ui.global::<FbackupState>()
            .get_snapshots_note()
            .contains("not there")
    });
    assert_eq!(s.get_snapshot_total(), 0);
    tab_to(&ui, "Run on a schedule");
    tab_to(&ui, "SNAPSHOTS");
    tab_to(&ui, "RETENTION");
    press(&ui, Key::Return);
    assert_eq!(s.get_tab(), 2);
    tab_to(&ui, "Dry run");
    // Ctrl+Return runs the selected job.
    s.invoke_select_job(0);
    assert_eq!(s.get_job_name(), "documents");
    ctrl(&ui, Key::Return);
    wait(&ui, "the backup", |ui| {
        let s = ui.global::<FbackupState>();
        !s.get_busy() && s.get_word() != "READY"
    });
    assert_eq!(s.get_word(), "DAMAGED");
    assert_eq!(s.get_result_total(), 2);
    assert_eq!(s.get_results().row_data(0).unwrap().badge, "NOT READ");
    // The running job cannot be started twice.
    s.invoke_select_job(fb_job("videos"));
    assert!(!s.get_can_run());
    assert!(s.get_run_hint().contains("running already"));
}

#[test]
fn fbackup_stop_asks_first() {
    let (ui, _app) = fb_ready(Duration::from_millis(60));
    let s = ui.global::<FbackupState>();
    ctrl(&ui, Key::Return);
    assert!(s.get_busy());
    assert_eq!(s.get_word(), "WORKING");
    ctrl(&ui, ".");
    let a = ui.global::<AppState>();
    assert!(a.get_dialog_shown());
    assert_eq!(a.get_dialog_confirm(), "Stop backup");
    // Still running while the question is open.
    assert!(s.get_busy());
    a.invoke_dialog_confirmed();
    wait(&ui, "the stop", |ui| {
        !ui.global::<FbackupState>().get_busy()
    });
    assert_eq!(s.get_word(), "STOPPED");
}

#[test]
fn fbackup_prune_needs_a_dry_run_then_confirm() {
    let (ui, _app) = fb_ready(Duration::ZERO);
    let s = ui.global::<FbackupState>();
    let a = ui.global::<AppState>();
    s.invoke_select_job(fb_job("photos"));
    s.set_tab(2);
    assert!(!s.get_can_prune());
    assert!(s.get_prune_hint().contains("dry run"));
    s.invoke_prune();
    assert!(!a.get_dialog_shown(), "no prune without a dry run");
    tab_to(&ui, "Dry run");
    press(&ui, Key::Return);
    wait(&ui, "the dry run", |ui| {
        let s = ui.global::<FbackupState>();
        !s.get_busy() && s.get_decision_total() > 0
    });
    // Every row (the list shows as many as fit).
    s.invoke_decisions_window(0, 50);
    let removes = (0..s.get_decisions().row_count())
        .filter(|&i| s.get_decisions().row_data(i).unwrap().badge == "REMOVE")
        .count();
    assert!(removes > 0);
    assert_eq!(s.get_word(), "PREVIEW", "a dry run is never done");
    assert!(s.get_can_prune());
    // A changed rule needs a new dry run.
    s.invoke_set_keep(1, 6);
    assert!(!s.get_can_prune());
    s.invoke_set_keep(1, 7);
    assert!(s.get_can_prune());
    // Prune asks first; Cancel changes nothing.
    tab_to(&ui, "Prune");
    press(&ui, Key::Return);
    assert!(a.get_dialog_shown());
    assert_eq!(a.get_dialog_confirm(), "Remove snapshots");
    a.invoke_dialog_cancelled();
    assert!(!s.get_busy());
    s.invoke_prune();
    assert!(a.get_dialog_shown());
    a.invoke_dialog_confirmed();
    wait(&ui, "the prune", |ui| {
        let s = ui.global::<FbackupState>();
        !s.get_busy() && s.get_headline().contains("removed")
    });
    assert_eq!(s.get_word(), "COMPLETE");
    assert!(!s.get_can_prune(), "the next prune needs a new dry run");
}

#[test]
fn fbackup_restore_refuses_a_folder_with_files() {
    let (ui, app) = fb_ready(Duration::ZERO);
    let s = ui.global::<FbackupState>();
    let dir = std::env::temp_dir().join(format!("ds-fbackup-ui-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("keep.txt"), b"mine").unwrap();
    pages::fbackup::set_target(&app, dir.clone());
    assert!(!s.get_can_restore());
    assert!(
        s.get_restore_hint().contains("not empty"),
        "{}",
        s.get_restore_hint()
    );
    s.invoke_restore();
    assert!(!s.get_busy());
    // A new folder is fine (the demo writes nothing).
    let new = dir.join("restored");
    pages::fbackup::set_target(&app, new.clone());
    assert!(s.get_can_restore());
    tab_to(&ui, "Snapshots");
    press(&ui, Key::DownArrow);
    assert_eq!(s.get_snapshot_current(), 1);
    tab_to(&ui, "Restore snapshot");
    press(&ui, Key::Return);
    wait(&ui, "the restore", |ui| {
        ui.global::<FbackupState>().get_has_restored()
    });
    assert_eq!(s.get_word(), "DAMAGED", "{}", s.get_headline());
    assert_eq!(s.get_results().row_data(0).unwrap().badge, "DAMAGED");
    assert!(!new.exists());
    assert!(
        s.get_target().is_empty(),
        "the next restore needs a new folder"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn fbackup_schedule_and_new_job() {
    let (ui, app) = fb_ready(Duration::ZERO);
    let s = ui.global::<FbackupState>();
    // The schedule goes through the demo backend: no timer is touched.
    s.invoke_select_job(fb_job("new-camera"));
    assert!(!s.get_schedule_on());
    s.invoke_set_schedule(true);
    wait(&ui, "the schedule", |ui| {
        let s = ui.global::<FbackupState>();
        s.get_schedule_on() && !s.get_schedule_busy()
    });
    assert!(s.get_schedule_text().contains("timer"));
    // A new job.
    s.invoke_open_new(true);
    assert!(!s.get_can_add());
    s.invoke_set_new_name("photos".into());
    assert!(s.get_add_hint().contains("already"));
    s.invoke_set_new_name("letters".into());
    pages::fbackup::set_new_repo(&app, PathBuf::from("/media/user/Backup/repo"));
    pages::fbackup::add_new_paths(&app, vec![PathBuf::from("/home/user/Letters")]);
    assert!(s.get_can_add(), "{}", s.get_add_hint());
    tab_to(&ui, "Save job");
    press(&ui, Key::Return);
    wait(&ui, "the new job", |ui| {
        ui.global::<FbackupState>().get_job_total() == 8
    });
    assert_eq!(s.get_job_name(), "letters");
    assert!(!s.get_new_open());
    assert!(!s.get_schedule_on(), "a new job has no schedule");
}

/// The snapshot browser from the keyboard: open, into a folder, up, one
/// file chosen and restored alone (the demo writes nothing).
#[test]
fn fbackup_browse_and_restore_one_file() {
    let (ui, app) = fb_ready(Duration::ZERO);
    let s = ui.global::<FbackupState>();
    s.invoke_select_job(fb_job("photos"));
    wait(&ui, "the snapshots", |ui| {
        ui.global::<FbackupState>().get_snapshot_total() > 0
    });
    tab_to(&ui, "Snapshots");
    press(&ui, Key::DownArrow);
    tab_to(&ui, "Browse files");
    press(&ui, Key::Return);
    wait(&ui, "the top of the snapshot", |ui| {
        let s = ui.global::<FbackupState>();
        s.get_browsing() && s.get_entry_total() == 2
    });
    s.invoke_entries_window(0, 50);
    assert_eq!(s.get_entries().row_data(0).unwrap().title, "Pictures");
    assert!(s.get_browse_top());
    tab_to(&ui, "Files in the snapshot");
    press(&ui, Key::DownArrow);
    press(&ui, Key::UpArrow);
    press(&ui, Key::Return);
    wait(&ui, "Pictures", |ui| {
        ui.global::<FbackupState>()
            .get_browse_path()
            .ends_with("/Pictures")
    });
    s.invoke_entries_window(0, 50);
    // Into 2025: the incomplete snapshot's damaged files show.
    s.invoke_enter_entry(1);
    wait(&ui, "2025", |ui| {
        ui.global::<FbackupState>()
            .get_browse_path()
            .ends_with("/Pictures/2025")
    });
    s.invoke_entries_window(0, 50);
    let badges: Vec<String> = (0..s.get_entries().row_count())
        .map(|i| s.get_entries().row_data(i).unwrap().badge.to_string())
        .collect();
    assert_eq!(badges.iter().filter(|b| *b == "DAMAGED").count(), 2);
    // Nothing chosen: the folder shown is what Restore takes.
    assert_eq!(s.get_restore_text(), "Restore 2025");
    s.invoke_select_entry(0);
    assert_eq!(s.get_restore_text(), "Restore beach-01.jpg");
    let new = std::env::temp_dir().join(format!("ds-fbackup-one-{}", std::process::id()));
    pages::fbackup::set_target(&app, new.clone());
    tab_to(&ui, "Restore beach-01.jpg");
    press(&ui, Key::Return);
    wait(&ui, "the restore", |ui| {
        ui.global::<FbackupState>().get_has_restored()
    });
    assert_eq!(s.get_word(), "COMPLETE", "{}", s.get_headline());
    assert!(
        s.get_headline().contains("Restored 1 files") || s.get_headline().contains("Restored 1 ")
    );
    assert!(!new.exists(), "the demo writes nothing");
    // Up, then back to the list.
    tab_to(&ui, "Up");
    press(&ui, Key::Return);
    wait(&ui, "Pictures again", |ui| {
        ui.global::<FbackupState>()
            .get_browse_path()
            .ends_with("/Pictures")
    });
    tab_to(&ui, "Snapshots");
    press(&ui, Key::Return);
    assert!(!s.get_browsing());
    assert_eq!(s.get_restore_text(), "Restore snapshot");
}

/// Edit a job, store its keep rules, delete it: the question says the
/// repository stays, and Keep the job changes nothing.
#[test]
fn fbackup_edit_keep_rules_and_delete() {
    let (ui, app) = fb_ready(Duration::ZERO);
    let s = ui.global::<FbackupState>();
    let a = ui.global::<AppState>();
    s.invoke_select_job(fb_job("photos"));
    tab_to(&ui, "Edit job");
    press(&ui, Key::Return);
    assert!(s.get_editing() && s.get_new_open());
    assert_eq!(s.get_new_exclude(), "*.tmp, .thumbnails/");
    assert!(s.get_can_add(), "{}", s.get_add_hint());
    s.invoke_set_new_exclude("*.tmp".into());
    pages::fbackup::add_new_paths(&app, vec![PathBuf::from("/home/user/Scans")]);
    tab_to(&ui, "Save changes");
    press(&ui, Key::Return);
    wait(&ui, "the saved job", |ui| {
        !ui.global::<FbackupState>().get_new_open()
    });
    assert!(
        a.get_toast_text().contains("saved"),
        "{}",
        a.get_toast_text()
    );
    assert_eq!(s.get_job_total(), 7, "an edit adds no job");
    let details: Vec<String> = s
        .get_details()
        .iter()
        .map(|d| d.value.to_string())
        .collect();
    assert!(
        details.iter().any(|d| d.contains("/home/user/Scans")),
        "{details:?}"
    );
    // Keep rules: photos stores 7 daily, 4 weekly, 12 monthly.
    s.set_tab(2);
    assert!(!s.get_can_save_keep());
    assert!(s.get_keep_note().contains("7 daily"));
    s.invoke_set_keep(0, 3);
    assert!(s.get_can_save_keep());
    tab_to(&ui, "Save as the job's rules");
    press(&ui, Key::Return);
    wait(&ui, "the stored rules", |ui| {
        ui.global::<AppState>()
            .get_toast_text()
            .contains("from now on")
    });
    assert!(
        a.get_toast_text().contains("3 last"),
        "{}",
        a.get_toast_text()
    );
    assert!(!s.get_can_save_keep());
    // Delete asks first and names the repository that is kept.
    tab_to(&ui, "Delete job");
    press(&ui, Key::Return);
    assert!(a.get_dialog_shown());
    assert_eq!(a.get_dialog_confirm(), "Delete job");
    assert!(a.get_dialog_body().contains("NOT deleted"));
    assert!(a.get_dialog_body().contains("/media/user/Backup/repo"));
    a.invoke_dialog_cancelled();
    assert_eq!(s.get_job_total(), 7);
    s.invoke_delete_job();
    a.invoke_dialog_confirmed();
    wait(&ui, "the delete", |ui| {
        ui.global::<FbackupState>().get_job_total() == 6
    });
    assert!(
        a.get_toast_text().contains("are kept"),
        "{}",
        a.get_toast_text()
    );
    assert_ne!(s.get_job_name(), "photos");
    // A running job cannot be deleted.
    s.invoke_select_job(5);
    assert_eq!(s.get_job_name(), "videos");
    assert!(!s.get_can_delete());
}

// ==== fbackup (end) ====

// ==== fixes (begin) ====

/// Drives links to Diagnose; Diagnose's next step picks the drive on Disc
/// backup.
#[test]
fn drives_to_diagnose_to_backup() {
    let (ui, app) = setup("drives");
    wait(&ui, "the device list", |ui| {
        ui.global::<DrivesState>().get_has_device()
    });
    let node = ui.global::<DrivesState>().get_node().to_string();
    assert_eq!(node, "/dev/sr1");
    tab_to(&ui, "Diagnose");
    press(&ui, Key::Return);
    assert_eq!(ui.global::<AppState>().get_page(), "diagnose");
    wait(&ui, "the diagnosis", |ui| {
        ui.global::<DiagnoseState>().get_has_view()
    });
    let d = ui.global::<DiagnoseState>();
    assert!(
        d.get_next_label().contains("Back Up"),
        "{}",
        d.get_next_label()
    );
    d.invoke_next();
    assert_eq!(ui.global::<AppState>().get_page(), "backup");
    // The drive list arrives later: the diagnosed drive is chosen.
    let mut drives = drivesalvage_gui::backend::demo::demo_drives();
    drives.reverse();
    app.backup.borrow_mut().set_drives(drives);
    assert_eq!(
        app.backup.borrow().selected_drive().unwrap().device,
        PathBuf::from("/dev/sr1")
    );
}

/// The Files page names one txg: the one the pool was read at.
#[test]
fn zfs_txg_is_the_same_everywhere() {
    use drivesalvage_gui::files::Mode;
    let (ui, app) = setup("files");
    let f = ui.global::<FilesState>();
    pages::files::open_image(&app, PathBuf::from("/home/user/Rescue/zfs-member-1.img"));
    wait(&ui, "the pool", |ui| {
        ui.global::<FilesState>().get_txgs().row_count() > 1
    });
    assert_eq!(app.pages.files.state.borrow().mode, Mode::Zfs);
    assert!(
        f.get_source_text().contains("read at 48212"),
        "{}",
        f.get_source_text()
    );
    assert!(f.get_txgs().row_data(0).unwrap().contains("48212"));
    ctrl(&ui, Key::Return);
    wait(&ui, "the listing", |ui| {
        ui.global::<FilesState>().get_has_tree()
    });
    let notes: Vec<String> = f.get_notes().iter().map(|s| s.to_string()).collect();
    assert!(notes.iter().any(|n| n.contains("txg 48212")), "{notes:?}");
    assert!(!notes.iter().any(|n| n.contains("txg 48213")), "{notes:?}");
}

// ==== fixes (end) ====
