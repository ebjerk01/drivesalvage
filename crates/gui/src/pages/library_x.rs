// SPDX-License-Identifier: GPL-3.0-or-later
//! The Disc library page's catalogue extras, as in the GTK app: the kind
//! filter and photo thumbnails, a disc's tracks and files (an extracted
//! file opens), Read again for one disc, the Duplicates… sheet, Open
//! library folder, a queue row's folder, and the weekly library check
//! (a systemd user timer; the demo backend never installs one).
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use slint::{ComponentHandle, Image, ModelRc, VecModel};

use super::kit_b::strings;
use super::{background, list_row, open_path, rows_in, ss, window};
use crate::app::{update_model, App};
use crate::backup::{Notice, Tone};
use crate::library::KINDS;
use crate::library_x;
use crate::ui::{AppWindow, LibraryState, ListRow};

#[derive(Default)]
pub struct View {
    contents: Rc<VecModel<ListRow>>,
    contents_win: Cell<(usize, usize)>,
    dups: Rc<VecModel<ListRow>>,
    dups_win: Cell<(usize, usize)>,
    /// The duplicates (title, subtitle, badge) and their summary.
    dup_rows: RefCell<Vec<(String, String, String)>>,
    pub dups_shown: Cell<bool>,
    dups_summary: RefCell<String>,
    /// Thumbnails by their name in the catalogue (`None`: not readable).
    thumbs: RefCell<HashMap<String, Option<Image>>>,
    pending: RefCell<HashSet<String>>,
    /// The weekly library check: on, and the library it was read for.
    pub weekly: Cell<bool>,
    weekly_of: RefCell<Option<PathBuf>>,
    weekly_busy: Cell<bool>,
    /// The file opened last (tests).
    pub opened: RefCell<Option<PathBuf>>,
    /// A batch ended: show its report once the library is read again.
    pub show_report: Cell<bool>,
}

fn with(app: &Rc<App>, f: fn(&App)) -> impl Fn() + 'static {
    let w = Rc::downgrade(app);
    move || {
        if let Some(app) = w.upgrade() {
            f(&app);
        }
    }
}

fn with_i(app: &Rc<App>, f: fn(&App, i32)) -> impl Fn(i32) + 'static {
    let w = Rc::downgrade(app);
    move |i| {
        if let Some(app) = w.upgrade() {
            f(&app, i);
        }
    }
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<LibraryState>();
    let v = &app.pages.library_x;
    s.set_kinds(strings(KINDS.iter().map(|k| k.0.to_owned())));
    s.set_contents(ModelRc::from(v.contents.clone()));
    s.set_dups(ModelRc::from(v.dups.clone()));
    s.on_set_kind(with_i(app, |app, i| {
        app.pages
            .library
            .state
            .borrow_mut()
            .set_kind(i.max(0) as usize);
        super::library::render(app);
    }));
    let w = Rc::downgrade(app);
    s.on_contents_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.library_x.contents_win.set(window(f, c));
            render(&app);
        }
    });
    s.on_open_content(with_i(app, |app, i| open_content(app, i.max(0) as usize)));
    s.on_read_again(with(app, read_again));
    s.on_show_duplicates(with(app, show_duplicates));
    s.on_close_duplicates(with(app, |app| {
        app.pages.library_x.dups_shown.set(false);
        render(app);
        app.with_ui(|ui| ui.invoke_focus_start());
    }));
    let w = Rc::downgrade(app);
    s.on_dups_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.library_x.dups_win.set(window(f, c));
            render(&app);
        }
    });
    s.on_open_library_folder(with(app, |app| {
        let root = app.pages.library.state.borrow().root.clone();
        if let Some(r) = root {
            open_path(app, &r);
        }
    }));
    s.on_open_queue(with_i(app, |app, i| open_queue(app, i.max(0) as usize)));
    let w = Rc::downgrade(app);
    s.on_set_weekly_check(move |on| {
        if let Some(app) = w.upgrade() {
            set_weekly(&app, on);
        }
    });
}

