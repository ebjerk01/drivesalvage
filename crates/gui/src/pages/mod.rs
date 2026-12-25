// SPDX-License-Identifier: GPL-3.0-or-later
//! The pages beyond Disc backup: Disc library, Audio CD, Drives and Work
//! log. Each page has a toolkit-free state machine (`crate::library`,
//! `crate::audio`, `crate::drives`, `crate::worklog`) and glue here that
//! wires it to its Slint global and renders it.
//!
//! Work runs on worker threads; results come back through the app's
//! [`Mailbox`]: a worker posts a closure, the UI thread runs it with the
//! app (scheduled with `slint::invoke_from_event_loop`, or drained by
//! [`crate::app::pump`] in tests).
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

pub mod audio;
pub mod backup_x;
pub mod drives;
pub mod library;
pub mod library_x;
// Wave B: Disk rescue, Files, Images, Salvage, Diagnose.
pub mod diagnose;
pub mod files;
pub mod images;
pub mod jobs;
pub mod kit_b;
pub mod rescue;
pub mod salvage;
pub mod shots;
pub mod shots_b;
pub mod worklog;
// Wave C: Burn, Error correction, Virtual drives, Tape capture, Create
// image, Settings, About, File backup.
pub mod about;
pub mod burn;
pub mod create;
pub mod ecc;
pub mod fbackup;
pub mod settings;
pub mod shots_5;
pub mod shots_c;
pub mod shots_p;
pub mod tape;
pub mod vdrives;
// Data tapes & archives.
pub mod archives;
pub mod shots_d;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::app::App;
use crate::backup::Tone;
use crate::ui::{AppState, ListRow, LogRow, Stat};

/// Work for the UI thread, posted by a worker.
pub type Post = Box<dyn FnOnce(&App) + Send>;

/// The queue of work posted to the UI thread of one app.
#[derive(Clone, Default)]
pub struct Mailbox {
    queue: Arc<Mutex<Vec<Post>>>,
    scheduled: Arc<AtomicBool>,
}

impl Mailbox {
    /// Queue `f` for the UI thread and wake it.
    pub fn post(&self, f: impl FnOnce(&App) + Send + 'static) {
        if let Ok(mut q) = self.queue.lock() {
            q.push(Box::new(f));
        }
        if !self.scheduled.swap(true, Ordering::AcqRel) {
            let s = self.scheduled.clone();
            if slint::invoke_from_event_loop(move || {
                s.store(false, Ordering::Release);
                crate::app::pump();
            })
            .is_err()
            {
                // No event loop (tests, screenshots): drained by pump().
                self.scheduled.store(false, Ordering::Release);
            }
        }
    }

    /// Run everything queued (also what that queues). Returns whether
    /// anything ran.
    pub fn drain(&self, app: &App) -> bool {
        let mut any = false;
        loop {
            let jobs = match self.queue.lock() {
                Ok(mut q) => std::mem::take(&mut *q),
                Err(_) => return any,
            };
            if jobs.is_empty() {
                return any;
            }
            any = true;
            for j in jobs {
                j(app);
            }
        }
    }
}

/// The views of the pages, kept by the app.
#[derive(Default)]
pub struct Pages {
    pub audio: audio::View,
    pub drives: drives::View,
    pub library: library::View,
    pub worklog: worklog::View,
    pub rescue: rescue::View,
    pub files: files::View,
    pub images: images::View,
    pub salvage: salvage::View,
    pub diagnose: diagnose::View,
    pub burn: burn::View,
    pub ecc: ecc::View,
    pub vdrives: vdrives::View,
    pub tape: tape::View,
    pub create: create::View,
    pub settings: settings::View,
    pub about: about::View,
    pub fbackup: fbackup::View,
    pub backup_x: backup_x::View,
    pub library_x: library_x::View,
    pub archives: archives::View,
    timer: slint::Timer,
}

pub(crate) fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

pub(crate) fn tone(t: Tone) -> crate::ui::Tone {
    crate::app::ui_tone(t)
}

