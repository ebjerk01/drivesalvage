// SPDX-License-Identifier: GPL-3.0-or-later
//! Disc backup: back up a CD, DVD or Blu-ray into a .dsr project with an
//! image, map, checksum, file report and the intact files; retry damaged
//! areas; re-export. All drive commands run on this page's worker thread,
//! one at a time; background drive checks never disable a button.
//!
//! Provenance: original code over the app library and GTK4/libadwaita.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use drivesalvage::optical::{self, DriveReport};
use drivesalvage_ui::{self as engine, sectormap::SectorMap, Job, Outcome, Phase, Update};
use gtk::glib;
use serde_json::{json, Value};

use super::Page;
use crate::app::Ctx;
use crate::udisks;
use crate::widgets::{self, End, FilesPanel, FilesSource, JobPanel, MapView};

struct Disc {
    device: PathBuf,
    label: String,
    report: DriveReport,
}

/// What the job hands back, with the files it read for the result view.
struct Finished {
    project: PathBuf,
    result: Result<Outcome, String>,
    map: Option<SectorMap>,
    report: Option<Value>,
}

enum Message {
    /// Drive list and the selected drive's disc (or why there is none).
    Drives(Vec<PathBuf>, Result<Box<Disc>, String>),
    Update(Update),
    Finished(Box<Finished>),
    Ejected(Result<&'static str, String>),
}

enum Command {
    Probe(Option<PathBuf>),
    Run(Box<Job>, bool),
    Eject(PathBuf, Option<PathBuf>),
}

fn describe(device: &Path, report: &DriveReport, label: &str) -> String {
    match engine::medium(report) {
        Ok(kind) => format!(
            "{} · {} · {} · {}",
            if label.is_empty() {
                "Unnamed disc"
            } else {
                label
            },
            kind.to_uppercase(),
            engine::human::bytes(report.blocks().unwrap_or(0) * 2048),
            report
                .disc
                .as_ref()
                .map(|d| format!(
                    "{}, {} session(s)",
                    drivesalvage_core::mmc::disc_status_name(d.disc_status),
                    d.sessions
                ))
                .unwrap_or_else(|| "session information unavailable".into())
        ),
        Err(e) => format!("{e} ({})", device.display()),
    }
}

fn worker(
    rx: std::sync::mpsc::Receiver<Command>,
    tx: async_channel::Sender<Message>,
    stop: Arc<AtomicBool>,
) {
    while let Ok(command) = rx.recv() {
        match command {
            Command::Probe(selected) => {
                let list = engine::disks::optical_drives();
                let selected = selected
                    .filter(|p| list.contains(p))
                    .or_else(|| list.first().cloned());
                let disc = match selected {
                    Some(device) => optical::open_device(&device, 3)
                        .and_then(|mut d| optical::probe::probe(&mut d))
                        .map(|report| {
                            let label = if report.ready {
                                udisks::label(&device).unwrap_or_default()
                            } else {
                                String::new()
                            };
                            Box::new(Disc {
                                device,
                                label,
                                report,
                            })
                        }),
                    None => Err("No optical drive found".into()),
                };
                let _ = tx.send_blocking(Message::Drives(list, disc));
            }
            Command::Run(job, auto_eject) => {
                let project = job.project.clone();
                let mut update = |u| {
                    let _ = tx.send_blocking(Message::Update(u));
                };
                let mut result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if job.read {
                        let mut d = optical::open_device(&job.device, 30)?;
                        let max = d.max_transfer_bytes();
                        job.run(Some((&mut d, max)), &stop, &mut update)
                    } else {
                        job.run::<drivesalvage_transport::linux::LinuxDevice>(
                            None,
                            &stop,
                            &mut update,
                        )
                    }
                }))
                .unwrap_or_else(|_| Err("Internal error; see the work log".into()));
                if auto_eject
                    && job.read
                    && result.as_ref().is_ok_and(|r| r.clean)
                    && !stop.load(Ordering::Relaxed)
                {
                    let e = udisks::eject(&job.device).map_err(|e| e.to_string());
                    let _ = engine::log(
                        project.parent(),
                        "eject",
                        json!({"automatic":true,"result":e}),
                    );
                    if let (Err(e), Ok(outcome)) = (e, &mut result) {
                        outcome.verdict.push_str(&format!(" · Eject failed: {e}"));
                    }
                }
                // Files for the result view, read here and not on the main thread.
                let (map, report) = match &result {
                    Ok(o) => (
                        o.map
                            .as_ref()
                            .and_then(|(m, s)| engine::rescue::load_map(m, *s))
                            .map(|mut m| {
                                for g in &o.between_sessions {
                                    m.set(g.clone(), engine::sectormap::Cell::Gap);
                                }
                                m
                            }),
                        o.file_report
                            .as_ref()
                            .and_then(|p| std::fs::read(p).ok())
                            .and_then(|b| serde_json::from_slice(&b).ok()),
                    ),
                    Err(_) => (None, None),
                };
                let _ = tx.send_blocking(Message::Finished(Box::new(Finished {
                    project,
                    result,
                    map,
                    report,
                })));
            }
            Command::Eject(device, project) => {
                let result = udisks::eject(&device).map_err(|e| e.to_string());
                let _ = engine::log(
                    project.as_deref().and_then(Path::parent),
                    "eject",
                    json!({"device":device,"result":result}),
                );
                let _ = tx.send_blocking(Message::Ejected(result));
            }
        }
    }
}

