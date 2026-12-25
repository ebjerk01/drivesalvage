// SPDX-License-Identifier: GPL-3.0-or-later
//! The app: connects the Slint window to the page state machines and the
//! backend worker. Everything here runs on the UI thread; the worker's
//! messages arrive through [`App::pump`] (scheduled with
//! `slint::invoke_from_event_loop`).
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell as StdCell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::backend::{self, Backend};
use crate::backup::{Backup, JobKind, Notice, Phase, Tone};
use crate::map::{Cell, SectorMap};
use crate::mapview::MapView;
use crate::runner::{Command, Msg, Worker};
use crate::settings::Settings;
use crate::tree::FileTree;
use crate::ui::{
    AppState, AppWindow, BackupState, CellState, DriveView, GalleryState, JobPhase, LegendItem,
    LogLine, NavItem, Stat, Theme, TreeRow,
};

/// One sidebar entry: id, title, section heading, live in this app.
pub const PAGES: &[(&str, &str, &str, bool)] = &[
    ("backup", "Disc backup", "BACKUP", true),
    ("audio", "Audio CD", "", true),
    ("library", "Disc library", "", true),
    ("fbackup", "File backup", "", true),
    ("rescue", "Disk rescue", "RESCUE", true),
    ("files", "Files", "", true),
    ("diagnose", "Diagnose", "", true),
    ("images", "Images", "IMAGES", true),
    ("salvage", "Salvage", "", true),
    ("archives", "Data tapes & archives", "", true),
    ("create", "Create image", "", true),
    ("burn", "Burn", "", true),
    ("ecc", "Error correction", "", true),
    ("vdrives", "Virtual drives", "", true),
    ("drives", "Drives", "SYSTEM", true),
    ("worklog", "Work log", "", true),
    ("tape", "Tape capture", "", true),
    ("settings", "Settings", "", true),
    ("about", "About", "", true),
];

/// How the app behaves (the real app, the screenshot harness, tests).
#[derive(Debug, Clone)]
pub struct Options {
    /// Probe the drives at start and every two seconds.
    pub probe: bool,
    /// Open the desktop's file chooser and file manager.
    pub desktop: bool,
    /// Show the component gallery in the sidebar.
    pub gallery: bool,
    /// Where settings are kept (`None`: not saved).
    pub settings: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            probe: true,
            desktop: true,
            gallery: false,
            settings: Some(crate::settings::path()),
        }
    }
}

/// What the open dialog's confirm button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DialogAction {
    Close,
    CancelJob,
    /// A question of another page (`crate::pages::dialog_answer`).
    Page(u32),
    /// "A job is still running": confirm shows its page.
    ShowPage(&'static str),
}

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Drain the worker's messages into the app on the UI thread.
pub fn pump() {
    if let Some(app) = APP.with(|a| a.borrow().clone()) {
        app.pump();
    }
}

pub struct App {
    ui: slint::Weak<AppWindow>,
    pub backup: RefCell<Backup>,
    map: RefCell<MapView>,
    pub(crate) files: RefCell<FileTree>,
    gallery: RefCell<(SectorMap, MapView, FileTree)>,
    worker: Worker,
    rx: Receiver<Msg>,
    pub(crate) settings: RefCell<Settings>,
    pub(crate) opts: Options,
    /// The engine, for the pages beyond Disc backup.
    pub backend: Arc<dyn Backend>,
    /// Work their worker threads post to the UI thread.
    pub mail: crate::pages::Mailbox,
    pub pages: crate::pages::Pages,
    cells: Rc<VecModel<CellState>>,
    gallery_cells: Rc<VecModel<CellState>>,
    file_rows: Rc<VecModel<TreeRow>>,
    gallery_rows: Rc<VecModel<TreeRow>>,
    file_window: StdCell<(usize, usize)>,
    gallery_window: StdCell<(usize, usize)>,
    rendered_map: StdCell<u64>,
    dialog: StdCell<Option<DialogAction>>,
    timer: slint::Timer,
    /// Eject after the job that is running (when it ends clean).
    eject_after: StdCell<bool>,
    /// The jobs that ran at the last look (`crate::pages::jobs::watch`).
    pub(crate) jobs_seen: RefCell<Vec<&'static str>>,
    /// The job-end notifications this app made (heading, text).
    pub notified: RefCell<Vec<(String, String)>>,
    /// Polls for a drive that stopped answering (drivesalvage::stall) and
    /// shows it as a toast while it lasts.
    stall_timer: slint::Timer,
    stall: RefCell<drivesalvage_appcore::stall::StallWatch>,
}

/// How a question is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// The confirm button has the focus.
    Plain,
    /// The safe answer has the focus; the confirm button is not red
    /// (stopping a job that keeps what it did, deleting a job's settings).
    Careful,
    /// The safe answer has the focus and the confirm button is red: the
    /// answer destroys data (overwrites a device, prunes snapshots).
    Destroys,
}

/// `true`: destroys data (the old `destructive` flag).
impl From<bool> for Ask {
    fn from(destructive: bool) -> Ask {
        if destructive {
            Ask::Destroys
        } else {
            Ask::Plain
        }
    }
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

pub fn ui_tone(t: Tone) -> crate::ui::Tone {
    match t {
        Tone::Neutral => crate::ui::Tone::Neutral,
        Tone::Accent => crate::ui::Tone::Accent,
        Tone::Good => crate::ui::Tone::Good,
        Tone::Warn => crate::ui::Tone::Warn,
        Tone::Bad => crate::ui::Tone::Bad,
        Tone::Unknown => crate::ui::Tone::Unknown,
    }
}

pub(crate) fn cell_state(c: Cell) -> CellState {
    match c {
        Cell::Good => CellState::Good,
        Cell::Recovered => CellState::Recovered,
        Cell::Untried => CellState::Untried,
        Cell::Pending => CellState::Pending,
        Cell::Bad => CellState::Bad,
        Cell::Gap => CellState::Gap,
    }
}

fn stats(v: Vec<(String, String, Tone)>) -> ModelRc<Stat> {
    ModelRc::new(VecModel::from(
        v.into_iter()
            .map(|(label, value, tone)| Stat {
                label: ss(label),
                value: ss(value),
                tone: ui_tone(tone),
            })
            .collect::<Vec<_>>(),
    ))
}

pub(crate) fn legend(map: &SectorMap) -> ModelRc<LegendItem> {
    ModelRc::new(VecModel::from(
        MapView::legend(map)
            .into_iter()
            .map(|(c, label, count)| LegendItem {
                state: cell_state(c),
                label: ss(label),
                count: ss(count),
            })
            .collect::<Vec<_>>(),
    ))
}

/// Replace a model's rows, touching only those that changed.
pub(crate) fn update_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    use slint::Model;
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (i, r) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&r) {
            model.set_row_data(i, r);
        }
    }
}

