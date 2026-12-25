// SPDX-License-Identifier: GPL-3.0-or-later
//! The Data tapes & archives page with the real backend on a simulated tape
//! drive (the kernel's `scsi_debug` with `ptype=1`), driven from the
//! keyboard: the drive listed (only `Linux` / `scsi_debug`: anything else
//! stops the test before a command is sent), identified, tape motion
//! refused until switched on, a rewind, the read of every tape file into a
//! new folder with sizes equal to `dd` reading the same tape. Run by
//! `scripts/vtest/guitapetest.sh` (root, the module loaded and the tape
//! written there); skipped unless `DRIVESALVAGE_GUI_TAPE_E2E=1`.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::appcore::AppcoreBackend;
use drivesalvage_gui::backend::sysfs::Filter;
use drivesalvage_gui::pages;
use drivesalvage_gui::ui::*;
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

fn wait(ui: &AppWindow, what: &str, secs: u64, done: impl Fn(&AppWindow) -> bool) {
    let t = Instant::now();
    while !done(ui) {
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
        app::pump();
    }
}

#[test]
fn scsi_debug_tape_read_through_the_page() {
    if std::env::var("DRIVESALVAGE_GUI_TAPE_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: run scripts/vtest/guitapetest.sh");
        return;
    }
    let out = PathBuf::from(std::env::var("DRIVESALVAGE_GUI_TAPE_OUT").unwrap());
    let sizes: Vec<u64> = std::env::var("DRIVESALVAGE_GUI_TAPE_SIZES")
        .unwrap()
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    let backend = AppcoreBackend {
        filter: Filter {
            vendor: Some("Linux".into()),
            devices: Vec::new(),
        },
        settings: None,
        ..AppcoreBackend::default()
    };
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    ui.show().unwrap();
    let app: std::rc::Rc<App> = App::install(
        &ui,
        Arc::new(backend),
        Options {
            probe: false,
            desktop: false,
            gallery: false,
            settings: None,
        },
    );
    ui.invoke_focus_start();
    ui.global::<AppState>().invoke_navigate("archives".into());
    let s = ui.global::<ArchivesState>();
    wait(&ui, "the drive list", 20, |ui| {
        ui.global::<ArchivesState>().get_listed()
    });
    let drives: Vec<String> = s.get_drives().iter().map(|d| d.to_string()).collect();
    assert_eq!(drives.len(), 1, "only the simulated tape: {drives:?}");
    assert!(
        drives[0].starts_with("Linux scsi_debug · /dev/nst"),
        "not the simulated tape, stopping: {drives:?}"
    );
    wait(&ui, "identify", 30, |ui| {
        let s = ui.global::<ArchivesState>();
        !s.get_identifying() && s.get_drive_props().row_count() > 3
    });
    let props: Vec<(String, String)> = s
        .get_drive_props()
        .iter()
        .map(|p| (p.label.to_string(), p.value.to_string()))
        .collect();
    eprintln!("identify: {props:?}");
    assert!(
        props.iter().any(|(k, v)| k == "Status" && v == "ready"),
        "{props:?}"
    );
    // Tape motion is off: nothing moves.
    assert!(!s.get_can_move());
    s.invoke_move_tape(0);
    assert!(!s.get_moving());
    pages::archives::set_flag(&app, "allow_motion", true);
    s.invoke_move_tape(0);
    wait(&ui, "the rewind", 60, |ui| {
        !ui.global::<ArchivesState>().get_moving()
    });
    assert!(
        s.get_tape_headline().contains("done"),
        "{}",
        s.get_tape_headline()
    );
    wait(&ui, "identify after the rewind", 30, |ui| {
        let s = ui.global::<ArchivesState>();
        !s.get_identifying() && s.get_drive_props().row_count() > 3
    });
    pages::archives::set_flag(&app, "allow_motion", false);
    pages::archives::set_parent(&app, out.clone());
    assert!(s.get_can_read(), "{}", s.get_read_hint());
    ctrl(&ui, Key::Return);
    assert!(s.get_busy());
    wait(&ui, "the read", 300, |ui| {
        !ui.global::<ArchivesState>().get_busy()
    });
    eprintln!("read: {}", s.get_tape_headline());
    for l in s.get_tape_log().iter() {
        eprintln!("  {} {}", l.time, l.text);
    }
    assert_eq!(s.get_tape_word(), "COMPLETE", "{}", s.get_tape_headline());
    let files = s.get_tape_files();
    assert_eq!(files.row_count(), sizes.len());
    let folder = std::fs::read_dir(&out)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("the new tape folder");
    for (i, size) in sizes.iter().enumerate() {
        let p = folder.join(format!("file-{i:04}.bin"));
        let got = std::fs::metadata(&p).unwrap().len();
        assert_eq!(got, *size, "{}", p.display());
    }
    assert!(folder.join("report.json").is_file());
}
