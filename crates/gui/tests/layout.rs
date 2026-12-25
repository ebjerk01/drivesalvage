// SPDX-License-Identifier: GPL-3.0-or-later
//! Layout checks with Slint's testing backend: the Disc library's catalogue
//! (the list of discs, the selected disc's record, its contents and
//! buttons) stays inside its panel at the default size, a short laptop
//! window, a large window and the narrow layout (420 px wide, tall enough
//! that the whole scrolling column is in view: the search API leaves out
//! what a Flickable clips). Before the fix the list
//! and the record ran past the panel's bottom at 1280x800 and "Read again"
//! past its right edge. Every page's header (its title and buttons) and the
//! narrow layout's top bar stay inside the narrowest window the app allows
//! (420 px) in every screenshot state: "Start batch Ctrl+↵" ran past it.
//! Tab keeps the focused control in view in every scrolling column: the
//! record column of the Disc library at 1366x700, and every page at a
//! short laptop window and in the narrow layout. Every button stays inside
//! its panel in every screenshot state, at 1366x700 and 420x800. No panel
//! runs past the window, and a page's header keeps its height in every
//! state, at 1280x800 and 420x800.
//!
//! Every check runs once per font ("leg"): Inter, the app's font, and each
//! installed fallback the app may pick without it (DejaVu Sans, Noto Sans,
//! Cantarell; `theme::SANS`), set explicitly so the result does not depend
//! on the build machine's default font. Before the fix the layouts were
//! only checked with Inter, and with Noto Sans the narrow Create image
//! header and the Disc library's record ran out of room. A font that is not
//! installed is skipped with a note; at least one fallback must run.
//! `DRIVESALVAGE_GUI_LAYOUT_FONTS="DejaVu Sans,Noto Sans"` runs only those.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::demo::{DemoBackend, DEMO_BLOCKS};
use drivesalvage_gui::pages::shots_5;
use drivesalvage_gui::shots;
use drivesalvage_gui::theme;
use drivesalvage_gui::ui::{AppWindow, FocusTrace, SettingsState, Theme};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, SharedString};

/// The sans families under test: the app's own first, then the fallbacks
/// of `theme::SANS`.
const LEG_FONTS: &[&str] = &["Inter", "DejaVu Sans", "Noto Sans", "Cantarell"];

/// Debian/Ubuntu packages of the fallbacks, for the failure message.
const FALLBACK_PACKAGES: &str = "fonts-dejavu-core, fonts-noto-core or fonts-cantarell";

/// The (sans, mono) pairs to run: Inter with JetBrains Mono, each fallback
/// sans with the mono font the app picks without JetBrains Mono.
fn legs() -> Vec<(String, String)> {
    let has = theme::installed();
    let only: Option<Vec<String>> = std::env::var("DRIVESALVAGE_GUI_LAYOUT_FONTS")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.split(',').map(|s| s.trim().to_owned()).collect());
    let mut out = Vec::new();
    for &sans in LEG_FONTS {
        if only.as_ref().is_some_and(|o| !o.iter().any(|f| f == sans)) {
            continue;
        }
        if !has(sans) {
            eprintln!("layout: font {sans:?} is not installed, its leg is skipped");
            continue;
        }
        let mono = if sans == "Inter" {
            theme::choose(theme::MONO, &has)
        } else {
            theme::choose(&theme::MONO[1..], &has)
        };
        out.push((sans.to_owned(), mono));
    }
    if let Some(o) = &only {
        assert!(
            !out.is_empty(),
            "none of DRIVESALVAGE_GUI_LAYOUT_FONTS={o:?} is installed"
        );
    } else {
        assert!(
            out.iter().any(|(s, _)| s != "Inter"),
            "no fallback sans font is installed (of {:?}): install {FALLBACK_PACKAGES}",
            &LEG_FONTS[1..]
        );
    }
    out
}

thread_local! {
    /// The (sans, mono) families `setup_with` gives the window.
    static FONTS: RefCell<(String, String)> = RefCell::new(("Inter".into(), "JetBrains Mono".into()));
}

