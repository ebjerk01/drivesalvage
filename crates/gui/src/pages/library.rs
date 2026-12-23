// SPDX-License-Identifier: GPL-3.0-or-later
//! Disc library glue: [`crate::library::Library`] to `LibraryState`; the
//! library read, the batch, the reports, the library check and the
//! background service's status on worker threads.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drivesalvage_appcore::library::DriveCard;
use drivesalvage_appcore::Update;
use jiff::Timestamp;
use slint::{ComponentHandle, ModelRc, VecModel};

use super::{background, list_row, open_path, rows_in, ss, stats, tone, window};
use crate::app::{update_model, App};
use crate::backup::{Notice, Tone};
use crate::library::{card_look, outcome_look, Library, Phase, DUPLICATES};
use crate::ui::{AppWindow, CardView, DriveChoice, LibraryState, ListRow, PagePhase};

/// The page's dialog: stop the batch?
pub const ASK_STOP: u32 = 2;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Library>,
    entries: Rc<VecModel<ListRow>>,
    queue: Rc<VecModel<ListRow>>,
    reports: Rc<VecModel<ListRow>>,
    entries_win: Cell<(usize, usize)>,
    queue_win: Cell<(usize, usize)>,
    reports_win: Cell<(usize, usize)>,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    check_stop: RefCell<Option<Arc<AtomicBool>>>,
    drives_loaded: Cell<bool>,
}

