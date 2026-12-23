// SPDX-License-Identifier: GPL-3.0-or-later
//! UI tests of the wave-B pages (Disk rescue, Files, Images, Salvage,
//! Diagnose) with Slint's testing backend (no window, no display) and the
//! demo backend: each page driven from the keyboard, its safety gates, the
//! worker threads' answers and the hand-overs between pages. Nothing is
//! read or written: the demo backend makes everything up.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::demo::{DemoBackend, DEMO_BLOCKS};
use drivesalvage_gui::backend::demo_pages_b::{demo_image, DEMO_IMAGES, DEMO_RESCUE};
use drivesalvage_gui::pages;
use drivesalvage_gui::ui::{
    AppState, AppWindow, DiagnoseState, FilesState, FocusTrace, ImagesState, PagePhase,
    RescueState, SalvageState,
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
            "timed out waiting for {what}: {}",
            dump(ui)
        );
        std::thread::sleep(Duration::from_millis(5));
        app::pump();
    }
}

/// The pages' headlines, for a failure message.
fn dump(ui: &AppWindow) -> String {
    let r = ui.global::<RescueState>();
    let f = ui.global::<FilesState>();
    let i = ui.global::<ImagesState>();
    let s = ui.global::<SalvageState>();
    let d = ui.global::<DiagnoseState>();
    format!(
        "rescue {:?} {:?} {:?}; files {:?} {:?}; images {:?} {:?}; salvage {:?} {:?} {:?}; diagnose {:?}",
        r.get_phase(),
        r.get_headline(),
        r.get_start_hint(),
        f.get_phase(),
        f.get_headline(),
        i.get_phase(),
        i.get_headline(),
        s.get_phase(),
        s.get_headline(),
        s.get_start_hint(),
        d.get_headline()
    )
}

#[test]
fn disk_rescue_from_the_keyboard() {
    let (ui, app) = setup("rescue");
    let s = ui.global::<RescueState>();
    wait(&ui, "the disk list", |ui| {
        ui.global::<RescueState>().get_disk_total() == 3
    });
    assert!(!s.get_can_start());
    assert!(s.get_start_hint().contains("Pick a disk"));
    // The disk list is the first stop of the page.
    tab_to(&ui, "Disks to rescue");
    press(&ui, Key::DownArrow);
    assert_eq!(s.get_disk_current(), 0);
    assert!(s.get_is_disk());
    wait(&ui, "SMART", |ui| {
        ui.global::<RescueState>().get_has_health()
    });
    assert_eq!(s.get_health_word(), "FAILING");
    assert!(s.get_start_hint().contains("rescue folder"));
    // The folder (the chooser is the desktop's; tests set it).
    pages::rescue::set_folder(&app, PathBuf::from(DEMO_RESCUE));
    assert!(s.get_start_hint().contains("Allow reading this disk"));
    tab_to(&ui, "Allow reading this disk");
    press(&ui, " ");
    assert!(s.get_allow_device());
    wait(&ui, "the safety checks", |ui| {
        ui.global::<RescueState>().get_can_start()
    });
    assert!(s.get_checks().row_count() >= 4);
    assert!(s.get_target().as_str().starts_with(DEMO_RESCUE));
    // Ctrl+Return rescues; the map and the summary come back.
    ctrl(&ui, Key::Return);
    wait(&ui, "the rescue", |ui| {
        let s = ui.global::<RescueState>();
        !s.get_busy() && s.get_has_result()
    });
    assert_eq!(s.get_phase(), PagePhase::Problems);
    assert!(s.get_has_map());
    assert!(s.get_events().row_count() > 0);
    assert!(s.get_result_stats().row_count() > 0);
    // A folder on the disk being rescued is refused.
    pages::rescue::set_folder(&app, PathBuf::from("/media/failing"));
    wait(&ui, "the refusal", |ui| {
        ui.global::<RescueState>()
            .get_start_hint()
            .contains("refuses")
    });
    assert!(!s.get_can_start());
    ctrl(&ui, Key::Return);
    assert!(!s.get_busy());
}

