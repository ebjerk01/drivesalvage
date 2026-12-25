// SPDX-License-Identifier: GPL-3.0-or-later
//! Burn glue: [`crate::burn::Burn`] to `BurnState`; the target list and the
//! dry run on worker threads, the confirmed write as a job.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use slint::ComponentHandle;

use super::kit_b::{self, checks, choose, hms, log_lines, strings, Pick};
use super::{background, ss, tone};
use crate::app::{App, DialogAction};
use crate::backup::Tone;
use crate::burn::{Burn, Offset, Phase, SPEEDS};
use crate::ui::{AppWindow, BurnState, PagePhase};

/// The page's dialogs use ids 40 to 49 ([`answer`]).
pub const ASK_STOP: u32 = 40;
/// Write (after the typed identity)?
pub const ASK_WRITE: u32 = 41;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Burn>,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    loading: Cell<bool>,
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

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<BurnState>();
    s.set_speeds(strings(SPEEDS.iter().map(|(l, _)| (*l).to_owned())));
    s.on_set_kind(with_i(app, |app, i| {
        let again = app.pages.burn.state.borrow_mut().set_usb(i == 1);
        if again {
            load(app);
        }
        render(app);
    }));
    s.on_select_target(with_i(app, |app, i| {
        app.pages
            .burn
            .state
            .borrow_mut()
            .select_target(i.max(0) as usize);
        render(app);
    }));
    s.on_refresh(with(app, load));
    s.on_choose_image(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Image to write (ISO, CUE/BIN, CloneCD)",
            None,
            |app, p| set_source(app, p[0].clone(), false),
        )
    }));
    s.on_choose_folder(with(app, |app| {
        choose(app, Pick::Folder, "Folder to burn", None, |app, p| {
            set_source(app, p[0].clone(), true)
        })
    }));
    let w = Rc::downgrade(app);
    s.on_set_flag(move |name, v| {
        if let Some(app) = w.upgrade() {
            app.pages.burn.state.borrow_mut().set_flag(&name, v);
            render(&app);
        }
    });
    s.on_set_speed(with_i(app, |app, i| {
        app.pages
            .burn
            .state
            .borrow_mut()
            .set_speed(i.max(0) as usize);
        render(app);
    }));
    s.on_set_offset(with_i(app, |app, i| {
        let o = match i {
            1 => Offset::Database,
            2 => Offset::Manual,
            _ => Offset::None,
        };
        app.pages.burn.state.borrow_mut().set_offset(o);
        render(app);
    }));
    s.on_set_offset_samples(with_i(app, |app, n| {
        app.pages.burn.state.borrow_mut().set_offset_samples(n);
        render(app);
    }));
    s.on_check(with(app, check));
    let w = Rc::downgrade(app);
    s.on_set_typed(move |t| {
        if let Some(app) = w.upgrade() {
            app.pages.burn.state.borrow_mut().set_typed(&t);
            render(&app);
        }
    });
    s.on_write(with(app, ask_write));
    s.on_stop(with(app, ask_stop));
    // Straight to the Opt-in tab, where Writing is.
    s.on_open_settings(with(app, |app| {
        kit_b::go(app, "settings");
        app.with_ui(|ui| ui.global::<crate::ui::SettingsState>().set_tab(3));
    }));
    render(app);
}

/// The page was opened: list the drives (or sticks) once.
pub fn shown(app: &App) {
    if !app.pages.burn.state.borrow().loaded {
        load(app);
    }
    render(app);
}

/// List the targets again (sysfs only, nothing is opened).
pub fn load(app: &App) {
    if app.pages.burn.loading.replace(true) {
        return;
    }
    let usb = {
        let mut st = app.pages.burn.state.borrow_mut();
        st.loading = true;
        st.usb
    };
    let b = app.backend.clone();
    background(
        app,
        "burn targets",
        move || (usb, b.burn_targets(usb)),
        |app, (usb, list)| {
            app.pages.burn.loading.set(false);
            let again = {
                let mut st = app.pages.burn.state.borrow_mut();
                st.set_targets(usb, list);
                st.usb != usb
            };
            if again {
                load(app);
            }
            render(app);
        },
    );
    render(app);
}

/// The image or folder to write (tests and other pages call this).
pub fn set_source(app: &App, p: std::path::PathBuf, dir: bool) {
    app.pages.burn.state.borrow_mut().set_source(p, dir);
    render(app);
}

/// Ctrl+Return or Dry run: ask the drive (read-only); nothing is written.
pub fn check(app: &App) {
    let Some(r) = app.pages.burn.state.borrow_mut().start_check() else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    let r2 = r.clone();
    background(
        app,
        "burn dry run",
        move || b.burn_dry_run(&r2),
        move |app, p| {
            app.pages.burn.state.borrow_mut().checked(r, p);
            render(app);
        },
    );
    render(app);
}

/// Ctrl+Return: the dry run (the write needs its button and a question).
pub fn start(app: &App) {
    check(app);
}

/// Write…: one more question first.
pub fn ask_write(app: &App) {
    sync_allowed(app);
    let q = {
        let st = app.pages.burn.state.borrow();
        if st.write_blocker().is_some() {
            None
        } else {
            st.question()
        }
    };
    let Some((title, body, confirm)) = q else {
        render(app);
        return;
    };
    app.show_dialog(
        DialogAction::Page(ASK_WRITE),
        &title,
        &body,
        Tone::Warn,
        &confirm,
        "Cancel",
        true,
    );
}