fn tree_rows(t: &FileTree, first: usize, count: usize) -> Vec<TreeRow> {
    t.window(first, count)
        .into_iter()
        .map(|r| TreeRow {
            index: r.index as i32,
            depth: r.depth.min(64) as i32,
            has_children: r.has_children,
            expanded: r.expanded,
            name: ss(r.name),
            status: ss(r.status),
            tone: ui_tone(r.tone),
            size: ss(r.size),
            detail: ss(r.detail),
            marked: false,
        })
        .collect()
}

impl App {
    /// Set up `ui` with `backend` and make it the app of this thread.
    pub fn install(ui: &AppWindow, backend: Arc<dyn Backend>, opts: Options) -> Rc<App> {
        let settings = opts
            .settings
            .as_deref()
            .map(Settings::load)
            .unwrap_or_default();
        let scheduled = Arc::new(AtomicBool::new(false));
        let notify = {
            let scheduled = scheduled.clone();
            move || {
                if !scheduled.swap(true, Ordering::AcqRel) {
                    let s = scheduled.clone();
                    if slint::invoke_from_event_loop(move || {
                        s.store(false, Ordering::Release);
                        pump();
                    })
                    .is_err()
                    {
                        scheduled.store(false, Ordering::Release);
                    }
                }
            }
        };
        let (worker, rx) = Worker::spawn(backend.clone(), notify);
        let backup = Backup::new(
            settings.backup_folder.clone(),
            settings.passes,
            settings.extract,
            settings.auto_eject,
        );
        let app = Rc::new(App {
            ui: ui.as_weak(),
            backup: RefCell::new(backup),
            map: RefCell::new(MapView::default()),
            files: RefCell::new(FileTree::default()),
            gallery: RefCell::new(gallery_map()),
            worker,
            rx,
            settings: RefCell::new(settings),
            opts,
            backend,
            mail: crate::pages::Mailbox::default(),
            pages: crate::pages::Pages::default(),
            cells: Rc::new(VecModel::default()),
            gallery_cells: Rc::new(VecModel::default()),
            file_rows: Rc::new(VecModel::default()),
            gallery_rows: Rc::new(VecModel::default()),
            file_window: StdCell::new((0, 0)),
            gallery_window: StdCell::new((0, 0)),
            rendered_map: StdCell::new(u64::MAX),
            dialog: StdCell::new(None),
            timer: slint::Timer::default(),
            eject_after: StdCell::new(false),
            jobs_seen: RefCell::new(Vec::new()),
            notified: RefCell::new(Vec::new()),
            stall_timer: slint::Timer::default(),
            stall: RefCell::new(drivesalvage_appcore::stall::StallWatch::new()),
        });
        APP.with(|a| *a.borrow_mut() = Some(app.clone()));
        app.setup(ui);
        crate::pages::install(&app, ui);
        // The window's close button asks first while a job runs.
        let weak = Rc::downgrade(&app);
        ui.window()
            .on_close_requested(move || match weak.upgrade() {
                Some(app) if !crate::pages::jobs::may_close(&app) => {
                    slint::CloseRequestResponse::KeepWindowShown
                }
                _ => slint::CloseRequestResponse::HideWindow,
            });
        if app.opts.probe {
            app.worker.send(Command::Probe(None));
            let weak = Rc::downgrade(&app);
            app.timer.start(
                slint::TimerMode::Repeated,
                Duration::from_secs(2),
                move || {
                    if let Some(app) = weak.upgrade() {
                        app.probe();
                    }
                },
            );
        }
        {
            let weak = Rc::downgrade(&app);
            app.stall_timer.start(
                slint::TimerMode::Repeated,
                Duration::from_secs(1),
                move || {
                    if let Some(app) = weak.upgrade() {
                        app.poll_stall();
                    }
                },
            );
        }
        app.render();
        app
    }

    /// "drive not answering for N s ..." while a watched command is
    /// stalled, as a toast with "Stop waiting" that stays while it lasts
    /// (`appcore::stall`). The window polls this
    /// every second.
    pub fn poll_stall(&self) {
        let view = self.stall.borrow_mut().poll();
        self.show_stall(&view);
    }

    /// Shows a stall view: a banner that stays in the status panel of the
    /// page whose job reads (or at the top of any other page), with "Stop
    /// waiting", until the stall ends.
    pub fn show_stall(&self, view: &drivesalvage_appcore::stall::StallView) {
        use drivesalvage_appcore::stall::{StallView, STOP_WAITING_HINT};
        match view {
            StallView::Show { text, stopping } => {
                let page = crate::pages::jobs::stall_page(self);
                self.with_ui(|ui| {
                    let s = ui.global::<AppState>();
                    s.set_stall_text(ss(text));
                    s.set_stall_page(ss(page));
                    s.set_stall_page_title(ss(crate::pages::jobs::title(page)));
                    s.set_stall_action(ss(view.action()));
                    s.set_stall_action_hint(ss(STOP_WAITING_HINT));
                    s.set_stall_action_enabled(!*stopping);
                    s.set_stall_shown(true);
                });
            }
            StallView::Hide => self.with_ui(|ui| {
                let s = ui.global::<AppState>();
                s.set_stall_shown(false);
                s.set_stall_action(SharedString::new());
            }),
            StallView::Idle => {}
        }
    }

