// SPDX-License-Identifier: GPL-3.0-or-later
//! Drives glue: [`crate::drives::Drives`] to `DrivesState`.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

use super::{background, list_row, rows_in, ss, stats, tone, window};
use crate::app::{update_model, App};
use crate::backup::Tone;
use crate::drives::{level_tone, level_word, Device, Drives, Kind};
use crate::ui::{AppWindow, DrivesState, HopView, ListRow};

#[derive(Default)]
pub struct View {
    pub state: RefCell<Drives>,
    rows: Rc<VecModel<ListRow>>,
    win: Cell<(usize, usize)>,
    loading: Cell<bool>,
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<DrivesState>();
    s.set_devices(ModelRc::from(app.pages.drives.rows.clone()));
    let w = Rc::downgrade(app);
    s.on_devices_window(move |f, c| {
        if let Some(app) = w.upgrade() {
            app.pages.drives.win.set(window(f, c));
            render_rows(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_select_device(move |i| {
        if let Some(app) = w.upgrade() {
            let d = app
                .pages
                .drives
                .state
                .borrow_mut()
                .select(i.max(0) as usize);
            if let Some(d) = d {
                read(&app, d);
            }
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_again(move || {
        if let Some(app) = w.upgrade() {
            let d = app.pages.drives.state.borrow_mut().again();
            if let Some(d) = d {
                read(&app, d);
            }
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_refresh(move || {
        if let Some(app) = w.upgrade() {
            load(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_diagnose(move || {
        if let Some(app) = w.upgrade() {
            diagnose(&app);
        }
    });
    render(app);
}

/// The selected device on the Diagnose page, diagnosed at once.
pub fn diagnose(app: &App) {
    let node = app.pages.drives.state.borrow().selected.clone();
    if let Some(node) = node {
        super::diagnose::diagnose_device(app, node);
        super::kit_b::go(app, "diagnose");
    }
}

/// List the devices again (sysfs only).
pub fn load(app: &App) {
    if app.pages.drives.loading.replace(true) {
        return;
    }
    let b = app.backend.clone();
    background(app, "drives", move || b.devices(), loaded);
}

pub fn loaded(app: &App, list: Vec<Device>) {
    app.pages.drives.loading.set(false);
    let d = app.pages.drives.state.borrow_mut().set_devices(list);
    if let Some(d) = d {
        read(app, d);
    }
    render(app);
}

fn read(app: &App, d: Device) {
    let b = app.backend.clone();
    let node = d.node.clone();
    background(
        app,
        "drive details",
        move || b.device_details(&d),
        move |app, r| {
            app.pages.drives.state.borrow_mut().set_details(&node, r);
            render(app);
        },
    );
}

fn render_rows(app: &App) {
    let v = &app.pages.drives;
    let st = v.state.borrow();
    let rows = rows_in(v.win.get(), st.devices.len(), |i| {
        let (t, sub, meta, tn, badge, bt) = st.row(i)?;
        Some(list_row(i, &t, &sub, &meta, tn, &badge, bt, false))
    });
    drop(st);
    update_model(&v.rows, rows);
}

fn pairs(v: &[(String, String)]) -> Vec<(String, String, Tone)> {
    v.iter()
        .map(|(a, b)| (a.clone(), b.clone(), Tone::Neutral))
        .collect()
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<DrivesState>();
    let st = app.pages.drives.state.borrow();
    s.set_device_total(st.devices.len() as i32);
    s.set_device_current(st.current().map_or(-1, |i| i as i32));
    s.set_devices_note(ss(st.note()));
    s.set_counts(ss(if st.loaded {
        st.counts()
    } else {
        String::new()
    }));
    let d = st.device();
    s.set_has_device(d.is_some());
    s.set_optical(d.is_some_and(|d| d.kind == Kind::Optical));
    s.set_title(ss(d.map(Device::title).unwrap_or_default()));
    s.set_node(ss(d
        .map(|d| d.node.display().to_string())
        .unwrap_or_default()));
    s.set_kind_word(ss(d
        .map(|d| match d.kind {
            Kind::Optical => "OPTICAL DRIVE".to_owned(),
            Kind::Disk => format!("DISK · {}", d.kind_word()),
        })
        .unwrap_or_default()));
    let (h, ht) = st.headline();
    s.set_headline(ss(h));
    s.set_headline_tone(tone(ht));
    s.set_busy(st.busy());
    let x = st.details();
    s.set_has_details(x.is_some());
    let x = x.cloned().unwrap_or_default();
    s.set_identity(stats(pairs(&x.identity)));
    s.set_capabilities(stats(
        x.capabilities
            .iter()
            .map(|(a, b, fine)| {
                (
                    a.clone(),
                    b.clone(),
                    if *fine { Tone::Neutral } else { Tone::Warn },
                )
            })
            .collect(),
    ));
    s.set_profiles(ss(x.profiles.join(" · ")));
    s.set_writes(ss(x.writes.join(" · ")));
    s.set_db(stats(pairs(&x.db)));
    s.set_db_note(ss(&x.db_note));
    match &x.health {
        Some((l, t)) => {
            s.set_has_health(true);
            s.set_health_word(ss(level_word(*l)));
            s.set_health_tone(tone(level_tone(*l)));
            s.set_health_text(ss(t));
        }
        None => {
            s.set_has_health(false);
            s.set_health_word(ss(""));
        }
    }
    s.set_hops(ModelRc::new(VecModel::from(
        x.transport
            .iter()
            .map(|h| HopView {
                kind: ss(h.kind),
                name: ss(&h.name),
                detail: ss(&h.detail),
            })
            .collect::<Vec<_>>(),
    )));
    s.set_firmware(ss(&x.firmware));
    s.set_errors(ss(if x.errors.is_empty() {
        String::new()
    } else {
        format!("Identify steps that failed: {}", x.errors.join("; "))
    }));
    drop(st);
    render_rows(app);
}