fn write(app: &App) {
    sync_allowed(app);
    let allowed = app.settings.borrow().allow_writing;
    let Some((r, id, typed)) = app.pages.burn.state.borrow_mut().start_write(&hms()) else {
        render(app);
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.burn.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    let name = if matches!(r, drivesalvage_appcore::burn::Request::Usb { .. }) {
        "write image"
    } else {
        "burn"
    };
    kit_b::run_job(
        app,
        name,
        move |ev| b.burn_write(&r, &id, &typed, allowed, &stop, ev),
        |app, v| {
            {
                let mut st = app.pages.burn.state.borrow_mut();
                let t = hms();
                for e in v {
                    st.event(&t, e);
                }
            }
            render(app);
        },
        |app, r| {
            app.pages.burn.stop.borrow_mut().take();
            app.pages.burn.state.borrow_mut().finish(&hms(), r);
            render(app);
        },
    );
    render(app);
}

/// Ctrl+. or Stop: ask first.
pub fn ask_stop(app: &App) {
    if app.pages.burn.state.borrow().phase != Phase::Working {
        return;
    }
    let usb = matches!(
        app.pages.burn.state.borrow().request(),
        Some(drivesalvage_appcore::burn::Request::Usb { .. })
    );
    super::ask(
        app,
        ASK_STOP,
        if usb {
            "Stop writing the stick?"
        } else {
            "Stop the burn?"
        },
        if usb {
            "The stick keeps what was written so far: it will not work until it is written again."
        } else {
            "The burn stops between writes. A stopped burn can leave the disc unusable (a rewritable disc can be erased and written again)."
        },
        "Stop writing",
        true,
    );
}

fn stop(app: &App) {
    if app.pages.burn.state.borrow_mut().stop() {
        if let Some(s) = app.pages.burn.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

/// F5: list the drives again.
pub fn refresh(app: &App) {
    load(app);
}

/// A dialog of this page (id 40 to 49) was confirmed.
pub fn answer(app: &App, id: u32) {
    match id {
        ASK_STOP => stop(app),
        ASK_WRITE => write(app),
        _ => {}
    }
}

/// The Writing setting (Settings can change it at any time).
fn sync_allowed(app: &App) {
    let a = app.settings.borrow().allow_writing;
    app.pages.burn.state.borrow_mut().allowed = a;
}

pub fn render(app: &App) {
    sync_allowed(app);
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<BurnState>();
    let st = app.pages.burn.state.borrow();
    let busy = st.busy();
    s.set_kind(i32::from(st.usb));
    s.set_targets(strings(st.targets.iter().map(|t| t.title.clone())));
    s.set_target(if st.targets.is_empty() {
        -1
    } else {
        st.target as i32
    });
    s.set_loading(st.loading);
    s.set_targets_note(ss(match (st.loading, st.targets.is_empty(), st.usb) {
        (true, _, _) => "Looking for drives…",
        (false, true, false) => "No optical drive found",
        (false, true, true) => "No USB stick or memory card found (system disks are never listed)",
        _ => "",
    }));
    s.set_source(ss(st
        .source
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    s.set_source_dir(st.source_dir);
    s.set_options_enabled(st.editable());
    s.set_simulate(st.simulate);
    s.set_erase(st.erase);
    s.set_multisession(st.multisession);
    s.set_verify(st.verify);
    s.set_unmount(st.unmount);
    s.set_speed(st.speed as i32);
    s.set_offset(match st.offset {
        Offset::None => 0,
        Offset::Database => 1,
        Offset::Manual => 2,
    });
    s.set_offset_samples(st.offset_samples);
    s.set_offset_note(ss(st.offset_note()));
    // The dry run.
    s.set_checking(st.checking);
    let cb = st.check_blocker();
    s.set_can_check(cb.is_none());
    s.set_check_hint(ss(cb.unwrap_or_default()));
    let (pt, ptone) = st.plan_title();
    s.set_plan_title(ss(pt));
    s.set_plan_tone(tone(ptone));
    s.set_plan_target(ss(st.plan_target()));
    s.set_plan_rows(checks(st.plan_rows()));
    s.set_has_plan(st.plan.is_some());
    s.set_identity(ss(st.identity().unwrap_or_default()));
    s.set_allowed(st.allowed);
    if s.get_typed().as_str() != st.typed {
        s.set_typed(ss(&st.typed));
    }
    let wb = st.write_blocker();
    s.set_can_write(wb.is_none());
    s.set_write_hint(ss(wb.unwrap_or_default()));
    s.set_write_label(ss(st.write_label()));
    s.set_write_danger(!matches!(
        st.request(),
        Some(drivesalvage_appcore::burn::Request::Disc { simulate: true, .. })
    ));
    let (dh, dt) = st.danger_row().unwrap_or_default();
    s.set_danger_head(ss(dh));
    s.set_danger_text(ss(dt));
    s.set_typed_match(match st.typed_matches() {
        None => 0,
        Some(true) => 1,
        Some(false) => 2,
    });
    // The job.
    s.set_phase(match st.phase {
        Phase::Idle => PagePhase::Idle,
        Phase::Working => PagePhase::Working,
        Phase::Stopping => PagePhase::Stopping,
        Phase::Done => PagePhase::Done,
        Phase::Problems | Phase::Stopped => PagePhase::Problems,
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
    s.set_has_result(st.result.is_some() || st.error.is_some());
}