    /// "Stop waiting" on the stall toast: every watched command of the
    /// app that is past its timeout stops being waited for.
    pub fn stop_waiting(&self) {
        if self.stall.borrow_mut().stop_waiting() {
            self.poll_stall();
        }
    }

    pub(crate) fn with_ui(&self, f: impl FnOnce(&AppWindow)) {
        if let Some(ui) = self.ui.upgrade() {
            f(&ui);
        }
    }

    /// Colour the window as Settings say: light, dark or as the desktop.
    pub fn apply_scheme(&self) {
        let scheme = self.settings.borrow().scheme;
        self.with_ui(|ui| {
            let light = ui.global::<AppState>().get_system_light();
            apply_palette(ui, crate::theme::palette(scheme, light));
        });
    }

    /// The window, while it exists.
    pub fn ui(&self) -> Option<AppWindow> {
        self.ui.upgrade()
    }

    fn setup(self: &Rc<Self>, ui: &AppWindow) {
        let (sans, mono) = crate::theme::pick_fonts();
        let theme = ui.global::<Theme>();
        theme.set_font_sans(ss(sans));
        theme.set_font_mono(ss(mono));
        theme.set_reduced_motion(self.settings.borrow().reduced_motion);
        apply_palette(
            ui,
            crate::theme::palette(
                self.settings.borrow().scheme,
                ui.global::<AppState>().get_system_light(),
            ),
        );

        let state = ui.global::<AppState>();
        let mut pages = Vec::new();
        for (id, title, section, live) in PAGES.iter() {
            pages.push(NavItem {
                id: ss(id),
                title: ss(title),
                section: ss(section),
                live: *live,
                shortcut: ss(crate::pages::jobs::key_hint(id)),
            });
        }
        state.set_key_pages(ModelRc::new(VecModel::from(
            crate::pages::jobs::KEY_PAGES
                .iter()
                .map(ss)
                .collect::<Vec<_>>(),
        )));
        state.set_menu_items(ModelRc::new(VecModel::from(
            crate::pages::jobs::MENU
                .iter()
                .map(|(_, t)| ss(t))
                .collect::<Vec<_>>(),
        )));
        if self.opts.gallery {
            pages.push(NavItem {
                id: ss("gallery"),
                title: ss("Component gallery"),
                section: ss("DESIGN"),
                live: true,
                shortcut: ss(""),
            });
        }
        state.set_pages(ModelRc::new(VecModel::from(pages)));
        state.set_version(ss(format!("drivesalvage {}", drivesalvage::version_line())));

        let weak = Rc::downgrade(self);
        let on = move |f: fn(&App)| {
            let w: Weak<App> = weak.clone();
            move || {
                if let Some(app) = w.upgrade() {
                    f(&app);
                }
            }
        };
        let w = Rc::downgrade(self);
        state.on_navigate(move |id| {
            if let Some(app) = w.upgrade() {
                app.with_ui(|ui| ui.global::<AppState>().set_page(id.clone()));
                crate::pages::shown(&app, &id);
            }
        });
        state.on_toast_dismissed(on(|app| {
            app.with_ui(|ui| ui.global::<AppState>().set_toast_shown(false))
        }));
        state.on_toast_action_clicked(on(|app| app.stop_waiting()));
        state.on_stall_action_clicked(on(|app| app.stop_waiting()));
        state.on_dialog_confirmed(on(|app| app.dialog_answer(true)));
        state.on_dialog_cancelled(on(|app| app.dialog_answer(false)));
        state.on_dialog_alt_chosen(on(|app| app.dialog_alt()));
        state.on_open_image(on(crate::pages::jobs::open_image));
        state.on_quit(on(crate::pages::jobs::quit));
        let w = Rc::downgrade(self);
        state.on_menu_chosen(move |i| {
            if let Some(app) = w.upgrade() {
                if let Some((id, _)) = crate::pages::jobs::MENU.get(i.max(0) as usize) {
                    crate::pages::jobs::menu(&app, id);
                }
            }
        });
        let w = Rc::downgrade(self);
        state.on_system_scheme_changed(move || {
            if let Some(app) = w.upgrade() {
                app.apply_scheme();
            }
        });
        let w = Rc::downgrade(self);
        state.on_set_reduced_motion(move |v| {
            if let Some(app) = w.upgrade() {
                app.with_ui(|ui| ui.global::<Theme>().set_reduced_motion(v));
                app.settings.borrow_mut().reduced_motion = v;
                app.save_settings();
            }
        });
        // The page shortcuts act on the page shown.
        state.on_start_job(on(|app| {
            if !crate::pages::start_job(app) {
                app.start(JobKind::New)
            }
        }));
        state.on_cancel_job(on(|app| {
            if !crate::pages::cancel_job(app) {
                app.ask_cancel()
            }
        }));
        state.on_refresh(on(|app| {
            if !crate::pages::refresh(app) {
                app.probe()
            }
        }));

        let b = ui.global::<BackupState>();
        b.set_map_cells(ModelRc::from(self.cells.clone()));
        b.set_file_rows(ModelRc::from(self.file_rows.clone()));
        let w = Rc::downgrade(self);
        b.on_select_drive(move |i| {
            if let Some(app) = w.upgrade() {
                if app.backup.borrow_mut().select(i.max(0) as usize) {
                    app.probe();
                }
                app.render();
            }
        });
        b.on_choose_folder(on(|app| app.choose_folder()));
        let w = Rc::downgrade(self);
        b.on_set_passes(move |v| {
            if let Some(app) = w.upgrade() {
                let v = v.clamp(1, 99) as u32;
                app.backup.borrow_mut().passes = v;
                app.settings.borrow_mut().passes = v;
                app.save_settings();
                app.render();
            }
        });
        let w = Rc::downgrade(self);
        b.on_set_extract(move |v| {
            if let Some(app) = w.upgrade() {
                app.backup.borrow_mut().extract = v;
                app.settings.borrow_mut().extract = v;
                app.save_settings();
                app.render();
            }
        });
        let w = Rc::downgrade(self);
        b.on_set_eject(move |v| {
            if let Some(app) = w.upgrade() {
                app.backup.borrow_mut().eject = v;
                app.settings.borrow_mut().auto_eject = v;
                app.save_settings();
                app.render();
            }
        });
        let w = Rc::downgrade(self);
        b.on_set_ecc(move |v| {
            if let Some(app) = w.upgrade() {
                app.settings.borrow_mut().ecc_after_backup = v;
                app.save_settings();
                app.render();
            }
        });
        b.on_start(on(|app| app.start(JobKind::New)));
        b.on_cancel(on(|app| app.ask_cancel()));
        b.on_retry(on(|app| app.start(JobKind::Retry)));
        b.on_reexport(on(|app| app.start(JobKind::Export)));
        b.on_open_project(on(|app| app.choose_project()));
        b.on_open_folder(on(|app| app.open_folder()));
        b.on_eject_disc(on(|app| app.eject()));
        b.on_new_backup(on(|app| {
            app.backup.borrow_mut().new_backup();
            app.render();
        }));
        let w = Rc::downgrade(self);
        b.on_map_geometry(move |c, r| {
            if let Some(app) = w.upgrade() {
                if app.map.borrow_mut().set_geometry(c, r) {
                    app.rendered_map.set(u64::MAX);
                    app.render();
                }
            }
        });
        // The map may have sized itself before the handler existed.
        b.set_map_epoch(1);
        let w = Rc::downgrade(self);
        b.on_map_describe(move |i| {
            w.upgrade()
                .and_then(|app| {
                    let b = app.backup.borrow();
                    let m = b.map.as_ref()?;
                    Some(ss(app.map.borrow().describe(m, i.max(0) as usize)))
                })
                .unwrap_or_default()
        });
        let w = Rc::downgrade(self);
        b.on_map_zoom_in(move |i| {
            if let Some(app) = w.upgrade() {
                let changed = app
                    .backup
                    .borrow()
                    .map
                    .as_ref()
                    .is_some_and(|m| app.map.borrow_mut().zoom_in(m, i.max(0) as usize));
                if changed {
                    app.rendered_map.set(u64::MAX);
                    app.render();
                }
            }
        });
        b.on_map_zoom_out(on(|app| {
            let changed = app
                .backup
                .borrow()
                .map
                .as_ref()
                .is_some_and(|m| app.map.borrow_mut().zoom_out(m));
            if changed {
                app.rendered_map.set(u64::MAX);
                app.render();
            }
        }));
        b.on_map_zoom_reset(on(|app| {
            if app.map.borrow_mut().reset() {
                app.rendered_map.set(u64::MAX);
                app.render();
            }
        }));
        let w = Rc::downgrade(self);
        b.on_files_window(move |f, c| {
            if let Some(app) = w.upgrade() {
                app.file_window
                    .set((f.max(0) as usize, c.clamp(0, 500) as usize));
                app.render_files();
            }
        });
        let w = Rc::downgrade(self);
        b.on_files_toggle(move |i| {
            if let Some(app) = w.upgrade() {
                if app.files.borrow_mut().toggle(i.max(0) as usize) {
                    app.render_files();
                }
            }
        });
        // files-activate: crate::pages::backup_x (a folder opens, a file opens).

        self.setup_gallery(ui);
    }

