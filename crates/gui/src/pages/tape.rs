// SPDX-License-Identifier: GPL-3.0-or-later
//! Tape capture glue: [`crate::tape::Tape`] to `TapeState`; the camera
//! look-up, the transport buttons and the capture, recovery and MP4 jobs on
//! worker threads.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_appcore::tape::{Camera, Project, Split, Transport};
use slint::{ComponentHandle, ModelRc, VecModel};

use super::kit_b::{choose, hms, log_lines, strings, Pick};
use super::{background, list_row, open_path, rows_in, ss, stats, tone, window};
use crate::app::{update_model, App};
use crate::tape::{Phase, Tape, TapeEvent, STARTS};
use crate::ui::{AppWindow, ListRow, PagePhase, TapeState};

/// The page's dialog: stop the job?
pub const ASK_STOP: u32 = 70;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Tape>,
    rows: Rc<VecModel<ListRow>>,
    win: Cell<(usize, usize)>,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    ready: Cell<bool>,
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
    move |v| {
        if let Some(app) = w.upgrade() {
            f(&app, v)
        }
    }
}

/// The settings and folders, from the backend, once.
fn init(app: &App) {
    if app.pages.tape.ready.replace(true) {
        return;
    }
    let parent = app.backend.tape_parent();
    let name = app.backend.tape_next_name(&parent);
    let sim = app.backend.tape_sim();
    *app.pages.tape.state.borrow_mut() = Tape::new(parent, name, sim);
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    init(app);
    let s = ui.global::<TapeState>();
    s.set_rows(ModelRc::from(app.pages.tape.rows.clone()));
    s.set_starts(strings(STARTS.iter().map(|s| s.to_string())));
    s.set_splits(strings(Split::ALL.iter().map(|s| s.label().to_string())));
    s.on_refresh(with(app, refresh));
    s.on_copied(with(app, |app| {
        app.toast(&crate::backup::Notice {
            text: "Commands copied".into(),
            tone: crate::backup::Tone::Neutral,
        })
    }));
    s.on_control(with_i(app, |app, i| {
        if let Some(t) = Transport::ALL.get(i.max(0) as usize) {
            control(app, *t);
        }
    }));
    let w = Rc::downgrade(app);
    s.on_set_name(move |t| {
        if let Some(app) = w.upgrade() {
            app.pages.tape.state.borrow_mut().set_name(&t);
            render(&app);
        }
    });
    s.on_choose_parent(with(app, |app| {
        let start = app.pages.tape.state.borrow().parent.clone();
        choose(
            app,
            Pick::Folder,
            "Choose where tape projects are saved",
            start,
            |app, p| set_parent(app, p[0].clone()),
        )
    }));
    s.on_set_start(with_i(app, |app, i| {
        app.pages.tape.state.borrow_mut().from_start = i == 0;
        render(app);
    }));
    s.on_set_blank(with_i(app, |app, v| {
        app.pages.tape.state.borrow_mut().max_blank_s = v.clamp(3, 120) as u32;
        render(app);
    }));
    s.on_set_split(with_i(app, |app, i| {
        app.pages.tape.state.borrow_mut().split = (i.max(0) as usize).min(Split::ALL.len() - 1);
        render(app);
    }));
    let w = Rc::downgrade(app);
    s.on_set_flag(move |k, v| {
        if let Some(app) = w.upgrade() {
            {
                let mut st = app.pages.tape.state.borrow_mut();
                match k.as_str() {
                    "manual" => st.manual = v,
                    "avi" => st.avi = v,
                    _ => {}
                }
            }
            render(&app);
        }
    });
    s.on_set_passes(with_i(app, |app, v| {
        app.pages.tape.state.borrow_mut().passes = v.clamp(1, 10) as u32;
        render(app);
    }));
    s.on_capture(with(app, start));
    s.on_stop(with(app, ask_stop));
    s.on_recover(with(app, recover));
    s.on_convert(with(app, convert));
    s.on_open_project(with(app, |app| {
        let start = app.pages.tape.state.borrow().parent.clone();
        choose(
            app,
            Pick::Folder,
            "Choose a tape project folder",
            start,
            |app, p| open_project(app, p[0].clone()),
        )
    }));
    s.on_open_folder(with(app, |app| {
        let p = app
            .pages
            .tape
            .state
            .borrow()
            .project_dir()
            .map(|p| p.to_path_buf());
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    s.on_open_mp4(with(app, |app| {
        let p = app
            .pages
            .tape
            .state
            .borrow()
            .project
            .as_ref()
            .map(Project::mp4_dir);
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    s.on_open_scene(with(app, |app| {
        let p = app.pages.tape.state.borrow().selected_file();
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    let w = Rc::downgrade(app);
    s.on_rows_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.tape.win.set(window(f, c));
            render_rows(&app);
        }
    });
    s.on_select_row(with_i(app, |app, i| {
        app.pages.tape.state.borrow_mut().select(i.max(0) as usize);
        render(app);
    }));
    render(app);
}

/// The page was opened: look for a camera (the first time), and whether
/// ffmpeg is there.
pub fn shown(app: &App) {
    let first = app.pages.tape.state.borrow().ffmpeg.is_none();
    if first {
        let b = app.backend.clone();
        background(
            app,
            "ffmpeg",
            move || b.tape_ffmpeg(),
            |app, v| {
                let mut st = app.pages.tape.state.borrow_mut();
                if st.ffmpeg.is_none() {
                    st.ffmpeg = Some(v);
                }
                drop(st);
                render(app);
            },
        );
    }
    if !app.pages.tape.state.borrow().loaded {
        refresh(app);
    }
}

/// F5 or Look again: ask the FireWire bus.
/// Every two seconds while the page is shown: the camera's tape status
/// and time code, not while a job runs.
pub fn tick(app: &App) {
    let poll = {
        let st = app.pages.tape.state.borrow();
        st.found() && !st.busy() && !st.asking
    };
    if poll {
        refresh(app);
    }
}

pub fn refresh(app: &App) {
    if !app.pages.tape.state.borrow_mut().ask() {
        return;
    }
    let b = app.backend.clone();
    background(
        app,
        "tape camera",
        move || b.tape_camera(),
        |app, (c, status)| set_camera(app, c, status),
    );
    render(app);
}

/// What the bus answered (public for tests and screenshots).
pub fn set_camera(app: &App, c: Camera, status: Option<Result<String, String>>) {
    app.pages.tape.state.borrow_mut().set_camera(c, status);
    render(app);
}

fn control(app: &App, what: Transport) {
    let device = {
        let mut st = app.pages.tape.state.borrow_mut();
        if !st.control() {
            return;
        }
        st.device.clone()
    };
    let b = app.backend.clone();
    background(
        app,
        "tape control",
        move || b.tape_control(what, device.as_deref()),
        |app, r| {
            app.pages.tape.state.borrow_mut().controlled(r);
            render(app);
        },
    );
    render(app);
}

/// Where new tapes go; the name becomes the next free one there.
pub fn set_parent(app: &App, p: PathBuf) {
    let next = app.backend.tape_next_name(&p);
    app.pages.tape.state.borrow_mut().set_parent(p, next);
    render(app);
}

/// Show a project captured earlier.
pub fn open_project(app: &App, dir: PathBuf) {
    if app.pages.tape.state.borrow().busy() {
        return;
    }
    let b = app.backend.clone();
    background(
        app,
        "tape project",
        move || b.tape_open(&dir),
        |app, r| {
            app.pages.tape.state.borrow_mut().opened(r);
            render(app);
        },
    );
}

/// Run a tape job on a worker thread named `name`; its events reach the
/// page in batches (at most ~12 a second), then `done` gets the result. A
/// panic of the engine ends the job with an error.
fn run<T: Send + 'static>(
    app: &App,
    name: &str,
    work: impl FnOnce(&mut dyn FnMut(TapeEvent)) -> Result<T, String> + Send + 'static,
    done: impl FnOnce(&App, Result<T, String>) + Send + 'static,
) {
    let mail = app.mail.clone();
    let what = name.to_owned();
    let spawned = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let mut batch: Vec<(String, TapeEvent)> = Vec::new();
            let mut last = Instant::now();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                work(&mut |e| {
                    batch.push((hms(), e));
                    if last.elapsed() >= Duration::from_millis(80) {
                        last = Instant::now();
                        let b = std::mem::take(&mut batch);
                        mail.post(move |app| events(app, b));
                    }
                })
            }))
            .unwrap_or_else(|_| Err(format!("The {what} stopped on an internal error")));
            if !batch.is_empty() {
                mail.post(move |app| events(app, batch));
            }
            mail.post(move |app| done(app, r));
        });
    if let Err(e) = spawned {
        app.error_dialog("Cannot start a worker thread", &e.to_string());
    }
}

