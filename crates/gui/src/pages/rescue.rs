// SPDX-License-Identifier: GPL-3.0-or-later
//! Disk rescue glue: [`crate::rescue::Rescue`] to `RescueState`; the disk
//! list, SMART, the safety checks (re-run after every change, one at a
//! time) and the rescue on worker threads.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use slint::{ComponentHandle, ModelRc, VecModel};

use super::kit_b::{self, checks, choose, hms, log_lines, MapPane, Pick};
use super::{background, list_row, open_path, rows_in, ss, stats, tone, window};
use crate::app::{update_model, App};
use crate::backend::pages_b::JobEvent;
use crate::rescue::{Flag, Phase, Rescue, Src};
use crate::ui::{AppWindow, ListRow, PagePhase, RescueState};

/// The page's dialog: stop the rescue?
pub const ASK_STOP: u32 = 20;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Rescue>,
    rows: Rc<VecModel<ListRow>>,
    win: Cell<(usize, usize)>,
    map: MapPane,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    loading: Cell<bool>,
    /// A safety check is running; another follows when it is stale.
    checking: Cell<bool>,
    started: Cell<Option<Instant>>,
    /// A disk to select once the list has it (from Diagnose).
    pending: RefCell<Option<PathBuf>>,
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
    {
        let mut st = app.pages.rescue.state.borrow_mut();
        st.today = kit_b::today();
        st.folder = app.settings.borrow().rescue_folder.clone();
    }
    let s = ui.global::<RescueState>();
    s.set_disks(ModelRc::from(app.pages.rescue.rows.clone()));
    s.set_map_cells(ModelRc::from(app.pages.rescue.map.cells.clone()));
    let w = Rc::downgrade(app);
    s.on_disks_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.rescue.win.set(window(f, c));
            render_rows(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_select_disk(move |i| {
        if let Some(app) = w.upgrade() {
            select_disk(&app, i.max(0) as usize);
        }
    });
    s.on_choose_file(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose an image file to rescue from",
            None,
            |app, p| set_source_file(app, p[0].clone()),
        )
    }));
    s.on_choose_folder(with(app, |app| {
        let start = app.pages.rescue.state.borrow().folder.clone();
        choose(
            app,
            Pick::Folder,
            "Choose the rescue folder (on another disk)",
            start,
            |app, p| set_folder(app, p[0].clone()),
        )
    }));
    s.on_choose_resume(with(app, |app| {
        let start = app.pages.rescue.state.borrow().folder.clone();
        choose(
            app,
            Pick::Folder,
            "Choose the folder of the rescue to continue",
            start,
            |app, p| resume(app, p[0].clone()),
        )
    }));
    s.on_clear_resume(with(app, |app| {
        app.pages.rescue.state.borrow_mut().set_resume(None);
        check(app);
        render(app);
    }));
    let w = Rc::downgrade(app);
    s.on_set_name(move |t| {
        if let Some(app) = w.upgrade() {
            app.pages.rescue.state.borrow_mut().set_name(&t);
            check(&app);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_flag(move |id, v| {
        if let Some(app) = w.upgrade() {
            set_flag(&app, &id, v);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_number(move |id, v| {
        if let Some(app) = w.upgrade() {
            {
                let mut st = app.pages.rescue.state.borrow_mut();
                match id.as_str() {
                    "wait-s" => st.set_wait_s(v),
                    "timeout-s" => st.set_timeout_s(v),
                    "retries" => st.set_retries(v),
                    _ => {}
                }
            }
            check(&app);
            render(&app);
        }
    });
    s.on_start(with(app, start));
    s.on_stop(with(app, ask_stop));
    s.on_open_folder(with(app, |app| {
        let d = app.pages.rescue.state.borrow().last_folder.clone();
        if let Some(d) = d {
            open_path(app, &d);
        }
    }));
    s.on_browse_files(with(app, browse_files));
    s.on_refresh(with(app, load));
    let w = Rc::downgrade(app);
    s.on_map_geometry(move |c, r| {
        if let Some(app) = w.upgrade() {
            if app.pages.rescue.map.geometry(c, r) {
                render_map(&app);
            }
        }
    });
    let w = Rc::downgrade(app);
    s.on_map_describe(move |i| {
        w.upgrade()
            .map(|app| {
                let st = app.pages.rescue.state.borrow();
                app.pages.rescue.map.describe(st.map.as_ref(), i)
            })
            .unwrap_or_default()
    });
    let w = Rc::downgrade(app);
    s.on_map_zoom_in(move |i| {
        if let Some(app) = w.upgrade() {
            let z = {
                let st = app.pages.rescue.state.borrow();
                app.pages.rescue.map.zoom_in(st.map.as_ref(), i)
            };
            if z {
                render_map(&app);
            }
        }
    });
    s.on_map_zoom_out(with(app, |app| {
        let z = {
            let st = app.pages.rescue.state.borrow();
            app.pages.rescue.map.zoom_out(st.map.as_ref())
        };
        if z {
            render_map(app);
        }
    }));
    s.on_map_zoom_reset(with(app, |app| {
        if app.pages.rescue.map.zoom_reset() {
            render_map(app);
        }
    }));
    render(app);
}

/// List the disks (sysfs only).
pub fn load(app: &App) {
    if app.pages.rescue.loading.replace(true) {
        return;
    }
    let b = app.backend.clone();
    background(
        app,
        "rescue disks",
        move || b.rescue_disks(),
        |app, list| {
            app.pages.rescue.loading.set(false);
            let n = app.pages.rescue.state.borrow_mut().set_disks(list);
            if let Some(n) = n {
                health(app, n);
            }
            let pending = app.pages.rescue.pending.borrow_mut().take();
            if let Some(p) = pending {
                select_node(app, p);
            }
            check(app);
            render(app);
        },
    );
}

/// Select the disk `node` as the source (now, or once the list has it).
pub fn select_node(app: &App, node: PathBuf) {
    let i = {
        let st = app.pages.rescue.state.borrow();
        st.loaded
            .then(|| st.disks.iter().position(|d| d.node == node))
            .flatten()
    };
    match i {
        Some(i) => select_disk(app, i),
        None => *app.pages.rescue.pending.borrow_mut() = Some(node),
    }
}

/// Pick disk `i` of the list as the source.
pub fn select_disk(app: &App, i: usize) {
    let n = app.pages.rescue.state.borrow_mut().select(i);
    if let Some(n) = n {
        health(app, n);
    }
    check(app);
    render(app);
}

/// Rescue from an image file instead of a disk.
pub fn set_source_file(app: &App, p: PathBuf) {
    app.pages.rescue.state.borrow_mut().set_file(p);
    check(app);
    render(app);
}

/// Where rescues go (also kept in the settings).
pub fn set_folder(app: &App, p: PathBuf) {
    app.pages.rescue.state.borrow_mut().set_folder(p.clone());
    app.settings.borrow_mut().rescue_folder = Some(p);
    app.save_settings();
    check(app);
    render(app);
}

/// A switch, by its id in the page ("wait", "allow-device", ...).
pub fn set_flag(app: &App, id: &str, v: bool) {
    if let Some(f) = Flag::from_id(id) {
        app.pages.rescue.state.borrow_mut().set_flag(f, v);
        check(app);
    }
    render(app);
}

/// Continue the rescue in `folder` (its map tells the name).
pub fn resume(app: &App, folder: PathBuf) {
    let b = app.backend.clone();
    let f = folder.clone();
    background(
        app,
        "rescue resume",
        move || b.rescue_map_in(&f),
        move |app, r| match r {
            Ok(name) => {
                app.pages
                    .rescue
                    .state
                    .borrow_mut()
                    .set_resume(Some((folder, name)));
                check(app);
                render(app);
            }
            Err(e) => app.error_dialog("Cannot continue that rescue", &e),
        },
    );
}

fn health(app: &App, node: PathBuf) {
    let b = app.backend.clone();
    let n = node.clone();
    background(
        app,
        "rescue health",
        move || b.disk_health(&n),
        move |app, r| {
            if app.pages.rescue.state.borrow_mut().set_health(&node, r) {
                render(app);
            }
        },
    );
}

/// Run the safety checks for the current choice (one at a time; a stale
/// answer starts another).
fn check(app: &App) {
    if app.pages.rescue.checking.get() {
        return;
    }
    let Some((generation, o)) = app.pages.rescue.state.borrow_mut().check() else {
        return;
    };
    app.pages.rescue.checking.set(true);
    let b = app.backend.clone();
    background(
        app,
        "rescue checks",
        move || b.rescue_preflight(&o),
        move |app, r| {
            app.pages.rescue.checking.set(false);
            let fresh = app
                .pages
                .rescue
                .state
                .borrow_mut()
                .set_preflight(generation, r);
            if !fresh {
                check(app);
            }
            render(app);
        },
    );
}

/// Ctrl+Return or Start rescue.
pub fn start(app: &App) {
    let Some(o) = app.pages.rescue.state.borrow_mut().start() else {
        render(app);
        return;
    };
    app.pages.rescue.map.reset();
    app.with_ui(|ui| ui.global::<RescueState>().set_tab(0));
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.rescue.stop.borrow_mut() = Some(stop.clone());
    app.pages.rescue.started.set(Some(Instant::now()));
    let b = app.backend.clone();
    kit_b::run_job(
        app,
        "disk rescue",
        move |ev| b.rescue_run(&o, &stop, ev),
        events,
        |app, r| {
            app.pages.rescue.stop.borrow_mut().take();
            let secs = app
                .pages
                .rescue
                .started
                .take()
                .map_or(0.0, |t| t.elapsed().as_secs_f64());
            app.pages.rescue.state.borrow_mut().finish(r, secs);
            check(app);
            render(app);
        },
    );
    render(app);
}

fn events(app: &App, v: Vec<JobEvent>) {
    let t = hms();
    let mut reset = false;
    {
        let mut st = app.pages.rescue.state.borrow_mut();
        for e in v {
            reset |= matches!(e, JobEvent::MapReset(_));
            st.event(&t, e);
        }
    }
    if reset {
        app.pages.rescue.map.reset();
    }
    render(app);
}

/// Ctrl+. or Stop rescue: ask first.
pub fn ask_stop(app: &App) {
    if app.pages.rescue.state.borrow().phase != Phase::Running {
        return;
    }
    super::ask(
        app,
        ASK_STOP,
        "Stop the rescue?",
        "The disk is left alone after the current read. Everything read so far and the map are kept: start the rescue again with the same folder and name to continue where it stopped.",
        "Stop rescue",
        false,
    );
}

/// The answer to [`ask_stop`].
pub fn stop(app: &App) {
    if app.pages.rescue.state.borrow_mut().stop() {
        if let Some(s) = app.pages.rescue.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

/// Browse the files of the rescued image (the Files page).
pub fn browse_files(app: &App) {
    let img = app
        .pages
        .rescue
        .state
        .borrow()
        .image()
        .map(|p| p.to_path_buf());
    if let Some(p) = img {
        super::files::open_image(app, p);
        kit_b::go(app, "files");
    }
}

fn render_rows(app: &App) {
    let v = &app.pages.rescue;
    let st = v.state.borrow();
    let cur = st.current();
    let rows = rows_in(v.win.get(), st.disks.len(), |i| {
        let (t, sub, meta, tn, badge, bt) = st.row(i)?;
        Some(list_row(i, &t, &sub, &meta, tn, &badge, bt, cur == Some(i)))
    });
    drop(st);
    update_model(&v.rows, rows);
}

fn render_map(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<RescueState>();
    let st = app.pages.rescue.state.borrow();
    let out = app.pages.rescue.map.render(st.map.as_ref());
    s.set_has_map(out.is_some());
    if let Some(o) = out {
        s.set_map_reading(if st.busy() { o.reading } else { -1 });
        s.set_map_scale(o.scale);
        s.set_map_legend(o.legend);
        s.set_map_summary(o.summary);
        s.set_map_live(st.busy() && o.live);
    }
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<RescueState>();
    let st = app.pages.rescue.state.borrow();
    s.set_disk_total(st.disks.len() as i32);
    s.set_disk_current(st.current().map_or(-1, |i| i as i32));
    s.set_disks_note(ss(st.disks_note()));
    s.set_has_source(st.source.is_some());
    s.set_is_disk(matches!(st.source, Some(Src::Disk(_))));
    let (t, n) = st.source_lines();
    s.set_source_title(ss(t));
    s.set_source_note(ss(n));
    s.set_health_busy(st.health_busy.is_some());
    match st.health_view() {
        Some((w, t, text)) => {
            s.set_has_health(true);
            s.set_health_word(ss(w));
            s.set_health_tone(tone(t));
            s.set_health_text(ss(text));
        }
        None => {
            s.set_has_health(false);
            s.set_health_word(ss(""));
            s.set_health_text(ss(""));
        }
    }
    s.set_folder(ss(st
        .folder
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    if s.get_name().as_str() != st.name {
        s.set_name(ss(&st.name));
    }
    s.set_resume(ss(st
        .resume
        .as_ref()
        .map(|(f, n)| format!("{} ({n})", f.display()))
        .unwrap_or_default()));
    s.set_resuming(st.resume.is_some() || matches!(&st.preflight, Some(Ok(p)) if p.resume));
    s.set_target(ss(st
        .target()
        .map(|(f, n)| format!("{}/{n}.img", f.display()))
        .unwrap_or_default()));
    let busy = st.busy();
    s.set_options_enabled(!busy);
    s.set_wait(st.wait);
    s.set_wait_s(st.wait_s as i32);
    s.set_timeout(st.timeout);
    s.set_timeout_s(st.timeout_s as i32);
    s.set_retries(st.retries);
    s.set_reverse(st.reverse);
    s.set_no_scrape(st.no_scrape);
    s.set_direct(st.direct);
    s.set_allow_device(st.allow_device);
    s.set_allow_zfs(st.allow_zfs);
    s.set_allow_placement(st.allow_placement);
    s.set_checks(checks(st.check_lines()));
    s.set_checks_note(ss(st.checks_note()));
    s.set_checking(st.preflight.is_none() && st.options().is_some());
    s.set_phase(match st.phase {
        Phase::Idle | Phase::Stopped => PagePhase::Idle,
        Phase::Running => PagePhase::Working,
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
    s.set_stats(stats(st.stats()));
    s.set_events(log_lines(&st.events));
    s.set_has_result(st.outcome.is_some());
    s.set_result_stats(stats(st.result_stats()));
    s.set_can_open(st.last_folder.is_some() && !busy);
    s.set_can_browse(st.image().is_some_and(|p| p.exists()) && !busy);
    drop(st);
    render_rows(app);
    render_map(app);
}