    fn setup_gallery(self: &Rc<Self>, ui: &AppWindow) {
        let g = ui.global::<GalleryState>();
        g.set_map_cells(ModelRc::from(self.gallery_cells.clone()));
        g.set_rows(ModelRc::from(self.gallery_rows.clone()));
        {
            let gal = self.gallery.borrow();
            g.set_map_legend(legend(&gal.0));
            g.set_map_summary(ss(gal.0.summary()));
            g.set_total(gal.2.len() as i32);
        }
        g.set_stats(stats(vec![
            ("READ".into(), "46.2%".into(), Tone::Accent),
            ("FAILED".into(), "2\u{2009}318".into(), Tone::Warn),
            ("SPEED".into(), "10.9 MB/s".into(), Tone::Neutral),
            ("TIME LEFT".into(), "3 min 41 s".into(), Tone::Neutral),
        ]));
        g.set_drives(ModelRc::new(VecModel::from(vec![
            DriveView {
                device: ss("/dev/sr1"),
                model: ss("DSTEST Virtual BD-RE"),
                medium: ss("DVD-R · HOLIDAY_2024"),
                state: ss("Reading · pass 1/3"),
                tone: crate::ui::Tone::Accent,
                active: true,
                progress: 0.46,
                attention: ss(""),
            },
            DriveView {
                device: ss("/dev/sr2"),
                model: ss("DSTEST Virtual DVD-RW"),
                medium: ss("CD-R · MIXTAPE"),
                state: ss("Ready"),
                tone: crate::ui::Tone::Good,
                active: false,
                progress: -1.0,
                attention: ss(""),
            },
            DriveView {
                device: ss("/dev/sr3"),
                model: ss("DSTEST Virtual CD-RW"),
                medium: ss("No disc"),
                state: ss("Read error"),
                tone: crate::ui::Tone::Bad,
                active: false,
                progress: -1.0,
                attention: ss("ATTENTION"),
            },
        ])));
        g.set_log(ModelRc::new(VecModel::from(
            [
                ("10:15:02", "▸ Read disc", Tone::Accent),
                (
                    "10:15:02",
                    "pass 1: forward read of 2\u{2009}138\u{2009}880 sectors",
                    Tone::Neutral,
                ),
                (
                    "10:16:40",
                    "pass 1: LBA 310\u{2009}000 unreadable (sense 3/11/05)",
                    Tone::Warn,
                ),
                (
                    "10:17:12",
                    "pass 1: LBA 333\u{2009}000 unreadable (sense 3/11/05)",
                    Tone::Warn,
                ),
                ("10:21:55", "Finished: 3 files damaged", Tone::Warn),
                ("10:21:55", "All 53 files intact", Tone::Good),
                ("10:21:56", "Backup stopped: disk full", Tone::Bad),
            ]
            .iter()
            .map(|(t, x, tone)| LogLine {
                time: ss(t),
                text: ss(x),
                tone: ui_tone(*tone),
            })
            .collect::<Vec<_>>(),
        )));
        let w = Rc::downgrade(self);
        g.on_map_geometry(move |c, r| {
            if let Some(app) = w.upgrade() {
                let mut gal = app.gallery.borrow_mut();
                gal.1.set_geometry(c, r);
                drop(gal);
                app.render_gallery_map();
            }
        });
        g.set_map_epoch(1);
        let w = Rc::downgrade(self);
        g.on_map_describe(move |i| {
            w.upgrade()
                .map(|app| {
                    let gal = app.gallery.borrow();
                    ss(gal.1.describe(&gal.0, i.max(0) as usize))
                })
                .unwrap_or_default()
        });
        let w = Rc::downgrade(self);
        g.on_map_zoom_in(move |i| {
            if let Some(app) = w.upgrade() {
                let mut gal = app.gallery.borrow_mut();
                let (map, view, _) = &mut *gal;
                view.zoom_in(map, i.max(0) as usize);
                drop(gal);
                app.render_gallery_map();
            }
        });
        let w = Rc::downgrade(self);
        g.on_map_zoom_out(move || {
            if let Some(app) = w.upgrade() {
                let mut gal = app.gallery.borrow_mut();
                let (map, view, _) = &mut *gal;
                view.zoom_out(map);
                drop(gal);
                app.render_gallery_map();
            }
        });
        let w = Rc::downgrade(self);
        g.on_map_zoom_reset(move || {
            if let Some(app) = w.upgrade() {
                app.gallery.borrow_mut().1.reset();
                app.render_gallery_map();
            }
        });
        let w = Rc::downgrade(self);
        g.on_tree_window(move |f, c| {
            if let Some(app) = w.upgrade() {
                app.gallery_window
                    .set((f.max(0) as usize, c.clamp(0, 500) as usize));
                app.render_gallery_tree();
            }
        });
        let w = Rc::downgrade(self);
        g.on_tree_toggle(move |i| {
            if let Some(app) = w.upgrade() {
                if app.gallery.borrow_mut().2.toggle(i.max(0) as usize) {
                    app.render_gallery_tree();
                }
            }
        });
        let w = Rc::downgrade(self);
        g.on_pick(move || {
            if let Some(app) = w.upgrade() {
                app.pick_folder("Choose a folder", |app, p| {
                    app.with_ui(|ui| {
                        ui.global::<GalleryState>()
                            .set_picked(ss(p.display().to_string()))
                    });
                });
            }
        });
        let w = Rc::downgrade(self);
        g.on_show_toast(move || {
            if let Some(app) = w.upgrade() {
                app.toast(&Notice {
                    text: "Disc ejected".into(),
                    tone: Tone::Good,
                });
            }
        });
        let w = Rc::downgrade(self);
        g.on_show_dialog(move || {
            if let Some(app) = w.upgrade() {
                app.error_dialog(
                    "Cannot start the backup",
                    "The backup folder is not writable (permission denied). Choose another folder under Backup folder.",
                );
            }
        });
    }

