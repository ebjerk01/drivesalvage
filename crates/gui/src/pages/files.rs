// SPDX-License-Identifier: GPL-3.0-or-later
//! Files glue: [`crate::files::Files`] to `FilesState`; what an image is,
//! the ZFS pool, the file listing and the copy on worker threads.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drivesalvage_appcore::diskfiles::default_out;
use slint::{ComponentHandle, ModelRc, VecModel};

use super::kit_b::{self, choose, strings, Pick};
use super::{background, open_path, ss, stats, tone, window};
use crate::app::{update_model, App};
use crate::backend::pages_b::JobEvent;
use crate::files::{png_rgba, Files, Job, Mode, Phase};
use crate::ui::{AppWindow, FilesState, PagePhase, TreeRow};

/// The page's dialog: stop the listing or the copy?
pub const ASK_STOP: u32 = 21;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Files>,
    rows: Rc<VecModel<TreeRow>>,
    win: Cell<(usize, usize)>,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    /// A ZFS volume is being copied out.
    pub copying_volume: Cell<bool>,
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

fn with_b(app: &Rc<App>, f: fn(&App, bool)) -> impl Fn(bool) + 'static {
    let w = Rc::downgrade(app);
    move |v| {
        if let Some(app) = w.upgrade() {
            f(&app, v)
        }
    }
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<FilesState>();
    s.set_rows(ModelRc::from(app.pages.files.rows.clone()));
    s.on_set_mode(with_i(app, |app, i| {
        app.pages.files.state.borrow_mut().set_mode(Mode::of(i));
        render(app);
    }));
    s.on_choose_image(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose a disk image, a virtual disk or a .dsvol volume",
            None,
            |app, p| open_image(app, p[0].clone()),
        )
    }));
    s.on_choose_map(with(app, |app| {
        choose(app, Pick::File, "Choose the image's map", None, |app, p| {
            set_map(app, Some(p[0].clone()))
        })
    }));
    s.on_clear_map(with(app, |app| set_map(app, None)));
    s.on_set_search(with_b(app, |app, v| {
        app.pages.files.state.borrow_mut().search = v;
        render(app);
    }));
    s.on_add_members(with(app, |app| {
        choose(
            app,
            Pick::Files,
            "Choose the images of the pool's disks",
            None,
            add_members,
        )
    }));
    s.on_clear_members(with(app, |app| {
        app.pages.files.state.borrow_mut().clear_members();
        render(app);
    }));
    s.on_set_txg(with_i(app, |app, i| {
        let again = app
            .pages
            .files
            .state
            .borrow_mut()
            .set_txg(i.max(0) as usize);
        if again {
            pool(app);
        }
        render(app);
    }));
    s.on_set_dataset(with_i(app, |app, i| {
        app.pages
            .files
            .state
            .borrow_mut()
            .set_dataset(i.max(0) as usize);
        render(app);
    }));
    s.on_set_slot(with_i(app, |app, i| {
        app.pages.files.state.borrow_mut().set_slot(i.max(0) as u32);
        render(app);
    }));
    s.on_scan(with(app, scan));
    s.on_stop(with(app, ask_stop));
    let w = Rc::downgrade(app);
    s.on_rows_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.files.win.set(window(f, c));
            render_rows(&app);
        }
    });
    s.on_toggle(with_i(app, |app, i| {
        if app.pages.files.state.borrow_mut().toggle(i.max(0) as usize) {
            render(app);
        }
    }));
    s.on_select(with_i(app, |app, i| {
        app.pages
            .files
            .state
            .borrow_mut()
            .set_current(i.max(0) as usize);
        render(app);
    }));
    let w = Rc::downgrade(app);
    s.on_set_query(move |q| {
        if let Some(app) = w.upgrade() {
            app.pages.files.state.borrow_mut().set_query(&q);
            render(&app);
        }
    });
    s.on_set_deleted(with_b(app, |app, v| {
        app.pages.files.state.borrow_mut().set_deleted(v);
        render(app);
    }));
    s.on_choose_out(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Choose a new or empty folder for the copies",
            None,
            |app, p| set_out(app, p[0].clone()),
        )
    }));
    s.on_mark(with_i(app, |app, i| mark(app, i.max(0) as usize)));
    s.on_clear_marks(with(app, |app| {
        app.pages.files.state.borrow_mut().clear_marks();
        render(app);
    }));
    s.on_copy_volume(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Choose a new or empty folder for the volume's disk image",
            None,
            |app, p| copy_volume_into(app, p[0].clone()),
        )
    }));
    s.on_copy_selected(with(app, |app| copy(app, false)));
    s.on_copy_all(with(app, |app| copy(app, true)));
    s.on_open_out(with(app, |app| {
        let out = app
            .pages
            .files
            .state
            .borrow()
            .copied
            .as_ref()
            .map(|c| c.out.clone());
        if let Some(o) = out {
            open_path(app, &o);
        }
    }));
    render(app);
}

