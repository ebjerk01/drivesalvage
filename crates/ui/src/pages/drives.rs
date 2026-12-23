// SPDX-License-Identifier: GPL-3.0-or-later
//! Drives: every optical drive and disk with its identity; optical
//! capabilities and the inserted disc; SMART data and logs of disks; the
//! firmware revision and how it can be updated. Only read-only identify
//! commands are sent.
//!
//! Provenance: original code over the CLI library's identify commands and
//! GTK4/libadwaita.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_appcore::disks::{self, Disk, Level};
use drivesalvage_appcore::run_text;

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets;

#[derive(Clone)]
enum Device {
    Optical(PathBuf),
    Disk(Box<Disk>),
}

impl Device {
    fn node(&self) -> PathBuf {
        match self {
            Device::Optical(p) => p.clone(),
            Device::Disk(d) => d.node.clone(),
        }
    }
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Drives",
        "What each drive is and what it can do. Disks show their SMART health and logs (reading them needs root); \
         optical drives their features and the inserted disc.",
    );
    let group = adw::PreferencesGroup::builder().title("Devices").build();
    let refresh_btn = widgets::icon_button("view-refresh-symbolic", "Refresh (F5)");
    group.set_header_suffix(Some(&refresh_btn));
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(["boxed-list"])
        .build();
    list.update_property(&[gtk::accessible::Property::Label("Devices")]);
    group.add(&list);
    body.append(&group);

    let details = adw::PreferencesGroup::builder().title("Details").build();
    let summary = adw::ActionRow::builder()
        .use_markup(false)
        .title("Select a device")
        .subtitle_selectable(true)
        .build();
    let diagnose_btn = widgets::button("_Diagnose…", None);
    diagnose_btn.set_valign(gtk::Align::Center);
    diagnose_btn.set_tooltip_text(Some(
        "What is likely wrong, what can be recovered and the next safe step",
    ));
    diagnose_btn.set_visible(false);
    summary.add_suffix(&diagnose_btn);
    details.add(&summary);
    body.append(&details);
    let stack = adw::ViewStack::new();
    let (id_scroll, id_view) = widgets::text_view(320);
    let (logs_scroll, logs_view) = widgets::text_view(320);
    let (fw_scroll, fw_view) = widgets::text_view(200);
    stack.add_titled_with_icon(
        &id_scroll,
        Some("identity"),
        "Identity",
        "dialog-information-symbolic",
    );
    let logs_page = stack.add_titled_with_icon(
        &logs_scroll,
        Some("logs"),
        "SMART and logs",
        "document-properties-symbolic",
    );
    stack.add_titled_with_icon(
        &fw_scroll,
        Some("firmware"),
        "Firmware",
        "emblem-system-symbolic",
    );
    let switcher = adw::ViewSwitcher::builder()
        .stack(&stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();
    body.append(&switcher);
    body.append(&stack);
    // Shown once a device is selected.
    switcher.set_visible(false);
    stack.set_visible(false);

    let devices: Rc<RefCell<Vec<Device>>> = Rc::new(RefCell::new(Vec::new()));
    let selected: Rc<RefCell<Option<PathBuf>>> = Rc::new(RefCell::new(None));
    {
        let (ctx, selected) = (ctx.clone(), selected.clone());
        diagnose_btn.connect_clicked(move |_| {
            let dev = selected.borrow().clone();
            ctx.open_with("diagnose", dev.as_deref());
        });
    }
    let load = {
        let (list, devices) = (list.clone(), devices.clone());
        move || {
            let (list, devices) = (list.clone(), devices.clone());
            runner::background(
                || (disks::optical_drives(), disks::list()),
                move |(optical, disks)| {
                    while let Some(c) = list.first_child() {
                        list.remove(&c);
                    }
                    let mut all: Vec<Device> = optical.into_iter().map(Device::Optical).collect();
                    all.extend(disks.into_iter().map(|d| Device::Disk(Box::new(d))));
                    if all.is_empty() {
                        list.append(
                            &adw::ActionRow::builder()
                                .use_markup(false)
                                .title("No drives found")
                                .build(),
                        );
                    }
                    for d in &all {
                        let row = match d {
                            Device::Optical(p) => {
                                let r = adw::ActionRow::builder()
                                    .use_markup(false)
                                    .title(format!("Optical drive ({})", p.display()))
                                    .subtitle("CD / DVD / Blu-ray")
                                    .build();
                                r.add_prefix(&gtk::Image::from_icon_name("media-optical-symbolic"));
                                r
                            }
                            Device::Disk(k) => {
                                let r = adw::ActionRow::builder()
                                    .use_markup(false)
                                    .title(k.title())
                                    .subtitle(format!(
                                        "{} · {}{}{}",
                                        k.kind(),
                                        k.bus.name(),
                                        k.serial
                                            .as_ref()
                                            .map(|s| format!(" · serial {s}"))
                                            .unwrap_or_default(),
                                        // SCSI path: bridge or HBA, driver, H:C:T:L.
                                        k.transport
                                            .as_ref()
                                            .map(|t| format!(" · {t}"))
                                            .unwrap_or_default()
                                    ))
                                    .build();
                                r.add_prefix(&gtk::Image::from_icon_name(
                                    "drive-harddisk-symbolic",
                                ));
                                r
                            }
                        };
                        row.set_activatable(true);
                        list.append(&row);
                    }
                    *devices.borrow_mut() = all;
                    // DRIVESALVAGE_UI_SELECT_FIRST shows the first device (screenshots).
                    if std::env::var_os("DRIVESALVAGE_UI_SELECT_FIRST").is_some() {
                        list.select_row(list.row_at_index(0).as_ref());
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
        let (devices, summary, id_view, logs_view, logs_page, fw_view) = (
            devices.clone(),
            summary.clone(),
            id_view.clone(),
            logs_view.clone(),
            logs_page.clone(),
            fw_view.clone(),
        );
        let (selected, diagnose_btn) = (selected.clone(), diagnose_btn.clone());
        let (switcher, stack) = (switcher.clone(), stack.clone());
        // Only the newest selection's answer is shown.
        let generation = Rc::new(std::cell::Cell::new(0u64));
        list.connect_row_selected(move |_, row| {
            let Some(d) = row.and_then(|r| devices.borrow().get(r.index() as usize).cloned())
            else {
                return;
            };
            switcher.set_visible(true);
            stack.set_visible(true);
            generation.set(generation.get() + 1);
            let (gen, current) = (generation.get(), generation.clone());
            let node = d.node();
            let n = node.to_string_lossy().into_owned();
            summary.set_title(&n);
            summary.set_subtitle("Reading…");
            diagnose_btn.set_visible(true);
            *selected.borrow_mut() = Some(node.clone());
            fw_view.buffer().set_text("Reading…");
            {
                // Firmware revision and update support: identify data only.
                let (fw_view, current, node) = (fw_view.clone(), current.clone(), node.clone());
                runner::background(
                    move || drivesalvage_appcore::diagnose::firmware_text(&node),
                    move |text| {
                        if current.get() == gen {
                            fw_view.buffer().set_text(&text);
                        }
                    },
                );
            }
            id_view.buffer().set_text("Reading…");
            logs_view.buffer().set_text("");
            let (summary, id_view, logs_view) =
                (summary.clone(), id_view.clone(), logs_view.clone());
            match d {
                Device::Optical(_) => {
                    logs_page.set_visible(false);
                    runner::background(
                        move || run_text(&["optical", "identify", &n]),
                        move |text| {
                            if current.get() != gen {
                                return;
                            }
                            summary.set_subtitle(
                                text.lines()
                                    .find(|l| !l.trim().is_empty())
                                    .unwrap_or("No answer"),
                            );
                            id_view.buffer().set_text(&text);
                        },
                    );
                }
                Device::Disk(_) => {
                    logs_page.set_visible(true);
                    runner::background(
                        move || (run_text(&["identify", &n]), disks::smart(&node)),
                        move |(id, (health, logs))| {
                            if current.get() != gen {
                                return;
                            }
                            let verdict = match health.level {
                                Level::Good => "SMART: good",
                                Level::Warning => "SMART: warning",
                                Level::Failing => "SMART: failing",
                                Level::Unknown => "SMART: unknown",
                            };
                            // One line here; the full text is in the views below.
                            let first = health.text.lines().next().unwrap_or_default();
                            summary.set_subtitle(&format!("{verdict} — {first}"));
                            id_view.buffer().set_text(&id);
                            logs_view.buffer().set_text(&logs);
                        },
                    );
                }
            }
        });
    }
    let mut p = Page::new("drives", "Drives", "computer-symbolic", scroll);
    p.refresh = Some(Box::new(move || load()));
    p
}