    fn render_gallery_map(&self) {
        let mut gal = self.gallery.borrow_mut();
        let (map, view, _) = &mut *gal;
        view.render(map);
        let cells: Vec<CellState> = view.cells.iter().map(|c| cell_state(*c)).collect();
        let reading = map
            .position
            .and_then(|p| view.cell_of(p))
            .map_or(-1, |i| i as i32);
        let scale = view.scale_text(map);
        drop(gal);
        update_model(&self.gallery_cells, cells);
        self.with_ui(|ui| {
            let g = ui.global::<GalleryState>();
            g.set_map_reading(reading);
            g.set_map_scale(ss(scale));
        });
    }

    fn render_gallery_tree(&self) {
        let (f, c) = self.gallery_window.get();
        let gal = self.gallery.borrow();
        let rows = tree_rows(&gal.2, f, c);
        let total = gal.2.len() as i32;
        drop(gal);
        update_model(&self.gallery_rows, rows);
        self.with_ui(|ui| ui.global::<GalleryState>().set_total(total));
    }

    /// Ask the worker for the drive list and the selected drive's disc.
    pub fn probe(&self) {
        let b = self.backup.borrow();
        if b.phase.busy() || b.ejecting || self.worker.probing.load(Ordering::Relaxed) {
            return;
        }
        let want = b.selected_drive().map(|d| d.device.clone());
        drop(b);
        self.worker.send(Command::Probe(want));
    }

    /// Handle every message the worker queued, then redraw once.
    pub fn pump(&self) {
        crate::pages::jobs::watch(self);
        let mut any = false;
        while let Ok(m) = self.rx.try_recv() {
            self.handle(m);
            any = true;
        }
        if any {
            self.render();
        }
        self.mail.drain(self);
        crate::pages::jobs::watch(self);
    }

