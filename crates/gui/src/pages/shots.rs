// SPDX-License-Identifier: GPL-3.0-or-later
//! Screenshot states of the pages beyond Disc backup (`--screenshot`),
//! filled synchronously with the demo data: nothing is opened or written.
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use slint::ComponentHandle;

use crate::app::App;
use crate::backend::demo_audio::{demo_found, demo_live_at, demo_rip};
use crate::backend::demo_library::{
    demo_batch_events, demo_check, demo_library, demo_report, DEMO_LIBRARY,
};
use crate::backend::demo_pages::{demo_details, demo_devices, demo_jobs};
use crate::ui::{AppState, AppWindow, AudioState, LibraryState};
use crate::worklog::Filter;

fn page(app: &App, ui: &AppWindow, id: &str) {
    crate::shots::idle(app, ui);
    ui.global::<AppState>().set_page(id.into());
}

fn worklog(app: &App, filter: Filter, select: Option<usize>, only: bool) {
    let mut st = app.pages.worklog.state.borrow_mut();
    st.set_jobs(Ok(demo_jobs()));
    st.set_filter(filter);
    if let Some(i) = select {
        st.select(i);
    }
    if let Some(f) = st.selected.clone() {
        let lines = app.backend.job_log(&f);
        st.set_lines(&f, lines);
    }
    st.set_only_problems(only);
    drop(st);
    super::worklog::render(app);
}

pub fn worklog_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "worklog");
    worklog(app, Filter::All, Some(1), false);
}

pub fn worklog_working(app: &App, ui: &AppWindow) {
    page(app, ui, "worklog");
    worklog(app, Filter::All, Some(0), false);
}

pub fn worklog_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "worklog");
    worklog(app, Filter::Problems, Some(0), true);
}

fn drives(app: &App, select: usize, answer: bool) {
    let mut st = app.pages.drives.state.borrow_mut();
    st.set_devices(demo_devices());
    let d = st.select(select).or_else(|| st.device().cloned());
    if let (Some(d), true) = (d, answer) {
        st.set_details(&d.node, demo_details(&d));
    }
    drop(st);
    super::drives::render(app);
}

pub fn drives_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "drives");
    drives(app, 0, true);
}

pub fn drives_working(app: &App, ui: &AppWindow) {
    page(app, ui, "drives");
    drives(app, 3, false);
}

pub fn drives_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "drives");
    drives(app, 3, true);
}

pub fn drives_error(app: &App, ui: &AppWindow) {
    page(app, ui, "drives");
    drives(app, 1, true);
}

pub fn worklog_error(app: &App, ui: &AppWindow) {
    page(app, ui, "worklog");
    let mut st = app.pages.worklog.state.borrow_mut();
    st.set_jobs(Err(
        "Cannot read the job index /home/user/.local/state/drivesalvage/jobs.jsonl: Permission denied (os error 13)"
            .into(),
    ));
    drop(st);
    super::worklog::render(app);
}

fn audio(app: &App, drive: usize) {
    let mut st = app.pages.audio.state.borrow_mut();
    st.folder = Some("/home/user/Music/Rips".into());
    st.set_drives(demo_devices());
    st.select(drive);
    if let Some(node) = st.device().map(|d| d.node.clone()) {
        let disc = app.backend.audio_info(&node);
        st.set_disc(&node, disc);
    }
}

fn audio_rip(app: &App, fraction: Option<f64>) {
    let mut st = app.pages.audio.state.borrow_mut();
    st.accuraterip = true;
    st.musicbrainz = true;
    if let Some(node) = st.ask_names() {
        st.set_names(&node, Ok(demo_found()));
    }
    let Some((o, d)) = st.start() else {
        return;
    };
    match fraction {
        Some(f) => {
            let (live, pass, x) = demo_live_at(&d, &o.mode, f);
            st.set_live(live);
            st.set_progress(Some(x), &pass);
        }
        None => {
            let stop = std::sync::atomic::AtomicBool::new(false);
            let r = demo_rip(&o, &d, &stop, &mut |_| {}, std::time::Duration::ZERO);
            st.finish(r);
        }
    }
}

