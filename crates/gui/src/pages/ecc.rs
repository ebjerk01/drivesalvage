// SPDX-License-Identifier: GPL-3.0-or-later
//! Error correction glue: [`crate::ecc::Ecc`] to `EccState`; the ECC jobs
//! on a worker thread.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drivesalvage_appcore::ecc::{media, REDUNDANCY};
use slint::ComponentHandle;

use super::kit_b::{self, choose, hms, strings, Pick};
use super::{open_path, ss, tone};
use crate::app::App;
use crate::backend::pages_b::JobEvent;
use crate::ecc::{Action, Ecc, Phase};
use crate::ui::{AppWindow, EccState, LogLine, PagePhase};

/// The page's dialogs use ids 50 to 59 ([`answer`]).
pub const ASK_STOP: u32 = 50;
/// Replace the existing error-correction data?
pub const ASK_REPLACE: u32 = 51;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Ecc>,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    ready: std::cell::Cell<bool>,
}

fn with(app: &Rc<App>, f: fn(&App)) -> impl Fn() + 'static {
    let w = Rc::downgrade(app);
    move || {
        if let Some(app) = w.upgrade() {
            f(&app)
        }
    }
}

fn with_i(app: &Rc<App>, f: fn(&App, usize)) -> impl Fn(i32) + 'static {
    let w = Rc::downgrade(app);
    move |v| {
        if let Some(app) = w.upgrade() {
            f(&app, v.max(0) as usize)
        }
    }
}

