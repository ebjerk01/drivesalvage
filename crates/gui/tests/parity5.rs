// SPDX-License-Identifier: GPL-3.0-or-later
//! UI tests of the last parity pass with the 1.0.0-rc2 desktop app
//! (docs/GUI.md, History), with Slint's testing backend and the demo backend:
//! the window's shortcuts, main menu and shortcuts sheet, the close guard
//! while a job runs, job-end notifications, and the Disc backup page's
//! file list (filter, Open file, Save damaged files) and Repair with ECC;
//! the Disc library's kinds, contents, Read again, Duplicates and weekly
//! check; Audio CD's Verify a rip; tape polling; salvage previews; the
//! colour scheme.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::demo::{demo_disc, demo_drives, DemoBackend, DEMO_BLOCKS};
use drivesalvage_gui::runner::Msg;
use drivesalvage_gui::ui::{
    AppState, AppWindow, AudioState, BackupState, FocusTrace, JobPhase, LibraryState, SalvageState,
    Theme,
};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Model, SharedString};

fn setup(delay: Duration, tag: &str) -> (AppWindow, Rc<App>, PathBuf) {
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
    app.handle(Msg::Drives(
        demo_drives(),
        Some(("/dev/sr1".into(), Ok(demo_disc()))),
    ));
    let dir = std::env::temp_dir().join(format!("ds-gui-p5-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    app.set_folder(dir.clone());
    ui.invoke_focus_start();
    (ui, app, dir)
}

fn press(ui: &AppWindow, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn with_key(ui: &AppWindow, k: Key, text: impl Into<SharedString>) {
    let c: SharedString = k.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: c.clone() });
    press(ui, text);
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: c });
}

fn ctrl(ui: &AppWindow, text: impl Into<SharedString>) {
    with_key(ui, Key::Control, text);
}

fn focused(ui: &AppWindow) -> String {
    ui.global::<FocusTrace>().get_current().to_string()
}

fn tab_to(ui: &AppWindow, label: &str) {
    let mut seen = Vec::new();
    for _ in 0..80 {
        press(ui, Key::Tab);
        let f = focused(ui);
        if f.starts_with(label) {
            return;
        }
        seen.push(f);
    }
    panic!("Tab never reached {label:?}; focus went {seen:?}");
}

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

fn page(ui: &AppWindow) -> String {
    ui.global::<AppState>().get_page().to_string()
}

/// Ctrl+1 … 9 open the first nine pages, in the 1.0.0-rc2 order (File
/// backup has no key), Ctrl+, Settings, Ctrl+O the Images page; the sidebar shows the
/// same keys.
#[test]
fn page_keys_open_the_first_nine_pages() {
    let (ui, _app, dir) = setup(Duration::ZERO, "keys");
    let want = [
        ("1", "backup"),
        ("2", "audio"),
        ("3", "library"),
        ("4", "rescue"),
        ("5", "files"),
        ("6", "diagnose"),
        ("7", "images"),
        ("8", "salvage"),
        ("9", "create"),
    ];
    for (k, id) in want {
        ctrl(&ui, k);
        assert_eq!(page(&ui), id, "Ctrl+{k}");
    }
    let hints: Vec<(String, String)> = ui
        .global::<AppState>()
        .get_pages()
        .iter()
        .map(|p| (p.id.to_string(), p.shortcut.to_string()))
        .collect();
    assert!(hints.contains(&("rescue".into(), "^4".into())), "{hints:?}");
    assert!(
        hints.contains(&("fbackup".into(), String::new())),
        "{hints:?}"
    );
    assert!(
        hints.contains(&("settings".into(), "^,".into())),
        "{hints:?}"
    );
    ctrl(&ui, ",");
    assert_eq!(page(&ui), "settings");
    ctrl(&ui, "o");
    assert_eq!(page(&ui), "images");
    let _ = std::fs::remove_dir_all(dir);
}

