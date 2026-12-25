// SPDX-License-Identifier: GPL-3.0-or-later
//! Data tapes & archives glue: [`crate::archives::Archives`] to
//! `ArchivesState`; identify, tape motion, the tape read, opening an
//! archive and extracting on worker threads.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_appcore::archives::{Source, What};
use drivesalvage_appcore::datatape::{Motion, TapeEvent, BUFFERS};
use slint::{ComponentHandle, ModelRc, VecModel};

use super::kit_b::{self, choose, hms, log_lines, strings, today, Pick};
use super::{background, list_row, open_path, ss, stats, tone, window};
use crate::app::{update_model, App};
use crate::archives::{Archives, Phase};
use crate::archtree::Filter;
use crate::backend::pages_b::JobEvent;
use crate::backup::Tone;
use crate::ui::{AppWindow, ArchivesState, PagePhase, SetView, Stat, TreeRow};

/// The page's dialogs use ids 140 to 149 ([`answer`]): stop the tape read.
pub const ASK_STOP: u32 = 140;
/// Stop the extraction.
pub const ASK_STOP_EXTRACT: u32 = 141;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Archives>,
    rows: Rc<VecModel<TreeRow>>,
    win: Cell<(usize, usize)>,
    /// The running tape read.
    stop: RefCell<Option<Arc<AtomicBool>>>,
    /// The running opening or extraction of an archive.
    arch_stop: RefCell<Option<Arc<AtomicBool>>>,
    listed: Cell<bool>,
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

