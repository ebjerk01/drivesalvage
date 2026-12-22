// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnose: what a drive reports about itself, against the drive
//! database: the state, findings, what can be recovered and the next safe
//! step, with a button that opens Disk rescue or Disc backup on the drive.
//! Only the read-only identify and log commands are sent (docs/DIAGNOSE.md);
//! saved JSON files need no device at all.
//!
//! Provenance: original code over [`crate::diagnose`] and GTK4/libadwaita.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_appcore::diagnose::{self, View};
use drivesalvage_appcore::disks;
use drivesalvage_diag::db::Severity;
use drivesalvage_diag::engine::State;

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets;

#[derive(Default)]
struct S {
    devices: Vec<(PathBuf, String)>,
    view: Option<View>,
    busy: bool,
}

fn clear(b: &gtk::Box) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

fn list_group(title: &str, lines: &[String], icon: &str) -> Option<adw::PreferencesGroup> {
    if lines.is_empty() {
        return None;
    }
    let g = adw::PreferencesGroup::builder().title(title).build();
    for l in lines {
        let (head, cmd) = match l.split_once("\n    ") {
            Some((h, c)) => (h, Some(c)),
            None => (l.as_str(), None),
        };
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title(head)
            .title_lines(0)
            .title_selectable(true)
            .build();
        if let Some(c) = cmd {
            row.set_subtitle(c);
            row.set_subtitle_selectable(true);
        }
        row.add_prefix(&gtk::Image::from_icon_name(icon));
        g.add(&row);
    }
    Some(g)
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Diagnose",
        "What a drive reports about itself, compared with the drive database: what is likely wrong, what can \
         still be recovered and the next safe step. Only the read-only identify and log commands are sent: \
         nothing is written and no self-test is started. Saved reports (identify, logs, smartctl --json) \
         need no drive at all.",
    );
    let state = Rc::new(RefCell::new(S::default()));

    let group = adw::PreferencesGroup::builder().title("Drive").build();
    let refresh_btn = widgets::icon_button("view-refresh-symbolic", "Refresh (F5)");
    group.set_header_suffix(Some(&refresh_btn));
    let device = adw::ComboRow::builder()
        .title("Drive")
        .subtitle("A disk or an optical drive")
        .build();
    group.add(&device);
    body.append(&group);
    let run_btn = widgets::button("_Diagnose", Some("suggested-action"));
    run_btn.set_tooltip_text(Some("Ctrl+Return"));
    let files_btn = widgets::button("Saved _Reports…", None);
    files_btn.set_tooltip_text(Some(
        "identify, logs, optical identify or smartctl --json -x output of one drive",
    ));
    body.append(&widgets::button_row(&[&run_btn, &files_btn]));
    let note = widgets::label("", &["dim-label"]);
    body.append(&note);

    // The result.
    let result = gtk::Box::new(gtk::Orientation::Vertical, 18);
    result.set_visible(false);
    let headline = widgets::label("", &["title-2"]);
    let summary = widgets::label("", &[]);
    let source = widgets::label("", &["dim-label"]);
    let next_btn = widgets::button("", Some("suggested-action"));
    let copy_btn = widgets::button("_Copy Report", None);
    let sections = gtk::Box::new(gtk::Orientation::Vertical, 18);
    result.append(&headline);
    result.append(&source);
    result.append(&summary);
    result.append(&widgets::button_row(&[&next_btn, &copy_btn]));
    result.append(&sections);
    body.append(&result);

    let show = {
        let (state, headline, summary, source, next_btn, sections, result) = (
            state.clone(),
            headline.clone(),
            summary.clone(),
            source.clone(),
            next_btn.clone(),
            sections.clone(),
            result.clone(),
        );
        move |v: View| {
            for c in ["success", "warning", "error"] {
                headline.remove_css_class(c);
            }
            headline.add_css_class(match v.state {
                State::NoProblemFound => "success",
                State::Degraded | State::NoMedium => "warning",
                State::Failing | State::FirmwareFailure => "error",
            });
            headline.set_text(&v.headline);
            summary.set_text(&v.summary);
            source.set_text(&format!(
                "{} · {}",
                if v.optical { "Optical drive" } else { "Disk" },
                v.source
            ));
            match &v.next {
                Some(n) => {
                    next_btn.set_label(&n.label);
                    next_btn.set_visible(true);
                }
                None => next_btn.set_visible(false),
            }
            clear(&sections);
            if !v.findings.is_empty() {
                let g = adw::PreferencesGroup::builder().title("Findings").build();
                for (sev, title, detail) in &v.findings {
                    let row = adw::ActionRow::builder()
                        .use_markup(false)
                        .title(title)
                        .subtitle(detail)
                        .title_lines(0)
                        .subtitle_lines(0)
                        .build();
                    let (icon, class) = match sev {
                        Severity::Critical => ("dialog-error-symbolic", "error"),
                        Severity::Warning => ("dialog-warning-symbolic", "warning"),
                        Severity::Info => ("dialog-information-symbolic", "dim-label"),
                    };
                    let img = gtk::Image::from_icon_name(icon);
                    img.add_css_class(class);
                    img.set_tooltip_text(Some(&format!("{sev:?}")));
                    row.add_prefix(&img);
                    g.add(&row);
                }
                sections.append(&g);
            }
            for (title, lines, icon) in [
                (
                    "What can be recovered",
                    &v.recoverable,
                    "object-select-symbolic",
                ),
                ("Next safe steps", &v.steps, "go-next-symbolic"),
                ("Do not", &v.do_not, "action-unavailable-symbolic"),
                ("Firmware", &v.firmware, "emblem-system-symbolic"),
            ] {
                if let Some(g) = list_group(title, lines, icon) {
                    sections.append(&g);
                }
            }
            if v.seed_data {
                sections.append(&widgets::label(
                    "The drive database is seed data: a small start with public sources (docs/DB.md).",
                    &["dim-label"],
                ));
            }
            result.set_visible(true);
            state.borrow_mut().view = Some(v);
        }
    };
    let show = Rc::new(show);

    let finish = {
        let (state, note, run_btn, files_btn, show, ctx) = (
            state.clone(),
            note.clone(),
            run_btn.clone(),
            files_btn.clone(),
            show.clone(),
            ctx.clone(),
        );
        move |r: drivesalvage_appcore::Result<View>| {
            state.borrow_mut().busy = false;
            run_btn.set_sensitive(true);
            files_btn.set_sensitive(true);
            match r {
                Ok(v) => {
                    note.set_text("");
                    show(v);
                }
                Err(e) => {
                    note.set_text("");
                    crate::app::show_error(&ctx.window, "No diagnosis", &e);
                }
            }
        }
    };
    let finish = Rc::new(finish);
    let begin = {
        let (state, note, run_btn, files_btn) = (
            state.clone(),
            note.clone(),
            run_btn.clone(),
            files_btn.clone(),
        );
        move |what: &str| -> bool {
            if state.borrow().busy {
                return false;
            }
            state.borrow_mut().busy = true;
            run_btn.set_sensitive(false);
            files_btn.set_sensitive(false);
            note.set_text(what);
            true
        }
    };
    let begin = Rc::new(begin);

    let diagnose_device = {
        let (state, device, begin, finish) =
            (state.clone(), device.clone(), begin.clone(), finish.clone());
        move || {
            let Some((dev, _)) = state
                .borrow()
                .devices
                .get(device.selected() as usize)
                .cloned()
            else {
                return;
            };
            if !begin(&format!("Asking {} about itself…", dev.display())) {
                return;
            }
            let finish = finish.clone();
            runner::background(move || diagnose::device(&dev), move |r| finish(r));
        }
    };
    let diagnose_device = Rc::new(diagnose_device);
    {
        let d = diagnose_device.clone();
        run_btn.connect_clicked(move |_| d());
    }
    let diagnose_files = {
        let (begin, finish) = (begin.clone(), finish.clone());
        move |paths: Vec<PathBuf>| {
            if !begin("Reading the saved reports…") {
                return;
            }
            let finish = finish.clone();
            runner::background(move || diagnose::files(&paths), move |r| finish(r));
        }
    };
    let diagnose_files = Rc::new(diagnose_files);
    {
        let (ctx2, f) = (ctx.clone(), diagnose_files.clone());
        files_btn.connect_clicked(move |_| {
            let f = f.clone();
            widgets::choose_files(&ctx2.window, "Saved reports of one drive", move |p| f(p));
        });
    }
    {
        let (ctx2, state2) = (ctx.clone(), state.clone());
        next_btn.connect_clicked(move |_| {
            let next = state2.borrow().view.as_ref().and_then(|v| v.next.clone());
            if let Some(n) = next {
                ctx2.open_with(n.page, n.device.as_deref());
            }
        });
        let (ctx3, state3) = (ctx.clone(), state.clone());
        copy_btn.connect_clicked(move |b| {
            if let Some(v) = state3.borrow().view.as_ref() {
                b.clipboard().set_text(&diagnose::render(v));
                ctx3.toast("Report copied");
            }
        });
    }

    // The devices: optical drives and disks, from sysfs (nothing is opened).
    // DRIVESALVAGE_UI_DIAGNOSE_DEVICE: add this device to the list and
    // diagnose it at start (screenshots with a virtual drive).
    let env_dev = std::env::var_os("DRIVESALVAGE_UI_DIAGNOSE_DEVICE").map(PathBuf::from);
    let load = {
        let (state, device) = (state.clone(), device.clone());
        move |after: Box<dyn FnOnce()>| {
            let (state, device) = (state.clone(), device.clone());
            let env_dev = env_dev.clone();
            runner::background(
                move || {
                    let mut v: Vec<(PathBuf, String)> = disks::optical_drives()
                        .into_iter()
                        .map(|p| {
                            let t = format!("Optical drive ({})", p.display());
                            (p, t)
                        })
                        .collect();
                    v.extend(disks::list().into_iter().map(|d| {
                        let t = format!("{} ({})", d.title(), d.node.display());
                        (d.node, t)
                    }));
                    if let Some(e) = env_dev {
                        if !v.iter().any(|x| x.0 == e) {
                            let t = format!("{}", e.display());
                            v.insert(0, (e, t));
                        }
                    }
                    v
                },
                move |list| {
                    let keep = state
                        .borrow()
                        .devices
                        .get(device.selected() as usize)
                        .map(|d| d.0.clone());
                    let titles: Vec<&str> = list.iter().map(|d| d.1.as_str()).collect();
                    device.set_model(Some(&gtk::StringList::new(&titles)));
                    let pos = keep
                        .and_then(|k| list.iter().position(|d| d.0 == k))
                        .unwrap_or(0);
                    device.set_selected(pos as u32);
                    device.set_subtitle(if list.is_empty() {
                        "No drives found"
                    } else {
                        "A disk or an optical drive"
                    });
                    state.borrow_mut().devices = list;
                    after();
                },
            );
        }
    };
    let load = Rc::new(load);
    if std::env::var_os("DRIVESALVAGE_UI_DIAGNOSE_DEVICE").is_some() {
        let d = diagnose_device.clone();
        load(Box::new(move || d()));
    } else {
        load(Box::new(|| {}));
    }
    {
        let load = load.clone();
        refresh_btn.connect_clicked(move |_| load(Box::new(|| {})));
    }
    // The Drives page's Diagnose button.
    {
        let (state, device, d, load) = (
            state.clone(),
            device.clone(),
            diagnose_device.clone(),
            load.clone(),
        );
        ctx.on_open_with("diagnose", move |p| {
            let pos = state.borrow().devices.iter().position(|x| x.0 == p);
            match pos {
                Some(i) => {
                    device.set_selected(i as u32);
                    d();
                }
                None => load(Box::new(|| {})),
            }
        });
    }
    // DRIVESALVAGE_UI_DIAGNOSE_FILES: diagnose saved reports at start
    // (screenshots; colon-separated paths).
    if let Some(v) = std::env::var_os("DRIVESALVAGE_UI_DIAGNOSE_FILES") {
        diagnose_files(std::env::split_paths(&v).collect());
    }

    let mut p = Page::new("diagnose", "Diagnose", "system-search-symbolic", scroll);
    p.start = Some(Box::new(move || diagnose_device()));
    p.refresh = Some(Box::new(move || load(Box::new(|| {}))));
    p
}
