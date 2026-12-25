// SPDX-License-Identifier: GPL-3.0-or-later
//! Images glue: [`crate::images::Images`] to `ImagesState`; opening an
//! image and its tools (extract, convert, verify, hashes, DAT check,
//! redumper import) on worker threads.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drivesalvage_appcore::images::CONVERT_TARGETS;
use slint::{ComponentHandle, ModelRc, VecModel};

use super::kit_b::{self, choose, strings, MapPane, Pick};
use super::{background, list_row, open_path, rows_in, ss, stats, tone, window};
use crate::app::{update_model, App};
use crate::backend::pages_b::JobEvent;
use crate::images::{Filter, ImageJob, Images, Phase};
use crate::ui::{AppWindow, ImagesState, ListRow, PagePhase};

/// The page's dialog: stop the tool?
pub const ASK_STOP: u32 = 22;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Images>,
    files: Rc<VecModel<ListRow>>,
    win: Cell<(usize, usize)>,
    map: MapPane,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    /// The folder "Show in its folder" showed last (tests).
    pub shown_folder: RefCell<Option<PathBuf>>,
}

fn with(app: &Rc<App>, f: fn(&App)) -> impl Fn() + 'static {
    let w = Rc::downgrade(app);
    move || {
        if let Some(app) = w.upgrade() {
            f(&app)
        }
    }
}

fn with_i(app: &Rc<App>, f: fn(&App, i32)) -> impl Fn(i32) + 'static {
    let w = Rc::downgrade(app);
    move |i| {
        if let Some(app) = w.upgrade() {
            f(&app, i)
        }
    }
}

fn exists(p: &Path) -> bool {
    p.exists()
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<ImagesState>();
    s.set_files(ModelRc::from(app.pages.images.files.clone()));
    s.set_map_cells(ModelRc::from(app.pages.images.map.cells.clone()));
    s.set_targets(strings(
        CONVERT_TARGETS.iter().map(|(_, name)| (*name).to_owned()),
    ));
    s.on_open_image(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Open a disc image (ISO, CUE, CCD, CHD, MDS, NRG, CDI…)",
            None,
            |app, p| open(app, p[0].clone()),
        )
    }));
    s.on_choose_out(with(app, |app| {
        let start = app.pages.images.state.borrow().out_dir();
        choose(
            app,
            Pick::Folder,
            "Choose the folder for new files",
            start,
            |app, p| set_out(app, p[0].clone()),
        )
    }));
    let w = Rc::downgrade(app);
    s.on_run(move |what| {
        if let Some(app) = w.upgrade() {
            run(&app, &what);
        }
    });
    s.on_set_target(with_i(app, |app, i| {
        app.pages.images.state.borrow_mut().target =
            (i.max(0) as usize).min(CONVERT_TARGETS.len() - 1);
        render(app);
    }));
    let w = Rc::downgrade(app);
    s.on_set_repair(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.images.state.borrow_mut().repair = v;
            render(&app);
        }
    });
    s.on_choose_dat(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose a DAT file (Redump, No-Intro)",
            None,
            |app, p| check_dat(app, p[0].clone()),
        )
    }));
    s.on_import_dump(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose a redumper dump (.scram)",
            None,
            |app, p| import_dump(app, p[0].clone()),
        )
    }));
    s.on_salvage(with(app, to_salvage));
    s.on_stop(with(app, ask_stop));
    s.on_show_image_folder(with(app, |app| {
        let d = app
            .pages
            .images
            .state
            .borrow()
            .image
            .as_ref()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        if let Some(d) = d {
            *app.pages.images.shown_folder.borrow_mut() = Some(d.clone());
            open_path(app, &d);
        }
    }));
    s.on_open_folder(with(app, |app| {
        let d = {
            let st = app.pages.images.state.borrow();
            st.extracted
                .clone()
                .or_else(|| st.done.as_ref().and_then(|d| d.output.clone()))
                .and_then(|p| {
                    if p.is_dir() {
                        Some(p)
                    } else {
                        p.parent().map(Path::to_path_buf)
                    }
                })
                .or_else(|| st.out_dir())
        };
        if let Some(d) = d {
            open_path(app, &d);
        }
    }));
    let w = Rc::downgrade(app);
    s.on_files_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.images.win.set(window(f, c));
            render_files(&app);
        }
    });
    s.on_select_file(with_i(app, |app, i| {
        app.pages.images.state.borrow_mut().current = i.max(0) as usize;
    }));
    s.on_set_filter(with_i(app, |app, i| {
        app.pages
            .images
            .state
            .borrow_mut()
            .set_filter(Filter::of(i));
        render(app);
    }));
    let w = Rc::downgrade(app);
    s.on_map_geometry(move |c, r| {
        if let Some(app) = w.upgrade() {
            if app.pages.images.map.geometry(c, r) {
                render_map(&app);
            }
        }
    });
    let w = Rc::downgrade(app);
    s.on_map_describe(move |i| {
        w.upgrade()
            .map(|app| {
                let st = app.pages.images.state.borrow();
                app.pages.images.map.describe(st.map.as_ref(), i)
            })
            .unwrap_or_default()
    });
    s.on_map_zoom_in(with_i(app, |app, i| {
        let z = {
            let st = app.pages.images.state.borrow();
            app.pages.images.map.zoom_in(st.map.as_ref(), i)
        };
        if z {
            render_map(app);
        }
    }));
    s.on_map_zoom_out(with(app, |app| {
        let z = {
            let st = app.pages.images.state.borrow();
            app.pages.images.map.zoom_out(st.map.as_ref())
        };
        if z {
            render_map(app);
        }
    }));
    s.on_map_zoom_reset(with(app, |app| {
        if app.pages.images.map.zoom_reset() {
            render_map(app);
        }
    }));
    render(app);
}

