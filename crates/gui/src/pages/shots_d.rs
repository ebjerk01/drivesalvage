// SPDX-License-Identifier: GPL-3.0-or-later
//! Screenshot states of the Data tapes & archives page (`--screenshot`),
//! filled synchronously with the demo data: no device is opened and
//! nothing is read or written. `crate::shots::STATES` lists them.
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use drivesalvage_appcore::archives::Source;
use drivesalvage_appcore::datatape::TapeEvent;
use slint::ComponentHandle;

use crate::app::App;
use crate::backend::demo::DemoBackend;
use crate::backend::demo_pages_d::{DEMO_BKF, DEMO_TAR};
use crate::backend::pages_d::PagesD;
use crate::backup::Tone;
use crate::ui::{AppState, AppWindow};

const T: &str = "10:15:02";
const TODAY: &str = "2026-12-23";

fn demo() -> DemoBackend {
    DemoBackend {
        delay: Duration::ZERO,
        ..DemoBackend::default()
    }
}

fn page(app: &App, ui: &AppWindow, tab: i32) {
    crate::shots::idle(app, ui);
    ui.global::<AppState>().set_page("archives".into());
    app.pages.archives.state.borrow_mut().tab = tab;
}

/// The demo drive listed and identified, the demo folder chosen.
fn tape_setup(app: &App) {
    let b = demo();
    let mut a = app.pages.archives.state.borrow_mut();
    a.tape.set_drives(b.dt_drives());
    let node = b.dt_drives()[0].node.clone();
    a.tape.set_view(&node, b.dt_identify(&node));
    a.tape.parent = Some(b.dt_parent());
}

/// Read the demo tape; `until`: stop after that many events (none: to
/// the end, finished).
fn tape_play(app: &App, until: Option<usize>) {
    let b = demo();
    let mut a = app.pages.archives.state.borrow_mut();
    let Some((node, o)) = a.tape.start(T, TODAY, &|_| false) else {
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let mut n = 0;
    let r = b.dt_read(&node, &o, &stop, &mut |e: TapeEvent| {
        n += 1;
        if until.is_some_and(|u| n >= u) {
            s2.store(true, Ordering::Relaxed);
        }
        if until.is_none_or(|u| n <= u) {
            a.tape.event(T, e);
        }
    });
    if until.is_none() {
        a.tape.finish(T, r);
    }
}

pub fn archives_idle(app: &App, ui: &AppWindow) {
    page(app, ui, 0);
    tape_setup(app);
    super::archives::render(app);
}

pub fn archives_working(app: &App, ui: &AppWindow) {
    page(app, ui, 0);
    tape_setup(app);
    tape_play(app, Some(30));
    super::archives::render(app);
}

pub fn archives_problems(app: &App, ui: &AppWindow) {
    page(app, ui, 0);
    tape_setup(app);
    tape_play(app, None);
    super::archives::render(app);
}

pub fn archives_error(app: &App, ui: &AppWindow) {
    page(app, ui, 0);
    tape_setup(app);
    {
        let mut a = app.pages.archives.state.borrow_mut();
        if a.tape.start(T, TODAY, &|_| false).is_some() {
            a.tape
                .event(T, TapeEvent::Step("Reading tape file 0".into()));
            a.tape.finish(
                T,
                Err("/dev/nst0: the drive reports MEDIUM ERROR (3/31/00, medium format corrupted) at the first block: the cartridge may be from a newer generation or damaged. Nothing was written.".into()),
            );
        }
    }
    super::archives::render(app);
}

/// Tape motion switched on and Rewind first chosen.
pub fn archives_motion(app: &App, ui: &AppWindow) {
    page(app, ui, 0);
    tape_setup(app);
    {
        let mut a = app.pages.archives.state.borrow_mut();
        a.tape.opts.allow_motion = true;
        a.tape.opts.rewind = true;
        a.tape.motion_done(T, Ok("Rewind: done".into()));
        let node = a.tape.drives[0].node.clone();
        a.tape.set_view(&node, demo().dt_identify(&node));
    }
    super::archives::render(app);
}

/// No tape drive.
pub fn archives_nodrive(app: &App, ui: &AppWindow) {
    page(app, ui, 0);
    {
        let mut a = app.pages.archives.state.borrow_mut();
        a.tape.set_drives(Vec::new());
        a.tape.parent = Some(demo().dt_parent());
    }
    super::archives::render(app);
}

/// Open `path` (and its further media) with the demo data.
fn arch_open(app: &App, path: &str, next: &[&str]) {
    let b = demo();
    let mut a = app.pages.archives.state.borrow_mut();
    let mut src = Source::new(path);
    src.next = next.iter().map(PathBuf::from).collect();
    if let Some(src) = a.arch.open(src) {
        let r = b.arch_open(&src, &AtomicBool::new(false), &mut |_| {});
        a.arch.set_opened(&src, r);
    }
    // The first damaged row is selected.
    let n = a.arch.tree.len();
    if let Some(r) = a
        .arch
        .tree
        .window(0, n)
        .iter()
        .find(|r| r.tone == Tone::Warn && !r.has_children)
    {
        a.arch.current = r.index;
    }
}

/// A tar with damage open, a damaged member selected.
pub fn archives_open(app: &App, ui: &AppWindow) {
    page(app, ui, 1);
    arch_open(app, DEMO_TAR, &[]);
    super::archives::render(app);
}

/// An NTBackup file with an encrypted set that goes on on another file.
pub fn archives_sets(app: &App, ui: &AppWindow) {
    page(app, ui, 1);
    arch_open(app, DEMO_BKF, &[]);
    super::archives::render(app);
}

/// The same backup with its second file added, problems only.
pub fn archives_spanned(app: &App, ui: &AppWindow) {
    page(app, ui, 1);
    arch_open(app, DEMO_BKF, &["/home/user/Backups/server-2009-2.bkf"]);
    {
        let mut a = app.pages.archives.state.borrow_mut();
        a.arch.set_filter(crate::archtree::Filter::Problems);
        a.arch.tree.mark(0);
    }
    super::archives::render(app);
}

/// Every member extracted: damaged and lost ones were not written.
pub fn archives_extracted(app: &App, ui: &AppWindow) {
    page(app, ui, 1);
    arch_open(app, DEMO_TAR, &[]);
    {
        let b = demo();
        let mut a = app.pages.archives.state.borrow_mut();
        if let Ok(req) = a.arch.request(true, &|_| false) {
            a.arch.start(T, &req);
            let r = b.arch_extract(&req, &AtomicBool::new(false), &mut |e| a.arch.event(T, e));
            a.arch.finish(T, r);
        }
    }
    super::archives::render(app);
}

/// A folder that is no archive.
pub fn archives_cannot(app: &App, ui: &AppWindow) {
    page(app, ui, 1);
    {
        let mut a = app.pages.archives.state.borrow_mut();
        if let Some(src) = a.arch.open(Source::new("/home/user/Tapes/tape-2026-12-01")) {
            a.arch.set_opened(
                &src,
                Err("/home/user/Tapes/tape-2026-12-01: a tape read folder of separate tape files. Open one of its tape files (file-NNNN.bin), or use the Open button of a tape file on the Read a tape tab.".into()),
            );
        }
    }
    super::archives::render(app);
}