    /// Handle one worker message (the screenshot harness feeds them too).
    pub fn handle(&self, m: Msg) {
        match m {
            Msg::Drives(list, disc) => {
                let mut b = self.backup.borrow_mut();
                b.set_drives(list);
                if let Some((d, r)) = disc {
                    b.probed(&d, r);
                }
            }
            Msg::Job(ev) => {
                let finished = matches!(ev, backend::Event::Finished(_));
                let notice = self.backup.borrow_mut().apply(ev);
                if finished {
                    let b = self.backup.borrow();
                    let tree = b
                        .outcome
                        .as_ref()
                        .and_then(|o| o.report.as_ref())
                        .map(FileTree::from_report)
                        .unwrap_or_default();
                    let clean = b.outcome.as_ref().is_some_and(|o| o.clean) && b.reading;
                    let device = b.selected_drive().map(|d| d.device.clone());
                    let damaged = b.phase == Phase::Damaged;
                    drop(b);
                    *self.files.borrow_mut() = tree;
                    self.with_ui(|ui| {
                        if damaged {
                            ui.global::<BackupState>().set_bottom_tab(1);
                        }
                    });
                    if clean && self.eject_after.replace(false) {
                        if let Some(d) = device {
                            self.backup.borrow_mut().ejecting = true;
                            self.worker.send(Command::Eject(d));
                        }
                    }
                    self.probe();
                }
                // The result (or why it stopped) stays in the page's own
                // Result panel with its next steps; no toast over it.
                drop(notice);
            }
            Msg::Ejected(_, r) => {
                let mut b = self.backup.borrow_mut();
                b.ejecting = false;
                b.disc = None;
                match &r {
                    Ok(t) => b.note(t.clone(), Tone::Neutral),
                    Err(e) => b.note(e.clone(), Tone::Bad),
                }
                drop(b);
                match r {
                    Ok(t) => self.toast(&Notice {
                        text: t,
                        tone: Tone::Good,
                    }),
                    Err(e) => self.error_dialog("Eject failed", &e),
                }
            }
        }
    }

