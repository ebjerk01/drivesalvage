// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end: the Error correction page with the real backend (appcore's
//! `ecc`) on a scratch image file: protect it (IMAGE.ecc), verify it,
//! damage a few bytes the way `dd conv=notrunc` would, verify again (the
//! damage is found), and write a repaired copy that must equal the
//! original. Driven from the keyboard through Slint's testing backend. Run
//! by scripts/vtest/guitest.sh, which makes the image and sets:
//!
//!   DS_GUI_E2E_ECC   the scratch image (a file in an empty folder)
//!
//! guitest.sh compares the repaired copy with its own copy of the
//! original afterwards (cmp). Without DS_GUI_E2E_ECC the test does nothing.

use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::appcore::AppcoreBackend;
use drivesalvage_gui::pages;
use drivesalvage_gui::ui::{AppState, AppWindow, EccState, FocusTrace};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, SharedString};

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

fn tab_to(ui: &AppWindow, label: &str) {
    for _ in 0..120 {
        press(ui, Key::Tab);
        if ui.global::<FocusTrace>().get_current().starts_with(label) {
            return;
        }
    }
    panic!("Tab never reached {label:?}");
}

/// Run the page's action and wait for its result; returns the word.
fn run(ui: &AppWindow, what: &str) -> String {
    let s = ui.global::<EccState>();
    assert!(s.get_can_start(), "{what}: {}", s.get_start_hint());
    ctrl(ui, Key::Return);
    let t = Instant::now();
    while s.get_busy() || !s.get_has_result() {
        assert!(
            t.elapsed() < Duration::from_secs(120),
            "timed out waiting for {what}: {}",
            s.get_headline()
        );
        std::thread::sleep(Duration::from_millis(20));
        app::pump();
    }
    eprintln!("{what}: {} · {}", s.get_word(), s.get_headline());
    s.get_word().to_string()
}

#[test]
fn protect_verify_damage_and_repair_an_image() {
    let Some(image) = std::env::var_os("DS_GUI_E2E_ECC").map(PathBuf::from) else {
        eprintln!("DS_GUI_E2E_ECC not set: skipped (see scripts/vtest/guitest.sh)");
        return;
    };
    assert!(image.is_file(), "{} must be an image file", image.display());
    let original = std::fs::read(&image).unwrap();
    assert!(original.len() >= 2048 * 64, "the image is too small");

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
    ui.global::<AppState>().invoke_navigate("ecc".into());
    let s = ui.global::<EccState>();
    pages::ecc::set_image(&app, image.clone());
    assert!(!s.get_has_ecc(), "a fresh image has no .ecc yet");

    // Protect: Action → Protect (two to the right), Ctrl+Return.
    tab_to(&ui, "Action");
    press(&ui, Key::RightArrow);
    press(&ui, Key::RightArrow);
    assert_eq!(s.get_button(), "Create ECC data");
    assert_eq!(run(&ui, "protect"), "COMPLETE");
    let mut ecc = image.clone().into_os_string();
    ecc.push(".ecc");
    let ecc = PathBuf::from(ecc);
    assert!(ecc.is_file(), "no {}", ecc.display());
    assert!(s.get_has_ecc(), "the new data is used from now on");

    // Verify: every block checks out.
    tab_to(&ui, "Action");
    press(&ui, Key::LeftArrow);
    press(&ui, Key::LeftArrow);
    assert_eq!(s.get_button(), "Verify");
    assert_eq!(run(&ui, "verify"), "COMPLETE");

    // Damage 3 blocks, as dd conv=notrunc would.
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&image)
            .unwrap();
        for block in [5u64, 17, 40] {
            f.seek(SeekFrom::Start(block * 2048 + 100)).unwrap();
            f.write_all(&[0x5a; 512]).unwrap();
        }
    }
    assert_eq!(run(&ui, "verify the damaged image"), "DAMAGED");
    assert!(
        s.get_headline().contains("can be repaired"),
        "{}",
        s.get_headline()
    );

    // Repair into a new file; the damaged image stays as it is.
    press(&ui, Key::RightArrow);
    assert_eq!(s.get_button(), "Repair");
    let out = PathBuf::from(s.get_output().as_str());
    assert!(!out.exists());
    assert_eq!(run(&ui, "repair"), "COMPLETE");
    let repaired = std::fs::read(&out).unwrap();
    assert!(
        repaired == original,
        "the repaired copy differs from the original"
    );
    assert!(
        std::fs::read(&image).unwrap() != original,
        "the image was changed"
    );
    eprintln!("repaired copy: {}", out.display());
}