/// Run `check` once per font leg, each in a thread of its own (with its
/// own testing platform); a leg's failure does not stop the others, and
/// the test fails at the end with every leg's message.
fn each_font(test: &str, check: impl Fn(&str) + Sync) {
    let check = &check;
    let failed: Vec<String> = std::thread::scope(|s| {
        let runs: Vec<_> = legs()
            .into_iter()
            .map(|(sans, mono)| {
                let leg = format!("[{sans}]");
                let fonts = (sans.clone(), mono.clone());
                let run = s.spawn(move || {
                    i_slint_backend_testing::init_no_event_loop();
                    eprintln!("layout: {test} with {} / {}", fonts.0, fonts.1);
                    FONTS.with(|f| *f.borrow_mut() = fonts);
                    check(&leg);
                });
                (sans, mono, run)
            })
            .collect();
        runs.into_iter()
            .filter_map(|(sans, mono, run)| {
                let e = run.join().err()?;
                let msg = e
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_default();
                Some(format!("with {sans} / {mono}: {msg}"))
            })
            .collect()
    });
    assert!(failed.is_empty(), "{test}:\n{}", failed.join("\n"));
}

/// A window of `w` x `h` (the testing platform is set up once per thread,
/// by the test).
fn setup(w: f32, h: f32) -> (AppWindow, Rc<App>) {
    setup_with(w, h, false)
}

fn setup_with(w: f32, h: f32, gallery: bool) -> (AppWindow, Rc<App>) {
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(LogicalSize::new(w, h));
    ui.show().unwrap();
    let app = App::install(
        &ui,
        Arc::new(DemoBackend {
            delay: Duration::ZERO,
            chunk: DEMO_BLOCKS / 40,
        }),
        Options {
            probe: false,
            desktop: false,
            gallery,
            settings: None,
        },
    );
    // The leg's fonts, in place of what `App::install` found installed.
    FONTS.with(|f| {
        let (sans, mono) = &*f.borrow();
        let t = ui.global::<Theme>();
        t.set_font_sans(sans.into());
        t.set_font_mono(mono.into());
    });
    app::pump();
    (ui, app)
}

/// (left, top, right, bottom) of an element.
type Rect = (f32, f32, f32, f32);

fn rect(e: &ElementHandle) -> Rect {
    let p = e.absolute_position();
    let s = e.size();
    (p.x, p.y, p.x + s.width, p.y + s.height)
}

/// The element with this accessible label (a button's label text has it
/// too: the largest, the button, is the one).
fn by_label(ui: &AppWindow, label: &str, at: &str) -> Rect {
    let all: Vec<Rect> = ElementHandle::find_by_accessible_label(ui, label)
        .map(|e| rect(&e))
        .collect();
    assert!(!all.is_empty(), "{at}: no {label:?}");
    let area = |r: &Rect| (r.2 - r.0) * (r.3 - r.1);
    let big = all
        .iter()
        .copied()
        .fold(all[0], |a, b| if area(&b) > area(&a) { b } else { a });
    // Every match is the same control: inside the largest.
    for r in &all {
        assert!(
            r.0 >= big.0 - 0.5 && r.2 <= big.2 + 0.5 && r.1 >= big.1 - 0.5 && r.3 <= big.3 + 0.5,
            "{at}: {label:?}: several controls {all:?}"
        );
    }
    big
}

fn by_id(ui: &AppWindow, id: &str) -> Rect {
    let all: Vec<_> = ElementHandle::find_by_element_id(ui, id).collect();
    assert_eq!(all.len(), 1, "{id:?}: {} elements", all.len());
    rect(&all[0])
}

fn inside(what: &str, r: Rect, outer: Rect, size: (f32, f32)) {
    const E: f32 = 0.5;
    assert!(
        r.0 >= outer.0 - E && r.1 >= outer.1 - E && r.2 <= outer.2 + E && r.3 <= outer.3 + E,
        "{what} {r:?} runs past {outer:?} at {}x{}",
        size.0,
        size.1
    );
}

#[test]
fn the_catalogue_fits_its_panel() {
    i_slint_backend_testing::init_no_event_loop();
    each_font("the_catalogue_fits_its_panel", catalogue_fits);
}

