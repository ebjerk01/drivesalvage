// SPDX-License-Identifier: GPL-3.0-or-later
//! The Disc backup page's file list actions and repairs, as in the GTK app
//! (`crates/ui/src/widgets.rs` FilesPanel, `crates/ui/src/pages/backup.rs`):
//!
//! - the file list's filter (all files, damaged and lost, intact);
//! - Open file (Return on a file, or the button) from the extracted files,
//!   and the folder of the extracted files;
//! - Save damaged files…: every readable file, damaged ones with their
//!   unreadable parts zero-filled and a `.damage.json` each, into a new
//!   `STEM-all-files` folder (`appcore::images::extract`);
//! - Repair with ECC…: rebuild the unreadable sectors of the project from
//!   an `.ecc` file or the disc's built-in error correction
//!   (`appcore::ecc::repair_project`), then re-export.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use slint::ComponentHandle;

use super::kit_b::{choose, run_job, Pick};
use super::{open_path, ss};
use crate::app::App;
use crate::backend::pages_b::JobEvent;
use crate::backup::{JobKind, Notice, Phase, Tone};
use crate::images::{free_name, ImageJob};
use crate::tree::Filter;
use crate::ui::{AppWindow, BackupState};

/// The question "Repair with error-correction data".
pub const ASK_ECC: u32 = 130;

#[derive(Default)]
pub struct View {
    /// Save damaged files runs.
    pub saving: Cell<bool>,
    /// The stop flag of a running repair.
    ecc_stop: RefCell<Option<Arc<AtomicBool>>>,
    /// The file Open file opened last (tests).
    pub opened: RefCell<Option<PathBuf>>,
}

fn with(app: &Rc<App>, f: fn(&App)) -> impl Fn() + 'static {
    let w = Rc::downgrade(app);
    move || {
        if let Some(app) = w.upgrade() {
            f(&app);
        }
    }
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let b = ui.global::<BackupState>();
    let w = Rc::downgrade(app);
    b.on_set_file_filter(move |i| {
        if let Some(app) = w.upgrade() {
            set_filter(&app, Filter::from_index(i));
        }
    });
    let w = Rc::downgrade(app);
    b.on_files_activate(move |i| {
        if let Some(app) = w.upgrade() {
            activate(&app, i.max(0) as usize);
        }
    });
    let w = Rc::downgrade(app);
    b.on_open_file(move |i| {
        if let Some(app) = w.upgrade() {
            open_file(&app, i.max(0) as usize);
        }
    });
    b.on_open_files_folder(with(app, open_files_folder));
    b.on_save_damaged(with(app, ask_save_damaged));
    b.on_repair_ecc(with(app, ask_repair));
}

/// Which files the list shows.
pub fn set_filter(app: &App, f: Filter) {
    if app.files.borrow_mut().set_filter(f) {
        app.with_ui(|ui| ui.global::<BackupState>().set_file_current(0));
        app.render();
    }
}

/// Return on a row: a folder opens or closes, a file opens.
pub fn activate(app: &App, row: usize) {
    let is_dir = app.files.borrow().path(row).is_some_and(|(_, d, _)| d);
    if is_dir {
        if app.files.borrow_mut().toggle(row) {
            app.render();
        }
    } else {
        open_file(app, row);
    }
}

fn extracted(app: &App) -> Option<PathBuf> {
    app.backup
        .borrow()
        .outcome
        .as_ref()
        .and_then(|o| o.extracted.clone())
}

fn toast(app: &App, text: &str, tone: Tone) {
    app.toast(&Notice {
        text: text.into(),
        tone,
    });
}