fn st(app: &App) -> std::cell::RefMut<'_, Archives> {
    app.pages.archives.state.borrow_mut()
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<ArchivesState>();
    s.set_buffers(strings(BUFFERS.iter().map(|b| b.1.to_owned())));
    s.set_rows(ModelRc::from(app.pages.archives.rows.clone()));
    s.on_set_tab(with_i(app, set_tab));
    s.on_refresh(with(app, refresh));
    s.on_select_drive(with_i(app, |app, i| {
        let n = st(app).tape.select(i.max(0) as usize);
        if n.is_some() {
            identify(app);
        }
        render(app);
    }));
    s.on_identify(with(app, identify));
    s.on_choose_parent(with(app, |app| {
        let start = st(app).tape.parent.clone();
        choose(
            app,
            Pick::Folder,
            "Choose where the tape files go (a new folder inside)",
            start,
            |app, p| set_parent(app, p[0].clone()),
        )
    }));
    let w = Rc::downgrade(app);
    s.on_set_flag(move |k, v| {
        if let Some(app) = w.upgrade() {
            set_flag(&app, k.as_str(), v);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_number(move |k, v| {
        if let Some(app) = w.upgrade() {
            {
                let mut a = st(&app);
                let o = &mut a.tape.opts;
                let v = v.max(0) as u32;
                match k.as_str() {
                    "retries" => o.retries = v.min(20),
                    "max_errors" => o.max_errors = v.clamp(1, 1000),
                    "max_files" => o.max_files = (v > 0).then_some(v),
                    _ => {}
                }
            }
            render(&app);
        }
    });
    s.on_set_buffer(with_i(app, |app, i| {
        st(app).tape.set_buffer(i.max(0) as usize);
        render(app);
    }));
    s.on_read(with(app, start_read));
    s.on_stop(with(app, ask_stop));
    s.on_move_tape(with_i(app, |app, i| {
        let m = match i {
            0 => Motion::Rewind,
            1 => Motion::Load,
            _ => Motion::Unload,
        };
        move_tape(app, m);
    }));
    s.on_open_tape_file(with_i(app, |app, i| {
        let p = st(app).tape.open_target(Some(i.max(0) as usize));
        if let Some(p) = p {
            open_source(app, p);
        }
    }));
    s.on_open_whole(with(app, |app| {
        let p = st(app).tape.open_target(None);
        if let Some(p) = p {
            open_source(app, p);
        }
    }));
    s.on_open_tape_folder(with(app, |app| {
        let p = st(app).tape.out.clone();
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    s.on_open_file(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Open an archive, a .bkf file or a tape file (file-NNNN.bin)",
            None,
            |app, p| open_source(app, p[0].clone()),
        )
    }));
    s.on_open_folder_input(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Open a tape read folder (MTF or LTFS tape)",
            None,
            |app, p| open_source(app, p[0].clone()),
        )
    }));
    s.on_add_next(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Add the next tape or file of the backup (.bkf, image, or a tape read folder's file)",
            None,
            |app, p| add_next(app, p[0].clone()),
        )
    }));
    s.on_add_next_folder(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Add the tape read folder of the next tape",
            None,
            |app, p| add_next(app, p[0].clone()),
        )
    }));
    s.on_set_filter(with_i(app, |app, i| {
        st(app).arch.set_filter(Filter::from_index(i));
        render(app);
    }));
    let w = Rc::downgrade(app);
    s.on_rows_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.archives.win.set(window(f, c));
            render_rows(&app);
        }
    });
    s.on_toggle(with_i(app, |app, i| {
        if st(app).arch.tree.toggle(i.max(0) as usize) {
            render(app);
        }
    }));
    s.on_mark(with_i(app, |app, i| {
        if st(app).arch.tree.mark(i.max(0) as usize) {
            render(app);
        }
    }));
    s.on_select(with_i(app, |app, i| select(app, i.max(0) as usize)));
    s.on_clear_marks(with(app, |app| {
        st(app).arch.tree.clear_marks();
        render(app);
    }));
    s.on_choose_out(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Choose where the new folder of extracted files goes",
            None,
            |app, p| set_out_parent(app, Some(p[0].clone())),
        )
    }));
    s.on_clear_out(with(app, |app| set_out_parent(app, None)));
    s.on_extract(move_bool(app, extract));
    s.on_open_output(with(app, |app| {
        let p = st(app).arch.extracted.as_ref().map(|x| x.out.clone());
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    render(app);
}

fn move_bool(app: &Rc<App>, f: fn(&App, bool)) -> impl Fn(bool) + 'static {
    let w = Rc::downgrade(app);
    move |v| {
        if let Some(app) = w.upgrade() {
            f(&app, v)
        }
    }
}

/// The page was opened: the drive list (once; F5 again).
pub fn shown(app: &App) {
    if !app.pages.archives.listed.replace(true) {
        list_drives(app);
    }
    render(app);
}

/// Show tab `i` (0: Read a tape, 1: Archives).
pub fn set_tab(app: &App, i: i32) {
    st(app).tab = i.clamp(0, 1);
    render(app);
}

fn list_drives(app: &App) {
    if st(app).tape.parent.is_none() {
        let p = app.backend.dt_parent();
        st(app).tape.parent = Some(p);
    }
    let b = app.backend.clone();
    background(
        app,
        "tape drives",
        move || b.dt_drives(),
        |app, v| {
            let n = st(app).tape.set_drives(v);
            if n.is_some() {
                identify(app);
            }
            render(app);
        },
    );
}

/// Ask the current drive what it holds (read-only commands).
pub fn identify(app: &App) {
    let Some(node) = st(app).tape.identify() else {
        return;
    };
    let b = app.backend.clone();
    let n = node.clone();
    background(
        app,
        "tape identify",
        move || b.dt_identify(&n),
        move |app, r| {
            st(app).tape.set_view(&node, r);
            render(app);
        },
    );
    render(app);
}

/// F5: the drive list again (Read a tape), the archive again (Archives).
pub fn refresh(app: &App) {
    let (tab, busy) = {
        let a = st(app);
        (a.tab, a.busy())
    };
    if busy {
        return;
    }
    if tab == 0 {
        list_drives(app);
        identify(app);
    } else {
        let src = st(app).arch.source.clone();
        if let Some(src) = src {
            open(app, src);
        }
    }
    render(app);
}

/// Where new tape read folders go.
pub fn set_parent(app: &App, p: PathBuf) {
    st(app).tape.parent = Some(p);
    render(app);
}

/// A read option or the tape-motion opt-in.
pub fn set_flag(app: &App, k: &str, v: bool) {
    {
        let mut a = st(app);
        match k {
            "allow_motion" => {
                a.tape.opts.allow_motion = v;
                if !v {
                    a.tape.opts.rewind = false;
                }
            }
            "rewind" => a.tape.opts.rewind = v,
            "variable" => a.tape.opts.variable = v,
            "include_damaged" => a.arch.include_damaged = v,
            _ => {}
        }
    }
    render(app);
}

fn exists(app: &App) -> impl Fn(&Path) -> bool {
    let b = app.backend.clone();
    move |p| b.dt_exists(p)
}

/// Ctrl+Return: read the tape (Read a tape) or extract the chosen members
/// (Archives).
pub fn start(app: &App) {
    if st(app).tab == 0 {
        start_read(app);
    } else {
        extract(app, false);
    }
}

/// Read the tape into a new folder.
pub fn start_read(app: &App) {
    let ex = exists(app);
    let job = st(app).tape.start(&hms(), &today(), &ex);
    let Some((node, o)) = job else {
        render(app);
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.archives.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    let mail = app.mail.clone();
    let spawned = std::thread::Builder::new()
        .name("tape read".into())
        .spawn(move || {
            let mut batch: Vec<TapeEvent> = Vec::new();
            let mut last = Instant::now();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                b.dt_read(&node, &o, &stop, &mut |e| {
                    batch.push(e);
                    if last.elapsed() >= Duration::from_millis(80) {
                        last = Instant::now();
                        let v = std::mem::take(&mut batch);
                        mail.post(move |app| tape_events(app, v));
                    }
                })
            }))
            .unwrap_or_else(|_| Err("The tape read stopped on an internal error".into()));
            if !batch.is_empty() {
                mail.post(move |app| tape_events(app, batch));
            }
            mail.post(move |app| {
                app.pages.archives.stop.borrow_mut().take();
                st(app).tape.finish(&hms(), r);
                render(app);
            });
        });
    if let Err(e) = spawned {
        st(app).tape.finish(&hms(), Err(e.to_string()));
    }
    render(app);
}

