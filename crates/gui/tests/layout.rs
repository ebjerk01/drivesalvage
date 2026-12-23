// SPDX-License-Identifier: GPL-3.0-or-later
//! Layout checks with Slint's testing backend: the Disc library's catalogue
//! (the list of discs, the selected disc's record, its contents and
//! buttons) stays inside its panel at the default size, a short laptop
//! window, a large window and the narrow layout (420 px wide, tall enough
//! that the whole scrolling column is in view: the search API leaves out
//! what a Flickable clips). Before the fix the list
//! and the record ran past the panel's bottom at 1280x800 and "Read again"
//! past its right edge.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::demo::{DemoBackend, DEMO_BLOCKS};
use drivesalvage_gui::pages::shots_5;
use drivesalvage_gui::ui::AppWindow;
use i_slint_backend_testing::ElementHandle;
use slint::{ComponentHandle, LogicalSize};

/// A window of `w` x `h` (the testing platform is set up once per thread,
/// by the test).
fn setup(w: f32, h: f32) -> (AppWindow, Rc<App>) {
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
            gallery: false,
            settings: None,
        },
    );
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
            let at = format!("{disc} at {}x{}", size.0, size.1);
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
