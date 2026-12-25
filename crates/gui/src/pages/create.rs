// SPDX-License-Identifier: GPL-3.0-or-later
//! Create image glue: [`crate::create::Create`] to `CreateState`; the
//! preview on a worker thread after every change, the image as a job.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use slint::ComponentHandle;

use super::kit_b::{self, choose, hms, log_lines, strings, Pick};
use super::{background, open_path, ss, tone};
use crate::app::App;
use crate::create::{Create, Phase, HYBRID, UDF};
use crate::ui::{AppWindow, CreateState, PagePhase};

/// The page's dialogs use ids 80 to 89 ([`answer`]).
pub const ASK_STOP: u32 = 80;

/// The preview waits this long for more typing.
const SETTLE: Duration = Duration::from_millis(200);

#[derive(Default)]
pub struct View {
    pub state: RefCell<Create>,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    /// The newest generation (a preview of an older one is not made).
    newest: Arc<AtomicU64>,
}

fn exists(p: &Path) -> bool {
    p.exists()
}

fn with(app: &Rc<App>, f: fn(&App)) -> impl Fn() + 'static {
    let w = Rc::downgrade(app);
    move || {
        if let Some(app) = w.upgrade() {
            f(&app)
        }
    }
}

/// Change the state, then preview and render.
fn change(app: &App, f: impl FnOnce(&mut Create)) {
    f(&mut app.pages.create.state.borrow_mut());
    preview(app);
    render(app);
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<CreateState>();
    s.set_udfs(strings(UDF.iter().map(|(l, _)| (*l).to_owned())));
    s.set_hybrids(strings(HYBRID.iter().map(|(l, _)| (*l).to_owned())));
    s.on_choose_folder(with(app, |app| {
        let start = app.pages.create.state.borrow().folder.clone();
        choose(
            app,
            Pick::Folder,
            "Folder to put into the image",
            start,
            |app, p| set_folder(app, p[0].clone()),
        )
    }));
    s.on_choose_save_in(with(app, |app| {
        let start = app.pages.create.state.borrow().save_in.clone();
        choose(
            app,
            Pick::Folder,
            "Where the image goes",
            start,
            |app, p| set_save_in(app, p[0].clone()),
        )
    }));
    let w = Rc::downgrade(app);
    s.on_set_name(move |n| {
        if let Some(app) = w.upgrade() {
            change(&app, |st| st.set_name(&n, &exists));
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_format(move |i| {
        if let Some(app) = w.upgrade() {
            change(&app, |st| st.set_cue(i == 1, &exists));
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_flag(move |name, v| {
        if let Some(app) = w.upgrade() {
            change(&app, |st| st.set_flag(&name, v));
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_text(move |name, v| {
        if let Some(app) = w.upgrade() {
            change(&app, |st| st.set_text(&name, &v));
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_choice(move |name, i| {
        if let Some(app) = w.upgrade() {
            // The level segment counts from 0, the level from 1.
            let i = if name == "level" { i + 1 } else { i };
            change(&app, |st| st.set_choice(&name, i.max(0) as usize));
        }
    });
    let w = Rc::downgrade(app);
    s.on_choose_boot(move |efi| {
        if let Some(app) = w.upgrade() {
            let (title, done): (&str, fn(&App, Vec<PathBuf>)) = if efi {
                ("UEFI boot image (FAT image with EFI/BOOT)", |app, p| {
                    set_boot(app, true, Some(p[0].clone()))
                })
            } else {
                ("BIOS boot image (El Torito, no emulation)", |app, p| {
                    set_boot(app, false, Some(p[0].clone()))
                })
            };
            let start = app.pages.create.state.borrow().folder.clone();
            choose(&app, Pick::File, title, start, done);
        }
    });
    let w = Rc::downgrade(app);
    s.on_clear_boot(move |efi| {
        if let Some(app) = w.upgrade() {
            set_boot(&app, efi, None);
        }
    });
    s.on_start(with(app, start));
    s.on_stop(with(app, ask_stop));
    s.on_open_folder(with(app, |app| {
        let d = {
            let st = app.pages.create.state.borrow();
            st.made
                .as_ref()
                .and_then(|m| m.parent().map(Path::to_owned))
                .or_else(|| st.save_in.clone())
        };
        if let Some(d) = d {
            open_path(app, &d);
        }
    }));
    s.on_burn_it(with(app, burn_it));
    render(app);
}

/// The folder to master (tests and other pages call this).
pub fn set_folder(app: &App, p: PathBuf) {
    change(app, |st| st.set_folder(p, &exists));
}

/// Where the image goes.
pub fn set_save_in(app: &App, p: PathBuf) {
    change(app, |st| st.set_save_in(p, &exists));
}

/// A boot image (`None` clears it).
pub fn set_boot(app: &App, efi: bool, p: Option<PathBuf>) {
    change(app, |st| st.set_boot(efi, p));
}

/// Make the preview of the current options (read-only), once typing
/// settles; an outdated one is dropped.
fn preview(app: &App) {
    let want = app.pages.create.state.borrow_mut().want_preview();
    let Some((generation, o)) = want else {
        return;
    };
    let newest = app.pages.create.newest.clone();
    newest.store(generation, Ordering::Relaxed);
    let b = app.backend.clone();
    background(
        app,
        "create preview",
        move || {
            std::thread::sleep(SETTLE);
            (newest.load(Ordering::Relaxed) == generation).then(|| b.create_preview(&o))
        },
        move |app, r| {
            if let Some(r) = r {
                if app.pages.create.state.borrow_mut().previewed(generation, r) {
                    render(app);
                }
            }
        },
    );
}

/// The page was opened.
pub fn shown(app: &App) {
    preview(app);
    render(app);
}

/// Ctrl+Return or Create image: write the image (a new file).
pub fn start(app: &App) {
    let Some(o) = app.pages.create.state.borrow_mut().start(&hms()) else {
        render(app);
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.create.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    kit_b::run_job(
        app,
        "create image",
        move |ev| b.create_run(&o, &stop, ev),
        |app, v| {
            {
                let mut st = app.pages.create.state.borrow_mut();
                let t = hms();
                for e in v {
                    st.event(&t, e);
                }
            }
            render(app);
        },
        |app, r| {
            app.pages.create.stop.borrow_mut().take();
            app.pages.create.state.borrow_mut().finish(&hms(), r);
            render(app);
        },
    );
    render(app);
}

/// Ctrl+. or Stop: ask first.
pub fn ask_stop(app: &App) {
    if app.pages.create.state.borrow().phase != Phase::Working {
        return;
    }
    super::ask(
        app,
        ASK_STOP,
        "Stop writing the image?",
        "The unfinished image is removed; the folder is not changed.",
        "Stop",
        false,
    );
}

fn stop(app: &App) {
    if app.pages.create.state.borrow_mut().stop() {
        if let Some(s) = app.pages.create.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

/// The image just made goes to the Burn page.
fn burn_it(app: &App) {
    let made = app.pages.create.state.borrow().made.clone();
    if let Some(m) = made {
        super::burn::set_source(app, m, false);
        kit_b::go(app, "burn");
    }
}

/// F5: check the output name and the layout again.
pub fn refresh(app: &App) {
    change(app, |st| {
        if !st.busy() {
            st.taken = st.output().is_some_and(|o| o.exists());
            st.changed();
        }
    });
}

/// A dialog of this page (id 80 to 89) was confirmed.
pub fn answer(app: &App, id: u32) {
    if id == ASK_STOP {
        stop(app);
    }
}

fn path(p: &Option<PathBuf>) -> slint::SharedString {
    ss(p.as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default())
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<CreateState>();
    let st = app.pages.create.state.borrow();
    let busy = st.busy();
    s.set_folder(path(&st.folder));
    s.set_save_in(path(&st.save_in));
    if s.get_name().as_str() != st.name {
        s.set_name(ss(&st.name));
    }
    s.set_format(i32::from(st.cue));
    s.set_output(path(&st.output()));
    s.set_taken(st.taken);
    if s.get_volid().as_str() != st.volid {
        s.set_volid(ss(&st.volid));
    }
    s.set_joliet(st.joliet);
    s.set_rock_ridge(st.rock_ridge);
    s.set_level(i32::from(st.level) - 1);
    s.set_udf(st.udf as i32);
    s.set_bridge(st.bridge);
    s.set_bios(path(&st.bios));
    s.set_efi(path(&st.efi));
    s.set_hybrid(st.hybrid as i32);
    if s.get_date().as_str() != st.date {
        s.set_date(ss(&st.date));
    }
    s.set_options_enabled(!busy);
    let (p, pt) = st.preview_text();
    s.set_preview(ss(p));
    s.set_preview_tone(tone(pt));
    s.set_previewing(st.previewing());
    let b = st.blocker();
    s.set_can_start(b.is_none());
    s.set_start_hint(ss(b.unwrap_or_default()));
    s.set_phase(match st.phase {
        Phase::Idle => PagePhase::Idle,
        Phase::Working => PagePhase::Working,
        Phase::Stopping => PagePhase::Stopping,
        Phase::Done => PagePhase::Done,
        Phase::Stopped => PagePhase::Problems,
        Phase::Failed => PagePhase::Failed,
    });
    s.set_busy(busy);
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
    s.set_events(log_lines(&st.log));
    s.set_made(path(&st.made));
}