/// F10 opens the main menu (arrows, Return), Ctrl+? the shortcuts sheet,
/// Escape closes both; Ctrl+Q closes the window when nothing runs.
#[test]
fn main_menu_shortcuts_and_quit() {
    let (ui, _app, dir) = setup(Duration::ZERO, "menu");
    let s = ui.global::<AppState>();
    press(&ui, Key::F10);
    assert!(s.get_menu_shown());
    assert_eq!(s.get_menu_items().row_count(), 4);
    press(&ui, Key::Escape);
    assert!(!s.get_menu_shown());
    // Menu: Down, Down, Return = About.
    press(&ui, Key::F10);
    press(&ui, Key::DownArrow);
    press(&ui, Key::DownArrow);
    press(&ui, Key::Return);
    assert!(!s.get_menu_shown());
    assert_eq!(page(&ui), "about");
    // Menu: the shortcuts.
    press(&ui, Key::F10);
    press(&ui, Key::DownArrow);
    press(&ui, Key::Return);
    assert!(s.get_shortcuts_shown());
    // Tab stays in the sheet; Escape closes it; the keys work again.
    press(&ui, Key::Tab);
    assert!(s.get_shortcuts_shown());
    press(&ui, Key::Escape);
    assert!(!s.get_shortcuts_shown());
    ctrl(&ui, "1");
    assert_eq!(page(&ui), "backup");
    // Ctrl+? (Ctrl+Shift+/ on most layouts).
    ctrl(&ui, "?");
    assert!(s.get_shortcuts_shown());
    press(&ui, Key::Escape);
    assert!(!s.get_shortcuts_shown());
    // Ctrl+Q with nothing running closes the window.
    assert!(ui.window().is_visible());
    ctrl(&ui, "q");
    assert!(!s.get_dialog_shown());
    assert!(!ui.window().is_visible());
    let _ = std::fs::remove_dir_all(dir);
}

/// While a job runs, Ctrl+Q (and the close button) keep the window and say
/// so; "Show the job" opens its page. When the job ends, a notification
/// (Settings: notify when a job ends) says how it ended; none when off.
#[test]
fn close_guard_and_job_end_notification() {
    let (ui, app, dir) = setup(Duration::from_millis(15), "close");
    let s = ui.global::<AppState>();
    let b = ui.global::<BackupState>();
    assert!(app.settings().notify, "notifications are on by default");
    ctrl(&ui, Key::Return);
    assert_eq!(b.get_phase(), JobPhase::Running);
    app::pump();
    ctrl(&ui, "4");
    assert_eq!(page(&ui), "rescue");
    ctrl(&ui, "q");
    assert!(ui.window().is_visible());
    assert!(s.get_dialog_shown());
    assert_eq!(s.get_dialog_title(), "A job is still running");
    assert!(
        s.get_dialog_body().contains("Disc backup"),
        "{}",
        s.get_dialog_body()
    );
    assert_eq!(focused(&ui), "Show the job");
    press(&ui, Key::Return);
    assert!(!s.get_dialog_shown());
    assert_eq!(page(&ui), "backup");
    // The window's close button: kept, asked.
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    assert!(ui.window().is_visible());
    assert!(s.get_dialog_shown());
    press(&ui, Key::Escape);
    assert!(!s.get_dialog_shown());
    // The job ends: one notification.
    wait(&ui, "the backup", |ui| {
        ui.global::<BackupState>().get_phase() == JobPhase::Damaged
    });
    app::pump();
    let n = app.notified.borrow().clone();
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0].0, "Disc backup finished");
    assert!(n[0].1.contains("damaged"), "{n:?}");
    // Notifications off: a stopped job says nothing.
    app.update_settings(|s| s.notify = false);
    ui.global::<BackupState>().invoke_new_backup();
    app.handle(Msg::Drives(
        demo_drives(),
        Some(("/dev/sr1".into(), Ok(demo_disc()))),
    ));
    ctrl(&ui, Key::Return);
    assert_eq!(b.get_phase(), JobPhase::Running);
    app.cancel();
    wait(&ui, "the stop", |ui| {
        ui.global::<BackupState>().get_phase() == JobPhase::Stopped
    });
    app::pump();
    assert_eq!(app.notified.borrow().len(), 1);
    // Nothing runs: the close button closes.
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    assert!(!s.get_dialog_shown());
    let _ = std::fs::remove_dir_all(dir);
}

