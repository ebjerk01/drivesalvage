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

use super::kit_b::MapPane;
use super::{background, list_row, open_path, rows_in, ss, stats, tone, window};
use crate::app::{update_model, App};
use crate::backup::{Notice, Tone};
use crate::library::{card_look, outcome_look, Chore, Library, Phase, ServiceCtl, DUPLICATES};
use crate::ui::{AppWindow, CardView, DriveChoice, LibraryState, ListRow, PagePhase};

/// The page's dialog: stop the batch?
pub const ASK_STOP: u32 = 2;
/// Its other dialogs (120 to 129, [`answer`]): replace a preset?
pub const ASK_REPLACE_PRESET: u32 = 120;
/// Delete the chosen preset?
pub const ASK_DELETE_PRESET: u32 = 121;
/// Stop the background service's batch?
pub const ASK_SERVICE_STOP: u32 = 122;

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
    chore_stop: RefCell<Option<Arc<AtomicBool>>>,
    drives_loaded: Cell<bool>,
    map: MapPane,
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
    install_more(app, &s);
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

fn install_more(app: &Rc<App>, s: &LibraryState) {
    let on = |f: fn(&App)| {
        let w = Rc::downgrade(app);
        move || {
            if let Some(app) = w.upgrade() {
                f(&app)
            }
        }
    };
    let text = |f: fn(&mut Library, &str)| {
        let w = Rc::downgrade(app);
        move |t: slint::SharedString| {
            if let Some(app) = w.upgrade() {
                f(&mut app.pages.library.state.borrow_mut(), &t);
                render(&app);
            }
        }
    };
    s.set_map_cells(ModelRc::from(app.pages.library.map.cells.clone()));
    s.on_set_preset_name(text(|l, t| l.preset_name = t.chars().take(64).collect()));
    s.on_save_preset(on(ask_save_preset));
    s.on_delete_preset(on(ask_delete_preset));
    let w = Rc::downgrade(app);
    s.on_open_note(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.library.state.borrow_mut().open_note(v);
            render(&app);
        }
    });
    s.on_set_note_title(text(|l, t| l.note_title = t.chars().take(200).collect()));
    s.on_set_note_text(text(|l, t| l.note_text = t.chars().take(4000).collect()));
    s.on_save_note(on(save_note));
    s.on_export_html(on(|app| {
        app.pick_folder(
            "Choose a new or empty folder for the catalogue page",
            export_html,
        )
    }));
    s.on_open_export(on(|app| {
        let p = app.pages.library.state.borrow().exported.clone();
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    s.on_rebuild(on(|app| chore(app, Chore::Rebuild)));
    s.on_stop_rebuild(on(|app| {
        if app.pages.library.state.borrow_mut().stop_chore() {
            if let Some(s) = app.pages.library.chore_stop.borrow().as_ref() {
                s.store(true, Ordering::Relaxed);
            }
        }
        render(app);
    }));
    s.on_retry(on(start_retry));
    s.on_service_start(on(service_start));
    let w = Rc::downgrade(app);
    s.on_service_intake(move |paused| {
        if let Some(app) = w.upgrade() {
            service_ctl(&app, ServiceCtl::Intake(paused));
        }
    });
    s.on_service_stop(on(ask_service_stop));
    let w = Rc::downgrade(app);
    s.on_service_stop_drive(move |i| {
        if let Some(app) = w.upgrade() {
            let d = app.pages.library.state.borrow().service_drives();
            if let Some((p, _, _)) = d.get(i.max(0) as usize) {
                service_ctl(&app, ServiceCtl::StopDrive(p.clone()));
            }
        }
    });
    let w = Rc::downgrade(app);
    s.on_service_eject(move |i| {
        if let Some(app) = w.upgrade() {
            let d = app.pages.library.state.borrow().service_drives();
            if let Some((p, _, _)) = d.get(i.max(0) as usize) {
                service_ctl(&app, ServiceCtl::Eject(p.clone()));
            }
        }
    });
    let w = Rc::downgrade(app);
    s.on_map_geometry(move |c, r| {
        if let Some(app) = w.upgrade() {
            if app.pages.library.map.geometry(c, r) {
                render_map(&app);
            }
        }
    });
    let w = Rc::downgrade(app);
    s.on_map_describe(move |i| {
        w.upgrade()
            .map(|app| {
                let st = app.pages.library.state.borrow();
                app.pages.library.map.describe(st.map.as_ref(), i)
            })
            .unwrap_or_default()
    });
    let w = Rc::downgrade(app);
    s.on_map_zoom_in(move |i| {
        if let Some(app) = w.upgrade() {
            let z = {
                let st = app.pages.library.state.borrow();
                app.pages.library.map.zoom_in(st.map.as_ref(), i)
            };
            if z {
                render_map(&app);
            }
        }
    });
    s.on_map_zoom_out(on(|app| {
        let z = {
            let st = app.pages.library.state.borrow();
            app.pages.library.map.zoom_out(st.map.as_ref())
        };
        if z {
            render_map(app);
        }
    }));
    s.on_map_zoom_reset(on(|app| {
        if app.pages.library.map.zoom_reset() {
            render_map(app);
        }
    }));
}

/// Show the page's last message as a toast.
fn notice(app: &App) {
    let n = app.pages.library.state.borrow_mut().notice.take();
    if let Some((text, tone)) = n {
        app.toast(&Notice { text, tone });
    }
}

/// Save the settings as a preset; a name in use asks first.
pub fn ask_save_preset(app: &App) {
    let (exists, name) = {
        let st = app.pages.library.state.borrow();
        if st.preset_blocker().is_some() {
            drop(st);
            render(app);
            return;
        }
        (st.preset_exists(), st.preset_name.trim().to_owned())
    };
    if exists {
        super::ask(
            app,
            ASK_REPLACE_PRESET,
            &format!("Replace the preset “{name}”?"),
            "A preset of that name is in the library. Its settings are replaced by the ones on this page.",
            "Replace preset",
            crate::app::Ask::Careful,
        );
    } else {
        save_preset(app);
    }
}

fn save_preset(app: &App) {
    let Some((o, name, replace)) = app.pages.library.state.borrow_mut().start_save_preset() else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "library preset",
        move || b.library_save_preset(&o, &name, replace),
        |app, r| {
            app.pages.library.state.borrow_mut().preset_saved(r);
            notice(app);
            load(app);
        },
    );
    render(app);
}

/// Delete the chosen preset (asks first).
pub fn ask_delete_preset(app: &App) {
    let Some((_, name)) = app.pages.library.state.borrow().delete_preset_question() else {
        return;
    };
    super::ask(
        app,
        ASK_DELETE_PRESET,
        &format!("Delete the preset “{name}”?"),
        "The preset is removed from the library. Discs and batch reports made with it stay as they are.",
        "Delete preset",
        crate::app::Ask::Careful,
    );
}

fn delete_preset(app: &App) {
    let Some((root, name)) = app.pages.library.state.borrow_mut().start_delete_preset() else {
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "library preset",
        move || b.library_delete_preset(&root, &name),
        |app, r| {
            app.pages.library.state.borrow_mut().preset_deleted(r);
            notice(app);
            load(app);
        },
    );
    render(app);
}

/// Save the selected disc's title and notes.
pub fn save_note(app: &App) {
    let Some((root, id, title, notes)) = app.pages.library.state.borrow_mut().start_save_note()
    else {
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "library note",
        move || b.library_save_note(&root, &id, &title, &notes),
        |app, r| {
            app.pages.library.state.borrow_mut().note_saved(r);
            notice(app);
            render(app);
        },
    );
    render(app);
}

/// Write the HTML catalogue into `dir` (a new or empty folder).
pub fn export_html(app: &App, dir: PathBuf) {
    chore(app, Chore::Export(dir));
}

fn chore(app: &App, c: Chore) {
    let Some(root) = app.pages.library.state.borrow_mut().start_chore(c.clone()) else {
        render(app);
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.library.chore_stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    background(
        app,
        "library chore",
        move || match c {
            Chore::Export(dir) => b.library_export(&root, &dir),
            Chore::Rebuild => b.library_rebuild(&root, &stop),
        },
        |app, r| {
            app.pages.library.chore_stop.borrow_mut().take();
            let rebuilt = app.pages.library.state.borrow().chore == Some(Chore::Rebuild);
            app.pages.library.state.borrow_mut().chore_done(r);
            if rebuilt {
                load(app);
            }
            render(app);
        },
    );
    render(app);
}

/// The retry batch: only the discs that need another pass.
pub fn start_retry(app: &App) {
    let Some(o) = app.pages.library.state.borrow_mut().start_retry() else {
        render(app);
        return;
    };
    run_batch(app, o);
}

/// Hand the batch to the background service.
pub fn service_start(app: &App) {
    let Some(o) = app.pages.library.state.borrow_mut().start_in_service() else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "service start",
        move || b.service_start(&o),
        |app, r| {
            app.pages.library.state.borrow_mut().service_done(r);
            notice(app);
            service(app);
        },
    );
    render(app);
}

fn service_ctl(app: &App, c: ServiceCtl) {
    let Some(c) = app.pages.library.state.borrow_mut().service_ctl(c) else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "service control",
        move || b.service_control(&c),
        |app, r| {
            app.pages.library.state.borrow_mut().service_done(r);
            notice(app);
            service(app);
        },
    );
    render(app);
}

