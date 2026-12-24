// SPDX-License-Identifier: GPL-3.0-or-later
//! UI tests of the Data tapes & archives page with Slint's testing backend
//! (no window, no display) and the demo backend: the tape read from the
//! keyboard, the tape-motion opt-in, stopping, opening a tape file in the
//! Archives tab, MTF sets that are encrypted or span files, extraction.
//! Then the appcore backend on a fake sysfs and a generated tar: tape
//! drives not in the list are refused, tape motion without the opt-in is
//! refused before anything is opened, and an archive is listed and
//! extracted for real. No tape drive is touched.
#![allow(dead_code, unused_imports)]

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_appcore::archives::{ExtractRequest, Source, Status};
use drivesalvage_appcore::datatape::Motion;
use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::appcore::AppcoreBackend;
use drivesalvage_gui::backend::demo::{DemoBackend, DEMO_BLOCKS};
use drivesalvage_gui::backend::demo_pages_d::{DEMO_BKF, DEMO_TAR};
use drivesalvage_gui::backend::pages_d::PagesD;
use drivesalvage_gui::backend::sysfs::Filter;
use drivesalvage_gui::pages;
use drivesalvage_gui::ui::*;
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Model, SharedString};

fn setup_with(delay: Duration) -> (AppWindow, Rc<App>) {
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
    ui.global::<AppState>().invoke_navigate("archives".into());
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

fn tab_to(ui: &AppWindow, label: &str) -> Vec<String> {
    let mut seen = Vec::new();
    for _ in 0..150 {
        press(ui, Key::Tab);
        let f = focused(ui);
        if f.starts_with(label) {
            return seen;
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

fn identified(ui: &AppWindow) -> bool {
    let s = ui.global::<ArchivesState>();
    s.get_has_drive() && !s.get_identifying() && s.get_drive_props().row_count() > 4
}

#[test]
fn tape_read_from_the_keyboard_with_motion_off_by_default() {
    let (ui, app) = setup_with(Duration::ZERO);
    let s = ui.global::<ArchivesState>();
    assert_eq!(s.get_tab(), 0);
    wait(&ui, "the drive list and identify", identified);
    assert!(s.get_drives().row_data(0).unwrap().contains("/dev/nst0"));
    assert_eq!(s.get_alerts().row_count(), 1, "the TapeAlert flag is shown");
    // Tape motion is off: the buttons are disabled and the page refuses.
    assert!(!s.get_allow_motion());
    assert!(!s.get_can_move());
    s.invoke_move_tape(0);
    assert!(!s.get_moving());
    // Rewind first needs the opt-in.
    pages::archives::set_flag(&app, "rewind", true);
    assert!(!s.get_can_read());
    assert!(
        s.get_read_hint().contains("Allow tape motion"),
        "{}",
        s.get_read_hint()
    );
    // The switch is reachable from the keyboard; Space turns it on.
    tab_to(&ui, "Allow tape motion");
    press(&ui, " ");
    assert!(s.get_allow_motion());
    assert!(s.get_can_read());
    assert!(s.get_can_move());
    s.invoke_move_tape(0);
    wait(&ui, "the rewind", |ui| {
        !ui.global::<ArchivesState>().get_moving()
    });
    assert_eq!(s.get_tape_headline(), "Rewind: done");
    // Read (Ctrl+Return) into a new folder.
    assert!(s.get_output().starts_with("/home/user/Tapes/tape-"));
    ctrl(&ui, Key::Return);
    assert!(s.get_busy());
    wait(&ui, "the read", |ui| {
        !ui.global::<ArchivesState>().get_busy()
    });
    assert_eq!(s.get_tape_word(), "DAMAGE", "{}", s.get_tape_headline());
    let files = s.get_tape_files();
    assert_eq!(files.row_count(), 3);
    assert!(files.row_data(0).unwrap().active, "the tar opens");
    assert!(!files.row_data(2).unwrap().active, "no archive in file 2");
    let stats = s.get_tape_stats();
    assert_eq!(stats.row_data(3).unwrap().value, "2", "two bad blocks");
    assert!(s.get_tape_log().row_count() > 3);
    // Open tape file 0 in the Archives tab.
    s.invoke_open_tape_file(0);
    assert_eq!(s.get_tab(), 1);
    wait(&ui, "the archive", |ui| {
        ui.global::<ArchivesState>().get_has_archive()
    });
    assert!(s.get_source().ends_with("file-0000.bin"));
    assert!(s.get_total() > 0);
    assert_eq!(s.get_arch_word(), "DAMAGE");
}

#[test]
fn tape_stop_asks_first_and_keeps_what_was_read() {
    let (ui, _app) = setup_with(Duration::from_millis(20));
    let s = ui.global::<ArchivesState>();
    wait(&ui, "the drive list and identify", identified);
    ctrl(&ui, Key::Return);
    assert!(s.get_busy());
    ctrl(&ui, ".");
    let a = ui.global::<AppState>();
    assert!(a.get_dialog_shown());
    assert_eq!(a.get_dialog_confirm(), "Stop");
    a.invoke_dialog_confirmed();
    wait(&ui, "the stop", |ui| {
        !ui.global::<ArchivesState>().get_busy()
    });
    assert_eq!(s.get_tape_word(), "STOPPED");
    assert!(s.get_tape_headline().contains("kept"));
}

fn opened(ui: &AppWindow) -> bool {
    let s = ui.global::<ArchivesState>();
    !s.get_opening() && (s.get_has_archive() || s.get_arch_word() == "CANNOT OPEN")
}

#[test]
fn mtf_sets_encrypted_and_spanned_then_extract() {
    let (ui, app) = setup_with(Duration::ZERO);
    let s = ui.global::<ArchivesState>();
    s.invoke_set_tab(1);
    assert!(!s.get_can_extract_all());
    pages::archives::open_source(&app, PathBuf::from(DEMO_BKF));
    wait(&ui, "the .bkf", opened);
    assert_eq!(s.get_sets().row_count(), 2);
    let set2 = s.get_sets().row_data(1).unwrap();
    assert_eq!(set2.badge, "ENCRYPTED");
    assert!(set2.why.contains("never decrypted"));
    assert!(s.get_locked_note().contains("never decrypts"));
    assert!(s.get_continues(), "the backup goes on on another file");
    // Add the next file: read again with it.
    pages::archives::add_next(&app, PathBuf::from("/home/user/Backups/server-2009-2.bkf"));
    wait(&ui, "the spanned backup", opened);
    assert!(!s.get_continues());
    assert_eq!(s.get_next_count(), 1);
    assert!(s
        .get_arch_props()
        .iter()
        .any(|p| p.label == "Medium 2" && p.value.ends_with("server-2009-2.bkf")));
    // Problems only; the encrypted member explains itself.
    s.invoke_set_filter(1);
    let n = s.get_total();
    assert!(n > 0);
    let mut found = false;
    for i in 0..n {
        pages::archives::select(&app, i as usize);
        if s.get_explain().contains("never decrypts") {
            found = true;
            break;
        }
    }
    assert!(found, "an encrypted member is explained");
    // Extract all into a new folder: the encrypted ones are not written.
    s.invoke_set_filter(0);
    s.invoke_extract(true);
    wait(&ui, "the extraction", |ui| {
        let s = ui.global::<ArchivesState>();
        !s.get_busy() && s.get_has_output()
    });
    assert_eq!(s.get_arch_word(), "DAMAGE", "{}", s.get_arch_headline());
    assert!(
        s.get_extract_details().contains("encrypted"),
        "{}",
        s.get_extract_details()
    );
}

#[test]
fn extract_chosen_from_the_keyboard_and_marks() {
    let (ui, app) = setup_with(Duration::ZERO);
    let s = ui.global::<ArchivesState>();
    pages::archives::open_source(&app, PathBuf::from(DEMO_TAR));
    wait(&ui, "the tar", opened);
    assert_eq!(s.get_tab(), 1);
    // The first row (a folder) is chosen with everything under it.
    assert!(s.get_can_extract(), "{}", s.get_extract_hint());
    s.invoke_mark(1);
    assert_eq!(s.get_marked(), 1);
    assert!(s.get_extract_hint().contains("marked"));
    s.invoke_clear_marks();
    assert_eq!(s.get_marked(), 0);
    pages::archives::set_flag(&app, "include_damaged", true);
    assert!(s.get_include_damaged());
    ctrl(&ui, Key::Return);
    wait(&ui, "the extraction", |ui| {
        let s = ui.global::<ArchivesState>();
        !s.get_busy() && s.get_has_output()
    });
    assert!(s.get_arch_log().row_count() >= 2);
    // A tape read folder of separate files does not open as a whole.
    pages::archives::open_source(&app, PathBuf::from("/home/user/Tapes/tape-2026-12-01"));
    wait(&ui, "the refusal", opened);
    assert_eq!(s.get_arch_word(), "CANNOT OPEN");
    assert!(s.get_arch_headline().contains("Open one of its tape files"));
}

// ---- The appcore backend ----------------------------------------------------

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-gui-pd-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// A POSIX ustar archive of `(name, data)` files.
fn tar(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, data) in files {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(b"0000644\0");
        h[108..116].copy_from_slice(b"0001750\0");
        h[116..124].copy_from_slice(b"0001750\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        h[136..148].copy_from_slice(b"14724001100\0");
        h[148..156].copy_from_slice(b"        ");
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

fn backend(root: &Path) -> AppcoreBackend {
    AppcoreBackend {
        filter: Filter::default(),
        sys: root.join("sys"),
        settings: None,
        ..AppcoreBackend::default()
    }
}

#[test]
fn appcore_refuses_tape_drives_not_listed_and_motion_without_the_opt_in() {
    let root = tmp("sys");
    let d = root.join("sys/bus/scsi/devices/9:0:0:0");
    fs::create_dir_all(d.join("scsi_tape/nst7")).unwrap();
    fs::write(d.join("type"), "1\n").unwrap();
    fs::write(d.join("vendor"), "DSTEST  \n").unwrap();
    fs::write(d.join("model"), "FAKE TAPE").unwrap();
    let b = backend(&root);
    let v = b.dt_drives();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].node, PathBuf::from("/dev/nst7"));
    let e = b.dt_identify(Path::new("/dev/sda")).unwrap_err();
    assert!(e.contains("not one of the tape drives"), "{e}");
    let e = b
        .dt_motion(Path::new("/dev/nst7"), Motion::Rewind, false)
        .unwrap_err();
    assert!(e.contains("Allow tape motion"), "{e}");
    let e = b
        .dt_motion(Path::new("/dev/sdb"), Motion::Unload, true)
        .unwrap_err();
    assert!(e.contains("not one of the tape drives"), "{e}");
    // A filter for another vendor hides it.
    let other = AppcoreBackend {
        filter: Filter {
            vendor: Some("OTHER".into()),
            devices: Vec::new(),
        },
        ..backend(&root)
    };
    assert!(other.dt_drives().is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn appcore_lists_and_extracts_a_real_tar() {
    let dir = tmp("tar");
    let a = dir.join("docs.tar");
    fs::write(
        &a,
        tar(&[
            ("docs/a.txt", b"hello\n"),
            ("docs/b.txt", b"world\n"),
            ("top.txt", b"x"),
        ]),
    )
    .unwrap();
    let b = backend(&dir);
    let src = Source::new(&a);
    let o = b
        .arch_open(&src, &AtomicBool::new(false), &mut |_| {})
        .unwrap();
    assert_eq!(o.report.members.len(), 3);
    assert!(o.report.members.iter().all(|m| m.status == Status::Intact));
    let out = dir.join("docs-files");
    let req = ExtractRequest {
        source: src.clone(),
        map: o.map.clone(),
        out: out.clone(),
        paths: vec!["docs".into()],
        include_damaged: false,
    };
    let x = b
        .arch_extract(&req, &AtomicBool::new(false), &mut |_| {})
        .unwrap();
    assert_eq!(x.report.written.len(), 2, "{:?}", x.report);
    assert_eq!(fs::read(out.join("docs/a.txt")).unwrap(), b"hello\n");
    assert!(!out.join("top.txt").exists(), "only the chosen folder");
    // The folder is not empty now: a second extraction is refused.
    let e = b
        .arch_extract(&req, &AtomicBool::new(false), &mut |_| {})
        .unwrap_err();
    assert!(!e.is_empty());
    fs::remove_dir_all(dir).unwrap();
}
