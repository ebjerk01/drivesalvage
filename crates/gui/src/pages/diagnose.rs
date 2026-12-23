// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnose glue: [`crate::diagnose::Diagnose`] to `DiagnoseState`; the
//! read-only diagnosis of a drive or disk, or of saved reports, on a
//! worker thread, and the next step on another page.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

use super::kit_b::{self, checks, choose, strings, Pick};
use super::{background, ss, tone};
use crate::app::App;
use crate::diagnose::Diagnose;
use crate::ui::{AppWindow, DiagnoseState, StepView};

#[derive(Default)]
pub struct View {
    pub state: RefCell<Diagnose>,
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

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<DiagnoseState>();
    let w = Rc::downgrade(app);
    s.on_select_device(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages
                .diagnose
                .state
                .borrow_mut()
                .select(i.max(0) as usize);
            render(&app);
        }
    });
    s.on_run(with(app, run));
    s.on_choose_reports(with(app, |app| {
        choose(
            app,
            Pick::Files,
            "Choose saved reports (identify, logs, smartctl -x or --json)",
            None,
            from_files,
        )
    }));
    s.on_next(with(app, next));
    s.on_copied(with(app, |app| {
        app.toast(&crate::backup::Notice {
            text: "Report copied".into(),
            tone: crate::backup::Tone::Neutral,
        })
    }));
    s.on_refresh(with(app, load));
    render(app);
}

/// List the drives and disks (sysfs only).
pub fn load(app: &App) {
    if app.pages.diagnose.loading.replace(true) {
        return;
    }
    let b = app.backend.clone();
    background(
        app,
        "diagnose devices",
        move || b.devices(),
        |app, list| {
            app.pages.diagnose.loading.set(false);
            let p = app.pages.diagnose.state.borrow_mut().set_devices(list);
            if let Some(p) = p {
                ask(app, p);
            }
            render(app);
        },
    );
}

/// Diagnose `device` (from another page); runs once the list has it.
pub fn diagnose_device(app: &App, device: PathBuf) {
    let p = app.pages.diagnose.state.borrow_mut().ask_for(device);
    match p {
        Some(p) => ask(app, p),
        None if !app.pages.diagnose.state.borrow().loaded => load(app),
        None => {}
    }
    render(app);
}

/// Ctrl+Return or Diagnose: ask the selected device.
pub fn run(app: &App) {
    let p = app.pages.diagnose.state.borrow_mut().run();
    if let Some(p) = p {
        ask(app, p);
    }
    render(app);
}

fn ask(app: &App, device: PathBuf) {
    let b = app.backend.clone();
    background(
        app,
        "diagnose",
        move || b.diagnose(&device),
        |app, r| {
            app.pages.diagnose.state.borrow_mut().set_view(r);
            render(app);
        },
    );
}

/// Diagnose from saved reports.
pub fn from_files(app: &App, paths: Vec<PathBuf>) {
    let p = app.pages.diagnose.state.borrow_mut().from_files(paths);
    if let Some(p) = p {
        let b = app.backend.clone();
        background(
            app,
            "diagnose files",
            move || b.diagnose_files(&p),
            |app, r| {
                app.pages.diagnose.state.borrow_mut().set_view(r);
                render(app);
            },
        );
    }
    render(app);
}

/// The diagnosis' next step, on its page.
fn next(app: &App) {
    let Some((_, page, device)) = app.pages.diagnose.state.borrow().next() else {
        return;
    };
    match (page, device) {
        ("rescue", Some(d)) => super::rescue::select_node(app, d),
        // Disc backup with the diagnosed drive chosen (probed at once).
        ("backup", Some(d)) => {
            app.backup.borrow_mut().select_device(&d);
            app.probe();
            app.render();
        }
        _ => {}
    }
    kit_b::go(app, page);
}

/// The whole diagnosis as text (to select and copy).
fn report(st: &Diagnose) -> String {
    let Some(v) = &st.view else {
        return st.error.clone().unwrap_or_default();
    };
    let mut t = format!("{}\n{}\n{}\n", v.source, v.headline, v.summary);
    let mut section = |title: &str, lines: Vec<String>| {
        if !lines.is_empty() {
            t.push_str(&format!("\n{title}\n"));
            for l in lines {
                t.push_str(&format!("  {l}\n"));
            }
        }
    };
    section(
        "Findings",
        st.findings()
            .into_iter()
            .map(|(a, b, _, w)| {
                format!(
                    "[{w}] {a}{}",
                    if b.is_empty() {
                        String::new()
                    } else {
                        format!(": {b}")
                    }
                )
            })
            .collect(),
    );
    section("Still recoverable", v.recoverable.clone());
    section("Next steps", v.steps.clone());
    section("Do not", v.do_not.clone());
    section("Firmware", v.firmware.clone());
    t
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<DiagnoseState>();
    let st = app.pages.diagnose.state.borrow();
    s.set_devices(strings(st.devices.iter().map(Diagnose::device_line)));
    s.set_device(st.current().map_or(-1, |i| i as i32));
    s.set_busy(st.busy());
    s.set_can_run(!st.busy() && st.selected.is_some());
    s.set_has_view(st.view.is_some());
    let (w, wt) = st.word();
    s.set_word(ss(w));
    s.set_word_tone(tone(wt));
    let (h, ht) = st.headline();
    s.set_headline(ss(h));
    s.set_headline_tone(tone(ht));
    s.set_source(ss(st.source()));
    let v = st.view.as_ref();
    s.set_summary(ss(v.map(|v| v.summary.clone()).unwrap_or_default()));
    s.set_findings(checks(st.findings()));
    s.set_recoverable(strings(
        v.map(|v| v.recoverable.clone()).unwrap_or_default(),
    ));
    s.set_steps(ModelRc::new(VecModel::from(
        st.steps()
            .into_iter()
            .map(|(text, command)| StepView {
                text: ss(text),
                command: ss(command),
            })
            .collect::<Vec<_>>(),
    )));
    s.set_do_not(strings(v.map(|v| v.do_not.clone()).unwrap_or_default()));
    s.set_firmware(strings(v.map(|v| v.firmware.clone()).unwrap_or_default()));
    s.set_seed_data(v.is_some_and(|v| v.seed_data));
    s.set_next_label(ss(st.next().map(|(l, _, _)| l).unwrap_or_default()));
    s.set_report(ss(report(&st)));
}