/// Open a disk image, a rescued disk, a virtual disk or a `.dsvol`
/// volume (a ZFS member or an Android image switches to that entry point).
pub fn open_image(app: &App, p: PathBuf) {
    app.pages.files.state.borrow_mut().set_image(p.clone());
    let b = app.backend.clone();
    let q = p.clone();
    background(
        app,
        "files detect",
        move || b.files_detect(&q),
        move |app, (d, map)| {
            let (fresh, zfs) = {
                let mut st = app.pages.files.state.borrow_mut();
                let fresh = st.set_detected(&p, d, map);
                (fresh, st.mode == Mode::Zfs && st.pool.is_none())
            };
            if fresh && zfs {
                pool(app);
            }
            render(app);
        },
    );
    render(app);
}

/// Copy the chosen ZFS volume out as a disk image into `out` (a new or
/// empty folder), then open that image here.
pub fn copy_volume_into(app: &App, out: PathBuf) {
    let v = &app.pages.files;
    let Some(t) = v.state.borrow().volume() else {
        return;
    };
    if v.state.borrow().busy() || v.copying_volume.replace(true) {
        return;
    }
    let b = app.backend.clone();
    background(
        app,
        "zfs volume",
        move || b.files_copy_volume(&t, &out, &AtomicBool::new(false), &mut |_| {}),
        |app, r| {
            app.pages.files.copying_volume.set(false);
            match r {
                Ok(c) => {
                    app.toast(&crate::backup::Notice {
                        text: c.verdict.clone(),
                        tone: if c.damaged {
                            crate::backup::Tone::Warn
                        } else {
                            crate::backup::Tone::Good
                        },
                    });
                    match c.image {
                        Some(img) => {
                            app.pages.files.state.borrow_mut().set_mode(Mode::Image);
                            open_image(app, img)
                        }
                        None => render(app),
                    }
                }
                Err(e) => {
                    app.error_dialog("The volume was not copied", &e);
                    render(app);
                }
            }
        },
    );
    render(app);
}

/// The image's map (none: read without one).
pub fn set_map(app: &App, m: Option<PathBuf>) {
    app.pages.files.state.borrow_mut().set_map(m);
    render(app);
}

/// Add images of a ZFS pool's disks.
pub fn add_members(app: &App, ps: Vec<PathBuf>) {
    let read = {
        let mut st = app.pages.files.state.borrow_mut();
        st.set_mode(Mode::Zfs);
        st.add_members(ps)
    };
    if read {
        pool(app);
    }
    render(app);
}

fn pool(app: &App) {
    let Some((members, txg)) = app.pages.files.state.borrow_mut().read_pool() else {
        return;
    };
    let b = app.backend.clone();
    let m = members.clone();
    background(
        app,
        "zfs pool",
        move || b.files_pool(&m, txg),
        move |app, r| {
            app.pages.files.state.borrow_mut().set_pool(&members, r);
            render(app);
        },
    );
}

/// Where copies go (a new or empty folder).
pub fn set_out(app: &App, p: PathBuf) {
    app.pages.files.state.borrow_mut().set_out(p);
    render(app);
}