fn events(app: &App, v: Vec<(String, TapeEvent)>) {
    {
        let mut st = app.pages.tape.state.borrow_mut();
        for (t, e) in v {
            st.event(&t, e);
        }
    }
    render(app);
}

fn new_stop(app: &App) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.tape.stop.borrow_mut() = Some(stop.clone());
    stop
}

fn finished(app: &App, r: Result<drivesalvage_appcore::tape::Outcome, String>) {
    app.pages.tape.stop.borrow_mut().take();
    app.pages.tape.state.borrow_mut().finish(r);
    render(app);
}

/// Ctrl+Return or Capture.
pub fn start(app: &App) {
    let (o, device) = {
        let mut st = app.pages.tape.state.borrow_mut();
        let Some(o) = st.start_capture() else {
            drop(st);
            render(app);
            return;
        };
        (o, st.device.clone())
    };
    app.with_ui(|ui| ui.global::<TapeState>().set_tab(0));
    let stop = new_stop(app);
    let b = app.backend.clone();
    run(
        app,
        "tape capture",
        move |ev| b.tape_capture(&o, device.as_deref(), &stop, ev),
        |app, r| {
            // The next tape needs a new folder.
            let parent = app.pages.tape.state.borrow().parent.clone();
            if let Some(p) = parent {
                let next = app.backend.tape_next_name(&p);
                app.pages.tape.state.borrow_mut().next_name(next);
            }
            finished(app, r);
        },
    );
    render(app);
}