    pub fn toast(&self, n: &Notice) {
        self.with_ui(|ui| {
            let s = ui.global::<AppState>();
            s.set_toast_text(ss(&n.text));
            s.set_toast_tone(ui_tone(n.tone));
            s.set_toast_action(SharedString::new());
            s.set_toast_shown(true);
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn show_dialog(
        &self,
        action: DialogAction,
        title: &str,
        body: &str,
        tone: Tone,
        confirm: &str,
        cancel: &str,
        ask: impl Into<Ask>,
    ) {
        let ask = ask.into();
        self.dialog.set(Some(action));
        self.with_ui(|ui| {
            let s = ui.global::<AppState>();
            s.set_dialog_title(ss(title));
            s.set_dialog_body(ss(body));
            s.set_dialog_tone(ui_tone(tone));
            s.set_dialog_confirm(ss(confirm));
            s.set_dialog_cancel(ss(cancel));
            // The safe answer has the focus in a careful question too; only
            // a question that destroys data gets a red button.
            s.set_dialog_destructive(ask != Ask::Plain);
            s.set_dialog_danger(ask == Ask::Destroys);
            s.set_dialog_alt(ss(""));
            s.set_dialog_shown(true);
            ui.invoke_focus_dialog();
        });
    }

    pub fn error_dialog(&self, title: &str, body: &str) {
        self.show_dialog(
            DialogAction::Close,
            title,
            body,
            Tone::Bad,
            "Close",
            "",
            false,
        );
    }

    fn dialog_answer(&self, confirmed: bool) {
        let action = self.dialog.take();
        self.with_ui(|ui| {
            ui.global::<AppState>().set_dialog_shown(false);
            ui.invoke_focus_start();
        });
        if confirmed && action == Some(DialogAction::CancelJob) {
            self.cancel();
        }
        if let Some(DialogAction::Page(id)) = action {
            crate::pages::dialog_answer(self, id, confirmed);
        }
        if let (true, Some(DialogAction::ShowPage(page))) = (confirmed, action) {
            crate::pages::kit_b::go(self, page);
        }
    }

    /// A page's question with a third answer (`alt`, between cancel and
    /// confirm): `crate::pages::dialog_alt` gets it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn show_dialog3(
        &self,
        id: u32,
        title: &str,
        body: &str,
        confirm: &str,
        alt: &str,
        cancel: &str,
    ) {
        self.show_dialog(
            DialogAction::Page(id),
            title,
            body,
            Tone::Neutral,
            confirm,
            cancel,
            false,
        );
        self.with_ui(|ui| ui.global::<AppState>().set_dialog_alt(ss(alt)));
    }

    fn dialog_alt(&self) {
        let action = self.dialog.take();
        self.with_ui(|ui| {
            ui.global::<AppState>().set_dialog_shown(false);
            ui.invoke_focus_start();
        });
        if let Some(DialogAction::Page(id)) = action {
            crate::pages::dialog_alt(self, id);
        }
    }

    /// Cancel asks first: the read so far is kept, but the rest of the disc
    /// is not read.
    pub fn ask_cancel(&self) {
        if self.backup.borrow().phase != Phase::Running {
            return;
        }
        self.show_dialog(
            DialogAction::CancelJob,
            "Stop the backup?",
            "The drive stops after the current read. The project keeps everything read so far: you can read the rest later with Read damaged areas again.",
            Tone::Warn,
            "Stop backup",
            "Keep reading",
            Ask::Careful,
        );
    }

    pub fn cancel(&self) {
        if self.backup.borrow_mut().cancel() {
            self.worker.cancel();
            crate::pages::backup_x::cancel(self);
            self.eject_after.set(false);
        }
        self.render();
    }

    pub fn start(&self, kind: JobKind) {
        let r = self.backup.borrow_mut().begin(kind, &mut backend::make_job);
        match r {
            Ok(req) => {
                self.eject_after.set(req.read && self.backup.borrow().eject);
                if kind == JobKind::New {
                    *self.files.borrow_mut() = FileTree::default();
                    self.map.borrow_mut().reset();
                    self.with_ui(|ui| ui.global::<BackupState>().set_bottom_tab(0));
                }
                self.worker.send(Command::Run(req));
            }
            Err(e) => {
                if kind != JobKind::New || self.backup.borrow().start_blocker().is_none() {
                    self.error_dialog("Cannot start the backup", &e);
                }
            }
        }
        self.render();
    }

    fn eject(&self) {
        let mut b = self.backup.borrow_mut();
        if !b.can_eject() {
            return;
        }
        if let Some(d) = b.selected_drive().map(|d| d.device.clone()) {
            b.ejecting = true;
            drop(b);
            self.worker.send(Command::Eject(d));
        }
        self.render();
    }

    /// A copy of the current settings (for tests).
    pub fn settings(&self) -> Settings {
        self.settings.borrow().clone()
    }

    /// Change the settings (and save them when the app keeps a file).
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) {
        f(&mut self.settings.borrow_mut());
        self.save_settings();
    }

    pub(crate) fn save_settings(&self) {
        if let Some(p) = &self.opts.settings {
            if let Err(e) = self.settings.borrow().save(p) {
                self.toast(&Notice {
                    text: format!("Settings not saved: {e}"),
                    tone: Tone::Bad,
                });
            }
        }
    }

    /// The desktop's folder chooser (XDG portal) on a helper thread; `done`
    /// runs on the UI thread with the choice.
    pub(crate) fn pick_folder(&self, title: &str, done: fn(&App, PathBuf)) {
        if !self.opts.desktop {
            return;
        }
        let title = title.to_owned();
        let start = self.settings.borrow().backup_folder.clone();
        std::thread::spawn(move || {
            let mut d = rfd::FileDialog::new().set_title(&title);
            if let Some(s) = start {
                d = d.set_directory(s);
            }
            if let Some(p) = d.pick_folder() {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = APP.with(|a| a.borrow().clone()) {
                        done(&app, p);
                    }
                });
            }
        });
    }

    pub fn set_folder(&self, p: PathBuf) {
        self.backup.borrow_mut().folder = Some(p.clone());
        self.settings.borrow_mut().backup_folder = Some(p);
        self.save_settings();
        self.render();
    }

    fn choose_folder(&self) {
        self.pick_folder("Choose the backup folder", |app, p| app.set_folder(p));
    }

    fn choose_project(&self) {
        self.pick_folder("Choose a .dsr project folder", |app, p| {
            let r = app.backup.borrow_mut().open_project(&p);
            match r {
                Ok(()) => *app.files.borrow_mut() = FileTree::default(),
                Err(e) => app.error_dialog("Not a recovery project", &e),
            }
            app.render();
        });
    }

    fn open_folder(&self) {
        let b = self.backup.borrow();
        let Some(folder) = b.result_folder().map(Path::to_owned).or_else(|| {
            b.project
                .as_ref()
                .and_then(|p| p.parent().map(Path::to_owned))
        }) else {
            return;
        };
        drop(b);
        if self.opts.desktop {
            if let Err(e) = std::process::Command::new("xdg-open").arg(&folder).spawn() {
                self.error_dialog(
                    "Cannot open the folder",
                    &format!("{}: {e}", folder.display()),
                );
            }
        }
    }

    fn render_files(&self) {
        let (f, c) = self.file_window.get();
        let t = self.files.borrow();
        let rows = tree_rows(&t, f, c);
        let total = t.len() as i32;
        let note = t.summary();
        drop(t);
        update_model(&self.file_rows, rows);
        self.with_ui(|ui| {
            let b = ui.global::<BackupState>();
            b.set_file_total(total);
            b.set_files_note(ss(note));
        });
    }

    /// Copy the page state into the window.
    pub fn render(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let b = self.backup.borrow();
        let s = ui.global::<BackupState>();
        let drives: Vec<DriveView> = b
            .drives
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let (mut state, mut tone, mut active, progress) = b.drive_state(i);
                if !(b.selected == Some(i) && b.phase.busy()) {
                    if let Some(owner) = crate::pages::jobs::drive_owner(self, &d.device) {
                        (state, tone, active) = (owner, Tone::Accent, true);
                    }
                }
                let medium = match (&b.disc, b.selected == Some(i)) {
                    (Some(disc), true) => format!("{} · {}", disc.profile, disc.title()),
                    (None, true) if b.phase.busy() => "Disc in use".into(),
                    (None, true) => "No disc checked".into(),
                    _ => "Not checked".into(),
                };
                DriveView {
                    device: ss(d.device.display().to_string()),
                    model: ss(d.name()),
                    medium: ss(medium),
                    state: ss(state),
                    tone: ui_tone(tone),
                    active,
                    progress,
                    attention: if b.selected == Some(i) && b.attention {
                        ss("ATTENTION")
                    } else {
                        ss("")
                    },
                }
            })
            .collect();
        let drives_model = ModelRc::new(VecModel::from(drives));
        s.set_drives(drives_model.clone());
        s.set_selected(b.selected.map_or(-1, |i| i as i32));
        s.set_multi_drive_hint(b.drives.len() > 1 && b.failed && b.project.is_some());
        s.set_disc_ready(b.disc.is_some());
        if let Some(d) = &b.disc {
            s.set_disc_title(ss(d.title()));
            s.set_disc_kind(ss(&d.profile));
        } else {
            s.set_disc_kind(ss(""));
        }
        s.set_disc_message(ss(if b.phase.busy() && b.reading {
            "The disc is being read"
        } else {
            &b.disc_message
        }));
        s.set_disc_stats(stats(b.disc_stats()));
        s.set_folder(ss(b
            .folder
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()));
        s.set_passes(b.passes as i32);
        s.set_extract(b.extract);
        s.set_eject(b.eject);
        // Error-correction data after a clean backup (appcore's Job reads
        // the setting from the settings file).
        s.set_ecc_available(true);
        s.set_ecc(self.settings.borrow().ecc_after_backup);
        s.set_phase(match b.phase {
            Phase::Idle => JobPhase::Idle,
            Phase::Running => JobPhase::Running,
            Phase::Cancelling => JobPhase::Cancelling,
            Phase::Done => JobPhase::Done,
            Phase::Damaged => JobPhase::Damaged,
            Phase::Stopped => JobPhase::Stopped,
        });
        let (w, wt) = b.status().pair();
        s.set_word(ss(w));
        s.set_word_tone(ui_tone(wt));
        let blocker = b.start_blocker();
        s.set_can_start(blocker.is_none());
        s.set_start_hint(ss(
            blocker.unwrap_or("Start a new backup of the inserted disc (Ctrl+Return)")
        ));
        s.set_can_cancel(b.phase == Phase::Running);
        s.set_can_retry(b.can_retry());
        s.set_can_export(b.can_export());
        s.set_can_open_folder(b.result_folder().is_some() || b.project.is_some());
        s.set_can_eject(b.can_eject());
        s.set_options_enabled(!b.phase.busy());
        s.set_step(ss(&b.step));
        s.set_progress(b.progress_fraction());
        s.set_progress_text(ss(b.progress_text()));
        s.set_live_stats(stats(b.live_stats()));
        // Coloured by what the job lost, as the chip (src/status.rs).
        let (verdict, tone) = match (&b.outcome, &b.error, b.phase) {
            (Some(o), _, _) => (o.verdict.clone(), b.status().tone()),
            (None, Some(e), _) => (e.clone(), b.status().tone()),
            (None, None, Phase::Stopped) => (
                "Project opened. Insert the original disc to read the damaged areas again, or re-export without a disc.".into(),
                Tone::Neutral,
            ),
            _ => (String::new(), Tone::Neutral),
        };
        s.set_verdict(ss(verdict));
        s.set_verdict_tone(ui_tone(tone));
        s.set_result_stats(stats(b.result_stats()));
        s.set_result_folder(ss(b
            .result_folder()
            .map(|p| p.display().to_string())
            .unwrap_or_default()));
        s.set_project(ss(b
            .project
            .as_ref()
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()));
        s.set_log(ModelRc::new(VecModel::from(
            b.log
                .iter()
                .map(|l| LogLine {
                    time: ss(&l.time),
                    text: ss(&l.text),
                    tone: ui_tone(l.tone),
                })
                .collect::<Vec<_>>(),
        )));
        // The map, when it changed.
        let version = b.map_version;
        let mut reading = -1;
        if let Some(m) = &b.map {
            let mut v = self.map.borrow_mut();
            if self.rendered_map.get() != version {
                v.render(m);
                let cells: Vec<CellState> = v.cells.iter().map(|c| cell_state(*c)).collect();
                update_model(&self.cells, cells);
                s.set_map_legend(legend(m));
                s.set_map_summary(ss(m.summary()));
                s.set_map_scale(ss(v.scale_text(m)));
                self.rendered_map.set(version);
            }
            if b.phase.busy() {
                reading = m
                    .position
                    .and_then(|p| v.cell_of(p))
                    .map_or(-1, |i| i as i32);
            }
        } else if self.rendered_map.get() != version {
            update_model(&self.cells, Vec::new());
            s.set_map_legend(ModelRc::default());
            s.set_map_summary(ss(
                "No disc read yet. The map fills in while the drive reads.",
            ));
            s.set_map_scale(ss(""));
            self.rendered_map.set(version);
        }
        s.set_map_reading(reading);
        s.set_map_live(b.phase.busy() && b.reading);
        let busy = b.phase.busy();
        drop(b);
        let a = ui.global::<AppState>();
        a.set_drives(drives_model);
        a.set_busy(busy);
        self.render_files();
        crate::pages::backup_x::render(self, &ui);
    }
}

