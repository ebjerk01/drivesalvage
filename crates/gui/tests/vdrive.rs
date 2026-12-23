// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end: the Disc backup page with the real backend (appcore's drive
//! worker) against a DSTEST virtual drive, driven from the keyboard through
//! Slint's testing backend. Run by scripts/vtest/guitest.sh, which starts
//! the drive and sets:
//!
//!   DS_GUI_E2E_FOLDER        backup folder (empty)
//!   DRIVESALVAGE_GUI_VENDOR  DSTEST (only DSTEST drives are listed)
//!   DRIVESALVAGE_GUI_DRIVES  the virtual drive's /dev/srN only
//!
//! Without DS_GUI_E2E_FOLDER the test does nothing.
//!
//! The Audio CD test runs when DS_GUI_E2E_AUDIO names an (empty) folder for
//! the rip; the virtual drive then holds an audio CD.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::appcore::AppcoreBackend;
use drivesalvage_gui::backend::Backend;
use drivesalvage_gui::ui::{
    AppState, AppWindow, AudioState, BackupState, CellState, FocusTrace, JobPhase, PagePhase,
};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Model, SharedString};

fn press(ui: &AppWindow, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn tab_to(ui: &AppWindow, label: &str) {
    for _ in 0..60 {
        press(ui, Key::Tab);
        if ui.global::<FocusTrace>().get_current().starts_with(label) {
            return;
        }
    }
    panic!("Tab never reached {label:?}");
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

#[test]
fn backup_retry_and_re_export_of_a_virtual_disc() {
    let Some(folder) = std::env::var_os("DS_GUI_E2E_FOLDER").map(PathBuf::from) else {
        eprintln!("DS_GUI_E2E_FOLDER not set: skipped (see scripts/vtest/guitest.sh)");
        return;
    };
    let backend = AppcoreBackend {
        settings: None,
        ..AppcoreBackend::default()
    };
    // Safety: the filter must leave exactly the virtual drive.
    let drives = backend.drives();
    assert_eq!(drives.len(), 1, "{drives:?}");
    assert_eq!(drives[0].vendor.trim(), "DSTEST");
    eprintln!("drive: {} {}", drives[0].device.display(), drives[0].name());

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    ui.show().unwrap();
    let app = App::install(
        &ui,
        Arc::new(backend),
        Options {
            probe: false,
            desktop: false,
            gallery: false,
            settings: None,
        },
    );
    app.set_folder(folder.clone());
    ui.invoke_focus_start();
    let b = ui.global::<BackupState>();
    app.probe();
    wait("the disc", 60, || b.get_disc_ready());
    eprintln!("disc: {} {}", b.get_disc_title(), b.get_disc_kind());
    assert_eq!(b.get_disc_title(), "VTESTVOL");

    // Backup from the keyboard.
    tab_to(&ui, "Start backup");
    press(&ui, Key::Return);
    assert_eq!(b.get_phase(), JobPhase::Running);
    let mut saw_live_map = false;
    let t = Instant::now();
    while b.get_phase() == JobPhase::Running || b.get_phase() == JobPhase::Cancelling {
        assert!(t.elapsed() < Duration::from_secs(600), "backup timed out");
        std::thread::sleep(Duration::from_millis(20));
        app::pump();
        saw_live_map |= b.get_map_live() && b.get_map_cells().row_count() > 0;
    }
    eprintln!("result: {:?} · {}", b.get_phase(), b.get_verdict());
    assert!(saw_live_map, "no live map while reading");
    assert_eq!(b.get_phase(), JobPhase::Damaged, "{}", b.get_verdict());
    assert!(
        b.get_verdict().contains("unreadable"),
        "{}",
        b.get_verdict()
    );
    assert!(b.get_map_cells().iter().any(|c| c == CellState::Bad));
    assert!(b.get_file_total() > 0);
    let jobs: Vec<PathBuf> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    let job = &jobs[0];
    assert!(job.join("disc.dsr").is_dir());
    assert!(job.join("worklog.jsonl").is_file());
    assert!(std::fs::read_dir(job).unwrap().any(|e| e
        .unwrap()
        .path()
        .extension()
        .is_some_and(|x| x == "iso")));

    // Read damaged areas again (the replayed damage stays).
    wait("the probe after the job", 60, || b.get_can_retry());
    tab_to(&ui, "Read damaged areas again");
    press(&ui, Key::Return);
    wait("the retry", 600, || {
        b.get_phase() != JobPhase::Running && b.get_phase() != JobPhase::Cancelling
    });
    eprintln!("retry: {:?} · {}", b.get_phase(), b.get_verdict());
    assert_eq!(b.get_phase(), JobPhase::Damaged, "{}", b.get_verdict());

    // Re-export without the disc.
    tab_to(&ui, "Re-export");
    press(&ui, Key::Return);
    wait("the re-export", 600, || {
        b.get_phase() != JobPhase::Running && b.get_phase() != JobPhase::Cancelling
    });
    eprintln!("re-export: {:?} · {}", b.get_phase(), b.get_verdict());
    assert_eq!(b.get_phase(), JobPhase::Damaged, "{}", b.get_verdict());
    let log = std::fs::read_to_string(job.join("worklog.jsonl")).unwrap();
    eprintln!("work log: {} lines", log.lines().count());
}

/// An audio CD on the virtual drive: read, ripped securely from the
/// keyboard, then verified, through appcore (`audio::rip`) as the app runs
/// it.
#[test]
fn audio_cd_rip_of_a_virtual_disc() {
    let Some(folder) = std::env::var_os("DS_GUI_E2E_AUDIO").map(PathBuf::from) else {
        eprintln!("DS_GUI_E2E_AUDIO not set: skipped (see scripts/vtest/guitest.sh)");
        return;
    };
    let backend = AppcoreBackend {
        settings: None,
        ..AppcoreBackend::default()
    };
    // Safety: the filter must leave exactly the virtual drive.
    let drives = backend.drives();
    assert_eq!(drives.len(), 1, "{drives:?}");
    assert_eq!(drives[0].vendor.trim(), "DSTEST");

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    ui.show().unwrap();
    let app = App::install(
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
    ui.global::<AppState>().invoke_navigate("audio".into());
    let s = ui.global::<AudioState>();
    wait("the audio CD", 60, || {
        s.get_has_disc() || s.get_headline_tone() == drivesalvage_gui::ui::Tone::Bad
    });
    assert!(s.get_has_disc(), "{}", s.get_headline());
    eprintln!("disc: {} · {}", s.get_album(), s.get_headline());
    assert_eq!(s.get_tracks().row_count(), 2);
    // The virtual drive is not in the drive database: the entered offset.
    assert!(!s.get_has_db());
    drivesalvage_gui::pages::audio::set_folder(&app, folder.clone());
    assert!(s.get_can_start(), "{}", s.get_start_hint());
    tab_to(&ui, "Start rip");
    press(&ui, Key::Return);
    assert_eq!(s.get_phase(), PagePhase::Working);
    let mut saw_progress = false;
    let t = Instant::now();
    while s.get_busy() {
        assert!(t.elapsed() < Duration::from_secs(600), "rip timed out");
        std::thread::sleep(Duration::from_millis(20));
        app::pump();
        saw_progress |= s.get_fraction() > 0.0
            && (0..s.get_tracks().row_count())
                .filter_map(|i| s.get_tracks().row_data(i))
                .any(|r| r.progress > 0.0);
    }
    eprintln!("result: {:?} · {}", s.get_phase(), s.get_headline());
    assert!(saw_progress, "no live track progress");
    assert_eq!(s.get_phase(), PagePhase::Done, "{}", s.get_headline());
    for i in 0..2 {
        let r = s.get_tracks().row_data(i).unwrap();
        assert_eq!(r.badge, "OK", "{r:?}");
        assert!(r.crc.contains("test = copy"), "{r:?}");
    }
    assert!(s.get_has_map());
    assert!(!s
        .get_map_cells()
        .iter()
        .any(|c| c == CellState::Bad || c == CellState::Pending));
    // Verify the files against the report.
    tab_to(&ui, "PROBLEMS");
    press(&ui, Key::Return);
    tab_to(&ui, "Verify files");
    press(&ui, Key::Return);
    wait("the verification", 120, || s.get_verified() != "");
    eprintln!("verify: {}", s.get_verified());
    assert_eq!(
        s.get_verified_tone(),
        drivesalvage_gui::ui::Tone::Good,
        "{}",
        s.get_verified()
    );
}