fn now() -> Timestamp {
    Timestamp::now()
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    {
        let s = app.settings.borrow();
        *app.pages.library.state.borrow_mut() = Library::new(s.archive_library.clone());
    }
    let s = ui.global::<LibraryState>();
    s.set_entries(ModelRc::from(app.pages.library.entries.clone()));
    s.set_queue(ModelRc::from(app.pages.library.queue.clone()));
    s.set_reports(ModelRc::from(app.pages.library.reports.clone()));
    let on = |f: fn(&App)| {
        let w = Rc::downgrade(app);
        move || {
            if let Some(app) = w.upgrade() {
                f(&app)
            }
        }
    };
    s.on_choose_folder(on(|app| {
        app.pick_folder("Choose the disc library folder", |app, p| {
            set_folder(app, p)
        })
    }));
    s.on_reload(on(load));
    let w = Rc::downgrade(app);
    s.on_toggle_drive(move |i, v| {
        if let Some(app) = w.upgrade() {
            app.pages
                .library
                .state
                .borrow_mut()
                .toggle_drive(i.max(0) as usize, v);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_preset(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().preset = i.max(0) as usize;
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_duplicate(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().duplicate =
                (i.max(0) as usize).min(DUPLICATES.len() - 1);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_refuse(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().refuse_protected = v;
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_max_discs(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().max_discs = v.clamp(0, 999) as u32;
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_max_failures(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().max_failures = v.clamp(1, 20) as u32;
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_name(move |t| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().name = t.chars().take(100).collect();
        }
    });
    s.on_start(on(start));
    s.on_stop(on(ask_stop));
    let w = Rc::downgrade(app);
    s.on_set_search(move |t| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().set_query(&t);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_entries_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.library.entries_win.set(window(f, c));
            render_lists(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_select_entry(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages
                .library
                .state
                .borrow_mut()
                .select(i.max(0) as usize);
            render(&app);
        }
    });
    s.on_open_entry(on(|app| {
        let f = app.pages.library.state.borrow().entry_folder();
        if let Some(f) = f {
            open_path(app, &f);
        }
    }));
    let w = Rc::downgrade(app);
    s.on_queue_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.library.queue_win.set(window(f, c));
            render_lists(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_reports_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.library.reports_win.set(window(f, c));
            render_lists(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_select_report(move |i| {
        if let Some(app) = w.upgrade() {
            read_report(&app, i.max(0) as usize);
        }
    });
    s.on_open_report(on(|app| {
        let st = app.pages.library.state.borrow();
        let p = st.report_current().and_then(|i| {
            let id = &st.reports().get(i)?.0;
            Some(drivesalvage_appcore::library::report_html(
                st.root.as_ref()?,
                id,
            ))
        });
        drop(st);
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    let w = Rc::downgrade(app);
    s.on_set_only_due(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().choice.only_due = v;
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_repair(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().choice.repair_copies = v;
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_create_ecc(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().choice.create_ecc = v;
        }
    });
    s.on_start_check(on(start_check));
    s.on_stop_check(on(|app| {
        if app.pages.library.state.borrow_mut().stop_check() {
            if let Some(s) = app.pages.library.check_stop.borrow().as_ref() {
                s.store(true, Ordering::Relaxed);
            }
        }
        render(app);
    }));
    render(app);
}

/// The library folder (also kept in the settings).
pub fn set_folder(app: &App, p: PathBuf) {
    if !app.pages.library.state.borrow_mut().set_root(p.clone()) {
        return;
    }
    app.settings.borrow_mut().archive_library = Some(p);
    app.save_settings();
    load(app);
}

/// The page was opened, or F5: the drives, the service and the library.
pub fn shown(app: &App) {
    if !app.pages.library.drives_loaded.replace(true) {
        drives(app);
    }
    load(app);
}

fn drives(app: &App) {
    let b = app.backend.clone();
    background(
        app,
        "library drives",
        move || b.devices(),
        |app, list| {
            app.pages.library.state.borrow_mut().set_drives(list);
            render(app);
        },
    );
}

/// Read the library (catalogue, checks, reports, presets) and the
/// service's status again.
pub fn load(app: &App) {
    service(app);
    let Some(root) = app.pages.library.state.borrow_mut().reload() else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    let r = root.clone();
    background(
        app,
        "library",
        move || b.library_open(&r),
        move |app, d| {
            app.pages.library.state.borrow_mut().set_data(&root, d);
            render(app);
        },
    );
    render(app);
}

/// Every two seconds while the page is shown: the service's status.
pub fn tick(app: &App) {
    if !app.pages.library.state.borrow().busy() {
        service(app);
    }
}

/// The background service's status (polled while the page is shown).
pub fn service(app: &App) {
    let b = app.backend.clone();
    background(
        app,
        "service status",
        move || b.service_status(),
        |app, s| {
            app.pages.library.state.borrow_mut().service = s.and_then(Result::ok);
            render(app);
        },
    );
}

fn read_report(app: &App, i: usize) {
    let (id, root) = {
        let mut st = app.pages.library.state.borrow_mut();
        let Some(id) = st.select_report(i) else {
            return;
        };
        let Some(root) = st.root.clone() else {
            return;
        };
        (id, root)
    };
    let b = app.backend.clone();
    let rid = id.clone();
    background(
        app,
        "batch report",
        move || b.library_report(&root, &rid),
        move |app, r| {
            app.pages.library.state.borrow_mut().set_report(&id, r);
            render(app);
        },
    );
    render(app);
}

/// Ctrl+Return or Start batch.
pub fn start(app: &App) {
    let Some(o) = app.pages.library.state.borrow_mut().start() else {
        render(app);
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.library.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    let mail = app.mail.clone();
    let spawned = std::thread::Builder::new()
        .name("library batch".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                b.library_batch(&o, &stop, &mut |d, e| {
                    let e = e.clone();
                    mail.post(move |app| {
                        let fx = app.pages.library.state.borrow_mut().event(d, &e);
                        if let Some(text) = fx.toast {
                            app.toast(&Notice {
                                text,
                                tone: Tone::Warn,
                            });
                        }
                        if fx.reload {
                            load(app);
                        }
                        render(app);
                    });
                })
            }))
            .unwrap_or_else(|_| Err("The batch stopped on an internal error".into()));
            mail.post(move |app| {
                app.pages.library.stop.borrow_mut().take();
                app.pages.library.state.borrow_mut().finish(r);
                load(app);
            });
        });
    if let Err(e) = spawned {
        app.pages
            .library
            .state
            .borrow_mut()
            .finish(Err(format!("Cannot start the batch: {e}")));
    }
    render(app);
}

/// Ctrl+. or Stop batch: ask first.
pub fn ask_stop(app: &App) {
    if app.pages.library.state.borrow().phase != Phase::Running {
        return;
    }
    super::ask(
        app,
        ASK_STOP,
        "Stop the batch?",
        "Each drive stops after its current step. Finished discs stay in the library; a disc being read is kept as interrupted and goes on at its next pass.",
        "Stop batch",
        true,
    );
}

/// The answer to [`ask_stop`].
pub fn stop(app: &App) {
    if app.pages.library.state.borrow_mut().stop() {
        if let Some(s) = app.pages.library.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

fn start_check(app: &App) {
    let (root, choice) = {
        let mut st = app.pages.library.state.borrow_mut();
        let Some(r) = st.start_check() else {
            return;
        };
        (r, st.choice)
    };
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.library.check_stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    let mail = app.mail.clone();
    let spawned = std::thread::Builder::new()
        .name("library check".into())
        .spawn(move || {
            let mut last = std::time::Instant::now() - std::time::Duration::from_secs(1);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                b.library_check(&root, choice, &stop, &mut |u| {
                    if let Update::Fraction(f, s) = u {
                        if last.elapsed() < std::time::Duration::from_millis(100) {
                            return;
                        }
                        last = std::time::Instant::now();
                        mail.post(move |app| {
                            app.pages.library.state.borrow_mut().check_progress(f, &s);
                            render(app);
                        });
                    }
                })
            }))
            .unwrap_or_else(|_| Err("The check stopped on an internal error".into()));
            mail.post(move |app| {
                app.pages.library.check_stop.borrow_mut().take();
                app.pages.library.state.borrow_mut().finish_check(r);
                load(app);
            });
        });
    if let Err(e) = spawned {
        app.pages
            .library
            .state
            .borrow_mut()
            .finish_check(Err(format!("Cannot start the check: {e}")));
    }
    render(app);
}

fn card(c: &DriveCard) -> CardView {
    let (t, active) = card_look(c.state);
    CardView {
        title: ss(c.title()),
        status: ss(c.status()),
        detail: ss(c.detail()),
        tone: tone(t),
        active,
        progress: c.fraction().map_or(-1.0, |f| f as f32),
        discs: ss(match c.discs {
            0 => String::new(),
            1 => "1 disc".into(),
            n => format!("{n} discs"),
        }),
    }
}

fn render_lists(app: &App) {
    let v = &app.pages.library;
    let st = v.state.borrow();
    let t = now();
    let rows = rows_in(v.entries_win.get(), st.shown(), |i| {
        let (title, sub, meta, tn, badge, bt) = st.row(i, t)?;
        Some(list_row(i, &title, &sub, &meta, tn, &badge, bt, false))
    });
    let q = st.queue();
    let queue = rows_in(v.queue_win.get(), q.len(), |i| {
        let r = q.get(i)?;
        let (tn, word) = outcome_look(r.outcome);
        Some(list_row(i, &r.title, &r.subtitle, "", tn, word, tn, false))
    });
    let reps = st.reports();
    let reports = rows_in(v.reports_win.get(), reps.len(), |i| {
        let r = reps.get(i)?;
        Some(list_row(
            i,
            &r.1,
            &r.2,
            "",
            Tone::Neutral,
            "",
            Tone::Neutral,
            false,
        ))
    });
    drop(st);
    update_model(&v.entries, rows);
    update_model(&v.queue, queue);
    update_model(&v.reports, reports);
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<LibraryState>();
    let st = app.pages.library.state.borrow();
    let t = now();
    s.set_folder(ss(st
        .root
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    s.set_loading(st.loading);
    s.set_error(ss(st.error.clone().unwrap_or_default()));
    s.set_summary(ss(match (&st.root, &st.data) {
        (None, _) => {
            "Choose the folder the library lives in (a new, empty folder starts a new library)."
                .to_owned()
        }
        (Some(_), None) if st.loading => "Reading the library…".to_owned(),
        (Some(_), None) => String::new(),
        (Some(_), Some(_)) => st.check_summary(t).text(),
    }));
    s.set_service(ss(st.service_text().unwrap_or_default()));
    // Settings.
    s.set_drives(ModelRc::new(VecModel::from(
        st.drives
            .iter()
            .zip(&st.use_drive)
            .map(|(d, on)| DriveChoice {
                title: ss(format!("{} · {}", d.node.display(), d.title())),
                on: *on,
            })
            .collect::<Vec<_>>(),
    )));
    let mut presets = vec![ss("App settings")];
    presets.extend(st.presets().iter().map(|p| ss(&p.name)));
    s.set_presets(ModelRc::new(VecModel::from(presets)));
    s.set_preset(st.preset as i32);
    s.set_preset_text(ss(st.preset_text()));
    s.set_duplicate(st.duplicate as i32);
    s.set_refuse_protected(st.refuse_protected);
    s.set_max_discs(st.max_discs as i32);
    s.set_max_failures(st.max_failures as i32);
    if s.get_name().as_str() != st.name {
        s.set_name(ss(&st.name));
    }
    s.set_options_enabled(!st.busy());
    let blocker = st.blocker();
    s.set_can_start(blocker.is_none());
    s.set_start_hint(ss(blocker.unwrap_or_default()));
    // The batch.
    s.set_phase(match st.phase {
        Phase::Idle => PagePhase::Idle,
        Phase::Running => PagePhase::Working,
        Phase::Stopping => PagePhase::Stopping,
        Phase::Done => PagePhase::Done,
        Phase::Problems => PagePhase::Problems,
        Phase::Failed => PagePhase::Failed,
    });
    s.set_busy(st.busy());
    let (w, wt) = st.word();
    s.set_word(ss(w));
    s.set_word_tone(tone(wt));
    let (h, ht) = st.headline();
    s.set_headline(ss(h));
    s.set_headline_tone(tone(ht));
    let cards: Vec<CardView> = match (&st.view, &st.service) {
        (Some(v), _) => v.cards.iter().map(card).collect(),
        (None, Some(svc)) if svc.batch.is_some() => svc.cards.iter().map(card).collect(),
        _ => Vec::new(),
    };
    s.set_cards(ModelRc::new(VecModel::from(cards)));
    s.set_queue_total(st.queue().len() as i32);
    // The catalogue.
    s.set_entry_total(st.shown() as i32);
    s.set_entry_current(st.current().map_or(-1, |i| i as i32));
    s.set_entries_note(ss(match (&st.root, &st.data) {
        (None, _) => "Choose the library folder first.",
        (Some(_), None) if st.loading => "Reading the catalogue…",
        (Some(_), None) => "The catalogue could not be read (above).",
        (Some(_), Some(d)) if d.entries.is_empty() => "No disc archived yet: start a batch.",
        _ => "No disc matches the search.",
    }));
    let (props, check, ct) = st.details(t);
    s.set_has_entry(st.entry().is_some());
    s.set_entry_title(ss(st
        .entry()
        .map(|e| {
            e.record
                .title
                .clone()
                .unwrap_or_else(|| e.record.label.clone())
        })
        .unwrap_or_default()));
    s.set_entry_props(stats(
        props
            .into_iter()
            .map(|(a, b)| (a, b, Tone::Neutral))
            .collect(),
    ));
    s.set_entry_check(ss(check));
    s.set_entry_check_tone(tone(ct));
    // The reports.
    s.set_report_total(st.reports().len() as i32);
    s.set_report_current(st.report_current().map_or(-1, |i| i as i32));
    match &st.report {
        Some(Ok(r)) => {
            s.set_has_report(true);
            s.set_report_note(ss(""));
            s.set_report_title(ss(&r.title));
            s.set_report_headline(ss(&r.headline));
            s.set_report_props(stats(
                r.properties
                    .iter()
                    .map(|(a, b)| (a.clone(), b.clone(), Tone::Neutral))
                    .collect(),
            ));
            s.set_report_drives(ModelRc::new(VecModel::from(
                r.drives
                    .iter()
                    .enumerate()
                    .map(|(i, (a, b, bad))| {
                        let t = if *bad { Tone::Bad } else { Tone::Neutral };
                        list_row(i, a, &b.replace('\n', " · "), "", t, "", t, false)
                    })
                    .collect::<Vec<_>>(),
            )));
            s.set_report_discs(ModelRc::new(VecModel::from(
                r.discs
                    .iter()
                    .enumerate()
                    .map(|(i, d)| {
                        let (t, word) = outcome_look(d.outcome);
                        list_row(i, &d.title, &d.subtitle, "", t, word, t, false)
                    })
                    .collect::<Vec<_>>(),
            )));
        }
        other => {
            s.set_has_report(false);
            s.set_report_note(ss(match other {
                Some(Err(e)) => format!("The report could not be read: {e}"),
                _ if st.report_loading => "Reading the report…".into(),
                _ if !st.reports().is_empty() => "Select a batch to see its report.".into(),
                _ => String::new(),
            }));
        }
    }
    // The library check.
    s.set_check_summary(ss(st.check_summary(t).text()));
    s.set_check_note(ss(st
        .data
        .as_ref()
        .and_then(|d| d.unfinished.clone())
        .unwrap_or_default()));
    s.set_only_due(st.choice.only_due);
    s.set_repair_copies(st.choice.repair_copies);
    s.set_create_ecc(st.choice.create_ecc);
    s.set_checking(st.checking);
    s.set_check_fraction(st.check_fraction.map_or(-1.0, |f| f as f32));
    s.set_check_step(ss(&st.check_step));
    match &st.check_result {
        Some(Ok((ok, verdict, details))) => {
            s.set_check_verdict(ss(verdict));
            s.set_check_tone(tone(if *ok { Tone::Good } else { Tone::Warn }));
            s.set_check_details(ss(details));
        }
        Some(Err(e)) => {
            s.set_check_verdict(ss(format!("The check did not finish: {e}")));
            s.set_check_tone(tone(Tone::Bad));
            s.set_check_details(ss(""));
        }
        None => {
            s.set_check_verdict(ss(""));
            s.set_check_details(ss(""));
        }
    }
    drop(st);
    render_lists(app);
}
