// SPDX-License-Identifier: GPL-3.0-or-later
//! Work log: every job the app ran (the job index) and, for the selected
//! job, its work log: each step, the command it ran, failures and how it
//! ended.
//!
//! Provenance: original code over the app's job index and GTK4/libadwaita.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_ui::worklog::{self, End, JobEntry, LogLine};

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets;

fn short_time(t: &str) -> String {
    // RFC 3339 "2026-12-22T10:11:12.123+01:00" -> "2026-12-22 10:11:12".
    let t = t.replace('T', " ");
    t.get(..19).unwrap_or(&t).to_owned()
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Work log",
        "Every job keeps a work log in its folder: what was run, with which options, what failed and how it ended.",
    );
    let jobs_group = adw::PreferencesGroup::builder().title("Jobs").build();
    let refresh_btn = widgets::icon_button("view-refresh-symbolic", "Refresh (F5)");
    jobs_group.set_header_suffix(Some(&refresh_btn));
    let jobs = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(["boxed-list"])
        .build();
    jobs.update_property(&[gtk::accessible::Property::Label("Jobs")]);
    let jobs_scroll = gtk::ScrolledWindow::builder()
        .min_content_height(200)
        .max_content_height(320)
        .propagate_natural_height(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&jobs)
        .build();
    jobs_group.add(&jobs_scroll);
    body.append(&jobs_group);

    let log_group = adw::PreferencesGroup::builder().title("Job").build();
    let head = adw::ActionRow::builder()
        .title("Select a job")
        .subtitle_selectable(true)
        .build();
    let open_btn = widgets::icon_button("folder-open-symbolic", "Open the job's folder");
    open_btn.set_sensitive(false);
    head.add_suffix(&open_btn);
    log_group.add(&head);
    let problems = adw::SwitchRow::builder()
        .title("Only problems")
        .subtitle("Errors, failed reads and warnings")
        .build();
    log_group.add(&problems);
    body.append(&log_group);
    let lines = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    lines.update_property(&[gtk::accessible::Property::Label("Work log lines")]);
    body.append(&lines);

    let entries: Rc<RefCell<Vec<JobEntry>>> = Rc::new(RefCell::new(Vec::new()));
    let current: Rc<RefCell<Vec<LogLine>>> = Rc::new(RefCell::new(Vec::new()));
    let selected: Rc<RefCell<Option<JobEntry>>> = Rc::new(RefCell::new(None));

    let render_lines = {
        let (lines, current, problems) = (lines.clone(), current.clone(), problems.clone());
        move || {
            while let Some(c) = lines.first_child() {
                lines.remove(&c);
            }
            let only = problems.is_active();
            let all = current.borrow();
            let shown: Vec<&LogLine> = all.iter().filter(|l| !only || l.problem).collect();
            if shown.is_empty() {
                lines.append(
                    &adw::ActionRow::builder()
                        .title(if only {
                            "No problems logged"
                        } else {
                            "Empty work log"
                        })
                        .build(),
                );
            }
            // A long log: the newest 2000 lines (the file keeps everything).
            let skip = shown.len().saturating_sub(2000);
            for l in shown.into_iter().skip(skip) {
                let row = adw::ActionRow::builder()
                    .title(glib_escape(&l.text))
                    .subtitle(format!("{} · {}", short_time(&l.time), l.event))
                    .title_selectable(true)
                    .build();
                if l.problem {
                    let img = gtk::Image::from_icon_name("dialog-warning-symbolic");
                    img.add_css_class("warning");
                    img.update_property(&[gtk::accessible::Property::Label("Problem")]);
                    row.add_prefix(&img);
                }
                lines.append(&row);
            }
        }
    };
    let render_lines = Rc::new(render_lines);
    {
        let render_lines = render_lines.clone();
        problems.connect_active_notify(move |_| render_lines());
    }

    let load = {
        let (jobs, entries, selected) = (jobs.clone(), entries.clone(), selected.clone());
        move || {
            let (jobs, entries, selected) = (jobs.clone(), entries.clone(), selected.clone());
            runner::background(
                || worklog::load_index(&worklog::index_path()),
                move |list| {
                    while let Some(c) = jobs.first_child() {
                        jobs.remove(&c);
                    }
                    if list.is_empty() {
                        jobs.append(&adw::ActionRow::builder().title("No jobs yet").build());
                    }
                    for j in &list {
                        let (icon, class, end) = match &j.end {
                            End::Open => (
                                "dialog-question-symbolic",
                                "dim-label",
                                "running, or the app stopped".to_owned(),
                            ),
                            End::Ok(r) => ("object-select-symbolic", "success", r.clone()),
                            End::Cancelled(e) => ("process-stop-symbolic", "warning", e.clone()),
                            End::Failed(e) => (
                                "dialog-error-symbolic",
                                "error",
                                e.lines().next().unwrap_or_default().to_owned(),
                            ),
                        };
                        let title = if j.label.is_empty() {
                            j.kind_title()
                        } else {
                            format!("{}: {}", j.kind_title(), j.label)
                        };
                        let row = adw::ActionRow::builder()
                            .title(glib_escape(&title))
                            .subtitle(glib_escape(&format!("{} · {end}", short_time(&j.started))))
                            .activatable(true)
                            .build();
                        let img = gtk::Image::from_icon_name(icon);
                        img.add_css_class(class);
                        row.add_prefix(&img);
                        jobs.append(&row);
                    }
                    // Keep the shown job selected after a reload; else show
                    // the newest one.
                    let keep = selected
                        .borrow()
                        .as_ref()
                        .and_then(|s| list.iter().position(|j| j.folder == s.folder));
                    let any = !list.is_empty();
                    *entries.borrow_mut() = list;
                    if any {
                        jobs.select_row(jobs.row_at_index(keep.unwrap_or(0) as i32).as_ref());
                    }
                },
            );
        }
    };
    let load = Rc::new(load);
    load();
    {
        let load = load.clone();
        refresh_btn.connect_clicked(move |_| load());
    }
    {
        let (entries, current, selected, head, open_btn, render_lines) = (
            entries.clone(),
            current.clone(),
            selected.clone(),
            head.clone(),
            open_btn.clone(),
            render_lines.clone(),
        );
        jobs.connect_row_selected(move |_, row| {
            let Some(j) = row.and_then(|r| entries.borrow().get(r.index() as usize).cloned())
            else {
                return;
            };
            head.set_title(&glib_escape(&format!("{} — {}", j.kind_title(), j.label)));
            head.set_subtitle(&j.folder.display().to_string());
            open_btn.set_sensitive(true);
            *selected.borrow_mut() = Some(j.clone());
            let (current, render_lines, selected) =
                (current.clone(), render_lines.clone(), selected.clone());
            let folder = j.folder.clone();
            runner::background(
                move || worklog::load_worklog(&j.folder),
                move |l| {
                    // A newer selection wins.
                    if selected.borrow().as_ref().map(|s| &s.folder) != Some(&folder) {
                        return;
                    }
                    *current.borrow_mut() = l;
                    render_lines();
                },
            );
        });
    }
    {
        let (ctx2, selected) = (ctx.clone(), selected.clone());
        open_btn.connect_clicked(move |_| {
            if let Some(j) = &*selected.borrow() {
                widgets::open_path(&ctx2, &j.folder);
            }
        });
    }
    let mut p = Page::new(
        "worklog",
        "Work log",
        "document-open-recent-symbolic",
        scroll,
    );
    {
        let load = load.clone();
        p.on_show = Some(Box::new(move || load()));
    }
    p.refresh = Some(Box::new(move || load()));
    p
}

/// Row titles are Pango markup: escape the text.
fn glib_escape(s: &str) -> String {
    gtk::glib::markup_escape_text(s).to_string()
}