fn tape_events(app: &App, v: Vec<TapeEvent>) {
    {
        let mut a = st(app);
        let t = hms();
        for e in v {
            a.tape.event(&t, e);
        }
    }
    render(app);
}

/// Rewind, load or unload (only with the opt-in switched on).
pub fn move_tape(app: &App, m: Motion) {
    let Some((node, m, allowed)) = st(app).tape.motion(m) else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "tape motion",
        move || b.dt_motion(&node, m, allowed),
        |app, r| {
            st(app).tape.motion_done(&hms(), r);
            render(app);
            identify(app);
        },
    );
    render(app);
}

/// Open `p` in the Archives tab (the tab is shown).
pub fn open_source(app: &App, p: PathBuf) {
    st(app).tab = 1;
    open(app, Source::new(p));
}

/// Read the backup again with its next medium.
pub fn add_next(app: &App, p: PathBuf) {
    let src = {
        let a = st(app);
        a.arch.source.clone().filter(|_| !a.arch.busy())
    };
    let Some(mut src) = src else {
        return;
    };
    if src.path == p || src.next.contains(&p) {
        app.error_dialog(
            "Already part of the backup",
            &format!("{} is already one of its media.", p.display()),
        );
        return;
    }
    src.next.push(p);
    open(app, src);
}