fn catalogue_fits(leg: &str) {
    for size in [
        (1280.0, 800.0),
        (1366.0, 700.0),
        (2560.0, 1440.0),
        (420.0, 2400.0),
    ] {
        for (disc, read_again) in [("contents", false), ("read-again", true)] {
            let (ui, app) = setup(size.0, size.1);
            if read_again {
                shots_5::library_read_again(&app, &ui);
            } else {
                shots_5::library_contents(&app, &ui);
            }
            app::pump();
            let at = format!("{leg} {disc} at {}x{}", size.0, size.1);
            let panel = by_label(&ui, "Library views", &at);
            let narrow = size.0 < 760.0;
            if !narrow {
                // The panel ends inside the window.
                assert!(panel.3 <= size.1 + 0.5, "{at}: panel {panel:?}");
            }
            inside(
                &format!("{at}: the list of discs"),
                by_label(&ui, "Discs", &at),
                panel,
                size,
            );
            // The record: wide windows scroll it in a column of its own,
            // the narrow layout stacks it in the page's column.
            let room = if narrow {
                panel
            } else {
                let f = by_id(&ui, "CatalogueView::details-flick");
                inside(&format!("{at}: the record"), f, panel, size);
                f
            };
            let mut buttons = vec!["Open folder", "Edit notes…"];
            if read_again {
                buttons.push("Read again");
            }
            for b in buttons {
                let r = by_label(&ui, b, &at);
                // Within the column's width (the record may scroll).
                assert!(
                    r.0 >= room.0 - 0.5 && r.2 <= room.2 + 0.5,
                    "{at}: {b} {r:?} is wider than {room:?}"
                );
                if narrow || size.1 >= 1000.0 {
                    inside(&format!("{at}: {b}"), r, room, size);
                }
            }
            if !read_again && (narrow || size.1 >= 1000.0) {
                // Tall enough to show the whole record with its contents.
                inside(
                    &format!("{at}: the contents"),
                    by_label(&ui, "Tracks and files of the disc", &at),
                    room,
                    size,
                );
            }
        }
    }
}

/// The narrowest window the app allows (`AppWindow`'s `min-width`).
const NARROWEST: f32 = 420.0;

#[test]
fn headers_fit_the_narrowest_window() {
    i_slint_backend_testing::init_no_event_loop();
    each_font("headers_fit_the_narrowest_window", headers_fit);
}

fn headers_fit(_leg: &str) {
    let size = (NARROWEST, 800.0);
    let mut bad = Vec::new();
    for (name, state) in shots::STATES {
        let (ui, app) = setup_with(size.0, size.1, true);
        state(&app, &ui);
        app::pump();
        let mut headers = 0;
        // A page's title row with its buttons (`PageHeader` is Disc
        // backup's), a second row of header buttons, and the narrow
        // layout's bar with the drawer button.
        for kind in ["PageTitle", "PageHeader", "PageActions", "TopBar"] {
            for header in ElementHandle::find_by_element_type_name(&ui, kind) {
                headers += 1;
                for e in header.query_descendants().find_all() {
                    if e.accessible_role()
                        .is_none_or(|r| r == AccessibleRole::None)
                    {
                        continue;
                    }
                    let r = rect(&e);
                    if r.2 - r.0 <= 0.0 {
                        continue;
                    }
                    if r.0 < -0.5 || r.1 < -0.5 || r.2 > size.0 + 0.5 {
                        let label = e.accessible_label().unwrap_or_default();
                        bad.push(format!("{name}: {kind} {label:?} at {r:?}"));
                    }
                }
            }
        }
        // And every panel's buttons stay inside it.
        panel_overflows(&ui, name, size, &mut bad);
        assert!(
            headers >= 2 || *name == "gallery",
            "{name}: {headers} headers found"
        );
        if *name == "library-idle" {
            assert_eq!(
                ElementHandle::find_by_element_type_name(&ui, "PageActions").count(),
                1,
                "{name}: the second row of header buttons"
            );
        }
    }
    assert!(
        bad.is_empty(),
        "header controls run past a {}x{} window, or buttons past their panel:\n{}",
        size.0,
        size.1,
        bad.join("\n")
    );
}