/// Open an image: its layout, map and files.
pub fn open(app: &App, p: PathBuf) {
    let Some(p) = app.pages.images.state.borrow_mut().open(p) else {
        return;
    };
    app.pages.images.map.reset();
    let b = app.backend.clone();
    let q = p.clone();
    background(
        app,
        "image open",
        move || {
            let r = b.image_open(&q);
            let m = r
                .as_ref()
                .ok()
                .and_then(|o| o.sector_map.as_ref())
                .map(crate::backend::appcore::convert_map);
            (r, m)
        },
        move |app, (r, m)| {
            app.pages.images.state.borrow_mut().set_opened(&p, r, m);
            render(app);
        },
    );
    render(app);
}

/// The folder new files go into.
pub fn set_out(app: &App, p: PathBuf) {
    app.pages.images.state.borrow_mut().out = Some(p);
    render(app);
}

/// Run a tool: "extract", "extract-all", "convert", "verify", "hashes".
pub fn run(app: &App, what: &str) {
    let job = app.pages.images.state.borrow().job_for(what, &exists);
    if let Some(j) = job {
        start_job(app, j);
    }
}

/// Ctrl+Return: extract the files (or hashes when there is no file list).
pub fn start(app: &App) {
    let what = if app.pages.images.state.borrow().has_files() {
        "extract"
    } else {
        "hashes"
    };
    run(app, what);
}

pub fn check_dat(app: &App, dat: PathBuf) {
    let job = app.pages.images.state.borrow().dat_job(dat);
    if let Some(j) = job {
        start_job(app, j);
    }
}

pub fn import_dump(app: &App, dump: PathBuf) {
    let job = app.pages.images.state.borrow().redumper_job(dump, &exists);
    if let Some(j) = job {
        start_job(app, j);
    }
}

fn start_job(app: &App, job: ImageJob) {
    app.pages.images.state.borrow_mut().start(&job);
    app.with_ui(|ui| ui.global::<ImagesState>().set_tab(3));
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.images.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    kit_b::run_job(
        app,
        "image tool",
        move |ev| b.image_job(&job, &stop, ev),
        events,
        |app, r| {
            app.pages.images.stop.borrow_mut().take();
            app.pages.images.state.borrow_mut().finish(r);
            render(app);
        },
    );
    render(app);
}