/// Recover damaged frames of the project.
pub fn recover(app: &App) {
    let (job, device) = {
        let mut st = app.pages.tape.state.borrow_mut();
        let job = st.start_recover();
        (job, st.device.clone())
    };
    let Some((dir, passes)) = job else {
        render(app);
        return;
    };
    let stop = new_stop(app);
    let b = app.backend.clone();
    run(
        app,
        "tape recovery",
        move |ev| b.tape_recover(&dir, passes, device.as_deref(), &stop, ev),
        finished,
    );
    render(app);
}

/// MP4 copies of every scene.
pub fn convert(app: &App) {
    let Some(dir) = app.pages.tape.state.borrow_mut().start_convert() else {
        render(app);
        return;
    };
    let stop = new_stop(app);
    let b = app.backend.clone();
    let d = dir.clone();
    run(
        app,
        "MP4 conversion",
        move |ev| b.tape_convert(&d, &stop, ev),
        move |app, r| {
            finished(app, r);
            // The copies made: read the project again.
            open_project_quiet(app, dir);
        },
    );
    render(app);
}

/// Read the project again after a job (keeps the job's result shown).
fn open_project_quiet(app: &App, dir: PathBuf) {
    let b = app.backend.clone();
    background(
        app,
        "tape project",
        move || b.tape_open(&dir),
        |app, r| {
            if let Ok(p) = r {
                let mut st = app.pages.tape.state.borrow_mut();
                if !st.busy() {
                    st.project = Some(p);
                }
            }
            render(app);
        },
    );
}

/// Ctrl+. or Stop: ask first.
pub fn ask_stop(app: &App) {
    let (phase, job) = {
        let st = app.pages.tape.state.borrow();
        (st.phase, st.job)
    };
    if phase != Phase::Working {
        return;
    }
    let (title, body) = match job {
        Some(crate::tape::Job::Capture) => (
            "Stop the capture?",
            "The scenes captured so far stay in the project folder; the rest of the tape is not copied.",
        ),
        Some(crate::tape::Job::Recover) => (
            "Stop the recovery?",
            "The frames repaired so far are kept; the others stay as they are.",
        ),
        _ => (
            "Stop making MP4 copies?",
            "The copies made so far are kept.",
        ),
    };
    super::ask(app, ASK_STOP, title, body, "Stop", false);
}