fn audio_tab(app: &App, ui: &AppWindow, tab: i32) {
    super::audio::render(app);
    ui.global::<AudioState>().set_tab(tab);
}

pub fn audio_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "audio");
    audio(app, 0);
    audio_tab(app, ui, 0);
}

pub fn audio_working(app: &App, ui: &AppWindow) {
    page(app, ui, "audio");
    audio(app, 0);
    audio_rip(app, Some(0.62));
    audio_tab(app, ui, 0);
}

pub fn audio_map(app: &App, ui: &AppWindow) {
    page(app, ui, "audio");
    audio(app, 0);
    audio_rip(app, Some(0.62));
    audio_tab(app, ui, 1);
}

pub fn audio_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "audio");
    audio(app, 0);
    audio_rip(app, None);
    audio_tab(app, ui, 0);
}

pub fn audio_result(app: &App, ui: &AppWindow) {
    page(app, ui, "audio");
    audio(app, 0);
    audio_rip(app, None);
    audio_tab(app, ui, 2);
}

pub fn audio_error(app: &App, ui: &AppWindow) {
    page(app, ui, "audio");
    audio(app, 1);
    audio_tab(app, ui, 0);
}

/// The demo library read, its drives listed; `events` of the demo batch
/// (`None`: no batch), then `end` (finished).
fn library(app: &App, events: Option<usize>, end: Option<Result<String, String>>) {
    let mut st = app.pages.library.state.borrow_mut();
    let root = std::path::PathBuf::from(DEMO_LIBRARY);
    st.set_root(root.clone());
    st.set_data(&root, Ok(demo_library()));
    st.set_drives(demo_devices());
    st.select(1);
    if let Some(n) = events {
        st.name = "Box 3".into();
        if let Some(o) = st.start() {
            for (d, e) in demo_batch_events(&o.drives).into_iter().take(n) {
                st.event(d, &e);
            }
        }
        if let Some(r) = end {
            st.finish(r);
        }
    }
    drop(st);
    super::library::render(app);
}

fn library_tab(app: &App, ui: &AppWindow, tab: i32) {
    super::library::render(app);
    ui.global::<LibraryState>().set_tab(tab);
}

pub fn library_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(app, None, None);
    library_tab(app, ui, 0);
}

pub fn library_working(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(app, Some(16), None);
    library_tab(app, ui, 0);
}

pub fn library_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(
        app,
        Some(usize::MAX),
        Some(Ok("Batch ended: no new disc arrived".into())),
    );
    library_tab(app, ui, 0);
}

pub fn library_error(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    {
        let mut st = app.pages.library.state.borrow_mut();
        let root = std::path::PathBuf::from(DEMO_LIBRARY);
        st.set_root(root.clone());
        st.set_data(
            &root,
            Err(
                "The catalogue cannot be read: catalogue.json: unexpected end of file (line 212)"
                    .into(),
            ),
        );
        st.set_drives(demo_devices());
    }
    library_tab(app, ui, 0);
}

pub fn library_catalogue(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(app, None, None);
    library_tab(app, ui, 1);
}

pub fn library_reports(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(app, None, None);
    {
        let mut st = app.pages.library.state.borrow_mut();
        if let Some(id) = st.select_report(0) {
            st.set_report(&id, Ok(demo_report(&id)));
        }
    }
    library_tab(app, ui, 2);
}

pub fn library_check(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(app, None, None);
    {
        let mut st = app.pages.library.state.borrow_mut();
        st.start_check();
        st.finish_check(Ok(demo_check()));
    }
    library_tab(app, ui, 3);
}

pub fn library_checking(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(app, None, None);
    {
        let mut st = app.pages.library.state.borrow_mut();
        st.start_check();
        st.check_progress(Some(0.44), "Disc 3 of 5: WEDDING_2019");
    }
    library_tab(app, ui, 3);
}