fn open(app: &App, src: Source) {
    let what = app.backend.arch_what(&src.path);
    let Some(src) = st(app).arch.open(src) else {
        render(app);
        return;
    };
    app.pages.archives.win.set((0, 0));
    if !what.opens() {
        let why = match what {
            What::Missing => format!("{} does not exist", src.path.display()),
            What::TapeFolder => format!(
                "{}: a tape read folder of separate tape files. Open one of its tape files (file-NNNN.bin), or use the Open button of a tape file on the Read a tape tab.",
                src.path.display()
            ),
            _ => format!(
                "{}: a folder that is not a tape read. Open an archive file, a .bkf file or a tape read folder.",
                src.path.display()
            ),
        };
        st(app).arch.set_opened(&src, Err(why));
        render(app);
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.archives.arch_stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    let s2 = src.clone();
    kit_b::run_job(
        app,
        "archive read",
        move |ev| b.arch_open(&s2, &stop, ev),
        open_events,
        move |app, r| {
            app.pages.archives.arch_stop.borrow_mut().take();
            st(app).arch.set_opened(&src, r);
            render(app);
        },
    );
    render(app);
}

fn open_events(app: &App, v: Vec<JobEvent>) {
    {
        let mut a = st(app);
        for e in v {
            a.arch.open_event(e);
        }
    }
    render(app);
}

/// Select visible row `i` of the member tree.
pub fn select(app: &App, i: usize) {
    st(app).arch.current = i;
    render(app);
}

/// Where new folders of extracted files go (`None`: next to the input).
pub fn set_out_parent(app: &App, p: Option<PathBuf>) {
    st(app).arch.out_parent = p;
    render(app);
}

/// Extract every member (`all`) or the chosen ones into a new folder.
pub fn extract(app: &App, all: bool) {
    let ex = exists(app);
    let req = st(app).arch.request(all, &ex);
    let req = match req {
        Ok(r) => r,
        Err(e) => {
            if !st(app).arch.busy() {
                app.error_dialog("Cannot extract", &e);
            }
            return;
        }
    };
    st(app).arch.start(&hms(), &req);
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.archives.arch_stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    kit_b::run_job(
        app,
        "archive extraction",
        move |ev| b.arch_extract(&req, &stop, ev),
        extract_events,
        |app, r| {
            app.pages.archives.arch_stop.borrow_mut().take();
            st(app).arch.finish(&hms(), r);
            render(app);
        },
    );
    render(app);
}

fn extract_events(app: &App, v: Vec<JobEvent>) {
    {
        let mut a = st(app);
        let t = hms();
        for e in v {
            a.arch.event(&t, e);
        }
    }
    render(app);
}

/// Ctrl+. or Stop: reading an archive stops at once (nothing is written);
/// a tape read or an extraction asks first (the current tab's job when
/// both run).
pub fn ask_stop(app: &App) {
    let (reading, tape, arch, tab) = {
        let a = st(app);
        (
            a.arch.opening,
            a.tape.phase == Phase::Working,
            a.arch.phase == Phase::Working,
            a.tab,
        )
    };
    if reading && (tab == 1 || !tape) {
        if let Some(s) = app.pages.archives.arch_stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
        return;
    }
    if tape && (tab == 0 || !arch) {
        super::ask(
            app,
            ASK_STOP,
            "Stop reading the tape?",
            "The read stops after the current block. The tape files read so far, the map and the report are kept; the tape stays where it is.",
            "Stop",
            false,
        );
    } else if arch {
        super::ask(
            app,
            ASK_STOP_EXTRACT,
            "Stop extracting?",
            "The files written so far are kept; the archive is not changed.",
            "Stop",
            false,
        );
    }
}

/// The answer to [`ask_stop`] for the tape read.
pub fn stop(app: &App) {
    if st(app).tape.stop() {
        if let Some(s) = app.pages.archives.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

/// The answer to [`ask_stop`] for the extraction.
pub fn stop_extract(app: &App) {
    if st(app).arch.stop() {
        if let Some(s) = app.pages.archives.arch_stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

/// A dialog of this page (id 140 to 149) was confirmed.
pub fn answer(app: &App, id: u32) {
    match id {
        ASK_STOP => stop(app),
        ASK_STOP_EXTRACT => stop_extract(app),
        _ => {}
    }
}

fn page_phase(p: Phase) -> PagePhase {
    match p {
        Phase::Idle | Phase::Stopped => PagePhase::Idle,
        Phase::Working => PagePhase::Working,
        Phase::Stopping => PagePhase::Stopping,
        Phase::Done => PagePhase::Done,
        Phase::Problems => PagePhase::Problems,
        Phase::Failed => PagePhase::Failed,
    }
}

fn render_rows(app: &App) {
    let v = &app.pages.archives;
    let (first, count) = v.win.get();
    let rows: Vec<TreeRow> = v
        .state
        .borrow()
        .arch
        .tree
        .window(first, count)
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

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn path_text(p: &Option<PathBuf>) -> slint::SharedString {
    ss(p.as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default())
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<ArchivesState>();
    let a = app.pages.archives.state.borrow();
    let ex = exists(app);
    s.set_tab(a.tab);
    s.set_busy(a.busy());

    // ---- Read a tape
    let t = &a.tape;
    let tbusy = t.busy();
    s.set_tape_busy(tbusy);
    s.set_drives(strings(
        t.drives
            .iter()
            .map(|d| format!("{} · {}", d.name(), d.node.display())),
    ));
    s.set_drive(if t.drives.is_empty() {
        -1
    } else {
        t.current as i32
    });
    s.set_has_drive(!t.drives.is_empty());
    s.set_listed(t.listed);
    s.set_identifying(t.identifying);
    s.set_drive_props(stats(t.drive_props()));
    let (alerts, alerts_note) = t.alerts();
    s.set_alerts(model(
        alerts
            .into_iter()
            .map(|(text, tn)| Stat {
                label: ss(""),
                value: ss(text),
                tone: tone(tn),
            })
            .collect(),
    ));
    s.set_alerts_note(ss(alerts_note));
    s.set_parent(path_text(&t.parent));
    s.set_output(ss(t
        .output(&today(), &ex)
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    s.set_allow_motion(t.opts.allow_motion);
    s.set_rewind(t.opts.rewind);
    s.set_variable(t.opts.variable);
    s.set_retries(t.opts.retries as i32);
    s.set_max_errors(t.opts.max_errors as i32);
    s.set_max_files(t.opts.max_files.unwrap_or(0) as i32);
    s.set_buffer(t.buffer as i32);
    let blocker = t.blocker(&today(), &ex);
    let can_read = blocker.is_none();
    s.set_can_read(can_read);
    s.set_read_hint(ss(blocker.unwrap_or_default()));
    s.set_can_move(!tbusy && t.opts.allow_motion && !t.drives.is_empty());
    s.set_moving(t.moving.is_some());
    s.set_tape_phase(page_phase(t.phase));
    let tst = if t.moving.is_some() {
        crate::status::Status::Working
    } else if t.phase == crate::archives::Phase::Idle {
        crate::status::Status::idle(false, can_read)
    } else {
        t.phase.status()
    };
    let (w, wt) = tst.pair();
    s.set_tape_word(ss(w));
    s.set_tape_word_tone(tone(wt));
    let (h, ht) = t.headline();
    s.set_tape_headline(ss(h));
    s.set_tape_headline_tone(tone(crate::status::line_tone(tst, ht)));
    s.set_tape_stats(stats(t.stats()));
    s.set_tape_log(log_lines(&t.log));
    let files = t.files();
    s.set_tape_files(model(
        files
            .iter()
            .take(200)
            .enumerate()
            .map(|(i, (title, sub, badge, tn, opens))| {
                let mut r = list_row(i, title, sub, "", *tn, badge, Tone::Neutral, *opens);
                r.meta = ss(if *opens { "" } else { "not an archive" });
                r
            })
            .collect(),
    ));
    s.set_tape_files_more(ss(if files.len() > 200 {
        format!("and {} more tape files: open the folder", files.len() - 200)
    } else {
        String::new()
    }));
    s.set_tape_whole(ss(t
        .outcome
        .as_ref()
        .and_then(|o| o.whole)
        .map(str::to_uppercase)
        .unwrap_or_default()));
    s.set_has_tape_folder(t.out.is_some() && !t.phase.busy() && t.phase != Phase::Idle);

    // ---- Archives
    let r = &a.arch;
    let abusy = r.busy();
    s.set_arch_busy(abusy);
    s.set_source(path_text(&r.source.as_ref().map(|s| s.path.clone())));
    s.set_opening(r.opening);
    s.set_open_fraction(if r.opening {
        r.open_fraction.map_or(-1.0, |f| f as f32)
    } else {
        -1.0
    });
    s.set_has_archive(r.opened.is_some());
    s.set_continues(r.opened.as_ref().is_some_and(|o| o.continues()));
    s.set_next_count(r.source.as_ref().map_or(0, |s| s.next.len() as i32));
    s.set_arch_props(stats(r.props()));
    s.set_sets(model(
        r.sets()
            .into_iter()
            .map(|(title, details, badge, tn, why)| SetView {
                title: ss(title),
                details: ss(details),
                badge: ss(badge),
                tone: tone(tn),
                why: ss(why),
            })
            .collect(),
    ));
    s.set_locked_note(ss(r.locked_note().unwrap_or_default()));
    s.set_total(r.tree.len() as i32);
    s.set_current(r.current as i32);
    s.set_filter(r.tree.filter().index());
    s.set_summary(ss(r.summary()));
    s.set_marked(r.tree.marked() as i32);
    s.set_empty_text(ss(if r.opening {
        "Reading…"
    } else if r.opened.is_some() {
        "No member matches this filter"
    } else {
        "Open an archive to see its members"
    }));
    s.set_detail(ss(r.detail()));
    s.set_explain(ss(r.explain()));
    s.set_include_damaged(r.include_damaged);
    s.set_out_parent(path_text(&r.out_parent));
    s.set_arch_output(ss(r
        .output(&ex)
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    let chosen = r.chosen();
    let (can_chosen, chosen_hint) = match r.request(false, &ex) {
        Ok(_) => (
            true,
            if r.tree.marked() > 0 {
                format!(
                    "Extract the {} marked rows into a new folder",
                    r.tree.marked()
                )
            } else {
                format!(
                    "Extract {} into a new folder",
                    crate::human::plural(chosen.len() as u64, "member", "members")
                )
            },
        ),
        Err(e) => (false, e),
    };
    s.set_can_extract(can_chosen);
    s.set_extract_hint(ss(chosen_hint));
    let (can_all, all_hint) = match r.request(true, &ex) {
        Ok(_) => (true, "Extract every member into a new folder".to_owned()),
        Err(e) => (false, e),
    };
    s.set_can_extract_all(can_all);
    s.set_extract_all_hint(ss(all_hint));
    s.set_arch_phase(page_phase(r.phase));
    let ast = {
        use crate::status::Status;
        if r.opening {
            Status::Working
        } else if r.phase == Phase::Idle {
            match (&r.opened, &r.open_error) {
                (_, Some(_)) => Status::Failed,
                (Some(o), _) => {
                    let s = &o.report.summary;
                    if s.damaged + s.lost > 0 {
                        Status::Damaged
                    } else if s.encrypted + s.unsupported > 0 {
                        // Members this app cannot read (encrypted, unsupported).
                        Status::Blocked
                    } else {
                        Status::Complete
                    }
                }
                (None, None) => Status::NeedsInput,
            }
        } else {
            r.phase.status()
        }
    };
    let (w, wt) = ast.pair();
    s.set_arch_word(ss(w));
    s.set_arch_word_tone(tone(wt));
    let (h, ht) = r.headline();
    s.set_arch_headline(ss(h));
    s.set_arch_headline_tone(tone(crate::status::line_tone(ast, ht)));
    s.set_arch_fraction(if r.phase.busy() {
        r.fraction.map_or(-1.0, |f| f as f32)
    } else {
        -1.0
    });
    s.set_arch_log(log_lines(&r.log));
    s.set_extract_details(ss(r
        .extracted
        .as_ref()
        .map(|x| x.details())
        .unwrap_or_default()));
    s.set_has_output(r.extracted.is_some());
    drop(a);
    render_rows(app);
}