pub(crate) fn stats(v: Vec<(String, String, Tone)>) -> ModelRc<Stat> {
    ModelRc::new(VecModel::from(
        v.into_iter()
            .map(|(label, value, t)| Stat {
                label: ss(label),
                value: ss(value),
                tone: tone(t),
            })
            .collect::<Vec<_>>(),
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn list_row(
    index: usize,
    title: &str,
    subtitle: &str,
    meta: &str,
    t: Tone,
    badge: &str,
    badge_tone: Tone,
    active: bool,
) -> ListRow {
    ListRow {
        index: index as i32,
        title: ss(title),
        subtitle: ss(subtitle),
        meta: ss(meta),
        tone: tone(t),
        badge: ss(badge),
        badge_tone: tone(badge_tone),
        active,
        thumb: slint::Image::default(),
    }
}

pub(crate) fn log_row(index: usize, time: &str, tag: &str, text: &str, t: Tone) -> LogRow {
    LogRow {
        index: index as i32,
        time: ss(time),
        tag: ss(tag),
        text: ss(text),
        tone: tone(t),
    }
}

/// A list window `(first, count)` from the window's callback.
pub(crate) fn window(first: i32, count: i32) -> (usize, usize) {
    (first.max(0) as usize, count.clamp(0, 500) as usize)
}

/// Rows `first .. first + count` of a list of `total` rows.
pub(crate) fn rows_in<T>(
    (first, count): (usize, usize),
    total: usize,
    mut row: impl FnMut(usize) -> Option<T>,
) -> Vec<T> {
    (first.min(total)..(first.saturating_add(count)).min(total))
        .filter_map(&mut row)
        .collect()
}

/// Set up every page on `ui`.
pub fn install(app: &std::rc::Rc<App>, ui: &crate::ui::AppWindow) {
    audio::install(app, ui);
    drives::install(app, ui);
    library::install(app, ui);
    worklog::install(app, ui);
    rescue::install(app, ui);
    files::install(app, ui);
    images::install(app, ui);
    salvage::install(app, ui);
    diagnose::install(app, ui);
    burn::install(app, ui);
    ecc::install(app, ui);
    vdrives::install(app, ui);
    tape::install(app, ui);
    create::install(app, ui);
    settings::install(app, ui);
    about::install(app, ui);
    fbackup::install(app, ui);
    backup_x::install(app, ui);
    library_x::install(app, ui);
    archives::install(app, ui);
    if app.opts.probe {
        let weak = std::rc::Rc::downgrade(app);
        app.pages.timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_secs(2),
            move || {
                if let Some(app) = weak.upgrade() {
                    tick(&app);
                }
            },
        );
    }
}

/// The page shown now.
pub fn current(app: &App) -> String {
    let mut p = String::new();
    app.with_ui(|ui| p = ui.global::<AppState>().get_page().to_string());
    p
}

/// A page was opened.
pub fn shown(app: &App, id: &str) {
    match id {
        "worklog" => worklog::load(app),
        "drives" if !app.pages.drives.state.borrow().loaded => drives::load(app),
        "audio" if !app.pages.audio.state.borrow().loaded => audio::load(app),
        "library" => library::shown(app),
        "rescue" if !app.pages.rescue.state.borrow().loaded => rescue::load(app),
        "salvage" => salvage::shown(app),
        "diagnose" if !app.pages.diagnose.state.borrow().loaded => diagnose::load(app),
        "burn" => burn::shown(app),
        "ecc" => ecc::shown(app),
        "vdrives" => vdrives::shown(app),
        "tape" => tape::shown(app),
        "create" => create::shown(app),
        "settings" => settings::shown(app),
        "about" => about::shown(app),
        "fbackup" => fbackup::shown(app),
        "archives" => archives::shown(app),
        _ => {}
    }
}

/// Every two seconds (the real app): keep a page with live data current.
fn tick(app: &App) {
    match current(app).as_str() {
        "worklog" => worklog::tick(app),
        "library" => library::tick(app),
        "vdrives" => vdrives::tick(app),
        "tape" => tape::tick(app),
        _ => {}
    }
}

/// Ctrl+Return on a page of this module: start its job. Returns whether
/// the current page is one of these pages.
pub fn start_job(app: &App) -> bool {
    match current(app).as_str() {
        "audio" => audio::start(app),
        "library" => library::start(app),
        "rescue" => rescue::start(app),
        "files" => files::start(app),
        "images" => images::start(app),
        "salvage" => salvage::start(app),
        "diagnose" => diagnose::run(app),
        "burn" => burn::start(app),
        "ecc" => ecc::start(app),
        "vdrives" => vdrives::start(app),
        "tape" => tape::start(app),
        "create" => create::start(app),
        "settings" => settings::start(app),
        "about" => about::start(app),
        "fbackup" => fbackup::start(app),
        "archives" => archives::start(app),
        "worklog" | "drives" => {}
        _ => return false,
    }
    true
}

/// Ctrl+. on a page of this module: stop its job.
pub fn cancel_job(app: &App) -> bool {
    match current(app).as_str() {
        "audio" => audio::ask_stop(app),
        "library" => library::ask_stop(app),
        "rescue" => rescue::ask_stop(app),
        "files" => files::ask_stop(app),
        "images" => images::ask_stop(app),
        "salvage" => salvage::ask_stop(app),
        "burn" => burn::ask_stop(app),
        "ecc" => ecc::ask_stop(app),
        "vdrives" => vdrives::ask_stop(app),
        "tape" => tape::ask_stop(app),
        "create" => create::ask_stop(app),
        "settings" => settings::ask_stop(app),
        "about" => about::ask_stop(app),
        "fbackup" => fbackup::ask_stop(app),
        "archives" => archives::ask_stop(app),
        "worklog" | "drives" | "diagnose" => {}
        _ => return false,
    }
    true
}

/// F5 on a page of this module: read its data again.
pub fn refresh(app: &App) -> bool {
    match current(app).as_str() {
        "audio" => audio::again(app),
        "library" => library::shown(app),
        "worklog" => worklog::load(app),
        "drives" => drives::load(app),
        "rescue" => rescue::load(app),
        "diagnose" => diagnose::load(app),
        "burn" => burn::refresh(app),
        "ecc" => ecc::refresh(app),
        "vdrives" => vdrives::refresh(app),
        "tape" => tape::refresh(app),
        "create" => create::refresh(app),
        "settings" => settings::refresh(app),
        "about" => about::refresh(app),
        "fbackup" => fbackup::refresh(app),
        "archives" => archives::refresh(app),
        "files" | "images" | "salvage" => {}
        _ => return false,
    }
    true
}

/// Ask a page's question in the app's dialog; the answer comes back in
/// [`dialog_answer`] with the same `id`.
pub fn ask(
    app: &App,
    id: u32,
    title: &str,
    body: &str,
    confirm: &str,
    destructive: impl Into<crate::app::Ask>,
) {
    app.show_dialog(
        crate::app::DialogAction::Page(id),
        title,
        body,
        Tone::Warn,
        confirm,
        "Keep going",
        destructive,
    );
}

/// A dialog of a page was answered.
pub fn dialog_answer(app: &App, id: u32, confirmed: bool) {
    match id {
        _ if !confirmed => {}
        audio::ASK_STOP => audio::stop(app),
        library::ASK_STOP => library::stop(app),
        rescue::ASK_STOP => rescue::stop(app),
        files::ASK_STOP => files::stop(app),
        images::ASK_STOP => images::stop(app),
        salvage::ASK_STOP => salvage::stop(app),
        40..=49 => burn::answer(app, id),
        50..=59 => ecc::answer(app, id),
        60..=69 => vdrives::answer(app, id),
        70..=79 => tape::answer(app, id),
        80..=89 => create::answer(app, id),
        90..=99 => settings::answer(app, id),
        100..=109 => about::answer(app, id),
        110..=119 => fbackup::answer(app, id),
        120..=129 => library::answer(app, id),
        130..=139 => backup_x::answer(app, id),
        140..=149 => archives::answer(app, id),
        _ => {}
    }
}

/// The third answer of a page's question (`App::show_dialog3`).
pub fn dialog_alt(app: &App, id: u32) {
    if let 130..=139 = id {
        backup_x::answer_alt(app, id)
    }
}

/// Show `path` in the desktop's file manager.
pub fn open_path(app: &App, path: &Path) {
    if !app.opts.desktop {
        return;
    }
    if let Err(e) = std::process::Command::new("xdg-open").arg(path).spawn() {
        app.error_dialog(
            "Cannot open the folder",
            &format!("{}: {e}", path.display()),
        );
    }
}

/// Run `work` on a worker thread named `name`, then `done` with its value
/// on the UI thread.
pub fn background<T: Send + 'static>(
    app: &App,
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&App, T) + Send + 'static,
) {
    let mail = app.mail.clone();
    let spawned = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let v = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
            if let Ok(v) = v {
                mail.post(move |app| done(app, v));
            }
        });
    if let Err(e) = spawned {
        app.error_dialog("Cannot start a worker thread", &e.to_string());
    }
}
