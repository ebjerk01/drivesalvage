// SPDX-License-Identifier: GPL-3.0-or-later
//! Salvage glue: [`crate::salvage::Salvage`] to `SalvageState`; the
//! partial-file salvage on a worker thread.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drivesalvage_appcore::salvage::default_out;
use slint::{ComponentHandle, Image, ModelRc, VecModel};

use super::kit_b::{self, choose, Pick};
use super::{background, list_row, open_path, rows_in, ss, tone, window};
use crate::app::{update_model, App};
use crate::backend::pages_b::JobEvent;
use crate::salvage::{Phase, Salvage};
use crate::ui::{AppWindow, ListRow, PagePhase, SalvageState};

/// The page's dialog: stop the salvage?
pub const ASK_STOP: u32 = 23;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Salvage>,
    rows: Rc<VecModel<ListRow>>,
    win: Cell<(usize, usize)>,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    asked: Cell<bool>,
    /// Previews read so far (`None`: not readable), shown in the rows.
    previews: RefCell<HashMap<PathBuf, Option<Image>>>,
    pending: RefCell<HashSet<PathBuf>>,
}

/// A preview shown in the app, read once in the background.
fn preview(app: &App, p: &Path) -> Image {
    let v = &app.pages.salvage;
    if let Some(img) = v.previews.borrow().get(p) {
        return img.clone().unwrap_or_default();
    }
    if v.previews.borrow().len() > 1_000 {
        v.previews.borrow_mut().clear();
    }
    if v.pending.borrow_mut().insert(p.to_path_buf()) {
        let b = app.backend.clone();
        let path = p.to_path_buf();
        background(
            app,
            "salvage preview",
            {
                let path = path.clone();
                move || {
                    b.salvage_preview(&path)
                        .ok()
                        .and_then(|png| crate::files::png_rgba(&png))
                }
            },
            move |app, r: Option<(u32, u32, Vec<u8>)>| {
                let v = &app.pages.salvage;
                v.pending.borrow_mut().remove(&path);
                let img = r.map(|(w, h, px)| {
                    Image::from_rgba8(
                        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&px, w, h),
                    )
                });
                v.previews.borrow_mut().insert(path, img);
                render(app);
            },
        );
    }
    Image::default()
}

fn with(app: &Rc<App>, f: fn(&App)) -> impl Fn() + 'static {
    let w = Rc::downgrade(app);
    move || {
        if let Some(app) = w.upgrade() {
            f(&app)
        }
    }
}