/// The state with the redundancy of the settings (once).
fn init(app: &App) {
    if !app.pages.ecc.ready.replace(true) {
        let level = app.settings.borrow().ecc_redundancy.clone();
        *app.pages.ecc.state.borrow_mut() = Ecc::new(&level);
    }
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    init(app);
    let s = ui.global::<EccState>();
    s.set_actions(strings(Action::ALL.iter().map(|a| a.label().to_owned())));
    s.set_levels(strings(REDUNDANCY.iter().map(|r| r.1.to_owned())));
    s.set_media(strings(media().into_iter().map(|m| m.1.to_owned())));
    s.on_choose_image(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose the image to protect, check or repair",
            None,
            |app, p| set_image(app, p[0].clone()),
        )
    }));
    s.on_choose_ecc(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose the error-correction data (.ecc)",
            None,
            |app, p| set_ecc(app, Some(p[0].clone())),
        )
    }));
    s.on_clear_ecc(with(app, |app| set_ecc(app, None)));
    s.on_choose_map(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose a rescue or backup map",
            None,
            |app, p| set_map(app, Some(p[0].clone())),
        )
    }));
    s.on_clear_map(with(app, |app| set_map(app, None)));
    s.on_choose_project(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Choose the disc.dsr folder of a backup",
            None,
            |app, p| set_project(app, p[0].clone()),
        )
    }));
    s.on_set_action(with_i(app, |app, i| {
        app.pages.ecc.state.borrow_mut().set_action(i);
        render(app);
    }));
    s.on_set_level(with_i(app, |app, i| {
        app.pages.ecc.state.borrow_mut().set_redundancy(i);
        render(app);
    }));
    s.on_set_medium(with_i(app, |app, i| {
        app.pages.ecc.state.borrow_mut().set_medium(i);
        render(app);
    }));
    s.on_start(with(app, start));
    s.on_stop(with(app, ask_stop));
    s.on_open_folder(with(app, |app| {
        let p = app.pages.ecc.state.borrow().output_folder();
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    render(app);
}

/// The page was opened.
pub fn shown(app: &App) {
    init(app);
    render(app);
}

/// Work on `image`; its `IMAGE.ecc` is used when there is one.
pub fn set_image(app: &App, image: PathBuf) {
    let found = app.backend.ecc_find(&image);
    app.pages.ecc.state.borrow_mut().set_image(image, found);
    render(app);
}

/// The error-correction data (`None`: inside the image).
pub fn set_ecc(app: &App, p: Option<PathBuf>) {
    app.pages.ecc.state.borrow_mut().set_ecc(p);
    render(app);
}

pub fn set_map(app: &App, p: Option<PathBuf>) {
    app.pages.ecc.state.borrow_mut().set_map(p);
    render(app);
}

/// A backup's `disc.dsr` folder (Project).
pub fn set_project(app: &App, p: PathBuf) {
    let r = app.pages.ecc.state.borrow_mut().set_project(p);
    if let Err(e) = r {
        app.error_dialog("Not a backup project", &e);
    }
    render(app);
}

/// Choose action `a` (tests and other pages).
pub fn set_action(app: &App, a: Action) {
    if let Some(i) = Action::ALL.iter().position(|x| *x == a) {
        app.pages.ecc.state.borrow_mut().set_action(i);
    }
    render(app);
}

/// Ctrl+Return or the start button. Creating data over an existing
/// `.ecc` file asks first.
pub fn start(app: &App) {
    let b = app.backend.clone();
    let exists = |p: &std::path::Path| b.ecc_exists(p);
    let job = app.pages.ecc.state.borrow().job(&exists, false);
    let Some(job) = job else {
        render(app);
        return;
    };
    if let crate::ecc::EccJob::Create { out, .. } = &job {
        if exists(out) {
            super::ask(
                app,
                ASK_REPLACE,
                "Replace the error-correction data?",
                &format!(
                    "{} exists. New data replaces it; the old data no longer protects anything once it is gone.",
                    out.display()
                ),
                "Replace",
                true,
            );
            return;
        }
    }
    run(app, job);
}

fn run(app: &App, job: crate::ecc::EccJob) {
    {
        // Protecting remembers the redundancy for next time.
        if let crate::ecc::EccJob::Create { redundancy, .. } = &job {
            if app.settings.borrow().ecc_redundancy != *redundancy {
                app.settings.borrow_mut().ecc_redundancy = redundancy.clone();
                app.save_settings();
            }
        }
    }
    let job = app.pages.ecc.state.borrow_mut().start(job, &hms());
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.ecc.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    kit_b::run_job(
        app,
        "error correction",
        move |ev| b.ecc_run(&job, &stop, ev),
        events,
        |app, r| {
            app.pages.ecc.stop.borrow_mut().take();
            app.pages.ecc.state.borrow_mut().finish(&hms(), r);
            render(app);
        },
    );
    render(app);
}

fn events(app: &App, v: Vec<JobEvent>) {
    {
        let mut st = app.pages.ecc.state.borrow_mut();
        let t = hms();
        for e in v {
            st.event(&t, e);
        }
    }
    render(app);
}

/// Ctrl+. or Stop: ask first.
pub fn ask_stop(app: &App) {
    if app.pages.ecc.state.borrow().phase != Phase::Working {
        return;
    }
    super::ask(
        app,
        ASK_STOP,
        "Stop the error-correction job?",
        "Nothing is changed: the image stays as it is and no partial file is kept.",
        "Stop",
        false,
    );
}

fn stop(app: &App) {
    if app.pages.ecc.state.borrow_mut().stop() {
        if let Some(s) = app.pages.ecc.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

/// F5: look for the image's `.ecc` file again.
pub fn refresh(app: &App) {
    let image = {
        let st = app.pages.ecc.state.borrow();
        st.image
            .clone()
            .filter(|_| !st.busy() && (st.ecc_found || st.ecc.is_none()))
    };
    if let Some(image) = image {
        let found = app.backend.ecc_find(&image);
        let mut st = app.pages.ecc.state.borrow_mut();
        st.ecc_found = found.is_some();
        st.ecc = found;
    }
    render(app);
}

/// A dialog of this page (id 50 to 59) was confirmed.
pub fn answer(app: &App, id: u32) {
    match id {
        ASK_STOP => stop(app),
        ASK_REPLACE => {
            let b = app.backend.clone();
            let exists = |p: &std::path::Path| b.ecc_exists(p);
            let job = app.pages.ecc.state.borrow().job(&exists, true);
            if let Some(job) = job {
                run(app, job);
            }
        }
        _ => {}
    }
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<EccState>();
    let st = app.pages.ecc.state.borrow();
    let busy = st.busy();
    let path = |p: &Option<PathBuf>| {
        ss(p.as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default())
    };
    s.set_image(path(&st.image));
    s.set_ecc_text(ss(st.ecc_text()));
    s.set_has_ecc(st.ecc.is_some());
    s.set_map_text(ss(st.map_text()));
    s.set_has_map(st.map.is_some());
    s.set_project(path(&st.project));
    s.set_action(
        Action::ALL
            .iter()
            .position(|a| *a == st.action)
            .unwrap_or(0) as i32,
    );
    s.set_explain(ss(st.action.explain()));
    s.set_level(st.redundancy as i32);
    s.set_level_text(ss(REDUNDANCY.get(st.redundancy).map_or("", |r| r.2)));
    s.set_medium(st.medium as i32);
    let b = app.backend.clone();
    s.set_output(ss(st
        .output(&|p| b.ecc_exists(p))
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    s.set_options_enabled(!busy);
    s.set_button(ss(st.action.button()));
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
    // Not kit_b::log_lines: "error-correction" is no error.
    let from = st.log.len().saturating_sub(400);
    let log: Vec<LogLine> = st.log[from..]
        .iter()
        .map(|(time, text)| LogLine {
            time: ss(time),
            text: ss(text),
            tone: tone(crate::ecc::line_tone(text)),
        })
        .collect();
    s.set_log(slint::ModelRc::new(slint::VecModel::from(log)));
    s.set_has_result(st.result.is_some());
    s.set_details(ss(st.details()));
    s.set_has_folder(st.output_folder().is_some());
}