#[test]
fn disk_rescue_stops_and_asks_first() {
    let (ui, app) = setup_with("rescue", Duration::from_millis(4));
    let s = ui.global::<RescueState>();
    wait(&ui, "the disk list", |ui| {
        ui.global::<RescueState>().get_disk_total() == 3
    });
    pages::rescue::select_disk(&app, 1);
    pages::rescue::set_folder(&app, PathBuf::from(DEMO_RESCUE));
    pages::rescue::set_flag(&app, "allow-device", true);
    wait(&ui, "the safety checks", |ui| {
        ui.global::<RescueState>().get_can_start()
    });
    ctrl(&ui, Key::Return);
    assert!(s.get_busy());
    ctrl(&ui, ".");
    let a = ui.global::<AppState>();
    assert!(a.get_dialog_shown());
    assert_eq!(a.get_dialog_confirm(), "Stop rescue");
    a.invoke_dialog_confirmed();
    wait(&ui, "the stop", |ui| !ui.global::<RescueState>().get_busy());
    assert!(s.get_headline().to_lowercase().contains("stopped"));
    // Continue it: the same folder resumes.
    assert!(s.get_can_start() || s.get_start_hint() == "Checking…");
}

#[test]
fn files_from_the_keyboard() {
    let (ui, app) = setup("files");
    let s = ui.global::<FilesState>();
    assert!(!s.get_can_scan());
    pages::files::open_image(&app, PathBuf::from(DEMO_RESCUE).join("disk.img"));
    wait(&ui, "what the image is", |ui| {
        ui.global::<FilesState>().get_has_map()
    });
    assert_eq!(s.get_mode(), 0);
    assert!(s.get_can_scan());
    ctrl(&ui, Key::Return);
    wait(&ui, "the files", |ui| {
        let s = ui.global::<FilesState>();
        !s.get_busy() && s.get_has_tree()
    });
    let shown = s.get_total();
    assert!(shown > 0);
    // The tree: Down moves, Right opens a folder.
    tab_to(&ui, "Partitions and files");
    press(&ui, Key::DownArrow);
    press(&ui, Key::RightArrow);
    assert!(s.get_total() >= shown);
    assert!(!s.get_selection().is_empty());
    // Deleted files on and off.
    s.invoke_set_deleted(true);
    let with_deleted = s.get_total();
    s.invoke_set_deleted(false);
    assert!(s.get_total() <= with_deleted);
    // A search lists matching paths.
    s.invoke_set_query("jpg".into());
    assert!(s.get_total() > 0);
    s.invoke_set_query("".into());
    // Copy everything into a new folder.
    pages::files::set_out(&app, PathBuf::from(DEMO_RESCUE).join("copied"));
    assert!(s.get_out().ends_with("copied"));
    tab_to(&ui, "Copy everything");
    press(&ui, Key::Return);
    wait(&ui, "the copy", |ui| {
        let s = ui.global::<FilesState>();
        !s.get_busy() && s.get_has_copy()
    });
    assert!(s.get_copy_stats().row_count() > 0);
    // The next copy goes to a new folder (not the one just filled).
    assert!(!s.get_out().ends_with("copied"));
}

#[test]
fn files_marks_copy_together_and_photos_preview() {
    let (ui, app) = setup("files");
    let s = ui.global::<FilesState>();
    pages::files::open_image(&app, PathBuf::from(DEMO_RESCUE).join("disk.img"));
    wait(&ui, "what the image is", |ui| {
        ui.global::<FilesState>().get_has_map()
    });
    ctrl(&ui, Key::Return);
    wait(&ui, "the files", |ui| {
        let s = ui.global::<FilesState>();
        !s.get_busy() && s.get_has_tree()
    });
    assert_eq!(s.get_copy_text(), "Copy selected");
    // A photo shows its preview.
    s.invoke_set_query("IMG_1001".into());
    assert_eq!(s.get_total(), 1);
    tab_to(&ui, "Partitions and files");
    wait(&ui, "the preview", |ui| {
        let s = ui.global::<FilesState>();
        s.get_has_preview() && !s.get_preview_loading()
    });
    assert!(s.get_preview_caption().contains("IMG_1001.JPG"));
    assert_eq!(s.get_preview().size().width, 240);
    // Space marks it; a second photo is marked from another search.
    press(&ui, " ");
    assert_eq!(s.get_marks(), 1);
    s.invoke_set_query("IMG_2001".into());
    tab_to(&ui, "Partitions and files");
    press(&ui, " ");
    assert_eq!(s.get_marks(), 2);
    assert!(s.get_selection().starts_with("Marked: 2 files"));
    // Space again unmarks; once more marks.
    press(&ui, " ");
    assert_eq!(s.get_marks(), 1);
    press(&ui, " ");
    s.invoke_set_query("".into());
    // A folder row has no preview.
    wait(&ui, "no preview", |ui| {
        !ui.global::<FilesState>().get_has_preview()
    });
    pages::files::set_out(&app, PathBuf::from(DEMO_RESCUE).join("marked"));
    tab_to(&ui, "Copy 2 marked");
    press(&ui, Key::Return);
    wait(&ui, "the copy", |ui| {
        let s = ui.global::<FilesState>();
        !s.get_busy() && s.get_has_copy()
    });
    let copied = s.get_copy_stats().row_data(0).unwrap();
    assert_eq!(copied.value, "2");
    tab_to(&ui, "Clear marks");
    press(&ui, Key::Return);
    assert_eq!(s.get_marks(), 0);
    assert_eq!(s.get_copy_text(), "Copy selected");
}