/// The file list after a damaged backup: the filter, Open file from the
/// extracted files (only files that were extracted), Save damaged files
/// into a new folder, and Repair with ECC (built-in) then a re-export.
#[test]
fn disc_backup_files_and_repair() {
    let (ui, app, dir) = setup(Duration::ZERO, "files");
    let s = ui.global::<AppState>();
    let b = ui.global::<BackupState>();
    ctrl(&ui, Key::Return);
    wait(&ui, "the result", |ui| {
        ui.global::<BackupState>().get_phase() == JobPhase::Damaged
    });
    app::pump();
    let all = b.get_file_total();
    assert!(all > 3);
    assert_eq!(b.get_bottom_tab(), 1, "a damaged backup shows its files");
    // The filter: damaged and lost only.
    tab_to(&ui, "Show");
    press(&ui, Key::RightArrow);
    assert_eq!(b.get_file_filter(), 1);
    let bad = b.get_file_total();
    assert!(bad < all && bad >= 3, "{bad} of {all}");
    assert!(b.get_file_rows().iter().all(|r| r.status != "Intact"));
    // Nothing was extracted (the demo writes nothing): Open file says so.
    assert!(!b.get_can_open_files());
    let row = (0..bad)
        .find(|&i| {
            !b.get_file_rows()
                .iter()
                .any(|r| r.index == i && r.name.ends_with('/'))
        })
        .unwrap();
    b.invoke_files_activate(row);
    assert!(
        s.get_toast_text().contains("Extract the files first"),
        "{}",
        s.get_toast_text()
    );
    // The intact files, extracted into FOLDER/files: Return opens one.
    let folder = app.backup.borrow().outcome.as_ref().unwrap().folder.clone();
    let files = folder.join("files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("README.TXT"), b"hello").unwrap();
    app.backup.borrow_mut().outcome.as_mut().unwrap().extracted = Some(files.clone());
    app.render();
    assert!(b.get_can_open_files());
    tab_to(&ui, "Show");
    press(&ui, Key::RightArrow);
    assert_eq!(b.get_file_filter(), 2);
    tab_to(&ui, "Files on the disc");
    press(&ui, Key::End);
    let last = b.get_file_current();
    assert_eq!(last, b.get_file_total() - 1);
    press(&ui, Key::Return);
    assert_eq!(
        app.pages.backup_x.opened.borrow().as_deref(),
        Some(files.join("README.TXT").as_path())
    );
    // A damaged file was not extracted: said, not opened.
    *app.pages.backup_x.opened.borrow_mut() = None;
    b.invoke_set_file_filter(1);
    b.invoke_open_file(row);
    assert!(app.pages.backup_x.opened.borrow().is_none());
    assert!(
        s.get_toast_text().contains("not extracted"),
        "{}",
        s.get_toast_text()
    );
    // Save damaged files into a chosen folder: a new STEM-all-files.
    assert!(b.get_can_save_damaged());
    let into = dir.join("out");
    std::fs::create_dir_all(into.join("HOLIDAY_2024-all-files")).unwrap();
    drivesalvage_gui::pages::backup_x::save_damaged_into(&app, &into);
    assert!(b.get_saving());
    assert!(!b.get_can_save_damaged());
    wait(&ui, "the saved files", |ui| {
        !ui.global::<BackupState>().get_saving()
    });
    assert_eq!(
        app.backup.borrow().outcome.as_ref().unwrap().extracted,
        Some(into.join("HOLIDAY_2024-all-files-2"))
    );
    assert!(
        s.get_toast_text().contains("zero-filled"),
        "{}",
        s.get_toast_text()
    );
    // Repair with ECC: three answers; Built-in repairs, then re-exports.
    assert!(b.get_can_repair_ecc());
    tab_to(&ui, "Repair with ECC");
    press(&ui, Key::Return);
    assert!(s.get_dialog_shown());
    assert_eq!(s.get_dialog_alt(), "Built-in");
    assert_eq!(focused(&ui), "Choose file…");
    press(&ui, Key::Tab);
    assert_eq!(focused(&ui), "Cancel");
    press(&ui, Key::Tab);
    assert_eq!(focused(&ui), "Built-in");
    press(&ui, Key::Return);
    assert!(!s.get_dialog_shown());
    assert_eq!(b.get_phase(), JobPhase::Running);
    wait(&ui, "the repair and the re-export", |ui| {
        let b = ui.global::<BackupState>();
        b.get_phase() != JobPhase::Running
            && app
                .backup
                .borrow()
                .log
                .iter()
                .any(|l| l.text.contains("Re-exporting"))
    });
    let log: Vec<String> = app
        .backup
        .borrow()
        .log
        .iter()
        .map(|l| l.text.clone())
        .collect();
    assert!(
        log.iter()
            .any(|l| l.contains("rebuilt from the error-correction data")),
        "{log:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The selected disc's position in the catalogue with record id `id`.
fn select_disc(app: &App, ui: &AppWindow, id: &str) {
    let s = ui.global::<LibraryState>();
    for i in 0..s.get_entry_total() {
        s.invoke_select_entry(i);
        let found = app
            .pages
            .library
            .state
            .borrow()
            .entry()
            .is_some_and(|e| e.record.id == id);
        if found {
            return;
        }
    }
    panic!("no disc {id} in the catalogue");
}

fn toast(ui: &AppWindow) -> String {
    ui.global::<AppState>().get_toast_text().to_string()
}

/// The catalogue by kind of file, a disc's tracks and files (open one),
/// Read again for one disc, the Duplicates sheet, the weekly library
/// check (the demo backend installs no timer), from the keyboard.
#[test]
fn disc_library_contents_duplicates_and_weekly_check() {
    let (ui, app, dir) = setup(Duration::ZERO, "library");
    ui.global::<AppState>().invoke_navigate("library".into());
    let s = ui.global::<LibraryState>();
    wait(&ui, "the drives", |ui| {
        ui.global::<LibraryState>().get_drives().row_count() >= 2
    });
    drivesalvage_gui::pages::library::set_folder(&app, dir.clone());
    wait(&ui, "the catalogue", |ui| {
        ui.global::<LibraryState>().get_entry_total() > 0
    });
    let all = s.get_entry_total();
    s.set_tab(1);
    // Kinds: only discs with audio files (none have any; the audio CD has
    // tracks, not files), then photos.
    assert_eq!(s.get_kinds().row_count(), 6);
    s.invoke_set_kind(1);
    let photos = s.get_entry_total();
    assert!(photos > 0 && photos < all, "{photos} of {all}");
    s.invoke_entries_window(0, 20);
    let first = s.get_entries().row_data(0).unwrap();
    assert!(
        first.subtitle.contains("matching file"),
        "{}",
        first.subtitle
    );
    s.invoke_set_kind(0);
    assert_eq!(s.get_entry_total(), all);
    // Thumbnails load in the background.
    select_disc(&app, &ui, "d0001");
    wait(&ui, "the thumbnails", |ui| {
        let s = ui.global::<LibraryState>();
        s.get_thumbs().row_count() > 0 && s.get_thumbs().iter().all(|t| t.size().width > 0)
    });
    // The disc's files: a copy that is not in the folder says so; one that
    // is opens.
    assert!(s.get_contents_total() >= 14, "{}", s.get_contents_total());
    assert!(!s.get_needs_pass());
    s.invoke_contents_window(0, 30);
    tab_to(&ui, "Tracks and files of the disc");
    s.set_contents_current(0);
    press(&ui, Key::Return);
    assert!(toast(&ui).contains("missing"), "{}", toast(&ui));
    let f = {
        let st = app.pages.library.state.borrow();
        let e = st.entry().unwrap();
        drivesalvage_gui::library_x::content_file(e, &st.entry_folder().unwrap(), 0).unwrap()
    };
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(&f, b"photo").unwrap();
    press(&ui, Key::Return);
    assert_eq!(
        app.pages.library_x.opened.borrow().as_deref(),
        Some(f.as_path())
    );
    // The audio CD: tracks.
    select_disc(&app, &ui, "d0006");
    s.invoke_contents_window(0, 30);
    let t = s.get_contents().row_data(0).unwrap();
    assert_eq!(t.title, "Track 1");
    // Read again: a damaged disc only.
    select_disc(&app, &ui, "d0002");
    assert!(
        s.get_needs_pass() && s.get_can_read_again(),
        "{}",
        s.get_read_again_hint()
    );
    tab_to(&ui, "Read again");
    press(&ui, Key::Return);
    assert!(toast(&ui).contains("only this disc"), "{}", toast(&ui));
    assert!(s.get_busy());
    wait(&ui, "the read-again batch", |ui| {
        !ui.global::<LibraryState>().get_busy()
    });
    // Its report opens on the Reports tab.
    wait(&ui, "the report", |ui| {
        ui.global::<LibraryState>().get_tab() == 2
    });
    // Duplicates: a sheet; Escape closes it.
    s.set_tab(1);
    tab_to(&ui, "Duplicates");
    press(&ui, Key::Return);
    assert!(s.get_dups_shown());
    assert!(s.get_dups_total() > 0);
    s.invoke_dups_window(0, 30);
    assert!(!s.get_dups_summary().is_empty());
    let mut kinds: Vec<String> = s.get_dups().iter().map(|r| r.badge.to_string()).collect();
    kinds.dedup();
    assert!(kinds.contains(&"FILE".to_string()), "{kinds:?}");
    press(&ui, Key::Escape);
    assert!(!s.get_dups_shown());
    // The weekly check.
    s.set_tab(3);
    assert!(!s.get_weekly_check());
    tab_to(&ui, "Check the library every week");
    press(&ui, " ");
    wait(&ui, "the weekly check on", |ui| {
        ui.global::<LibraryState>().get_weekly_check() && toast(ui).contains("every week")
    });
    press(&ui, " ");
    wait(&ui, "the weekly check off", |ui| {
        !ui.global::<LibraryState>().get_weekly_check() && toast(ui).contains("off")
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// Audio CD: Verify a rip checks an earlier rip's report.
#[test]
fn audio_cd_verifies_an_earlier_rip() {
    let (ui, app, dir) = setup(Duration::ZERO, "audio");
    ui.global::<AppState>().invoke_navigate("audio".into());
    let s = ui.global::<AudioState>();
    assert!(s.get_verified().is_empty());
    drivesalvage_gui::pages::audio::verify_report(&app, dir.join("OLD_RIP.json"));
    wait(&ui, "the verdict", |ui| {
        !ui.global::<AudioState>().get_verified().is_empty()
    });
    assert!(
        s.get_verified().contains("tracks match"),
        "{}",
        s.get_verified()
    );
    assert!(!s.get_verifying());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Tape capture: while the page is shown its status is read again (the
/// app's two-second tick), never while a command runs.
#[test]
fn tape_status_is_polled() {
    let (ui, app, dir) = setup(Duration::ZERO, "tape");
    ui.global::<AppState>().invoke_navigate("tape".into());
    wait(&ui, "the camera", |_| {
        let st = app.pages.tape.state.borrow();
        st.found() && !st.asking
    });
    drivesalvage_gui::pages::tape::tick(&app);
    assert!(
        app.pages.tape.state.borrow().asking,
        "a status read started"
    );
    wait(&ui, "the answer", |_| !app.pages.tape.state.borrow().asking);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Salvage: the previews show inside the app, in the rows and for the
/// selected file.
#[test]
fn salvage_previews_inside_the_app() {
    let (ui, app, dir) = setup(Duration::ZERO, "salvage");
    ui.global::<AppState>().invoke_navigate("salvage".into());
    drivesalvage_gui::pages::shots_b::salvage_problems(&app, &ui);
    let s = ui.global::<SalvageState>();
    s.invoke_rows_window(0, 10);
    let with_preview = (0..s.get_row_total())
        .find(|&i| {
            s.invoke_select_row(i);
            s.get_has_preview()
        })
        .expect("a file with a preview");
    wait(&ui, "the preview", |ui| {
        ui.global::<SalvageState>().get_preview().size().width > 0
    });
    let row = s
        .get_rows()
        .iter()
        .find(|r| r.index == with_preview)
        .unwrap();
    assert!(
        row.thumb.size().width > 0 || {
            // The row's picture arrives with the next render.
            app::pump();
            s.get_rows()
                .iter()
                .any(|r| r.index == with_preview && r.thumb.size().width > 0)
        }
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Settings colour scheme: light and dark are applied to the window;
/// System follows the desktop.
#[test]
fn colour_scheme_from_settings() {
    use drivesalvage_appcore::settings::Scheme;
    let (ui, app, dir) = setup(Duration::ZERO, "scheme");
    let t = ui.global::<Theme>();
    let bg = |t: &Theme| t.get_bg().as_argb_encoded() & 0xff_ffff;
    app.update_settings(|s| s.scheme = Scheme::Light);
    app.apply_scheme();
    assert_eq!(bg(&t), drivesalvage_gui::theme::LIGHT.bg);
    app.update_settings(|s| s.scheme = Scheme::Dark);
    app.apply_scheme();
    assert_eq!(bg(&t), drivesalvage_gui::theme::DARK.bg);
    app.update_settings(|s| s.scheme = Scheme::System);
    ui.global::<AppState>().set_system_light(true);
    ui.global::<AppState>().invoke_system_scheme_changed();
    assert_eq!(bg(&t), drivesalvage_gui::theme::LIGHT.bg);
    ui.global::<AppState>().set_system_light(false);
    ui.global::<AppState>().invoke_system_scheme_changed();
    assert_eq!(bg(&t), drivesalvage_gui::theme::DARK.bg);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Files: a ZFS volume (zvol) is not listed but copied out as a disk image
/// into a new or empty folder, then read from that image.
#[test]
fn files_copies_a_zfs_volume_out() {
    use drivesalvage_gui::ui::FilesState;
    let (ui, app, dir) = setup(Duration::ZERO, "zvol");
    ui.global::<AppState>().invoke_navigate("files".into());
    let s = ui.global::<FilesState>();
    drivesalvage_gui::pages::files::open_image(
        &app,
        PathBuf::from(drivesalvage_gui::backend::demo_pages_b::DEMO_IMAGES).join("tank-zfs-1.img"),
    );
    wait(&ui, "the pool", |ui| {
        let s = ui.global::<FilesState>();
        s.get_mode() == 1 && !s.get_pool_busy() && s.get_datasets().row_count() > 1
    });
    assert!(!s.get_is_volume());
    let vol = (0..s.get_datasets().row_count())
        .find(|&i| s.get_datasets().row_data(i).unwrap().contains("vm-disk"))
        .unwrap();
    s.invoke_set_dataset(vol as i32);
    assert!(s.get_is_volume());
    assert!(!s.get_can_scan());
    assert!(
        s.get_scan_hint().contains("volume"),
        "{}",
        s.get_scan_hint()
    );
    assert!(s.get_can_copy_volume());
    tab_to(&ui, "Copy out volume");
    let out = dir.join("vm");
    drivesalvage_gui::pages::files::copy_volume_into(&app, out.clone());
    wait(&ui, "the copy", |ui| {
        ui.global::<AppState>().get_toast_text().contains("copied")
    });
    // The copy is opened as a disk image.
    wait(&ui, "the image", |_| {
        app.pages.files.state.borrow().image.as_deref()
            == Some(out.join("tank_vm-disk.img").as_path())
    });
    assert_eq!(s.get_mode(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Images: "Show in its folder" shows the folder that holds the image.
#[test]
fn images_show_the_image_folder() {
    use drivesalvage_gui::backend::demo_pages_b::demo_image;
    use drivesalvage_gui::ui::ImagesState;
    let (ui, app, dir) = setup(Duration::ZERO, "images");
    ui.global::<AppState>().invoke_navigate("images".into());
    drivesalvage_gui::pages::images::open(&app, demo_image());
    wait(&ui, "the image", |ui| {
        ui.global::<ImagesState>().get_has_image()
    });
    tab_to(&ui, "Show in its folder");
    press(&ui, Key::Return);
    assert_eq!(
        app.pages.images.shown_folder.borrow().as_deref(),
        demo_image().parent()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