fn events(app: &App, v: Vec<JobEvent>) {
    {
        let mut st = app.pages.images.state.borrow_mut();
        for e in v {
            st.event(e);
        }
    }
    render(app);
}

/// Hand the image to the Salvage page.
fn to_salvage(app: &App) {
    let (img, map) = {
        let st = app.pages.images.state.borrow();
        match st.opened.as_ref() {
            Some(o) => (o.path.clone(), o.map.clone()),
            None => return,
        }
    };
    super::salvage::set_image(app, img, map);
    kit_b::go(app, "salvage");
}

/// Ctrl+. or Stop: ask first.
pub fn ask_stop(app: &App) {
    if app.pages.images.state.borrow().phase != Phase::Working {
        return;
    }
    super::ask(
        app,
        ASK_STOP,
        "Stop the tool?",
        "What was written so far stays as it is (a partial copy or extraction). The image itself is never changed.",
        "Stop",
        false,
    );
}

/// The answer to [`ask_stop`].
pub fn stop(app: &App) {
    if app.pages.images.state.borrow_mut().stop() {
        if let Some(s) = app.pages.images.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

fn render_files(app: &App) {
    let v = &app.pages.images;
    let st = v.state.borrow();
    let rows = rows_in(v.win.get(), st.file_total(), |i| {
        let (t, sub, meta, tn, badge) = st.file_row(i)?;
        Some(list_row(i, &t, &sub, &meta, tn, &badge, tn, false))
    });
    drop(st);
    update_model(&v.files, rows);
}

fn render_map(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<ImagesState>();
    let st = app.pages.images.state.borrow();
    let out = app.pages.images.map.render(st.map.as_ref());
    s.set_has_map(out.is_some());
    if let Some(o) = out {
        s.set_map_scale(o.scale);
        s.set_map_legend(o.legend);
        s.set_map_summary(o.summary);
    }
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<ImagesState>();
    let st = app.pages.images.state.borrow();
    let busy = st.busy();
    s.set_image(ss(st
        .image
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    s.set_has_image(st.opened.is_some());
    s.set_opening(st.opening);
    s.set_stats(stats(st.stats()));
    s.set_layout(ss(st
        .opened
        .as_ref()
        .map(|o| o.layout.clone())
        .unwrap_or_default()));
    s.set_out(ss(st
        .out_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    let ok = st.blocker().is_none();
    s.set_tools_enabled(ok);
    s.set_can_extract(ok && st.has_files());
    s.set_can_verify(ok && st.can_verify());
    s.set_target(st.target as i32);
    s.set_repair(st.repair);
    s.set_phase(match st.phase {
        Phase::Idle => PagePhase::Idle,
        Phase::Working => PagePhase::Working,
        Phase::Stopping => PagePhase::Stopping,
        Phase::Done => PagePhase::Done,
        Phase::Problems => PagePhase::Problems,
        Phase::Failed => PagePhase::Failed,
    });
    s.set_busy(matches!(st.phase, Phase::Working | Phase::Stopping));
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
    s.set_report(ss(st
        .done
        .as_ref()
        .map(|d| {
            if d.text.is_empty() {
                d.verdict.clone()
            } else {
                format!("{}\n\n{}", d.verdict, d.text)
            }
        })
        .or_else(|| st.error.clone())
        .unwrap_or_default()));
    s.set_has_extracted(
        st.extracted.is_some() || st.done.as_ref().is_some_and(|d| d.output.is_some()),
    );
    s.set_file_total(st.file_total() as i32);
    s.set_filter(match st.filter {
        Filter::All => 0,
        Filter::Problems => 1,
        Filter::Intact => 2,
    });
    s.set_files_summary(ss(st.files_summary()));
    drop(st);
    render_files(app);
    render_map(app);
}