/// A dialog of this page (id 70 to 79) was confirmed.
pub fn answer(app: &App, id: u32) {
    if id == ASK_STOP {
        stop(app);
    }
}

/// The answer to [`ask_stop`].
pub fn stop(app: &App) {
    if app.pages.tape.state.borrow_mut().stop() {
        if let Some(s) = app.pages.tape.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

fn render_rows(app: &App) {
    let v = &app.pages.tape;
    let st = v.state.borrow();
    let rows = rows_in(v.win.get(), st.scenes().len(), |i| {
        let (t, sub, meta, tn, badge) = st.row(i)?;
        Some(list_row(i, &t, &sub, &meta, tn, &badge, tn, false))
    });
    drop(st);
    update_model(&v.rows, rows);
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<TapeState>();
    let st = app.pages.tape.state.borrow();
    let busy = st.busy();
    // The camera.
    s.set_asking(st.asking);
    let (ct, cs, ctone) = st.camera_line();
    s.set_camera_title(ss(ct));
    s.set_camera_text(ss(cs));
    s.set_camera_tone(tone(ctone));
    s.set_camera_word(ss(st.camera_word()));
    s.set_found(st.found());
    s.set_hints(ss(st.hints()));
    s.set_fix(ss(st.fix()));
    s.set_sim_note(ss(st.sim.as_ref().map_or(String::new(), |p| {
        format!(
            "Simulated camcorder ({}={p}): the camera, its tape and its damage are made up; the files written are real.",
            drivesalvage_appcore::tape::SIM_ENV
        )
    })));
    let (tl, tt) = st.tape_line();
    s.set_tape_line(ss(tl));
    s.set_tape_tone(tone(tt));
    s.set_can_control(st.can_control());
    // The settings.
    s.set_options_enabled(!busy);
    s.set_name(ss(&st.name));
    s.set_parent(ss(st
        .parent
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    match st.target() {
        Ok(p) => {
            s.set_target(ss(format!("→ {}", p.display())));
            s.set_target_ok(true);
        }
        Err(e) => {
            s.set_target(ss(e));
            s.set_target_ok(false);
        }
    }
    s.set_start(if st.from_start { 0 } else { 1 });
    s.set_blank(st.max_blank_s as i32);
    s.set_split(st.split as i32);
    s.set_manual(st.manual);
    s.set_avi(st.avi);
    // The job.
    s.set_phase(match st.phase {
        Phase::Idle | Phase::Stopped => PagePhase::Idle,
        Phase::Working => PagePhase::Working,
        Phase::Stopping => PagePhase::Stopping,
        Phase::Done => PagePhase::Done,
        Phase::Problems => PagePhase::Problems,
        Phase::Failed => PagePhase::Failed,
    });
    s.set_busy(busy);
    let blocker = st.capture_blocker();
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
    s.set_stats(stats(if busy || st.phase != Phase::Idle {
        st.live_stats()
    } else {
        Vec::new()
    }));
    s.set_detail(ss(st.detail()));
    s.set_events(log_lines(&st.log));
    // The scenes.
    let n = st.scenes().len();
    s.set_row_total(n as i32);
    s.set_row_current(if n == 0 { -1 } else { st.current as i32 });
    s.set_has_project(st.project.is_some());
    s.set_project_line(ss(st.project_line()));
    s.set_project_folder(ss(st
        .project_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    // Afterwards.
    s.set_passes(st.passes as i32);
    let rb = st.recover_blocker();
    s.set_can_recover(rb.is_none());
    s.set_recover_hint(ss(rb.unwrap_or_default()));
    s.set_recover_text(ss(st.recover_text()));
    let cb = st.convert_blocker();
    s.set_can_convert(cb.is_none());
    s.set_convert_hint(ss(cb.unwrap_or_default()));
    s.set_mp4_text(ss(st.mp4_text()));
    s.set_has_mp4(st.mp4_count() > 0);
    drop(st);
    render_rows(app);
}