/// Stop the service's batch (asks first).
pub fn ask_service_stop(app: &App) {
    if !app
        .pages
        .library
        .state
        .borrow()
        .service
        .as_ref()
        .is_some_and(|s| s.batch.as_ref().is_some_and(|b| !b.stopping))
    {
        return;
    }
    super::ask(
        app,
        ASK_SERVICE_STOP,
        "Stop the service's batch?",
        "Each drive stops after its current step. Finished discs stay in the library; a disc being read is kept as interrupted and goes on at its next pass.",
        "Stop batch",
        crate::app::Ask::Careful,
    );
}

/// A dialog of this page (120 to 129) was confirmed.
pub fn answer(app: &App, id: u32) {
    match id {
        ASK_REPLACE_PRESET => save_preset(app),
        ASK_DELETE_PRESET => delete_preset(app),
        ASK_SERVICE_STOP => {
            let job = app
                .pages
                .library
                .state
                .borrow()
                .service
                .as_ref()
                .and_then(|s| s.batch.as_ref().map(|b| b.job.clone()));
            if let Some(job) = job {
                service_ctl(app, ServiceCtl::StopBatch(job));
            }
        }
        _ => {}
    }
}

fn render_map(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<LibraryState>();
    let st = app.pages.library.state.borrow();
    let out = app.pages.library.map.render(st.map.as_ref());
    s.set_has_map(out.is_some());
    if let Some(o) = out {
        s.set_map_reading(if st.busy() { o.reading } else { -1 });
        s.set_map_scale(o.scale);
        s.set_map_legend(o.legend);
        s.set_map_summary(o.summary);
        s.set_map_live(st.busy() && o.live);
    }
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

pub(crate) fn read_report(app: &App, i: usize) {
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
    run_batch(app, o);
}

pub(crate) fn run_batch(app: &App, o: drivesalvage_appcore::library::BatchOptions) {
    app.pages.library.map.reset();
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.library.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    let mail = app.mail.clone();
    let map_mail = app.mail.clone();
    let spawned = std::thread::Builder::new()
        .name("library batch".into())
        .spawn(move || {
            let mut map = move |e: crate::backend::pages_b::JobEvent| {
                map_mail.post(move |app| {
                    let reset = matches!(e, crate::backend::pages_b::JobEvent::MapReset(_));
                    app.pages.library.state.borrow_mut().map_event(e);
                    if reset {
                        app.pages.library.map.reset();
                    }
                    render_map(app);
                });
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                b.library_batch(&o, &stop, &mut map, &mut |d, e| {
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
                app.pages.library_x.show_report.set(true);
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
        crate::app::Ask::Careful,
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
        let mut r = list_row(i, &title, &sub, &meta, tn, &badge, bt, false);
        r.thumb = super::library_x::row_thumb(app, st.entry_at(i));
        Some(r)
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
    s.set_headline_tone(tone(crate::status::line_tone(st.status(), ht)));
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
    // Presets, notes, export and rebuild, retry, the service.
    if s.get_preset_name().as_str() != st.preset_name {
        s.set_preset_name(ss(&st.preset_name));
    }
    let pb = st.preset_blocker();
    s.set_can_save_preset(pb.is_none() && !st.busy());
    s.set_save_preset_text(ss(if st.preset_exists() {
        "Replace preset…"
    } else {
        "Save as preset"
    }));
    s.set_can_delete_preset(st.delete_preset_question().is_some());
    s.set_note_open(st.note_open);
    if s.get_note_title().as_str() != st.note_title {
        s.set_note_title(ss(&st.note_title));
    }
    if s.get_note_text().as_str() != st.note_text {
        s.set_note_text(ss(&st.note_text));
    }
    s.set_note_busy(st.note_busy);
    s.set_entry_notes(ss(st
        .entry()
        .and_then(|e| e.record.notes.clone())
        .unwrap_or_default()));
    let cb = st.chore_blocker();
    s.set_can_chore(cb.is_none());
    s.set_chore_hint(ss(cb.unwrap_or_default()));
    s.set_chore_running(st.chore.is_some());
    s.set_chore_word(ss(match (&st.chore, st.chore_stopping) {
        (Some(Chore::Export(_)), _) => "Writing the catalogue page…",
        (Some(Chore::Rebuild), false) => "Rebuilding the catalogue from the disc folders…",
        (Some(Chore::Rebuild), true) => "Stopping the rebuild…",
        (None, _) => "",
    }));
    match &st.chore_result {
        Some((ok, t)) => {
            s.set_chore_result(ss(t));
            s.set_chore_tone(tone(if *ok { Tone::Good } else { Tone::Bad }));
        }
        None => s.set_chore_result(ss("")),
    }
    s.set_has_export(st.exported.is_some() && st.chore.is_none());
    let n = st.retry_count();
    let rb = st.retry_blocker();
    s.set_can_retry(rb.is_none());
    s.set_retry_text(ss(match n {
        0 => "Retry discs…".to_owned(),
        n => format!("Retry {}", crate::human::plural(n as u64, "disc", "discs")),
    }));
    s.set_retry_hint(ss(rb.unwrap_or_else(|| {
        "Put in discs from the “needs another pass” list: each is read again where it failed; other discs are ejected unread".into()
    })));
    let svc = st.service.as_ref();
    s.set_service_on(svc.is_some());
    s.set_service_busy(st.service_busy);
    s.set_service_paused(svc.is_some_and(|s| s.intake_paused));
    s.set_service_batch(svc.is_some_and(|s| s.batch.as_ref().is_some_and(|b| !b.stopping)));
    let sb = st.service_start_blocker();
    s.set_can_service_start(sb.is_none() && !st.service_busy);
    s.set_service_start_hint(ss(sb.unwrap_or_default()));
    s.set_service_drives(ModelRc::new(VecModel::from(
        st.service_drives()
            .into_iter()
            .enumerate()
            .map(|(i, (p, line, busy))| {
                let t = if busy { Tone::Accent } else { Tone::Neutral };
                list_row(
                    i,
                    &p.display().to_string(),
                    &line,
                    "",
                    t,
                    if busy { "IN BATCH" } else { "" },
                    t,
                    busy,
                )
            })
            .collect::<Vec<_>>(),
    )));
    drop(st);
    render_lists(app);
    render_map(app);
    super::library_x::render(app);
}