/// A catalogue row's thumbnail: the disc's first photo, read once in the
/// background (the row shows without one meanwhile).
pub fn row_thumb(app: &App, e: Option<&drivesalvage_archive::Entry>) -> Image {
    let Some(name) = e
        .and_then(|e| e.thumbnails.first())
        .map(|t| t.image.clone())
    else {
        return Image::default();
    };
    thumb(app, &name)
}

fn thumb(app: &App, name: &str) -> Image {
    let v = &app.pages.library_x;
    if let Some(img) = v.thumbs.borrow().get(name) {
        return img.clone().unwrap_or_default();
    }
    let Some(root) = app.pages.library.state.borrow().root.clone() else {
        return Image::default();
    };
    // A bounded cache: a library with thousands of discs reads only what
    // is shown.
    if v.thumbs.borrow().len() > 2_000 {
        v.thumbs.borrow_mut().clear();
    }
    if v.pending.borrow_mut().insert(name.to_owned()) {
        let b = app.backend.clone();
        let n = name.to_owned();
        background(
            app,
            "library thumbnail",
            move || {
                b.library_thumb(&root, &n)
                    .ok()
                    .and_then(|png| crate::files::png_rgba(&png))
            },
            {
                let name = name.to_owned();
                move |app, r: Option<(u32, u32, Vec<u8>)>| {
                    let v = &app.pages.library_x;
                    v.pending.borrow_mut().remove(&name);
                    let img = r.map(|(w, h, px)| {
                        Image::from_rgba8(
                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                                &px, w, h,
                            ),
                        )
                    });
                    v.thumbs.borrow_mut().insert(name, img);
                    super::library::render(app);
                }
            },
        );
    }
    Image::default()
}

fn open_content(app: &App, i: usize) {
    let st = app.pages.library.state.borrow();
    let (Some(e), Some(dir)) = (st.entry(), st.entry_folder()) else {
        return;
    };
    let rows = library_x::contents(e);
    let Some(row) = rows.get(i) else {
        return;
    };
    match library_x::content_file(e, &dir, i) {
        Some(f) if f.exists() => {
            drop(st);
            *app.pages.library_x.opened.borrow_mut() = Some(f.clone());
            open_path(app, &f);
        }
        Some(_) => {
            drop(st);
            app.toast(&Notice {
                text: "The copy of this file is missing from the disc's folder: run Check library"
                    .into(),
                tone: Tone::Warn,
            });
        }
        None => {
            let text = if row.title.starts_with("Track ") {
                "Audio tracks are in the disc's image: open its folder"
            } else {
                "This file was not copied out of the disc (damaged or skipped)"
            };
            drop(st);
            app.toast(&Notice {
                text: text.into(),
                tone: Tone::Neutral,
            });
        }
    }
}

/// Read the selected disc again where it failed (only that disc).
pub fn read_again(app: &App) {
    let o = app.pages.library.state.borrow_mut().start_read_again();
    match o {
        Some(o) => {
            app.toast(&Notice {
                text: "Insert the disc when its drive opens: only this disc is read".into(),
                tone: Tone::Neutral,
            });
            super::library::run_batch(app, o);
        }
        None => super::library::render(app),
    }
}

fn show_duplicates(app: &App) {
    let (summary, rows) = library_x::duplicates(app.pages.library.state.borrow().all_entries());
    let v = &app.pages.library_x;
    *v.dups_summary.borrow_mut() = summary;
    *v.dup_rows.borrow_mut() = rows;
    v.dups_shown.set(true);
    render(app);
}

fn open_queue(app: &App, i: usize) {
    let folder = app
        .pages
        .library
        .state
        .borrow()
        .queue()
        .get(i)
        .and_then(|q| q.folder.clone());
    match folder {
        Some(f) => {
            *app.pages.library_x.opened.borrow_mut() = Some(f.clone());
            open_path(app, &f);
        }
        None => app.toast(&Notice {
            text: "This disc has no folder (it was not archived)".into(),
            tone: Tone::Neutral,
        }),
    }
}