/// Open the file of visible row `row` from the extracted files.
pub fn open_file(app: &App, row: usize) {
    let Some((path, dir, _)) = app.files.borrow().path(row) else {
        toast(app, "Select a file first", Tone::Neutral);
        return;
    };
    if dir {
        toast(app, "Select a file, not a folder", Tone::Neutral);
        return;
    }
    let Some(base) = extracted(app) else {
        toast(
            app,
            "Extract the files first (Save damaged files, or the backup's Extract intact files)",
            Tone::Warn,
        );
        return;
    };
    let f = base.join(path.trim_start_matches('/'));
    // The report's names come from the disc: never outside the folder.
    if path.split('/').any(|p| p == "..") || !f.exists() {
        toast(
            app,
            "This file was not extracted (damaged or lost). Use Save damaged files.",
            Tone::Warn,
        );
        return;
    }
    *app.pages.backup_x.opened.borrow_mut() = Some(f.clone());
    open_path(app, &f);
}

fn open_files_folder(app: &App) {
    match extracted(app) {
        Some(d) => open_path(app, &d),
        None => toast(app, "Nothing extracted yet", Tone::Neutral),
    }
}

fn ask_save_damaged(app: &App) {
    let start = app
        .backup
        .borrow()
        .outcome
        .as_ref()
        .map(|o| o.folder.clone());
    choose(
        app,
        Pick::Folder,
        "Save files, damaged ones too, into…",
        start,
        |app, p| save_damaged_into(app, &p[0]),
    );
}

/// Save every readable file of the last backup, damaged ones included, into
/// a new folder `STEM-all-files` (or `-2` …) inside `dir`.
pub fn save_damaged_into(app: &App, dir: &Path) {
    let b = app.backup.borrow();
    let Some(o) = b.outcome.as_ref() else {
        return;
    };
    let Some(image) = o.image.clone() else {
        drop(b);
        app.error_dialog(
            "Files not saved",
            "This backup has no data image to read files from.",
        );
        return;
    };
    if app.pages.backup_x.saving.get() || b.phase.busy() {
        return;
    }
    let stem = image
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "disc".into());
    let out = free_name(&|p: &Path| p.exists(), &|n| {
        dir.join(if n == 0 {
            format!("{stem}-all-files")
        } else {
            format!("{stem}-all-files-{n}")
        })
    });
    let job = ImageJob::Extract {
        image,
        map: o.map_file.clone(),
        out,
        include_damaged: true,
        view: Some((o.session_start, o.raw_first_lba)),
    };
    drop(b);
    app.pages.backup_x.saving.set(true);
    app.render();
    let be = app.backend.clone();
    run_job(
        app,
        "save damaged files",
        move |ev| be.image_job(&job, &AtomicBool::new(false), ev),
        |_, _| {},
        |app, r| {
            app.pages.backup_x.saving.set(false);
            match r {
                Ok(done) => {
                    if let (Some(d), Some(o)) =
                        (done.extracted, app.backup.borrow_mut().outcome.as_mut())
                    {
                        o.extracted = Some(d);
                    }
                    app.backup
                        .borrow_mut()
                        .note(done.verdict.clone(), Tone::Good);
                    toast(app, &done.verdict, Tone::Good);
                }
                Err(e) => app.error_dialog("Files not saved", &e),
            }
            app.render();
        },
    );
}

/// Whether Repair with ECC… applies: a project with unreadable sectors.
pub fn can_repair(app: &App) -> bool {
    let b = app.backup.borrow();
    !b.phase.busy() && b.project.is_some() && b.failed
}

fn ask_repair(app: &App) {
    if !can_repair(app) {
        return;
    }
    app.show_dialog3(
        ASK_ECC,
        "Repair with error-correction data",
        "Error-correction data made from a good copy of this disc can rebuild its unreadable sectors. \
         Choose its .ecc file, or use the error correction built into the disc image (discs burned with it).",
        "Choose file…",
        "Built-in",
        "Cancel",
    );
}

/// Confirm of a question of this page.
pub fn answer(app: &App, id: u32) {
    if id == ASK_ECC {
        choose(
            app,
            Pick::File,
            "Error-correction data (.ecc)",
            None,
            |app, p| repair_with(app, Some(p[0].clone())),
        );
    }
}

/// The third answer of a question of this page.
pub fn answer_alt(app: &App, id: u32) {
    if id == ASK_ECC {
        repair_with(app, None);
    }
}