/// Ctrl+Return or Read files.
pub fn scan(app: &App) {
    let Some((src, search)) = app.pages.files.state.borrow_mut().scan() else {
        render(app);
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.files.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    let s2 = src.clone();
    kit_b::run_job(
        app,
        "files scan",
        move |ev| b.files_scan(&s2, search, &stop, ev),
        events,
        move |app, r| {
            app.pages.files.stop.borrow_mut().take();
            app.pages.files.state.borrow_mut().scanned(src, r);
            render(app);
        },
    );
    render(app);
}

/// Ctrl+Return: read the files, or copy them all once read.
pub fn start(app: &App) {
    scan(app);
}

/// Space: mark or unmark row `row` for copying.
pub fn mark(app: &App, row: usize) {
    if app.pages.files.state.borrow_mut().mark(row) {
        render(app);
    }
}

/// Fetch the selected photo's preview when the selection moved to one.
fn preview(app: &App) {
    let Some((src, scanned, node)) = app.pages.files.state.borrow_mut().preview_request() else {
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "files preview",
        move || b.files_preview(&src, &scanned, node),
        move |app, r| {
            app.pages.files.state.borrow_mut().preview_done(node, r);
            render(app);
        },
    );
}

/// Copy the selected file or folder (`all`: everything) out.
pub fn copy(app: &App, all: bool) {
    let out = app.pages.files.state.borrow_mut().out_or(default_out);
    let Some(out) = out else {
        return;
    };
    let Some((src, scanned, picks, deleted)) =
        app.pages.files.state.borrow_mut().copy(all, out.clone())
    else {
        render(app);
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.files.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    kit_b::run_job(
        app,
        "files copy",
        move |ev| b.files_copy(&src, &scanned, &picks, deleted, &out, &stop, ev),
        events,
        |app, r| {
            app.pages.files.stop.borrow_mut().take();
            app.pages.files.state.borrow_mut().copy_done(r);
            render(app);
        },
    );
    render(app);
}

fn events(app: &App, v: Vec<JobEvent>) {
    {
        let mut st = app.pages.files.state.borrow_mut();
        for e in v {
            st.event(e);
        }
    }
    render(app);
}

/// Ctrl+. or Stop: ask first.
pub fn ask_stop(app: &App) {
    let job = {
        let st = app.pages.files.state.borrow();
        if st.phase != Phase::Working {
            return;
        }
        st.job
    };
    let (title, body, ok) = match job {
        Some(Job::Copy) => (
            "Stop copying?",
            "The files copied so far stay in the folder; the rest are not copied.",
            "Stop copy",
        ),
        _ => (
            "Stop reading the files?",
            "The listing is dropped; read the files again later.",
            "Stop",
        ),
    };
    super::ask(app, ASK_STOP, title, body, ok, false);
}

/// The answer to [`ask_stop`].
pub fn stop(app: &App) {
    if app.pages.files.state.borrow_mut().stop() {
        if let Some(s) = app.pages.files.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

fn render_rows(app: &App) {
    let v = &app.pages.files;
    let (first, count) = v.win.get();
    let rows: Vec<TreeRow> = v
        .state
        .borrow()
        .rows(first, count)
        .into_iter()
        .map(|r| TreeRow {
            index: r.index as i32,
            depth: r.depth as i32,
            has_children: r.has_children,
            expanded: r.expanded,
            name: ss(r.name),
            status: ss(r.status),
            tone: tone(r.tone),
            size: ss(r.size),
            detail: ss(r.detail),
            marked: r.marked,
        })
        .collect();
    update_model(&v.rows, rows);
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<FilesState>();
    let st = app.pages.files.state.borrow();
    let busy = st.busy();
    s.set_mode(st.mode.index());
    s.set_options_enabled(!busy);
    s.set_image(ss(st
        .image
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    s.set_map(ss(st.map_text()));
    s.set_has_map(st.map.is_some());
    s.set_source_text(ss(st.source_text()));
    s.set_search(st.search);
    s.set_members(strings(st.members.iter().map(|p| p.display().to_string())));
    s.set_pool_busy(st.pool_busy);
    s.set_txgs(strings(st.txg_options()));
    s.set_txg(st.txg_index() as i32);
    s.set_datasets(strings(st.dataset_options()));
    s.set_dataset(st.dataset_index() as i32);
    s.set_slot(st.slot as i32);
    s.set_phase(match st.phase {
        Phase::Idle => PagePhase::Idle,
        Phase::Working => PagePhase::Working,
        Phase::Stopping => PagePhase::Stopping,
        Phase::Done => PagePhase::Done,
        Phase::Problems => PagePhase::Problems,
        Phase::Failed => PagePhase::Failed,
    });
    s.set_busy(busy);
    let blocker = st.scan_blocker();
    s.set_can_scan(blocker.is_none());
    let copying = app.pages.files.copying_volume.get();
    s.set_is_volume(st.volume().is_some());
    s.set_copying_volume(copying);
    s.set_can_copy_volume(st.volume().is_some() && !busy && !copying);
    s.set_scan_hint(ss(blocker.unwrap_or_default()));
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
    s.set_notes(strings(
        st.tree().map(|t| t.notes.clone()).unwrap_or_default(),
    ));
    s.set_has_tree(st.tree().is_some());
    s.set_total(st.len() as i32);
    s.set_current(st.current as i32);
    if s.get_query().as_str() != st.query {
        s.set_query(ss(&st.query));
    }
    s.set_deleted(st.deleted);
    s.set_selection(ss(st.selection_text()));
    s.set_empty_text(ss(match st.tree() {
        None => "Read the files of an image: its partitions, folders and files show here with what is intact, damaged or deleted.",
        Some(t) if t.empty => "No file system was found. Try Search for lost partitions, or Salvage for the files that can still be carved out.",
        Some(_) if !st.query.trim().is_empty() => "No file matches the search.",
        Some(_) => "Nothing to show.",
    }));
    let out = st
        .out
        .clone()
        .or_else(|| st.tree().map(|t| default_out(&t.image)));
    s.set_out(ss(out.map(|p| p.display().to_string()).unwrap_or_default()));
    let cb = st.copy_blocker();
    s.set_can_copy(cb.is_none());
    s.set_copy_hint(ss(cb.unwrap_or_default()));
    s.set_has_copy(st.copied.is_some());
    s.set_copy_stats(stats(st.copy_stats()));
    s.set_copy_text(ss(st.copy_text()));
    s.set_marks(st.marked.len() as i32);
    match &st.preview {
        Some(p) => {
            let img = p.png.as_deref().and_then(png_rgba);
            let shown = p.loading || img.is_some();
            s.set_has_preview(shown);
            s.set_preview_loading(p.loading);
            s.set_preview_caption(ss(match &img {
                Some((w, h, _)) => format!("{}\n{} · preview {w} × {h}", p.name, p.size),
                None => p.name.clone(),
            }));
            s.set_preview(match img {
                Some((w, h, px)) => {
                    slint::Image::from_rgba8(
                        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&px, w, h),
                    )
                }
                None => slint::Image::default(),
            });
        }
        None => {
            s.set_has_preview(false);
            s.set_preview_loading(false);
        }
    }
    drop(st);
    render_rows(app);
    preview(app);
}