#[test]
fn files_zfs_pool_and_android_entry_points() {
    let (ui, app) = setup("files");
    let s = ui.global::<FilesState>();
    // A ZFS member image switches to the pool and reads it.
    pages::files::open_image(&app, PathBuf::from(DEMO_IMAGES).join("tank-zfs-1.img"));
    wait(&ui, "the pool", |ui| {
        let s = ui.global::<FilesState>();
        s.get_mode() == 1 && !s.get_pool_busy() && s.get_txgs().row_count() > 1
    });
    assert_eq!(s.get_mode(), 1);
    assert_eq!(s.get_members().row_count(), 1, "{}", dump(&ui));
    assert!(s.get_txgs().row_count() > 1);
    // A txg rewind reads the pool again.
    s.invoke_set_txg(2);
    wait(&ui, "the rewound pool", |ui| {
        !ui.global::<FilesState>().get_pool_busy()
    });
    assert_eq!(s.get_txg(), 2);
    // The encrypted dataset is detected and refused.
    let enc = (0..s.get_datasets().row_count())
        .find(|&i| s.get_datasets().row_data(i).unwrap().contains("vault"))
        .unwrap();
    s.invoke_set_dataset(enc as i32);
    assert!(!s.get_can_scan());
    assert!(s.get_scan_hint().to_lowercase().contains("encrypt"));
    s.invoke_set_dataset(0);
    assert!(s.get_can_scan());
    ctrl(&ui, Key::Return);
    wait(&ui, "the pool's files", |ui| {
        let s = ui.global::<FilesState>();
        !s.get_busy() && s.get_has_tree()
    });
    // An Android image.
    pages::files::open_image(&app, PathBuf::from(DEMO_IMAGES).join("super.img"));
    wait(&ui, "the Android image", |ui| {
        ui.global::<FilesState>().get_mode() == 2
    });
    s.invoke_set_slot(1);
    assert_eq!(s.get_slot(), 1);
    ctrl(&ui, Key::Return);
    wait(&ui, "the Android files", |ui| {
        let s = ui.global::<FilesState>();
        !s.get_busy() && s.get_has_tree()
    });
    // A .dsvol volume is an image too.
    s.invoke_set_mode(0);
    pages::files::open_image(&app, PathBuf::from(DEMO_IMAGES).join("raid.dsvol"));
    wait(&ui, "the volume", |ui| {
        ui.global::<FilesState>()
            .get_source_text()
            .contains("volume")
    });
    assert_eq!(s.get_mode(), 0);
}

#[test]
fn images_from_the_keyboard() {
    let (ui, app) = setup("images");
    let s = ui.global::<ImagesState>();
    pages::images::open(&app, demo_image());
    wait(&ui, "the image", |ui| {
        ui.global::<ImagesState>().get_has_image()
    });
    let all = s.get_file_total();
    assert!(all > 0);
    assert!(s.get_has_map());
    assert!(s.get_can_extract());
    // The filter: Problems shows fewer files.
    tab_to(&ui, "Show files");
    press(&ui, Key::RightArrow);
    assert_eq!(s.get_filter(), 1);
    assert!(s.get_file_total() < all);
    // Ctrl+Return extracts the intact files into a new folder.
    ctrl(&ui, Key::Return);
    wait(&ui, "the extraction", |ui| {
        let s = ui.global::<ImagesState>();
        !s.get_busy() && s.get_phase() != PagePhase::Idle
    });
    assert!(s.get_has_extracted());
    assert!(!s.get_report().is_empty());
    // Verify from the keyboard.
    tab_to(&ui, "Verify");
    press(&ui, Key::Return);
    wait(&ui, "the verify", |ui| {
        !ui.global::<ImagesState>().get_busy()
    });
    // A missing image is an error, not a hang.
    pages::images::open(&app, PathBuf::from(DEMO_IMAGES).join("missing.iso"));
    wait(&ui, "the error", |ui| {
        !ui.global::<ImagesState>().get_opening()
    });
    assert!(!s.get_has_image());
    assert!(s.get_headline().contains("No such file"));
}