fn set_weekly(app: &App, on: bool) {
    let v = &app.pages.library_x;
    let Some(root) = app.pages.library.state.borrow().root.clone() else {
        app.toast(&Notice {
            text: "Choose the library folder first".into(),
            tone: Tone::Warn,
        });
        render(app);
        return;
    };
    if v.weekly_busy.replace(true) {
        return;
    }
    render(app);
    let b = app.backend.clone();
    background(
        app,
        "library check timer",
        move || {
            let r = b.set_library_check_timer(&root, on);
            (r, b.library_check_timer(&root))
        },
        move |app, (r, now)| {
            let v = &app.pages.library_x;
            v.weekly_busy.set(false);
            v.weekly.set(now);
            match r {
                Ok(()) => app.toast(&Notice {
                    text: if on {
                        "The library is checked every week".into()
                    } else {
                        "The weekly library check is off".into()
                    },
                    tone: Tone::Good,
                }),
                Err(e) => app.error_dialog("Cannot switch the library check", &e),
            }
            render(app);
        },
    );
}

/// Read the weekly check's state when the library changes.
fn weekly_state(app: &App) {
    let v = &app.pages.library_x;
    let root = app.pages.library.state.borrow().root.clone();
    if *v.weekly_of.borrow() == root {
        return;
    }
    v.weekly_of.replace(root.clone());
    let Some(root) = root else {
        v.weekly.set(false);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "library check timer",
        move || b.library_check_timer(&root),
        |app, on| {
            app.pages.library_x.weekly.set(on);
            render(app);
        },
    );
}

/// Fill this part of the page (from `pages::library::render`).
pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    weekly_state(app);
    let s = ui.global::<LibraryState>();
    let v = &app.pages.library_x;
    // The batch report opens by itself when a batch ends (as in the GTK
    // app): the REPORTS tab with the newest report, the batch's own.
    let report_ready = {
        let st = app.pages.library.state.borrow();
        !st.loading && !st.busy() && st.data.is_some() && !st.reports().is_empty()
    };
    if report_ready && v.show_report.replace(false) {
        s.set_tab(2);
        s.set_report_current(0);
        super::library::read_report(app, 0);
        return;
    }
    let st = app.pages.library.state.borrow();
    s.set_kind(st.kind as i32);
    // The selected disc: thumbnails, tracks and files.
    let (rows, note, thumbs) = match st.entry() {
        Some(e) => (
            library_x::contents(e),
            library_x::contents_note(e),
            library_x::thumbs(e),
        ),
        None => (Vec::new(), String::new(), Vec::new()),
    };
    let total = rows.len();
    let shown = rows_in(v.contents_win.get(), total, |i| {
        let r = rows.get(i)?;
        Some(list_row(
            i,
            &r.title,
            &r.subtitle,
            &r.meta,
            r.tone,
            &r.badge,
            Tone::Unknown,
            false,
        ))
    });
    s.set_contents_total(total as i32);
    s.set_contents_note(ss(note));
    let read_again = st.read_again_blocker();
    s.set_can_read_again(read_again.is_none());
    s.set_needs_pass(st.entry().is_some_and(|e| e.record.state.needs_pass()));
    s.set_read_again_hint(ss(read_again.unwrap_or_else(|| {
        "Read this disc again where it failed: insert it when asked".into()
    })));
    s.set_weekly_check(v.weekly.get());
    s.set_weekly_busy(v.weekly_busy.get());
    let has_lib = st.data.is_some();
    drop(st);
    update_model(&v.contents, shown);
    let imgs: Vec<Image> = thumbs.iter().map(|(_, name)| thumb(app, name)).collect();
    s.set_thumbs(ModelRc::new(VecModel::from(imgs)));
    s.set_thumb_names(strings(thumbs.into_iter().map(|t| t.0)));
    // The duplicates sheet.
    let shown_dups = v.dups_shown.get() && has_lib;
    s.set_dups_shown(shown_dups);
    s.set_dups_summary(ss(v.dups_summary.borrow().as_str()));
    let d = v.dup_rows.borrow();
    s.set_dups_total(d.len() as i32);
    let rows = rows_in(v.dups_win.get(), d.len(), |i| {
        let (t, sub, badge) = d.get(i)?;
        let tn = if badge == "DISC" {
            Tone::Warn
        } else {
            Tone::Neutral
        };
        Some(list_row(i, t, sub, "", tn, badge, tn, false))
    });
    drop(d);
    update_model(&v.dups, rows);
}