/// Rebuild the project's unreadable sectors from `ecc` (`None`: the disc's
/// built-in error correction), then re-export.
pub fn repair_with(app: &App, ecc: Option<PathBuf>) {
    if !can_repair(app) {
        return;
    }
    let mut b = app.backup.borrow_mut();
    let Some(project) = b.project.clone() else {
        return;
    };
    b.phase = Phase::Running;
    b.reading = false;
    b.error = None;
    b.progress = None;
    b.step = "Repairing with error-correction data…".into();
    b.note(
        match &ecc {
            Some(e) => format!("Repair with error-correction data from {}", e.display()),
            None => "Repair with the disc's built-in error correction".into(),
        },
        Tone::Accent,
    );
    drop(b);
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.backup_x.ecc_stop.borrow_mut() = Some(stop.clone());
    app.render();
    let be = app.backend.clone();
    let job = crate::ecc::EccJob::Project { project, ecc };
    run_job(
        app,
        "repair with ecc",
        move |ev| be.ecc_run(&job, &stop, ev),
        on_events,
        |app, r| {
            app.pages.backup_x.ecc_stop.borrow_mut().take();
            let mut b = app.backup.borrow_mut();
            let cancelled = b.phase == Phase::Cancelling;
            // Idle-like: Re-export may start next.
            b.phase = Phase::Stopped;
            match r {
                Ok(rep) if rep.ok => {
                    b.note(rep.verdict.clone(), Tone::Good);
                    drop(b);
                    toast(app, &rep.verdict, Tone::Good);
                    // The repaired sectors show in a new export.
                    app.start(JobKind::Export);
                    return;
                }
                Ok(rep) => {
                    b.phase = Phase::Damaged;
                    b.step = "Not repaired".into();
                    b.note(rep.verdict.clone(), Tone::Warn);
                    if !rep.details.is_empty() {
                        b.note(rep.details.clone(), Tone::Neutral);
                    }
                    drop(b);
                    toast(app, &rep.verdict, Tone::Warn);
                }
                Err(e) => {
                    b.step = if cancelled { "Cancelled" } else { "Stopped" }.into();
                    b.note(e.clone(), if cancelled { Tone::Warn } else { Tone::Bad });
                    drop(b);
                    if !cancelled {
                        app.error_dialog("Repair with ECC failed", &e);
                    }
                }
            }
            app.render();
        },
    );
}

fn on_events(app: &App, evs: Vec<JobEvent>) {
    let mut b = app.backup.borrow_mut();
    for e in evs {
        match e {
            JobEvent::Step(t) => {
                b.note(t.clone(), Tone::Neutral);
                b.step = t;
            }
            JobEvent::Fraction(Some(f), t) => {
                b.step = format!("{t} · {:.0}%", (f * 100.0).clamp(0.0, 100.0));
            }
            JobEvent::Fraction(None, t) => b.step = t,
            JobEvent::MapReset(_) | JobEvent::Map(_) => {}
        }
    }
    drop(b);
    app.render();
}

/// Stop a running repair (the Disc backup page's Cancel).
pub fn cancel(app: &App) {
    if let Some(s) = app.pages.backup_x.ecc_stop.borrow().as_ref() {
        s.store(true, Ordering::Relaxed);
    }
}

/// Fill this part of the page's properties (from `App::render`).
pub fn render(app: &App, ui: &AppWindow) {
    let s = ui.global::<BackupState>();
    let b = app.backup.borrow();
    let finished = b.outcome.as_ref();
    let saving = app.pages.backup_x.saving.get();
    s.set_file_filter(app.files.borrow().filter().index());
    s.set_can_open_files(finished.is_some_and(|o| o.extracted.is_some()));
    s.set_can_save_damaged(
        !saving && !b.phase.busy() && finished.is_some_and(|o| o.image.is_some()),
    );
    s.set_saving(saving);
    s.set_can_repair_ecc(!b.phase.busy() && b.project.is_some() && b.failed);
    s.set_files_hint(ss(if finished.is_some_and(|o| o.extracted.is_some()) {
        "Return opens a file from the extracted files"
    } else {
        ""
    }));
}