fn with_b(app: &Rc<App>, f: fn(&App, bool)) -> impl Fn(bool) + 'static {
    let w = Rc::downgrade(app);
    move |v| {
        if let Some(app) = w.upgrade() {
            f(&app, v)
        }
    }
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<SalvageState>();
    s.set_rows(ModelRc::from(app.pages.salvage.rows.clone()));
    s.on_choose_image(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose the image to salvage files from",
            None,
            |app, p| {
                let map = drivesalvage_appcore::images::find_map(&p[0]);
                set_image(app, p[0].clone(), map)
            },
        )
    }));
    s.on_choose_map(with(app, |app| {
        choose(app, Pick::File, "Choose the image's map", None, |app, p| {
            app.pages.salvage.state.borrow_mut().map = Some(p[0].clone());
            render(app);
        })
    }));
    s.on_choose_out(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Choose a new or empty folder for the salvaged files",
            None,
            |app, p| set_out(app, p[0].clone()),
        )
    }));
    s.on_set_all(with_b(app, |app, v| {
        app.pages.salvage.state.borrow_mut().all = v;
        render(app);
    }));
    s.on_set_photorec(with_b(app, |app, v| {
        app.pages.salvage.state.borrow_mut().photorec = v;
        render(app);
    }));
    s.on_start(with(app, start));
    s.on_stop(with(app, ask_stop));
    let w = Rc::downgrade(app);
    s.on_rows_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.salvage.win.set(window(f, c));
            render_rows(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_select_row(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages.salvage.state.borrow_mut().current = i.max(0) as usize;
            render(&app);
        }
    });
    s.on_open_preview(with(app, |app| {
        let p = app
            .pages
            .salvage
            .state
            .borrow()
            .selected()
            .0
            .map(|p| p.to_path_buf());
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    s.on_open_partial(with(app, |app| {
        let p = app
            .pages
            .salvage
            .state
            .borrow()
            .selected()
            .1
            .map(|p| p.to_path_buf());
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    s.on_open_folder(with(app, |app| {
        let p = app
            .pages
            .salvage
            .state
            .borrow()
            .result
            .as_ref()
            .map(|r| r.out.clone());
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    s.on_open_carved(with(app, |app| {
        let p = app
            .pages
            .salvage
            .state
            .borrow()
            .result
            .as_ref()
            .and_then(|r| r.carved.clone());
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    render(app);
}

/// The page was opened: is PhotoRec there?
pub fn shown(app: &App) {
    if app.pages.salvage.asked.replace(true) {
        return;
    }
    let b = app.backend.clone();
    background(
        app,
        "photorec",
        move || b.photorec(),
        |app, v| {
            app.pages
                .salvage
                .state
                .borrow_mut()
                .set_photorec_available(v);
            render(app);
        },
    );
}

/// Salvage from `image` (with its map); results go next to it.
pub fn set_image(app: &App, image: PathBuf, map: Option<PathBuf>) {
    let out = default_out(&image);
    app.pages
        .salvage
        .state
        .borrow_mut()
        .set_image(image, map, out);
    render(app);
}

/// Where the salvaged files go (a new or empty folder).
pub fn set_out(app: &App, p: PathBuf) {
    app.pages.salvage.state.borrow_mut().out = Some(p);
    render(app);
}

/// Ctrl+Return or Salvage.
pub fn start(app: &App) {
    let Some(o) = app.pages.salvage.state.borrow_mut().start() else {
        render(app);
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.salvage.stop.borrow_mut() = Some(stop.clone());
    let image = o.image.clone();
    let b = app.backend.clone();
    kit_b::run_job(
        app,
        "salvage",
        move |ev| b.salvage_run(&o, &stop, ev),
        events,
        move |app, r| {
            app.pages.salvage.stop.borrow_mut().take();
            // The next run needs a new folder.
            let next = Some(default_out(&image));
            app.pages.salvage.state.borrow_mut().finish(r, next);
            render(app);
        },
    );
    render(app);
}

fn events(app: &App, v: Vec<JobEvent>) {
    {
        let mut st = app.pages.salvage.state.borrow_mut();
        for e in v {
            st.event(e);
        }
    }
    render(app);
}

/// Ctrl+. or Stop: ask first.
pub fn ask_stop(app: &App) {
    if app.pages.salvage.state.borrow().phase != Phase::Working {
        return;
    }
    super::ask(
        app,
        ASK_STOP,
        "Stop the salvage?",
        "The files salvaged so far stay in the folder; the rest are not looked at.",
        "Stop salvage",
        false,
    );
}

/// The answer to [`ask_stop`].
pub fn stop(app: &App) {
    if app.pages.salvage.state.borrow_mut().stop() {
        if let Some(s) = app.pages.salvage.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

fn render_rows(app: &App) {
    let v = &app.pages.salvage;
    let st = v.state.borrow();
    let rows = rows_in(v.win.get(), st.rows().len(), |i| {
        let (t, sub, meta, tn, badge) = st.row(i)?;
        let mut r = list_row(i, &t, &sub, &meta, tn, &badge, tn, false);
        if let Some(p) = st.rows().get(i).and_then(|r| r.preview.as_deref()) {
            r.thumb = preview(app, p);
        }
        Some(r)
    });
    drop(st);
    update_model(&v.rows, rows);
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<SalvageState>();
    let st = app.pages.salvage.state.borrow();
    let busy = st.busy();
    let path = |p: &Option<PathBuf>| {
        ss(p.as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default())
    };
    s.set_image(path(&st.image));
    s.set_map(ss(st
        .map
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()));
    s.set_out(path(&st.out));
    s.set_all(st.all);
    s.set_photorec(st.photorec);
    s.set_photorec_available(st.photorec_available);
    s.set_photorec_text(ss(st.photorec_text()));
    s.set_options_enabled(!busy);
    s.set_phase(match st.phase {
        Phase::Idle | Phase::Stopped => PagePhase::Idle,
        Phase::Working => PagePhase::Working,
        Phase::Stopping => PagePhase::Stopping,
        Phase::Done => PagePhase::Done,
        Phase::Problems => PagePhase::Problems,
        Phase::Failed => PagePhase::Failed,
    });
    s.set_busy(busy);
    let blocker = st.blocker();
    s.set_can_start(blocker.is_none());
    s.set_start_hint(ss(blocker.unwrap_or_default()));
    let (w, wt) = st.word();
    s.set_word(ss(w));
    s.set_word_tone(tone(wt));
    let (h, ht) = st.headline();
    s.set_headline(ss(h));
    s.set_headline_tone(tone(crate::status::line_tone(st.status(), ht)));
    s.set_fraction(if busy {
        st.fraction.map_or(-1.0, |f| f as f32)
    } else {
        -1.0
    });
    s.set_has_result(st.result.is_some());
    s.set_row_total(st.rows().len() as i32);
    s.set_row_current(if st.rows().is_empty() {
        -1
    } else {
        st.current as i32
    });
    let (pv, pa) = st.selected();
    s.set_has_preview(pv.is_some());
    let pv = pv.map(Path::to_path_buf);
    s.set_has_partial(pa.is_some());
    s.set_has_carved(st.result.as_ref().is_some_and(|r| r.carved.is_some()));
    s.set_result_folder(ss(st
        .result
        .as_ref()
        .map(|r| r.out.display().to_string())
        .unwrap_or_default()));
    drop(st);
    s.set_preview(pv.map(|p| preview(app, &p)).unwrap_or_default());
    render_rows(app);
}
