// SPDX-License-Identifier: GPL-3.0-or-later
//! About glue: [`crate::about::About`] to `AboutState`; the third-party
//! licence list and the diagnostics bundle (written on a worker thread into
//! a folder the user chooses).
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

use super::kit_b::{choose, Pick};
use super::{background, list_row, open_path, rows_in, ss, stats, tone, window};
use crate::about::{About, Bundle, HOMEPAGE};
use crate::app::{update_model, App};
use crate::backup::Tone;
use crate::ui::{AboutState, AppWindow, ListRow};

/// The page's dialogs use ids 100 to 109 ([`answer`]).
pub const ASK_STOP: u32 = 100;

#[derive(Default)]
pub struct View {
    pub state: RefCell<About>,
    rows: Rc<VecModel<ListRow>>,
    win: Cell<(usize, usize)>,
}

fn with(app: &Rc<App>, f: fn(&App)) -> impl Fn() + 'static {
    let w = Rc::downgrade(app);
    move || {
        if let Some(app) = w.upgrade() {
            f(&app)
        }
    }
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    *app.pages.about.state.borrow_mut() = About::new(drivesalvage::version_line());
    let s = ui.global::<AboutState>();
    s.set_crates(ModelRc::from(app.pages.about.rows.clone()));
    let w = Rc::downgrade(app);
    s.on_crates_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.about.win.set(window(f, c));
            render_rows(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_select_crate(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages.about.state.borrow_mut().select(i.max(0) as usize);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_query(move |q| {
        if let Some(app) = w.upgrade() {
            app.pages.about.state.borrow_mut().set_query(&q);
            render(&app);
        }
    });
    s.on_make_bundle(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Choose where the diagnostics folder goes",
            None,
            |app, p| bundle_into(app, p[0].clone()),
        )
    }));
    s.on_open_bundle(with(app, |app| {
        let p = match &app.pages.about.state.borrow().bundle {
            Some(Ok(b)) => Some(b.folder.clone()),
            _ => None,
        };
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    s.on_open_homepage(with(app, |app| {
        if app.opts.desktop {
            let _ = std::process::Command::new("xdg-open").arg(HOMEPAGE).spawn();
        }
    }));
    render(app);
}

/// `YYYYMMDD-HHMMSS` now.
fn stamp() -> String {
    let t = drivesalvage_appcore::clock::now();
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.year(),
        t.month(),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// Write the diagnostics bundle into a new folder under `parent`.
pub fn bundle_into(app: &App, parent: PathBuf) {
    if !app.pages.about.state.borrow_mut().start_bundle() {
        return;
    }
    render(app);
    let b = app.backend.clone();
    let version = app.pages.about.state.borrow().version.clone();
    let settings = app.opts.settings.clone();
    let stamp = stamp();
    background(
        app,
        "diagnostics",
        move || {
            let drives: Vec<String> = b
                .drives()
                .iter()
                .map(|d| format!("{} {}", d.device.display(), d.name()))
                .collect();
            b.about_bundle(&parent, &stamp, &version, settings.as_deref(), &drives)
                .map(|(folder, files)| Bundle { folder, files })
        },
        |app, r| {
            app.pages.about.state.borrow_mut().bundled(r);
            render(app);
        },
    );
}

/// The page was opened.
pub fn shown(_app: &App) {}

/// Ctrl+Return: nothing to start.
pub fn start(_app: &App) {}

/// Ctrl+.: nothing runs.
pub fn ask_stop(_app: &App) {}

/// F5: nothing to read again.
pub fn refresh(_app: &App) {}

/// A dialog of this page (id 100 to 109) was confirmed: none.
pub fn answer(_app: &App, _id: u32) {}

fn render_rows(app: &App) {
    let v = &app.pages.about;
    let st = v.state.borrow();
    let rows = rows_in(v.win.get(), st.shown.len(), |i| {
        let (t, sub) = st.row(i)?;
        Some(list_row(
            i,
            &t,
            &sub,
            "",
            Tone::Neutral,
            "",
            Tone::Neutral,
            false,
        ))
    });
    drop(st);
    update_model(&v.rows, rows);
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<AboutState>();
    let st = app.pages.about.state.borrow();
    s.set_version(ss(&st.version));
    s.set_licence(ss(
        "GNU General Public License, version 3 or later. This app uses the Slint toolkit under its GPL-3.0 option, so the program as a whole is distributed under GPL-3.0. There is no warranty.",
    ));
    s.set_homepage(ss(HOMEPAGE));
    s.set_summary(ss(st.summary()));
    s.set_intro(ss(&st.licences.intro));
    s.set_overview(stats(
        st.licences
            .overview
            .iter()
            .map(|(l, n)| (l.clone(), n.clone(), Tone::Neutral))
            .collect(),
    ));
    s.set_crate_total(st.shown.len() as i32);
    s.set_crate_current(if st.shown.is_empty() {
        -1
    } else {
        st.current as i32
    });
    s.set_query(ss(&st.query));
    s.set_licence_text(ss(st.selected_text()));
    s.set_bundling(st.bundling);
    s.set_has_bundle(matches!(st.bundle, Some(Ok(_))));
    let (t, tn) = st.bundle_text();
    s.set_bundle_text(ss(t));
    s.set_bundle_tone(tone(tn));
    drop(st);
    render_rows(app);
}
