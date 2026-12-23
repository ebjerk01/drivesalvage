// SPDX-License-Identifier: GPL-3.0-or-later
//! UI tests with Slint's testing backend (no window, no display): the
//! contrast of the design tokens, the keyboard focus order, keyboard
//! activation, the dialog focus trap and a whole demo backup driven through
//! the window and the worker thread.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::demo::{demo_disc, demo_drives, DemoBackend, DEMO_BLOCKS};
use drivesalvage_gui::runner::Msg;
use drivesalvage_gui::theme::{contrast, DARK, LIGHT};
use drivesalvage_gui::ui::{AppState, AppWindow, BackupState, FocusTrace, JobPhase, Theme};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Model, SharedString};

fn setup(delay: Duration) -> (AppWindow, Rc<App>, PathBuf) {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    ui.show().unwrap();
    let backend = DemoBackend {
        delay,
        chunk: DEMO_BLOCKS / 40,
    };
    let app = App::install(
        &ui,
        Arc::new(backend),
        Options {
            probe: false,
            desktop: false,
            gallery: true,
            settings: None,
        },
    );
    app.handle(Msg::Drives(
        demo_drives(),
        Some(("/dev/sr1".into(), Ok(demo_disc()))),
    ));
    let dir = std::env::temp_dir().join(format!(
        "ds-gui-test-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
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

/// Tab until the focused element's label starts with `label`.
fn tab_to(ui: &AppWindow, label: &str) {
    let mut seen = Vec::new();
    for _ in 0..60 {
        press(ui, Key::Tab);
        let f = focused(ui);
        if f.starts_with(label) {
            return;
        }
        seen.push(f);
    }
    panic!("Tab never reached {label:?}; focus went {seen:?}");
}

/// Pump the worker's messages until `done` or a timeout.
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

fn rgb(c: slint::Color) -> (u8, u8, u8) {
    (c.red(), c.green(), c.blue())
}

#[test]
fn tokens_meet_wcag_aa() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    let t = ui.global::<Theme>();
    // The dark palette in Rust is the one ui/theme.slint starts with.
    let argb = |c: slint::Color| c.as_argb_encoded();
    assert_eq!(argb(t.get_bg()), 0xff00_0000 | DARK.bg);
    assert_eq!(argb(t.get_text_faint()), 0xff00_0000 | DARK.text_faint);
    assert_eq!(argb(t.get_map_gap()), 0xff00_0000 | DARK.map_gap);
    assert_eq!(argb(t.get_scrim()), DARK.scrim);
    let mut failures = Vec::new();
    for (name, p) in [("dark", &DARK), ("light", &LIGHT)] {
        app::apply_palette(&ui, p);
        failures.extend(
            palette_failures(&t)
                .into_iter()
                .map(|f| format!("{name}: {f}")),
        );
    }
    assert!(
        failures.is_empty(),
        "contrast below WCAG AA:\n{}",
        failures.join("\n")
    );
}

/// Every text/background pair of the palette now set below its minimum.
fn palette_failures(t: &Theme) -> Vec<String> {
    let surfaces = [
        ("bg", t.get_bg()),
        ("panel", t.get_panel()),
        ("raised", t.get_raised()),
        ("sunken", t.get_sunken()),
    ];
    let mut failures = Vec::new();
    let mut check = |fg: &str, f: slint::Color, bg: &str, b: slint::Color, min: f64| {
        let r = contrast(rgb(f), rgb(b));
        if r < min {
            failures.push(format!("{fg} on {bg}: {r:.2} < {min}"));
        }
    };
    // Text (1.4.3, 4.5:1): every text colour, and every tone used as text,
    // on every surface.
    let texts = [
        ("text", t.get_text()),
        ("text-dim", t.get_text_dim()),
        ("text-faint", t.get_text_faint()),
        ("accent", t.get_accent()),
        ("good", t.get_good()),
        ("warn", t.get_warn()),
        ("bad", t.get_bad()),
        ("unknown", t.get_unknown()),
    ];
    for (fname, f) in texts {
        for (bname, b) in surfaces {
            check(fname, f, bname, b, 4.5);
        }
    }
    // Text on filled buttons and selected rows.
    for (bname, b) in [
        ("accent", t.get_accent()),
        ("accent-hover", t.get_accent_hover()),
        ("accent-pressed", t.get_accent_pressed()),
    ] {
        check("on-accent", t.get_on_accent(), bname, b, 4.5);
    }
    for (bname, b) in [
        ("danger", t.get_danger()),
        ("danger-hover", t.get_danger_hover()),
    ] {
        check("on-danger", t.get_on_danger(), bname, b, 4.5);
    }
    check(
        "text",
        t.get_text(),
        "accent-tint",
        t.get_accent_tint(),
        4.5,
    );
    check(
        "accent",
        t.get_accent(),
        "accent-tint",
        t.get_accent_tint(),
        4.5,
    );
    // Badges: the tone's text on its own tint.
    check("good", t.get_good(), "good-tint", t.get_good_tint(), 4.5);
    check("warn", t.get_warn(), "warn-tint", t.get_warn_tint(), 4.5);
    check("bad", t.get_bad(), "bad-tint", t.get_bad_tint(), 4.5);
    // Non-text (1.4.11, 3:1): the focus ring on every surface, the map's
    // states against the map background. "Not tried" is meant to recede and
    // is told apart by its legend entry and the summary line, so it is held
    // only to telling apart from the background at all.
    for (bname, b) in surfaces {
        check("focus", t.get_focus(), bname, b, 3.0);
    }
    for (fname, f) in [
        ("map-good", t.get_map_good()),
        ("map-recovered", t.get_map_recovered()),
        ("map-pending", t.get_map_pending()),
        ("map-bad", t.get_map_bad()),
        ("map-gap", t.get_map_gap()),
    ] {
        check(fname, f, "sunken", t.get_sunken(), 3.0);
    }
    check(
        "map-untried",
        t.get_map_untried(),
        "sunken",
        t.get_sunken(),
        1.3,
    );
    // Unreadable and read must differ for colour-blind users too: their
    // luminance differs, not just the hue.
    check(
        "map-bad",
        t.get_map_bad(),
        "map-good",
        t.get_map_good(),
        1.15,
    );
    check(
        "map-bad",
        t.get_map_bad(),
        "map-pending",
        t.get_map_pending(),
        1.15,
    );
    check(
        "map-recovered",
        t.get_map_recovered(),
        "map-good",
        t.get_map_good(),
        1.15,
    );
    failures
}

#[test]
fn focus_moves_through_the_page_in_order() {
    let (ui, _app, dir) = setup(Duration::ZERO);
    let mut order = Vec::new();
    for _ in 0..40 {
        press(&ui, Key::Tab);
        order.push(focused(&ui));
    }
    let at = |label: &str| {
        order
            .iter()
            .position(|f| f.starts_with(label))
            .unwrap_or_else(|| panic!("{label:?} not in the focus order {order:?}"))
    };
    // Navigation first, then the drives, the disc, the map, the log, the
    // backup options and Start.
    assert!(at("Pages") < at("DSTEST Virtual BD-RE"), "{order:?}");
    assert!(
        at("DSTEST Virtual BD-RE") < at("DSTEST Virtual DVD-RW"),
        "{order:?}"
    );
    assert!(at("DSTEST Virtual DVD-RW") < at("Eject"), "{order:?}");
    assert!(at("Eject") < at("Sector map"), "{order:?}");
    assert!(at("Sector map") < at("WORK LOG"), "{order:?}");
    assert!(at("WORK LOG") < at("Choose…"), "{order:?}");
    assert!(at("Choose…") < at("Read passes"), "{order:?}");
    assert!(at("Read passes") < at("Extract intact files"), "{order:?}");
    assert!(at("Eject when finished") < at("Start backup"), "{order:?}");
    assert!(at("Start backup") < at("Open project"), "{order:?}");
    // Tab wraps around, and Shift+Tab goes back.
    let first = order[at("Pages")].clone();
    assert!(
        order.iter().filter(|f| **f == first).count() >= 2,
        "no wrap: {order:?}"
    );
    tab_to(&ui, "Start backup");
    press(&ui, Key::Backtab);
    assert_eq!(focused(&ui), "Also create error-correction data");
    press(&ui, Key::Backtab);
    assert_eq!(focused(&ui), "Eject when finished");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn keyboard_selects_a_drive_and_opens_pages() {
    let (ui, _app, dir) = setup(Duration::ZERO);
    let b = ui.global::<BackupState>();
    assert_eq!(b.get_selected(), 0);
    tab_to(&ui, "DSTEST Virtual DVD-RW");
    press(&ui, " ");
    assert_eq!(b.get_selected(), 1);
    tab_to(&ui, "DSTEST Virtual BD-RE");
    press(&ui, Key::Return);
    assert_eq!(b.get_selected(), 0);
    // The sidebar is one stop: arrows move, Return opens.
    tab_to(&ui, "Pages");
    press(&ui, Key::DownArrow);
    press(&ui, Key::Return);
    assert_eq!(ui.global::<AppState>().get_page(), "audio");
    // Ctrl+1 goes back to Disc backup.
    ctrl(&ui, "1");
    assert_eq!(ui.global::<AppState>().get_page(), "backup");
    // The stepper takes arrows.
    tab_to(&ui, "Read passes");
    press(&ui, Key::UpArrow);
    assert_eq!(b.get_passes(), 4);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_dialog_keeps_the_focus_until_closed() {
    let (ui, app, dir) = setup(Duration::ZERO);
    app.error_dialog("Cannot start the backup", "Demo error");
    let s = ui.global::<AppState>();
    assert!(s.get_dialog_shown());
    assert_eq!(focused(&ui), "Close");
    for _ in 0..5 {
        press(&ui, Key::Tab);
        assert_eq!(focused(&ui), "Close");
    }
    press(&ui, Key::Escape);
    assert!(!s.get_dialog_shown());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_demo_backup_runs_from_the_keyboard_to_a_result() {
    let (ui, _app, dir) = setup(Duration::ZERO);
    let b = ui.global::<BackupState>();
    assert!(b.get_can_start(), "start hint: {}", b.get_start_hint());
    tab_to(&ui, "Start backup");
    press(&ui, Key::Return);
    assert_eq!(b.get_phase(), JobPhase::Running);
    wait(&ui, "the result", |ui| {
        ui.global::<BackupState>().get_phase() == JobPhase::Damaged
    });
    assert!(
        b.get_verdict().contains("3 files damaged"),
        "{}",
        b.get_verdict()
    );
    // After a read the drive is probed again; then a retry is offered.
    wait(&ui, "the probe after the job", |ui| {
        ui.global::<BackupState>().get_can_retry()
    });
    assert!(b
        .get_map_cells()
        .iter()
        .any(|c| c == drivesalvage_gui::ui::CellState::Bad));
    assert!(b.get_file_total() > 0);
    // The job folder was made in the chosen folder.
    let jobs: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert_eq!(jobs.len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cancel_asks_first_and_defaults_to_keep_reading() {
    let (ui, app, dir) = setup(Duration::from_millis(20));
    let b = ui.global::<BackupState>();
    let s = ui.global::<AppState>();
    ctrl(&ui, Key::Return);
    assert_eq!(b.get_phase(), JobPhase::Running);
    ctrl(&ui, ".");
    assert!(s.get_dialog_shown());
    assert_eq!(focused(&ui), "Keep reading");
    press(&ui, Key::Return);
    assert!(!s.get_dialog_shown());
    app::pump();
    assert_eq!(b.get_phase(), JobPhase::Running);
    // Now stop it: Tab to Stop backup.
    app.ask_cancel();
    press(&ui, Key::Tab);
    assert_eq!(focused(&ui), "Stop backup");
    press(&ui, Key::Return);
    wait(&ui, "the stop", |ui| {
        ui.global::<BackupState>().get_phase() == JobPhase::Stopped
    });
    assert!(b.get_can_retry() || b.get_can_export());
    let _ = std::fs::remove_dir_all(dir);
}
