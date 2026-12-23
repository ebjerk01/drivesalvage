// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end: the Disk rescue page with the real backend (appcore's
//! rescue) on an image file (never a disk), then the Files page on the
//! rescued image: read the files and copy everything out, and compare with
//! the files the image was made from. Driven from the keyboard through
//! Slint's testing backend. Run by scripts/vtest/guitest.sh, which makes
//! the image and sets:
//!
//!   DS_GUI_E2E_DISK    the image file to rescue (an ext4 file system)
//!   DS_GUI_E2E_TREE    the folder the image was made from
//!   DS_GUI_E2E_RESCUE  the folder for the rescue and the copies (empty)
//!   DRIVESALVAGE_GUI_VENDOR  DSTEST (only DSTEST disks are listed)
//!
//! Without DS_GUI_E2E_DISK the test does nothing.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::appcore::AppcoreBackend;
use drivesalvage_gui::backend::pages_b::PagesB;
use drivesalvage_gui::pages;
use drivesalvage_gui::ui::{AppState, AppWindow, FilesState, PagePhase, RescueState};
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

/// Every file under `dir`, relative.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                todo.push(p);
            } else {
                out.push(p.strip_prefix(dir).unwrap().to_path_buf());
            }
        }
    }
    out
}

#[test]
fn rescue_an_image_file_then_copy_its_files() {
    let Some(disk) = std::env::var_os("DS_GUI_E2E_DISK").map(PathBuf::from) else {
        eprintln!("DS_GUI_E2E_DISK not set: skipped (see scripts/vtest/guitest.sh)");
        return;
    };
    let tree = PathBuf::from(std::env::var_os("DS_GUI_E2E_TREE").expect("DS_GUI_E2E_TREE"));
    let work = PathBuf::from(std::env::var_os("DS_GUI_E2E_RESCUE").expect("DS_GUI_E2E_RESCUE"));
    assert!(disk.is_file(), "{} must be an image file", disk.display());
    let backend = AppcoreBackend {
        settings: None,
        ..AppcoreBackend::default()
    };
    // Safety: the page may list only DSTEST disks, and none is used here.
    for d in backend.rescue_disks() {
        assert_eq!(d.vendor.trim(), "DSTEST", "{d:?}");
    }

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
    ui.global::<AppState>().invoke_navigate("rescue".into());
    let r = ui.global::<RescueState>();
    pages::rescue::set_source_file(&app, disk.clone());
    pages::rescue::set_folder(&app, work.clone());
    wait("the safety checks", 30, || {
        let r = ui.global::<RescueState>();
        !r.get_checking() && r.get_checks().row_count() > 0
    });
    for i in 0..r.get_checks().row_count() {
        let c = r.get_checks().row_data(i).unwrap();
        eprintln!("check: [{}] {} {}", c.word, c.title, c.detail);
    }
    assert!(r.get_can_start(), "{}", r.get_start_hint());
    eprintln!("rescue into {}", r.get_target());
    ctrl(&ui, Key::Return);
    wait("the rescue", 300, || {
        let r = ui.global::<RescueState>();
        !r.get_busy() && r.get_has_result()
    });
    eprintln!("rescue: {}", r.get_headline());
    assert_eq!(r.get_phase(), PagePhase::Done, "{}", r.get_headline());
    assert!(r.get_has_map());
    assert!(r.get_can_browse());

    // Browse the rescued image's files and copy them all out.
    r.invoke_browse_files();
    assert_eq!(ui.global::<AppState>().get_page(), "files");
    let f = ui.global::<FilesState>();
    wait("what the image is", 30, || {
        ui.global::<FilesState>().get_can_scan()
    });
    ctrl(&ui, Key::Return);
    wait("the files", 120, || {
        let f = ui.global::<FilesState>();
        !f.get_busy() && f.get_has_tree()
    });
    eprintln!("files: {}", f.get_headline());
    assert!(f.get_total() > 0);
    let out = work.join("copied");
    pages::files::set_out(&app, out.clone());
    f.invoke_copy_all();
    wait("the copy", 120, || {
        let f = ui.global::<FilesState>();
        !f.get_busy() && f.get_has_copy()
    });
    eprintln!("copy: {}", f.get_headline());
    assert_eq!(f.get_phase(), PagePhase::Done, "{}", f.get_headline());

    // Every file of the tree came back, byte for byte.
    let copied = files_in(&out);
    let want = files_in(&tree);
    assert!(!want.is_empty());
    for rel in &want {
        let hit = copied
            .iter()
            .find(|c| c.ends_with(rel))
            .unwrap_or_else(|| panic!("{} was not copied; got {copied:?}", rel.display()));
        assert_eq!(
            std::fs::read(tree.join(rel)).unwrap(),
            std::fs::read(out.join(hit)).unwrap(),
            "{} differs",
            rel.display()
        );
    }
    eprintln!("{} files copied and identical", want.len());
}