/// Every button stays inside the panel it is in, across its width, in
/// every screenshot state at a short laptop window (the narrow layout is
/// checked with the headers). With DejaVu Sans "Save as preset" ran past
/// the Disc library's Batch panel.
#[test]
fn buttons_stay_inside_their_panels() {
    i_slint_backend_testing::init_no_event_loop();
    each_font("buttons_stay_inside_their_panels", |_| {
        let size = (1366.0, 700.0);
        let mut bad = Vec::new();
        for (name, state) in shots::STATES {
            let (ui, app) = setup_with(size.0, size.1, true);
            state(&app, &ui);
            app::pump();
            panel_overflows(&ui, name, size, &mut bad);
        }
        assert!(
            bad.is_empty(),
            "buttons run past their panel:\n{}",
            bad.join("\n")
        );
    });
}

/// No panel runs past the window's sides, and a page's header (its title,
/// subtitle and buttons) keeps its height in every state of the page, at
/// 1280x800 and in the narrow layout (420x800): the outside review found
/// Disk rescue's running column past the window edge and the panels
/// jumping up when a job started (the subtitle wrapped to two lines or
/// one by the header buttons' width).
#[test]
fn panels_fit_and_headers_hold_still() {
    i_slint_backend_testing::init_no_event_loop();
    each_font("panels_fit_and_headers_hold_still", |leg| {
        let mut bad = Vec::new();
        for size in [(1280.0, 800.0), (NARROWEST, 800.0)] {
            // Page id -> (state, header height) of its first state.
            let mut first: Vec<(String, String, f32)> = Vec::new();
            for (name, state) in shots::STATES {
                let (ui, app) = setup_with(size.0, size.1, true);
                state(&app, &ui);
                app::pump();
                let page = ui
                    .global::<drivesalvage_gui::ui::AppState>()
                    .get_page()
                    .to_string();
                let panels = ElementQuery::from_root(&ui)
                    .match_descendants()
                    .match_inherits("Panel")
                    .find_all();
                for panel in panels {
                    let p = rect(&panel);
                    if p.2 - p.0 <= 0.0 || p.3 - p.1 <= 0.0 {
                        continue;
                    }
                    if p.0 < -0.5 || p.2 > size.0 + 0.5 {
                        let msg = format!(
                            "{leg} {name} at {}x{}: panel {:?} {p:?} runs past the window",
                            size.0,
                            size.1,
                            panel.accessible_label().unwrap_or_default()
                        );
                        if !bad.contains(&msg) {
                            bad.push(msg);
                        }
                    }
                }
                let headers: Vec<Rect> = ["PageTitle", "PageHeader"]
                    .iter()
                    .flat_map(|k| ElementHandle::find_by_element_type_name(&ui, k))
                    .map(|h| rect(&h))
                    .filter(|r| r.2 - r.0 > 0.0)
                    .collect();
                let Some(h) = headers.first() else { continue };
                let height = h.3 - h.1;
                match first.iter().find(|(p, _, _)| *p == page) {
                    None => first.push((page, (*name).to_owned(), height)),
                    Some((_, was, h0)) if (height - h0).abs() > 0.5 => bad.push(format!(
                        "{leg} {name} at {}x{}: the {page} header is {height} px high, {h0} in {was}",
                        size.0, size.1
                    )),
                    Some(_) => {}
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    });
}

/// Buttons of the window that run past the side of their panel.
fn panel_overflows(ui: &AppWindow, name: &str, size: (f32, f32), bad: &mut Vec<String>) {
    let panels = ElementQuery::from_root(ui)
        .match_descendants()
        .match_inherits("Panel")
        .find_all();
    for panel in panels {
        let p = rect(&panel);
        if p.2 - p.0 <= 0.0 || p.3 - p.1 <= 0.0 {
            continue;
        }
        let title = panel.accessible_label().unwrap_or_default();
        for b in panel
            .query_descendants()
            .match_accessible_role(AccessibleRole::Button)
            .find_all()
        {
            let r = rect(&b);
            if r.2 - r.0 <= 0.0 || r.3 - r.1 <= 0.0 {
                continue;
            }
            if r.0 < p.0 - 0.5 || r.2 > p.2 + 0.5 {
                let label = b.accessible_label().unwrap_or_default();
                let msg = format!(
                    "{name} at {}x{}: {label:?} {r:?} runs past panel {title:?} {p:?}",
                    size.0, size.1
                );
                // A panel component that inherits Panel matches twice.
                if !bad.contains(&msg) {
                    bad.push(msg);
                }
            }
        }
    }
}

fn press(ui: &AppWindow, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

/// Tab until the focused element's label is `label`, letting a smooth
/// scroll finish after each step.
fn tab_to(ui: &AppWindow, label: &str) {
    let mut seen = Vec::new();
    for _ in 0..80 {
        press(ui, Key::Tab);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
        app::pump();
        let f = ui.global::<FocusTrace>().get_current().to_string();
        if f == label {
            return;
        }
        seen.push(f);
    }
    panic!("Tab never reached {label:?}; focus went {seen:?}");
}

#[test]
fn the_record_scrolls_to_the_keyboard_focus() {
    i_slint_backend_testing::init_no_event_loop();
    each_font("the_record_scrolls_to_the_keyboard_focus", record_scrolls);
}

fn record_scrolls(leg: &str) {
    let size = (1366.0, 700.0);
    let (ui, app) = setup(size.0, size.1);
    shots_5::library_contents(&app, &ui);
    app::pump();
    let at = &format!("{leg} contents at 1366x700");
    let flick = by_id(&ui, "CatalogueView::details-flick");
    let contents = "Tracks and files of the disc";
    // Below the fold: cut off at the bottom, or (a font with taller lines)
    // entirely, which leaves it out of the search.
    let before: Vec<Rect> = ElementHandle::find_by_accessible_label(&ui, contents)
        .map(|e| rect(&e))
        .filter(|r| r.3 > r.1)
        .collect();
    assert!(
        before.iter().all(|r| r.3 > flick.3 + 0.5),
        "{at}: the contents {before:?} are not below the fold of {flick:?}"
    );
    ui.invoke_focus_start();
    tab_to(&ui, contents);
    let after = by_label(&ui, contents, at);
    // Its top in view, and as much of it as fits.
    assert!(
        after.1 >= flick.1 - 0.5 && after.3.min(after.1 + (flick.3 - flick.1)) <= flick.3 + 0.5,
        "{at}: the focused contents {after:?} are not in view in {flick:?}"
    );
    // And back up: Shift+Tab to the record's first button shows it again.
    let shift: SharedString = Key::Shift.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: shift.clone(),
    });
    for _ in 0..20 {
        press(&ui, Key::Tab);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
        app::pump();
        if ui.global::<FocusTrace>().get_current() == "Open folder" {
            break;
        }
    }
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: shift });
    assert_eq!(ui.global::<FocusTrace>().get_current(), "Open folder");
    inside(
        &format!("{at}: the focused Open folder"),
        by_label(&ui, "Open folder", at),
        flick,
        size,
    );
}

