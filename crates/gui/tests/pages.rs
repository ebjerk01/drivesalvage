// SPDX-License-Identifier: GPL-3.0-or-later
//! UI tests of the pages beyond Disc backup (Disc library, Audio CD, Drives,
//! Work log) with Slint's testing backend (no window, no display) and the
//! demo backend: each page's state machine driven from the keyboard, the
//! focus order and the worker threads' answers.

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::demo::{DemoBackend, DEMO_BLOCKS};
use drivesalvage_gui::ui::{
    AppState, AppWindow, AudioState, DrivesState, FocusTrace, LibraryState, PagePhase, WorklogState,
};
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
    for _ in 0..80 {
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

#[test]
fn work_log_from_the_keyboard() {
    let (ui, _app) = setup("worklog");
    let s = ui.global::<WorklogState>();
    wait(&ui, "the job index", |ui| {
        ui.global::<WorklogState>().get_job_total() > 0
    });
    assert_eq!(s.get_job_total(), 10);
    assert_eq!(s.get_job_current(), 0);
    assert!(s.get_has_job());
    // The search box, the filters, the list, the job, the log: in order.
    let order = tab_to(&ui, "Jobs");
    assert!(order.iter().any(|f| f == "Search jobs"), "{order:?}");
    assert!(order.iter().any(|f| f == "Show jobs"), "{order:?}");
    assert!(order.iter().any(|f| f == "Kind"), "{order:?}");
    // Down selects the next job and reads its work log.
    press(&ui, Key::DownArrow);
    assert_eq!(s.get_job_current(), 1);
    wait(&ui, "the work log", |ui| {
        ui.global::<WorklogState>().get_line_total() > 0
    });
    assert!(s.get_job_title().contains("HOLIDAY_2024"));
    assert_eq!(s.get_job_word(), "DAMAGED");
    let all = s.get_line_total();
    // Only problems.
    let after = tab_to(&ui, "Only problems");
    assert!(after.iter().any(|f| f == "Open folder"), "{after:?}");
    assert!(
        after.iter().any(|f| f == "Search the work log"),
        "{after:?}"
    );
    press(&ui, " ");
    assert!(s.get_only_problems());
    assert!(s.get_line_total() > 0 && s.get_line_total() < all);
    // The filter: Problems shows the failed, the stopped and the damaged job.
    tab_to(&ui, "Show jobs");
    press(&ui, Key::RightArrow);
    assert_eq!(s.get_filter(), 1);
    assert_eq!(s.get_job_total(), 3);
    // A search narrows the list; Escape in the box clears it.
    s.invoke_set_search("wedding".into());
    assert_eq!(s.get_job_total(), 1);
    s.invoke_set_search("".into());
    assert_eq!(s.get_job_total(), 3);
    // F5 reads the index again and keeps the filter.
    press(&ui, Key::F5);
    wait(&ui, "the reload", |ui| {
        ui.global::<WorklogState>().get_job_total() == 3
    });
}

#[test]
fn drives_from_the_keyboard() {
    let (ui, _app) = setup("drives");
    let s = ui.global::<DrivesState>();
    wait(&ui, "the device list and the first details", |ui| {
        ui.global::<DrivesState>().get_has_details()
    });
    assert_eq!(s.get_device_total(), 4);
    assert_eq!(s.get_title(), "DSTEST Virtual BD-RE");
    assert!(s.get_optical());
    assert!(s.get_headline().starts_with("Answers normally"));
    tab_to(&ui, "Drives and disks");
    press(&ui, Key::End);
    assert_eq!(s.get_device_current(), 3);
    assert!(s.get_busy());
    wait(&ui, "the disk's details", |ui| {
        !ui.global::<DrivesState>().get_busy()
    });
    assert_eq!(s.get_health_word(), "FAILING");
    assert!(s.get_has_health());
    // Check again, from the keyboard.
    tab_to(&ui, "Check again");
    press(&ui, Key::Return);
    assert!(s.get_busy());
    wait(&ui, "the second read", |ui| {
        !ui.global::<DrivesState>().get_busy()
    });
    // The second optical drive does not answer: an error, not a hang.
    tab_to(&ui, "Drives and disks");
    press(&ui, Key::Home);
    press(&ui, Key::DownArrow);
    wait(&ui, "the error", |ui| {
        !ui.global::<DrivesState>().get_busy()
    });
    assert!(!s.get_has_details());
    assert!(s.get_headline().contains("did not answer"));
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ds-gui-pages-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn audio_cd_rip_from_the_keyboard() {
    let (ui, app) = setup("audio");
    let s = ui.global::<AudioState>();
    wait(&ui, "the disc", |ui| {
        ui.global::<AudioState>().get_has_disc()
    });
    assert_eq!(s.get_album(), "Demo Album");
    assert_eq!(s.get_tracks().row_count(), 8);
    // Without a folder the rip cannot start, and says why.
    assert!(!s.get_can_start());
    assert!(s.get_start_hint().contains("folder"));
    let dir = temp_dir("audio");
    drivesalvage_gui::pages::audio::set_folder(&app, dir.clone());
    assert!(s.get_can_start(), "{}", s.get_start_hint());
    // The settings in Tab order: mode, offset, format, the online lookups.
    let order = tab_to(&ui, "Rip mode");
    assert!(
        order
            .iter()
            .any(|f| f == "Drive" || f.starts_with("Read disc")),
        "{order:?}"
    );
    press(&ui, Key::RightArrow);
    assert_eq!(s.get_mode(), 1, "Test & copy");
    press(&ui, Key::LeftArrow);
    assert_eq!(s.get_mode(), 0);
    let after = tab_to(&ui, "Names from MusicBrainz");
    assert!(after.iter().any(|f| f == "File format"), "{after:?}");
    assert!(
        after
            .iter()
            .any(|f| f.starts_with("Check with AccurateRip")),
        "{after:?}"
    );
    // Online lookups are off until turned on; on, names are asked for.
    assert!(!s.get_musicbrainz());
    press(&ui, " ");
    assert!(s.get_musicbrainz());
    // Two editions and a compilation match the demo disc: a chooser,
    // reachable from the keyboard; the CD-TEXT names stay until a choice.
    wait(&ui, "the matches", |ui| {
        ui.global::<AudioState>().get_candidates().row_count() == 4
    });
    assert_ne!(s.get_album(), "Demo Album (Remastered)");
    tab_to(&ui, "MusicBrainz release");
    s.invoke_choose_release(1);
    wait(&ui, "the names", |ui| {
        ui.global::<AudioState>().get_album() == "Demo Album (Remastered)"
    });
    assert_eq!(s.get_release(), 1);
    assert!(
        s.get_names_text().contains("one of 3 matches"),
        "{}",
        s.get_names_text()
    );
    // Start rip; the demo disc has one unconfirmed position.
    tab_to(&ui, "Start rip");
    press(&ui, Key::Return);
    assert!(s.get_busy());
    wait(&ui, "the rip", |ui| {
        ui.global::<AudioState>().get_phase() == PagePhase::Problems
    });
    assert!(s.get_has_result());
    assert_eq!(s.get_suspicious().row_count(), 1);
    let t1 = s.get_tracks().row_data(0).unwrap();
    assert_eq!(t1.badge, "OK");
    assert!(t1.crc.contains("test = copy"), "{}", t1.crc);
    let t4 = s.get_tracks().row_data(3).unwrap();
    assert_eq!(t4.badge, "SUSPICIOUS");
    assert!(t4.line2.contains("did not agree"), "{}", t4.line2);
    assert!(s.get_has_map());
    // The sector map tab: the unconfirmed position is unreadable there.
    tab_to(&ui, "SECTOR MAP");
    press(&ui, Key::Return);
    assert_eq!(s.get_tab(), 1);
    app::pump();
    assert!(s
        .get_map_cells()
        .iter()
        .any(|c| c == drivesalvage_gui::ui::CellState::Bad));
    tab_to(&ui, "TRACKS");
    press(&ui, Key::Return);
    // The track list from the keyboard.
    tab_to(&ui, "Tracks");
    press(&ui, Key::End);
    assert_eq!(s.get_track(), 7);
    press(&ui, Key::Home);
    assert_eq!(s.get_track(), 0);
    // Verify the files.
    tab_to(&ui, "PROBLEMS");
    press(&ui, Key::Return);
    assert_eq!(s.get_tab(), 2);
    tab_to(&ui, "Verify files");
    press(&ui, Key::Return);
    wait(&ui, "the verification", |ui| {
        ui.global::<AudioState>().get_verified() != ""
    });
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn audio_cd_stop_asks_first_and_keeps_nothing() {
    let (ui, app) = setup_with("audio", Duration::from_millis(15));
    let s = ui.global::<AudioState>();
    let a = ui.global::<AppState>();
    wait(&ui, "the disc", |ui| {
        ui.global::<AudioState>().get_has_disc()
    });
    let dir = temp_dir("audio-stop");
    drivesalvage_gui::pages::audio::set_folder(&app, dir.clone());
    ctrl(&ui, Key::Return);
    assert_eq!(s.get_phase(), PagePhase::Working);
    // Escape keeps ripping.
    ctrl(&ui, ".");
    assert!(a.get_dialog_shown());
    press(&ui, Key::Escape);
    assert!(!a.get_dialog_shown());
    assert_eq!(s.get_phase(), PagePhase::Working);
    // Confirmed, it stops and keeps nothing.
    ctrl(&ui, ".");
    a.invoke_dialog_confirmed();
    assert_eq!(s.get_phase(), PagePhase::Stopping);
    wait(&ui, "the stop", |ui| {
        ui.global::<AudioState>().get_phase() == PagePhase::Idle
    });
    assert!(
        s.get_headline().contains("nothing was kept"),
        "{}",
        s.get_headline()
    );
    assert!(!s.get_has_map());
    // The other demo drive has no disc: an error, and no rip.
    s.invoke_select_drive(1);
    wait(&ui, "the empty drive", |ui| {
        !ui.global::<AudioState>().get_reading()
    });
    assert!(!s.get_has_disc());
    assert!(s.get_headline().contains("no medium"));
    assert!(!s.get_can_start());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn disc_library_batch_from_the_keyboard() {
    let (ui, app) = setup("library");
    let s = ui.global::<LibraryState>();
    wait(&ui, "the drives", |ui| {
        ui.global::<LibraryState>().get_drives().row_count() >= 2
    });
    // Without a library folder the batch cannot start, and says why.
    assert!(!s.get_can_start());
    assert!(
        s.get_start_hint().contains("folder"),
        "{}",
        s.get_start_hint()
    );
    let dir = temp_dir("library");
    drivesalvage_gui::pages::library::set_folder(&app, dir.clone());
    wait(&ui, "the catalogue", |ui| {
        ui.global::<LibraryState>().get_entry_total() > 0
    });
    assert!(s.get_can_start(), "{}", s.get_start_hint());
    let total = s.get_entry_total();
    // The batch settings are reachable from the keyboard.
    tab_to(&ui, "Preset");
    tab_to(&ui, "Batch name");
    tab_to(&ui, "Start batch");
    press(&ui, Key::Return);
    assert!(s.get_busy());
    assert_eq!(s.get_phase(), PagePhase::Working);
    wait(&ui, "the batch", |ui| {
        !ui.global::<LibraryState>().get_busy()
    });
    assert_eq!(
        s.get_phase(),
        PagePhase::Problems,
        "the demo batch has a failed disc"
    );
    assert!(s.get_cards().row_count() >= 2);
    assert!(s.get_queue_total() > 0);
    assert!(
        s.get_headline().contains("no new disc"),
        "{}",
        s.get_headline()
    );
    // The catalogue: search from the keyboard.
    tab_to(&ui, "CATALOGUE");
    press(&ui, Key::Return);
    assert_eq!(s.get_tab(), 1);
    tab_to(&ui, "Search the catalogue");
    for c in "wedding".chars() {
        press(&ui, c.to_string());
    }
    assert_eq!(s.get_entry_total(), 1);
    assert!(s.get_has_entry());
    assert_eq!(s.get_entry_check_tone(), drivesalvage_gui::ui::Tone::Bad);
    for _ in 0..7 {
        press(&ui, Key::Backspace);
    }
    assert_eq!(s.get_entry_total(), total);
    // The reports.
    tab_to(&ui, "REPORTS");
    press(&ui, Key::Return);
    assert_eq!(s.get_tab(), 2);
    assert!(s.get_report_total() > 0);
    s.invoke_select_report(0);
    wait(&ui, "the report", |ui| {
        ui.global::<LibraryState>().get_has_report()
    });
    assert!(s.get_report_discs().row_count() > 0);
    // The bit-rot check.
    tab_to(&ui, "BIT-ROT CHECK");
    press(&ui, Key::Return);
    assert_eq!(s.get_tab(), 3);
    tab_to(&ui, "Check library");
    press(&ui, Key::Return);
    wait(&ui, "the check", |ui| {
        let s = ui.global::<LibraryState>();
        !s.get_checking() && s.get_check_verdict() != ""
    });
    assert!(
        s.get_check_verdict().contains("WEDDING_2019"),
        "{}",
        s.get_check_verdict()
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn disc_library_stop_asks_first() {
    let (ui, app) = setup_with("library", Duration::from_millis(15));
    let s = ui.global::<LibraryState>();
    let a = ui.global::<AppState>();
    // The sidebar's drive rows (Disc backup's drive list).
    app.handle(drivesalvage_gui::runner::Msg::Drives(
        drivesalvage_gui::backend::demo::demo_drives(),
        None,
    ));
    wait(&ui, "the drives", |ui| {
        ui.global::<LibraryState>().get_drives().row_count() >= 2
    });
    let dir = temp_dir("library-stop");
    drivesalvage_gui::pages::library::set_folder(&app, dir.clone());
    wait(&ui, "the catalogue", |ui| {
        ui.global::<LibraryState>().get_can_start()
    });
    ctrl(&ui, Key::Return);
    assert_eq!(s.get_phase(), PagePhase::Working);
    // The sidebar says which job holds the drives.
    app.pump();
    let rows: Vec<String> = a
        .get_drives()
        .iter()
        .map(|d| format!("{} {}", d.device, d.state))
        .collect();
    assert!(
        rows.iter().any(|r| r.ends_with("Library · reading")),
        "{rows:?}"
    );
    // Escape keeps the batch going.
    ctrl(&ui, ".");
    assert!(a.get_dialog_shown());
    press(&ui, Key::Escape);
    assert!(!a.get_dialog_shown());
    assert_eq!(s.get_phase(), PagePhase::Working);
    ctrl(&ui, ".");
    a.invoke_dialog_confirmed();
    assert_eq!(s.get_phase(), PagePhase::Stopping);
    wait(&ui, "the stop", |ui| {
        !ui.global::<LibraryState>().get_busy()
    });
    assert!(s.get_headline().contains("stopped"), "{}", s.get_headline());
    // The batch settings can be changed again.
    assert!(s.get_options_enabled());
    let _ = std::fs::remove_dir_all(dir);
}

fn library_ready(tag: &str) -> (AppWindow, Rc<App>, std::path::PathBuf) {
    let (ui, app) = setup("library");
    wait(&ui, "the drives", |ui| {
        ui.global::<LibraryState>().get_drives().row_count() >= 2
    });
    let dir = temp_dir(tag);
    drivesalvage_gui::pages::library::set_folder(&app, dir.clone());
    wait(&ui, "the catalogue", |ui| {
        ui.global::<LibraryState>().get_entry_total() > 0
    });
    (ui, app, dir)
}

/// Presets saved (a name in use asks first) and deleted, a disc's notes,
/// the HTML export (never into a folder with files) and a rebuild, from
/// the keyboard. The demo backend writes nothing.
#[test]
fn disc_library_presets_notes_export_and_rebuild() {
    let (ui, _app, dir) = library_ready("library-more");
    let s = ui.global::<LibraryState>();
    let a = ui.global::<AppState>();
    // Presets.
    assert!(!s.get_can_save_preset());
    tab_to(&ui, "Save these settings as a preset");
    for c in "Box set".chars() {
        press(&ui, c.to_string());
    }
    assert!(s.get_can_save_preset());
    assert_eq!(s.get_save_preset_text(), "Save as preset");
    tab_to(&ui, "Save as preset");
    press(&ui, Key::Return);
    wait(&ui, "the saved preset", |ui| {
        ui.global::<AppState>().get_toast_text().contains("saved")
    });
    let first = s.get_presets().row_data(1).unwrap().to_string();
    s.invoke_set_preset_name(first.clone().into());
    assert_eq!(s.get_save_preset_text(), "Replace preset…");
    s.invoke_save_preset();
    assert!(a.get_dialog_shown(), "a name in use asks first");
    assert_eq!(a.get_dialog_confirm(), "Replace preset");
    a.invoke_dialog_cancelled();
    // Delete the chosen preset: asks first.
    assert!(!s.get_can_delete_preset());
    s.invoke_set_preset(1);
    assert!(s.get_can_delete_preset());
    tab_to(&ui, "Delete preset");
    press(&ui, Key::Return);
    assert_eq!(a.get_dialog_confirm(), "Delete preset");
    a.invoke_dialog_confirmed();
    wait(&ui, "the deleted preset", |ui| {
        ui.global::<AppState>().get_toast_text().contains("deleted")
    });
    assert_eq!(s.get_preset(), 0);
    // Notes of the selected disc.
    s.set_tab(1);
    s.invoke_select_entry(0);
    tab_to(&ui, "Edit notes");
    press(&ui, Key::Return);
    assert!(s.get_note_open());
    assert_eq!(s.get_note_title(), "Wedding, June 2019");
    tab_to(&ui, "Notes");
    for c in "Box 3".chars() {
        press(&ui, c.to_string());
    }
    press(&ui, Key::Return);
    wait(&ui, "the saved notes", |ui| {
        !ui.global::<LibraryState>().get_note_open()
    });
    assert_eq!(s.get_entry_notes(), "Box 3");
    // Export: a folder with files is refused, a new one is fine.
    std::fs::write(dir.join("keep.txt"), b"mine").unwrap();
    drivesalvage_gui::pages::library::export_html(&_app, dir.clone());
    wait(&ui, "the refused export", |ui| {
        !ui.global::<LibraryState>().get_chore_result().is_empty()
    });
    assert!(
        s.get_chore_result().contains("not empty"),
        "{}",
        s.get_chore_result()
    );
    assert!(!s.get_has_export());
    drivesalvage_gui::pages::library::export_html(&_app, dir.join("page"));
    wait(&ui, "the export", |ui| {
        ui.global::<LibraryState>().get_has_export()
    });
    assert!(s.get_chore_result().contains("Catalogue page written"));
    assert!(!dir.join("page").exists(), "the demo writes nothing");
    // Rebuild from the keyboard.
    tab_to(&ui, "Rebuild catalogue");
    press(&ui, Key::Return);
    wait(&ui, "the rebuild", |ui| {
        let s = ui.global::<LibraryState>();
        !s.get_chore_running() && s.get_chore_result().contains("rebuilt")
    });
    let _ = std::fs::remove_dir_all(dir);
}

/// The retry batch takes only the discs that need another pass; a
/// one-drive batch shows its live sector map; the background service's
/// controls (the demo service is put in place by the test).
#[test]
fn disc_library_retry_map_and_service() {
    let (ui, app, dir) = library_ready("library-retry");
    let s = ui.global::<LibraryState>();
    let a = ui.global::<AppState>();
    assert!(s.get_can_retry(), "{}", s.get_retry_hint());
    assert!(
        s.get_retry_text().starts_with("Retry "),
        "{}",
        s.get_retry_text()
    );
    // One drive: the live map.
    s.invoke_toggle_drive(1, false);
    tab_to(&ui, "Retry ");
    press(&ui, Key::Return);
    assert!(s.get_busy());
    assert!(
        s.get_headline().starts_with("Retry batch"),
        "{}",
        s.get_headline()
    );
    wait(&ui, "the batch", |ui| {
        !ui.global::<LibraryState>().get_busy()
    });
    assert!(s.get_has_map());
    assert!(!s.get_map_summary().is_empty());
    // The service (the demo backend has none: the test puts one in place,
    // again after each answer, whose status poll finds no service).
    assert!(!s.get_service_on());
    let with_service = || {
        app.pages.library.state.borrow_mut().service =
            Some(drivesalvage_gui::backend::demo_library::demo_service());
        drivesalvage_gui::pages::library::render(&app);
    };
    with_service();
    assert!(s.get_service_on());
    assert!(s.get_service_batch());
    // The console's chip agrees with its line (here the retry batch's
    // result; while idle, the service's batch: src/library.rs tests).
    assert_ne!(s.get_word(), "NEEDS INPUT");
    assert_eq!(s.get_service_drives().row_count(), 2);
    assert!(!s.get_can_service_start(), "{}", s.get_service_start_hint());
    tab_to(&ui, "Pause intake");
    press(&ui, Key::Return);
    wait(&ui, "the paused intake", |ui| {
        let s = ui.global::<LibraryState>();
        ui.global::<AppState>()
            .get_toast_text()
            .contains("Intake paused")
            && !s.get_service_on()
    });
    with_service();
    tab_to(&ui, "Stop service batch");
    press(&ui, Key::Return);
    assert_eq!(a.get_dialog_confirm(), "Stop batch");
    a.invoke_dialog_confirmed();
    wait(&ui, "the stopped service batch", |ui| {
        let s = ui.global::<LibraryState>();
        ui.global::<AppState>()
            .get_toast_text()
            .contains("current step")
            && !s.get_service_on()
    });
    with_service();
    s.invoke_service_eject(1);
    wait(&ui, "the eject", |ui| {
        ui.global::<AppState>()
            .get_toast_text()
            .contains("/dev/sr2 ejected")
    });
    let _ = std::fs::remove_dir_all(dir);
}