/// The gallery's demo map: the demo disc partly read, and its tree.
fn gallery_map() -> (SectorMap, MapView, FileTree) {
    let mut map = SectorMap::new(0..backend::demo::DEMO_BLOCKS, 2048);
    let stop = AtomicBool::new(false);
    let mut last = None;
    backend::demo::simulate(
        3,
        0.62,
        backend::demo::DEMO_BLOCKS / 300,
        Duration::ZERO,
        &stop,
        &mut |e| match e {
            backend::Event::Map(d) => {
                for (r, c) in d {
                    map.set(r, c);
                }
            }
            backend::Event::Progress(p) => last = p.lba,
            _ => {}
        },
    );
    map.position = last;
    (
        map,
        MapView::default(),
        FileTree::from_report(&backend::demo::demo_report(true)),
    )
}

/// Set every colour token of the design system to `p`.
pub fn apply_palette(ui: &AppWindow, p: &crate::theme::Palette) {
    let t = ui.global::<Theme>();
    let c = |v: u32| slint::Color::from_argb_encoded(0xff00_0000 | v);
    t.set_bg(c(p.bg));
    t.set_panel(c(p.panel));
    t.set_raised(c(p.raised));
    t.set_sunken(c(p.sunken));
    t.set_line(c(p.line));
    t.set_line_strong(c(p.line_strong));
    t.set_text(c(p.text));
    t.set_text_dim(c(p.text_dim));
    t.set_text_faint(c(p.text_faint));
    t.set_accent(c(p.accent));
    t.set_accent_hover(c(p.accent_hover));
    t.set_accent_pressed(c(p.accent_pressed));
    t.set_on_accent(c(p.on_accent));
    t.set_accent_tint(c(p.accent_tint));
    t.set_good(c(p.good));
    t.set_warn(c(p.warn));
    t.set_bad(c(p.bad));
    t.set_unknown(c(p.unknown));
    t.set_good_tint(c(p.good_tint));
    t.set_warn_tint(c(p.warn_tint));
    t.set_bad_tint(c(p.bad_tint));
    t.set_danger(c(p.danger));
    t.set_danger_hover(c(p.danger_hover));
    t.set_on_danger(c(p.on_danger));
    t.set_map_good(c(p.map_good));
    t.set_map_recovered(c(p.map_recovered));
    t.set_map_untried(c(p.map_untried));
    t.set_map_pending(c(p.map_pending));
    t.set_map_bad(c(p.map_bad));
    t.set_map_gap(c(p.map_gap));
    t.set_focus(c(p.focus));
    t.set_scrim(slint::Color::from_argb_encoded(p.scrim));
}