#[derive(Default)]
struct State {
    project: Option<PathBuf>,
    disc: Option<Box<Disc>>,
    /// Probe errors in a row (a busy or spinning-up drive fails a probe now
    /// and then; the disc shown is kept until two fail).
    misses: u32,
    /// A repair with error-correction data, running.
    ecc_job: Option<crate::runner::Job>,
    result: Option<PathBuf>,
    phase: Phase,
    failed: bool,
    drives: Vec<PathBuf>,
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Back up a CD, DVD or Blu-ray",
        "Reads the whole disc several times, keeps every read in a recovery project, and saves an image, \
         its map, a checksum, a file report and the intact files. Nothing is ever written to the disc.",
    );

    let drive_group = adw::PreferencesGroup::builder().title("Drive").build();
    let drive_model = gtk::StringList::new(&[]);
    let drive = adw::ComboRow::builder()
        .title("Optical drive")
        .model(&drive_model)
        .build();
    drive_group.add(&drive);
    let disc_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Disc")
        .subtitle("Checking optical drives…")
        .subtitle_selectable(true)
        .build();
    let eject = widgets::icon_button("media-eject-symbolic", "Eject the disc");
    disc_row.add_suffix(&eject);
    drive_group.add(&disc_row);
    body.append(&drive_group);

    let s = ctx.settings();
    let opts = adw::PreferencesGroup::builder().title("Backup").build();
    let folder_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Backup folder")
        .subtitle(
            s.backup_folder
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "Not chosen yet".into()),
        )
        .build();
    let folder_btn = widgets::button("_Choose…", None);
    folder_btn.set_valign(gtk::Align::Center);
    folder_row.add_suffix(&folder_btn);
    folder_row.set_activatable_widget(Some(&folder_btn));
    opts.add(&folder_row);
    let passes = adw::SpinRow::with_range(1.0, 99.0, 1.0);
    passes.set_title("Read passes");
    passes.set_subtitle("One forward pass, then retries of the sectors that failed");
    passes.set_value(f64::from(s.passes));
    opts.add(&passes);
    let extract = adw::SwitchRow::builder()
        .title("Extract intact files")
        .subtitle("Copy every file that was read completely into a files folder")
        .active(s.extract)
        .build();
    opts.add(&extract);
    let eject_on = adw::SwitchRow::builder()
        .title("Eject when finished")
        .subtitle("Only when every file is intact")
        .active(s.auto_eject)
        .build();
    opts.add(&eject_on);
    let ecc_on = adw::SwitchRow::builder()
        .title("Also create error-correction data")
        .subtitle(
            "Writes IMAGE.ecc next to the image, to repair a damaged copy of it later (keep it on other media). \
             Only for a backup in which every sector was read.",
        )
        .active(s.ecc_after_backup)
        .build();
    opts.add(&ecc_on);
    body.append(&opts);

    let start = widgets::button("_Start Backup", Some("suggested-action"));
    start.add_css_class("pill");
    start.set_tooltip_text(Some(
        "Start a new backup of the inserted disc (Ctrl+Return)",
    ));
    let open = widgets::button("_Open Project…", None);
    open.set_tooltip_text(Some(
        "Pick an earlier backup (.dsr folder) to retry or re-export",
    ));
    body.append(&widgets::button_row(&[&start, &open]));

    let panel = JobPanel::new();
    body.append(&panel.root);
    let map = MapView::new("Sector map");
    map.root.set_visible(false);
    body.append(&map.root);

    let retry = widgets::button("_Read Damaged Areas Again", None);
    retry.set_tooltip_text(Some(
        "Re-read only the sectors that failed, with the disc in the selected drive. \
         Reads from every drive are merged, so a second drive can fill the gaps.",
    ));
    let export = widgets::button("Re-_export", None);
    export.set_tooltip_text(Some(
        "Write the image, map and file report again from the project, without a disc",
    ));
    let repair_ecc = widgets::button("Repair with _ECC…", None);
    repair_ecc.set_tooltip_text(Some(
        "Rebuild the unreadable sectors from error-correction data made from a good copy of this disc \
         (an .ecc file, or the disc's own built-in error correction), then re-export",
    ));
    let open_folder = widgets::button("Open _Folder", None);
    let actions = widgets::button_row(&[&retry, &export, &repair_ecc, &open_folder]);
    body.append(&actions);
    let multi_hint = widgets::label(
        "Several drives found: to retry with another drive, insert the disc there and pick it under Drive. \
         Every drive's reads are kept and merged.",
        &["dim-label", "caption"],
    );
    multi_hint.set_visible(false);
    body.append(&multi_hint);
    let files = FilesPanel::new(ctx);
    body.append(&files.root);

    let state = Rc::new(RefCell::new(State::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let (out, incoming) = async_channel::unbounded();
    {
        let flag = stop.clone();
        std::thread::Builder::new()
            .name("disc backup".into())
            .spawn(move || worker(rx, out, flag))
            .expect("spawn the drive worker");
    }

    let refresh = {
        let (ctx, state, start, eject, open, retry, export, open_folder, drive, folder_btn, panel) = (
            ctx.clone(),
            state.clone(),
            start.clone(),
            eject.clone(),
            open.clone(),
            retry.clone(),
            export.clone(),
            open_folder.clone(),
            drive.clone(),
            folder_btn.clone(),
            panel.clone(),
        );
        let repair_ecc_btn = repair_ecc.clone();
        move || {
            let s = state.borrow();
            let idle = s.phase.idle();
            let ready = s
                .disc
                .as_ref()
                .is_some_and(|d| engine::medium(&d.report).is_ok());
            let has_folder = ctx.settings().backup_folder.is_some();
            start.set_sensitive(idle && ready && has_folder);
            start.set_tooltip_text(Some(if !has_folder {
                "Choose a backup folder first"
            } else if !ready {
                "Insert a disc with data"
            } else {
                "Start a new backup of the inserted disc (Ctrl+Return)"
            }));
            panel.cancel.set_sensitive(s.phase == Phase::Running);
            eject.set_sensitive(idle && s.disc.is_some());
            open.set_sensitive(!s.phase.busy());
            retry.set_sensitive(idle && ready && s.project.is_some() && s.failed);
            export.set_sensitive(idle && s.project.is_some());
            repair_ecc_btn.set_sensitive(idle && s.project.is_some() && s.failed);
            repair_ecc_btn.set_visible(s.project.is_some() && s.failed);
            open_folder.set_sensitive(s.result.is_some());
            drive.set_sensitive(!s.phase.busy());
            folder_btn.set_sensitive(!s.phase.busy());
        }
    };
    refresh();

    {
        let (ctx2, folder_row, refresh) = (ctx.clone(), folder_row.clone(), refresh.clone());
        folder_btn.connect_clicked(move |_| {
            let (ctx3, folder_row, refresh) = (ctx2.clone(), folder_row.clone(), refresh.clone());
            widgets::choose_folder(&ctx2.window, "Choose the backup folder", move |p| {
                folder_row.set_subtitle(&p.display().to_string());
                ctx3.update_settings(|s| s.backup_folder = Some(p));
                refresh();
            });
        });
    }
    {
        let ctx2 = ctx.clone();
        passes.connect_value_notify(move |p| {
            let v = p.value() as u32;
            if ctx2.settings().passes != v {
                ctx2.update_settings(|s| s.passes = v);
            }
        });
        let ctx2 = ctx.clone();
        extract.connect_active_notify(move |w| {
            let v = w.is_active();
            if ctx2.settings().extract != v {
                ctx2.update_settings(|s| s.extract = v);
            }
        });
        let ctx2 = ctx.clone();
        eject_on.connect_active_notify(move |w| {
            let v = w.is_active();
            if ctx2.settings().auto_eject != v {
                ctx2.update_settings(|s| s.auto_eject = v);
            }
        });
        let ctx2 = ctx.clone();
        ecc_on.connect_active_notify(move |w| {
            let v = w.is_active();
            if ctx2.settings().ecc_after_backup != v {
                ctx2.update_settings(|s| s.ecc_after_backup = v);
            }
        });
    }
    {
        let (passes, extract, eject_on, folder_row, refresh) = (
            passes.clone(),
            extract.clone(),
            eject_on.clone(),
            folder_row.clone(),
            refresh.clone(),
        );
        let ecc_switch = ecc_on.clone();
        ctx.on_settings_changed(move |s| {
            if passes.value() as u32 != s.passes {
                passes.set_value(f64::from(s.passes));
            }
            if extract.is_active() != s.extract {
                extract.set_active(s.extract);
            }
            if eject_on.is_active() != s.auto_eject {
                eject_on.set_active(s.auto_eject);
            }
            if ecc_switch.is_active() != s.ecc_after_backup {
                ecc_switch.set_active(s.ecc_after_backup);
            }
            if let Some(f) = &s.backup_folder {
                folder_row.set_subtitle(&f.display().to_string());
            }
            refresh();
        });
    }

    let launch = {
        let (ctx, state, tx, stop, extract, eject_on, panel, map, files, refresh) = (
            ctx.clone(),
            state.clone(),
            tx.clone(),
            stop.clone(),
            extract.clone(),
            eject_on.clone(),
            panel.clone(),
            map.clone(),
            files.clone(),
            refresh.clone(),
        );
        move |new: bool, read: bool| {
            let mut s = state.borrow_mut();
            if !s.phase.idle() {
                return;
            }
            let settings = ctx.settings();
            if let Some(e) = settings.drive_state_errors().first() {
                crate::app::show_error(&ctx.window, "Check the drive settings", e);
                return;
            }
            let label = s.disc.as_ref().map(|d| d.label.clone()).unwrap_or_default();
            let project = if new {
                let Some(base) = &settings.backup_folder else {
                    return;
                };
                // Creating a folder is quick, but it is file I/O: errors are shown.
                match engine::make_job(base, &label) {
                    Ok(p) => p.join("disc.dsr"),
                    Err(e) => {
                        crate::app::show_error(&ctx.window, "Cannot create the job folder", &e);
                        return;
                    }
                }
            } else {
                let Some(p) = &s.project else {
                    return;
                };
                p.clone()
            };
            let device = s
                .disc
                .as_ref()
                .map(|d| d.device.clone())
                .unwrap_or_default();
            let label = if new {
                label
            } else {
                project
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|n| n.to_str())
                    .unwrap_or("disc")
                    .to_owned()
            };
            if read && device.as_os_str().is_empty() {
                return;
            }
            let job = Job {
                project: project.clone(),
                label,
                device,
                extract: extract.is_active(),
                read,
                settings,
            };
            let _ = engine::log(
                project.parent(),
                if new {
                    "start"
                } else if read {
                    "retry"
                } else {
                    "re-export"
                },
                json!({"project":project}),
            );
            s.phase.begin(Phase::Running);
            s.project = Some(project);
            s.failed = false;
            stop.store(false, Ordering::Relaxed);
            panel.start(if read {
                "Reading the disc…"
            } else {
                "Exporting…"
            });
            if new {
                map.set(None);
            }
            map.root.set_visible(read || map.has_map());
            files.set(None, &[], FilesSource::default());
            ctx.job_started();
            let _ = tx.send(Command::Run(Box::new(job), eject_on.is_active()));
            drop(s);
            refresh();
        }
    };
    let launch = Rc::new(launch);
    {
        let launch = launch.clone();
        start.connect_clicked(move |_| launch(true, true));
    }
    {
        let launch = launch.clone();
        retry.connect_clicked(move |_| launch(false, true));
    }
    {
        let launch = launch.clone();
        export.connect_clicked(move |_| launch(false, false));
    }
    // Repair with error-correction data: rebuild the unreadable sectors in
    // the project, then re-export.
    let repair_with = {
        let (ctx, state, panel, refresh, launch) = (
            ctx.clone(),
            state.clone(),
            panel.clone(),
            refresh.clone(),
            launch.clone(),
        );
        Rc::new(move |ecc_file: Option<PathBuf>| {
            let project = {
                let mut s = state.borrow_mut();
                let Some(p) = s.project.clone() else { return };
                if !s.phase.idle() || !s.phase.begin(Phase::Running) {
                    return;
                }
                p
            };
            panel.start("Repairing with error-correction data…");
            refresh();
            let (panel2, panel3, state2, refresh2, launch2) = (
                panel.clone(),
                panel.clone(),
                state.clone(),
                refresh.clone(),
                launch.clone(),
            );
            let job = crate::runner::job(
                &ctx,
                "Repair with ECC",
                move |stop, up| {
                    engine::ecc::repair_project(&project, ecc_file.as_deref(), stop, up)
                },
                move |u| match u {
                    Update::Step(t) => panel2.step(&t),
                    Update::Fraction(Some(f), t) => panel2.fraction(f, &t),
                    Update::Fraction(None, t) => panel2.busy(&t),
                    _ => {}
                },
                move |r: &engine::Result<engine::ecc::Report>| {
                    {
                        let mut s = state2.borrow_mut();
                        s.phase.finish();
                        s.ecc_job = None;
                    }
                    refresh2();
                    match r {
                        Ok(rep) if rep.ok => {
                            panel3.step(&rep.verdict);
                            // The repaired sectors show in a new export.
                            launch2(false, false);
                            rep.verdict.clone()
                        }
                        Ok(rep) => {
                            panel3.finish(End::Damaged, &rep.verdict);
                            rep.verdict.clone()
                        }
                        Err(e) => {
                            let e = engine::human::error(e);
                            panel3.finish(End::Stopped, &e);
                            e
                        }
                    }
                },
            );
            state.borrow_mut().ecc_job = Some(job);
        })
    };
    {
        let (ctx2, repair_with) = (ctx.clone(), repair_with.clone());
        repair_ecc.connect_clicked(move |_| {
            let d = adw::AlertDialog::new(
                Some("Repair with error-correction data"),
                Some(
                    "Error-correction data made from a good copy of this disc can rebuild its unreadable sectors. \
                     Choose its .ecc file, or use the error correction built into the disc image \
                     (discs burned with it).",
                ),
            );
            d.add_responses(&[("cancel", "_Cancel"), ("builtin", "_Built-in"), ("file", "Choose _File…")]);
            d.set_response_appearance("file", adw::ResponseAppearance::Suggested);
            d.set_default_response(Some("file"));
            d.set_close_response("cancel");
            let (ctx3, repair_with) = (ctx2.clone(), repair_with.clone());
            d.connect_response(None, move |_, r| match r {
                "builtin" => repair_with(None),
                "file" => {
                    let repair_with = repair_with.clone();
                    widgets::choose_file(
                        &ctx3.window,
                        "Error-correction data",
                        &[("ECC data", &["*.ecc", "*.ECC"]), ("All files", &["*"])],
                        move |p| repair_with(Some(p)),
                    );
                }
                _ => {}
            });
            d.present(Some(&ctx2.window));
        });
    }
    let cancel = {
        let (state, stop, panel) = (state.clone(), stop.clone(), panel.clone());
        move || {
            let s = state.borrow();
            if s.phase != Phase::Running {
                return;
            }
            if let Some(j) = &s.ecc_job {
                j.cancel();
            }
            stop.store(true, Ordering::Relaxed);
            panel.cancelling();
            let _ = engine::log(
                s.project.as_deref().and_then(Path::parent),
                "cancel",
                json!(null),
            );
        }
    };
    let cancel = Rc::new(cancel);
    {
        let cancel = cancel.clone();
        panel.cancel.connect_clicked(move |_| cancel());
    }
    {
        let (state, tx, refresh) = (state.clone(), tx.clone(), refresh.clone());
        eject.connect_clicked(move |_| {
            let mut s = state.borrow_mut();
            if let Some(device) = s.disc.as_ref().map(|d| d.device.clone()) {
                if s.phase.begin(Phase::Ejecting) {
                    let _ = tx.send(Command::Eject(device, s.project.clone()));
                }
            }
            drop(s);
            refresh();
        });
    }
    {
        let (ctx2, state, refresh, panel) =
            (ctx.clone(), state.clone(), refresh.clone(), panel.clone());
        open.connect_clicked(move |_| {
            let (ctx3, state, refresh, panel) = (ctx2.clone(), state.clone(), refresh.clone(), panel.clone());
            widgets::choose_folder(&ctx2.window, "Choose a .dsr project folder", move |p| {
                let mut s = state.borrow_mut();
                if s.phase.busy() {
                    return;
                }
                if p.extension().and_then(|e| e.to_str()) != Some("dsr") {
                    ctx3.toast("Choose the disc.dsr folder inside a backup's job folder");
                    return;
                }
                let _ = engine::log(p.parent(), "open-project", json!({"project":p}));
                s.result = p.parent().map(Path::to_owned);
                s.project = Some(p);
                s.failed = true;
                panel.root.set_visible(true);
                panel.step("Project selected. Insert the original disc to read damaged areas again, or re-export without a disc.");
                drop(s);
                refresh();
            });
        });
    }
    {
        let (ctx2, state) = (ctx.clone(), state.clone());
        open_folder.connect_clicked(move |_| {
            if let Some(p) = &state.borrow().result {
                widgets::open_path(&ctx2, p);
            }
        });
    }
    {
        let (state, refresh) = (state.clone(), refresh.clone());
        drive.connect_selected_notify(move |d| {
            if let Ok(mut s) = state.try_borrow_mut() {
                if s.disc.as_ref().map(|disc| &disc.device) != s.drives.get(d.selected() as usize) {
                    s.disc = None;
                }
                drop(s);
                refresh();
            }
        });
    }
    // Diagnose's next step: select its drive.
    {
        let (state, drive) = (state.clone(), drive.clone());
        ctx.on_open_with("backup", move |p| {
            let pos = state.borrow().drives.iter().position(|d| d == p);
            if let Some(i) = pos {
                drive.set_selected(i as u32);
            }
        });
    }
    let probe = {
        let (state, tx, drive) = (state.clone(), tx.clone(), drive.clone());
        move || {
            let mut s = state.borrow_mut();
            if s.phase.begin(Phase::Probing) {
                let _ = tx.send(Command::Probe(
                    s.drives.get(drive.selected() as usize).cloned(),
                ));
            }
        }
    };
    {
        let probe = probe.clone();
        glib::timeout_add_local(Duration::from_secs(2), move || {
            probe();
            glib::ControlFlow::Continue
        });
    }
    probe();
    // Messages from the worker.
    {
        let (ctx, state, refresh, drive_model, drive, disc_row, panel, map, files, multi_hint) = (
            ctx.clone(),
            state.clone(),
            refresh.clone(),
            drive_model.clone(),
            drive.clone(),
            disc_row.clone(),
            panel.clone(),
            map.clone(),
            files.clone(),
            multi_hint.clone(),
        );
        glib::spawn_future_local(async move {
            while let Ok(message) = incoming.recv().await {
                match message {
                    Message::Drives(list, disc) => {
                        let mut s = state.borrow_mut();
                        s.phase.probed();
                        if s.drives != list {
                            let labels: Vec<String> =
                                list.iter().map(|p| p.display().to_string()).collect();
                            let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                            let n = drive_model.n_items();
                            drive_model.splice(0, n, &refs);
                            s.drives = list;
                            multi_hint.set_visible(s.drives.len() > 1);
                            if drive.selected() == gtk::INVALID_LIST_POSITION
                                && !s.drives.is_empty()
                            {
                                drive.set_selected(0);
                            }
                        }
                        match disc {
                            Ok(d) => {
                                disc_row.set_subtitle(&describe(&d.device, &d.report, &d.label));
                                s.misses = 0;
                                s.disc = Some(d);
                            }
                            Err(e) => {
                                let showing = s.disc.is_some();
                                if engine::probe_failed(&mut s.misses, showing) {
                                    disc_row.set_subtitle(&engine::human::error(&e));
                                    s.disc = None;
                                }
                            }
                        }
                    }
                    Message::Update(Update::Step(step)) => panel.step(&step),
                    Message::Update(Update::Progress {
                        done,
                        total,
                        failed,
                        speed,
                        eta,
                    }) => panel.fraction(
                        done as f64 / total.max(1) as f64,
                        &format!(
                            "{done} of {total} sectors · {failed} failed · {}/s · about {} left",
                            engine::human::bytes(speed as u64),
                            engine::human::duration(eta)
                        ),
                    ),
                    Message::Update(Update::Fraction(f, text)) => match f {
                        Some(f) => panel.fraction(f, &text),
                        None => panel.busy(&text),
                    },
                    Message::Update(Update::MapReset(m)) => {
                        map.root.set_visible(true);
                        map.set(Some(*m));
                    }
                    Message::Update(Update::Map(d)) => map.apply(&d),
                    Message::Update(Update::Audio(_)) => {}
                    Message::Finished(f) => {
                        let mut s = state.borrow_mut();
                        s.phase.finish();
                        s.disc = None;
                        s.result = f.project.parent().map(Path::to_owned);
                        let summary = match &f.result {
                            Ok(r) => {
                                panel.finish(End::of(r.clean), &r.verdict);
                                panel.step(&format!("Saved in {}", r.folder.display()));
                                s.failed = r.failed > 0;
                                s.result = Some(r.folder.clone());
                                if let Some(m) = f.map.clone() {
                                    map.root.set_visible(true);
                                    map.set(Some(m));
                                }
                                let (image, mapfile) = r
                                    .data_view
                                    .clone()
                                    .map(|(i, m)| (Some(i), Some(m)))
                                    .unwrap_or_default();
                                let extracted = r.folder.join("files");
                                files.set(
                                    f.report.as_ref(),
                                    &r.xa_files,
                                    FilesSource {
                                        image,
                                        map: mapfile,
                                        session_start: r.session_start,
                                        raw_first_lba: r.raw_first_lba,
                                        extracted: extracted.exists().then_some(extracted),
                                        suggest_dir: Some(r.folder.clone()),
                                    },
                                );
                                r.verdict.clone()
                            }
                            Err(e) => {
                                let e = engine::human::error(e);
                                panel.finish(End::Stopped, &e);
                                s.failed = true;
                                e
                            }
                        };
                        ctx.job_finished("Disc backup", &summary, f.result.is_ok());
                    }
                    Message::Ejected(r) => {
                        let mut s = state.borrow_mut();
                        s.phase.finish();
                        s.disc = None;
                        match r {
                            Ok(_) => ctx.toast("Disc ejected"),
                            Err(e) => crate::app::show_error(&ctx.window, "Eject failed", &e),
                        }
                    }
                }
                refresh();
            }
        });
    }

    // DRIVESALVAGE_UI_PROJECT re-exports a project at start (screenshots).
    if let Some(p) = std::env::var_os("DRIVESALVAGE_UI_PROJECT") {
        let p = PathBuf::from(p);
        {
            let mut s = state.borrow_mut();
            s.result = p.parent().map(Path::to_owned);
            s.project = Some(p);
        }
        launch(false, false);
    }

    let mut p = Page::new("backup", "Disc backup", "media-optical-symbolic", scroll);
    {
        let launch = launch.clone();
        let start = start.clone();
        p.start = Some(Box::new(move || {
            if start.is_sensitive() {
                launch(true, true);
            }
        }));
    }
    p.cancel = Some(Box::new(move || cancel()));
    p.refresh = Some(Box::new(probe));
    p
}