/// A state of every page with the most to Tab through (no dialog open);
/// Settings is walked on each of its tabs.
const WALKS: &[&str] = &[
    "backup-finished-damage",
    "worklog-problems",
    "drives-idle",
    "audio-result",
    "library-contents",
    "library-check",
    "library-reports",
    "rescue-summary",
    "files-idle",
    "images-report",
    "salvage-preview",
    "diagnose-steps",
    "burn-plan",
    "ecc-idle",
    "vdrives-idle",
    "tape-idle",
    "create-idle",
    "settings-idle",
    "about-idle",
    "fbackup-idle",
    "fbackup-browse",
    "archives-idle",
    "archives-problems",
    "archives-sets",
];

/// Tab through every page at a short laptop window and in the narrow
/// layout: after each step the focused control is in view in every
/// scrolling column (Flickable) it is in. Before the fix the narrow
/// Settings page did not scroll at all (its column had no height to
/// scroll), so the controls below the fold were out of reach.
#[test]
fn keyboard_focus_stays_in_view() {
    i_slint_backend_testing::init_no_event_loop();
    each_font("keyboard_focus_stays_in_view", focus_in_view);
}

fn focus_in_view(leg: &str) {
    let mut bad = Vec::new();
    for size in [(1366.0, 700.0), (NARROWEST, 700.0)] {
        for name in WALKS {
            let state = shots::STATES
                .iter()
                .find(|(n, _)| n == name)
                .unwrap_or_else(|| panic!("no state {name}"))
                .1;
            let tabs: &[i32] = if name.starts_with("settings") {
                &[0, 1, 2, 3]
            } else {
                &[-1]
            };
            for &tab in tabs {
                let (ui, app) = setup_with(size.0, size.1, true);
                state(&app, &ui);
                if tab >= 0 {
                    ui.global::<SettingsState>().set_tab(tab);
                }
                app::pump();
                let at = format!("{leg} {name} (tab {tab}) at {}x{}", size.0, size.1);
                ui.invoke_focus_start();
                // Once round the page (back at the first stop), at most 120.
                let mut first = String::new();
                for step in 0..120 {
                    press(&ui, Key::Tab);
                    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
                    app::pump();
                    let label = ui.global::<FocusTrace>().get_current().to_string();
                    if label.is_empty() {
                        continue;
                    }
                    if label == first {
                        break;
                    }
                    if first.is_empty() {
                        first = label.clone();
                    }
                    if let Err(e) = in_view(&ui, &label) {
                        bad.push(format!("{at}, Tab {step}: {e}"));
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "focus out of view:\n{}", bad.join("\n"));
}

/// Whether a control labelled `label` is in view: one of the elements
/// with that label (a panel may share a tab's name) is shown in every
/// Flickable it is in.
fn in_view(ui: &AppWindow, label: &str) -> Result<(), String> {
    // The search leaves out what a Flickable clips entirely.
    let all: Vec<Rect> = ElementHandle::find_by_accessible_label(ui, label)
        .map(|e| rect(&e))
        .filter(|r| r.3 > r.1)
        .collect();
    if all.is_empty() {
        return Err(format!("{label:?} is out of view"));
    }
    // Each scrolling column on screen with the elements of that label in it.
    let columns: Vec<(Rect, Vec<Rect>)> = ElementHandle::find_by_element_type_name(ui, "Flickable")
        .map(|f| {
            let inner = f
                .query_descendants()
                .match_accessible_label(label)
                .find_all()
                .iter()
                .map(rect)
                .collect();
            (rect(&f), inner)
        })
        // Not the narrow layout's closed drawer.
        .filter(|(fr, _)| fr.2 > 0.0 && fr.3 > fr.1)
        .collect();
    // Its top in view, and as much of it as fits.
    let shown =
        |r: &Rect, fr: &Rect| r.1 >= fr.1 - 0.5 && r.3.min(r.1 + (fr.3 - fr.1)) <= fr.3 + 0.5;
    let visible = |r: &Rect| {
        columns
            .iter()
            .filter(|(_, inner)| inner.contains(r))
            .all(|(fr, _)| shown(r, fr))
    };
    if all.iter().any(visible) {
        Ok(())
    } else {
        Err(format!("{label:?} {all:?} is out of view"))
    }
}

slint::slint! {
    #[edition = "1.19"]
    export component FontProbe inherits Window {
        in property <string> family;
        out property <length> sample-width: sample.preferred-width;
        sample := Text {
            text: "Open folder · Read again · Create image · Burn this image · Tracks and files of the disc";
            font-family: root.family;
            font-size: 14px;
        }
    }
}

/// The app falls back to the narrowest good sans first (`theme::SANS`
/// after Inter), so a machine without Inter keeps as much room as it can.
/// Prints the width of a line of button labels in every installed family.
#[test]
fn fallbacks_go_narrowest_first() {
    i_slint_backend_testing::init_no_event_loop();
    let has = theme::installed();
    let probe = FontProbe::new().unwrap();
    let mut widths = Vec::new();
    for &f in theme::SANS {
        if !has(f) {
            eprintln!("layout: font {f:?} is not installed");
            continue;
        }
        probe.set_family(f.into());
        let w = probe.get_sample_width();
        eprintln!("layout: {f}: {w:.1} px");
        if f != theme::SANS[0] {
            widths.push((f, w));
        }
    }
    for pair in widths.windows(2) {
        assert!(
            pair[0].1 <= pair[1].1 + 0.5,
            "fallback {} ({:.1} px) is wider than the next, {} ({:.1} px)",
            pair[0].0,
            pair[0].1,
            pair[1].0,
            pair[1].1
        );
    }
}