#[test]
fn salvage_from_the_keyboard_and_from_images() {
    let (ui, app) = setup("images");
    pages::images::open(&app, demo_image());
    wait(&ui, "the image", |ui| {
        ui.global::<ImagesState>().get_has_image()
    });
    // Images hands the image to Salvage.
    tab_to(&ui, "Salvage partial files");
    press(&ui, Key::Return);
    assert_eq!(ui.global::<AppState>().get_page(), "salvage");
    let s = ui.global::<SalvageState>();
    assert!(s.get_image().ends_with("holiday.iso"));
    assert!(!s.get_map().is_empty());
    wait(&ui, "PhotoRec", |ui| {
        ui.global::<SalvageState>().get_photorec_available()
    });
    assert!(s.get_can_start());
    ctrl(&ui, Key::Return);
    wait(&ui, "the salvage", |ui| {
        let s = ui.global::<SalvageState>();
        !s.get_busy() && s.get_has_result()
    });
    assert!(s.get_row_total() > 0);
    tab_to(&ui, "Salvaged files");
    press(&ui, Key::DownArrow);
    assert!(s.get_row_current() >= 0);
}

#[test]
fn diagnose_from_the_keyboard_and_on_to_rescue() {
    let (ui, _app) = setup("diagnose");
    let s = ui.global::<DiagnoseState>();
    wait(&ui, "the devices", |ui| {
        ui.global::<DiagnoseState>().get_devices().row_count() > 0
    });
    let sdx = (0..s.get_devices().row_count())
        .find(|&i| s.get_devices().row_data(i).unwrap().contains("/dev/sdx"))
        .unwrap();
    s.invoke_select_device(sdx as i32);
    assert!(s.get_can_run());
    ctrl(&ui, Key::Return);
    wait(&ui, "the diagnosis", |ui| {
        let s = ui.global::<DiagnoseState>();
        !s.get_busy() && s.get_has_view()
    });
    assert_eq!(s.get_word(), "FAILING");
    assert!(s.get_findings().row_count() > 0);
    assert!(!s.get_report().is_empty());
    assert!(!s.get_next_label().is_empty());
    // Copy report puts the whole report on the clipboard: paste it into
    // the Files search field to see.
    tab_to(&ui, "Copy report");
    press(&ui, Key::Return);
    assert_eq!(ui.global::<AppState>().get_toast_text(), "Report copied");
    ui.global::<AppState>().invoke_navigate("files".into());
    tab_to(&ui, "Search the files");
    ctrl(&ui, "v");
    let pasted = ui.global::<FilesState>().get_query().to_string();
    let report = s.get_report().to_string();
    // A one-line field: the report's line breaks become spaces.
    let head: String = pasted.chars().take(40).collect();
    assert!(
        head.chars().count() == 40 && report.replace('\n', " ").starts_with(&head),
        "pasted {pasted:?}"
    );
    ui.global::<FilesState>().invoke_set_query("".into());
    ui.global::<AppState>().invoke_navigate("diagnose".into());
    // The next step opens Disk rescue with the disk chosen.
    tab_to(&ui, &s.get_next_label());
    press(&ui, Key::Return);
    assert_eq!(ui.global::<AppState>().get_page(), "rescue");
    wait(&ui, "the disk on the rescue page", |ui| {
        ui.global::<RescueState>().get_disk_current() >= 0
    });
    assert!(ui
        .global::<RescueState>()
        .get_source_note()
        .contains("/dev/sdx"));
    // A drive that does not answer: an error, not a hang.
    ui.global::<AppState>().invoke_navigate("diagnose".into());
    let sr2 = (0..s.get_devices().row_count())
        .find(|&i| s.get_devices().row_data(i).unwrap().contains("/dev/sr2"))
        .unwrap();
    s.invoke_select_device(sr2 as i32);
    s.invoke_run();
    wait(&ui, "the error", |ui| {
        !ui.global::<DiagnoseState>().get_busy()
    });
    assert!(s.get_headline().contains("did not answer"));
}
