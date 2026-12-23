// SPDX-License-Identifier: GPL-3.0-or-later
//! Work log glue: [`crate::worklog::WorkLog`] to `WorklogState`.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use drivesalvage_appcore::worklog::End;
use slint::{ComponentHandle, ModelRc};

use super::{background, list_row, log_row, rows_in, ss, stats, tone, window};
use crate::app::{update_model, App};
use crate::ui::{AppWindow, ListRow, LogRow, WorklogState};
use crate::worklog::{end_text, end_word, job_title, Filter, WorkLog};

#[derive(Default)]
pub struct View {
    pub state: RefCell<WorkLog>,
    jobs: Rc<slint::VecModel<ListRow>>,
    lines: Rc<slint::VecModel<LogRow>>,
    jobs_window: Cell<(usize, usize)>,
    lines_window: Cell<(usize, usize)>,
    loading: Cell<bool>,
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<WorklogState>();
    let v = &app.pages.worklog;
    s.set_jobs(ModelRc::from(v.jobs.clone()));
    s.set_lines(ModelRc::from(v.lines.clone()));
    let w = Rc::downgrade(app);
    s.on_jobs_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.worklog.jobs_window.set(window(f, c));
            render_jobs(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_lines_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.worklog.lines_window.set(window(f, c));
            render_lines(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_select_job(move |i| {
        if let Some(app) = w.upgrade() {
            let f = app
                .pages
                .worklog
                .state
                .borrow_mut()
                .select(i.max(0) as usize);
            if let Some(f) = f {
                load_lines(&app, f);
            }
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_search(move |t| {
        if let Some(app) = w.upgrade() {
            app.pages.worklog.state.borrow_mut().set_search(&t);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_filter(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages
                .worklog
                .state
                .borrow_mut()
                .set_filter(Filter::from_index(i));
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_kind(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages
                .worklog
                .state
                .borrow_mut()
                .set_kind(i.max(0) as usize);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_only_problems(move |on| {
        if let Some(app) = w.upgrade() {
            app.pages.worklog.state.borrow_mut().set_only_problems(on);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_line_search(move |t| {
        if let Some(app) = w.upgrade() {
            app.pages.worklog.state.borrow_mut().set_line_search(&t);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_open_folder(move || {
        if let Some(app) = w.upgrade() {
            let f = app
                .pages
                .worklog
                .state
                .borrow()
                .job()
                .map(|j| j.folder.clone());
            if let Some(f) = f {
                super::open_path(&app, &f);
            }
        }
    });
    let w = Rc::downgrade(app);
    s.on_refresh(move || {
        if let Some(app) = w.upgrade() {
            load(&app);
        }
    });
    render(app);
}

/// Read the job index again (and the selected job's log).
pub fn load(app: &App) {
    let v = &app.pages.worklog;
    if v.loading.replace(true) {
        return;
    }
    let b = app.backend.clone();
    background(app, "work log", move || b.job_index(), loaded);
}

/// The job index arrived.
pub fn loaded(app: &App, r: Result<Vec<drivesalvage_appcore::worklog::JobEntry>, String>) {
    app.pages.worklog.loading.set(false);
    let f = app.pages.worklog.state.borrow_mut().set_jobs(r);
    if let Some(f) = f {
        load_lines(app, f);
    }
    render(app);
}

fn load_lines(app: &App, folder: PathBuf) {
    let b = app.backend.clone();
    let f = folder.clone();
    background(
        app,
        "work log",
        move || b.job_log(&f),
        move |app, r| {
            if app.pages.worklog.state.borrow_mut().set_lines(&folder, r) {
                render(app);
            }
        },
    );
}

/// The selected job is still running: read it again.
pub fn tick(app: &App) {
    let open = app
        .pages
        .worklog
        .state
        .borrow()
        .job()
        .is_some_and(|j| j.end == End::Open);
    if open {
        load(app);
    }
}

fn render_jobs(app: &App) {
    let v = &app.pages.worklog;
    let st = v.state.borrow();
    let rows = rows_in(v.jobs_window.get(), st.shown.len(), |i| {
        let (title, sub, meta, t, badge) = st.row(i)?;
        let open = st.jobs.get(st.shown[i]).is_some_and(|j| j.end == End::Open);
        Some(list_row(i, &title, &sub, &meta, t, badge, t, open))
    });
    drop(st);
    update_model(&v.jobs, rows);
}

fn render_lines(app: &App) {
    let v = &app.pages.worklog;
    let st = v.state.borrow();
    let rows = rows_in(v.lines_window.get(), st.shown_lines.len(), |i| {
        let (time, tag, text, t) = st.line(i)?;
        Some(log_row(i, &time, &tag, &text, t))
    });
    drop(st);
    update_model(&v.lines, rows);
}

/// Copy the page state into the window.
pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<WorklogState>();
    let v = &app.pages.worklog;
    {
        let st = v.state.borrow();
        s.set_job_total(st.shown.len() as i32);
        s.set_job_current(st.current().map_or(-1, |i| i as i32));
        s.set_jobs_note(ss(st.jobs_note()));
        s.set_counts(ss(if st.loaded {
            st.counts()
        } else {
            String::new()
        }));
        s.set_error(ss(st.error.clone().unwrap_or_default()));
        s.set_search(ss(&st.search));
        s.set_filter(
            Filter::ALL
                .iter()
                .position(|f| *f == st.filter)
                .unwrap_or(0) as i32,
        );
        let kinds: Vec<_> = st.kind_options().into_iter().map(ss).collect();
        s.set_kinds(ModelRc::new(slint::VecModel::from(kinds)));
        s.set_kind(st.kind as i32);
        match st.job() {
            Some(j) => {
                let (end, t) = end_text(&j.end);
                s.set_has_job(true);
                s.set_job_title(ss(job_title(j)));
                s.set_job_kind(ss(j.kind_title().to_uppercase()));
                s.set_job_word(ss(end_word(&j.end)));
                s.set_job_tone(tone(t));
                s.set_job_open(j.end == End::Open);
                s.set_job_end(ss(end));
                s.set_job_folder(ss(j.folder.display().to_string()));
            }
            None => {
                s.set_has_job(false);
                s.set_job_kind(ss(""));
            }
        }
        s.set_job_stats(stats(st.stats()));
        s.set_line_total(st.shown_lines.len() as i32);
        s.set_lines_note(ss(st.lines_note()));
        s.set_only_problems(st.only_problems);
        s.set_line_search(ss(&st.line_search));
    }
    render_jobs(app);
    render_lines(app);
}
