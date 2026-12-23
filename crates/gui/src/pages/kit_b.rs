// SPDX-License-Identifier: GPL-3.0-or-later
//! Helpers of the wave-B pages (Disk rescue, Files, Images, Salvage,
//! Diagnose): file choosers that answer through the app's mailbox, a job
//! runner that batches the engine's events for the UI thread, page
//! navigation and the clock for log lines.
//!
//! Provenance: original code over the Slint Rust API and `rfd`.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{ss, tone};
use crate::app::{cell_state, legend, update_model, App};
use crate::backend::pages_b::JobEvent;
use crate::backup::Tone;
use crate::map::SectorMap;
use crate::mapview::MapView;
use crate::ui::{AppState, CellState, CheckView, LegendItem, LogLine};

/// `HH:MM:SS` now, for log lines.
pub fn hms() -> String {
    let t = drivesalvage_appcore::clock::now();
    format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
}

/// `YYYY-MM-DD` today, for new job folders.
pub fn today() -> String {
    let t = drivesalvage_appcore::clock::now();
    format!("{:04}-{:02}-{:02}", t.year(), t.month(), t.day())
}

/// What a chooser picks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    File,
    Files,
    Folder,
}

/// The desktop's chooser (XDG portal) on a helper thread; `done` runs on
/// the UI thread with the choice (several for [`Pick::Files`]). Nothing
/// happens outside the desktop app (tests, screenshots): they call the
/// pages' setters.
pub fn choose(
    app: &App,
    what: Pick,
    title: &str,
    start: Option<PathBuf>,
    done: fn(&App, Vec<PathBuf>),
) {
    if !app.opts.desktop {
        return;
    }
    let title = title.to_owned();
    let mail = app.mail.clone();
    std::thread::spawn(move || {
        let mut d = rfd::FileDialog::new().set_title(&title);
        if let Some(s) = start.filter(|s| s.is_dir()) {
            d = d.set_directory(s);
        }
        let got: Vec<PathBuf> = match what {
            Pick::File => d.pick_file().into_iter().collect(),
            Pick::Files => d.pick_files().unwrap_or_default(),
            Pick::Folder => d.pick_folder().into_iter().collect(),
        };
        if !got.is_empty() {
            mail.post(move |app| done(app, got));
        }
    });
}

/// Show page `id` (as the sidebar does).
pub fn go(app: &App, id: &str) {
    // The focus goes to the window (the old page's controls are gone):
    // the shortcuts work at once, Tab starts at the new page.
    app.with_ui(|ui| {
        ui.global::<AppState>().set_page(ss(id));
        ui.invoke_focus_start();
    });
    super::shown(app, id);
}

/// Run a job on a worker thread named `name`. Its events reach `on_events`
/// on the UI thread in batches (at most ~12 a second; a new map and the
/// last batch at once), then `done` gets the result. A panic of the engine
/// ends the job with an error.
pub fn run_job<T: Send + 'static>(
    app: &App,
    name: &str,
    work: impl FnOnce(&mut dyn FnMut(JobEvent)) -> Result<T, String> + Send + 'static,
    on_events: fn(&App, Vec<JobEvent>),
    done: impl FnOnce(&App, Result<T, String>) + Send + 'static,
) {
    let mail = app.mail.clone();
    let what = name.to_owned();
    let spawned = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let mut batch: Vec<JobEvent> = Vec::new();
            let mut last = Instant::now();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                work(&mut |e| {
                    let urgent = matches!(e, JobEvent::MapReset(_));
                    batch.push(e);
                    if urgent || last.elapsed() >= Duration::from_millis(80) {
                        last = Instant::now();
                        let b = std::mem::take(&mut batch);
                        mail.post(move |app| on_events(app, b));
                    }
                })
            }))
            .unwrap_or_else(|_| Err(format!("The {what} stopped on an internal error")));
            if !batch.is_empty() {
                mail.post(move |app| on_events(app, batch));
            }
            mail.post(move |app| done(app, r));
        });
    if let Err(e) = spawned {
        app.error_dialog("Cannot start a worker thread", &e.to_string());
    }
}

/// Check rows for a Slint list.
pub fn checks(v: Vec<(String, String, Tone, &'static str)>) -> ModelRc<CheckView> {
    ModelRc::new(VecModel::from(
        v.into_iter()
            .map(|(title, detail, t, word)| CheckView {
                title: ss(title),
                detail: ss(detail),
                tone: tone(t),
                word: ss(word),
            })
            .collect::<Vec<_>>(),
    ))
}

/// Log lines for a [`crate::ui::LogLine`] console (the last 400).
pub fn log_lines(v: &[(String, String)]) -> ModelRc<LogLine> {
    let from = v.len().saturating_sub(400);
    ModelRc::new(VecModel::from(
        v[from..]
            .iter()
            .map(|(time, text)| LogLine {
                time: ss(time),
                text: ss(text),
                tone: tone(line_tone(text)),
            })
            .collect::<Vec<_>>(),
    ))
}

fn line_tone(t: &str) -> Tone {
    let l = t.to_ascii_lowercase();
    if l.contains("error") || l.contains("failed") || l.contains("unreadable") {
        Tone::Bad
    } else if l.contains("retry") || l.contains("slow") || l.contains("warning") {
        Tone::Warn
    } else {
        Tone::Neutral
    }
}

/// A sector map shown in a page: its cells and the view (zoom, grid).
#[derive(Default)]
pub struct MapPane {
    pub cells: Rc<VecModel<CellState>>,
    pub view: RefCell<MapView>,
}

/// What the page's map properties get.
pub struct MapOut {
    pub reading: i32,
    pub scale: SharedString,
    pub legend: ModelRc<LegendItem>,
    pub summary: SharedString,
    pub live: bool,
}

impl MapPane {
    /// A new map: the whole of it, no zoom.
    pub fn reset(&self) {
        let mut v = self.view.borrow_mut();
        let (cols, rows) = (v.cols, v.rows);
        *v = MapView {
            cols,
            rows,
            ..MapView::default()
        };
    }

    /// Fill the cells from `m` (none: empty).
    pub fn render(&self, m: Option<&SectorMap>) -> Option<MapOut> {
        let Some(m) = m else {
            update_model(&self.cells, Vec::new());
            return None;
        };
        let mut v = self.view.borrow_mut();
        if v.capacity() == 0 {
            // Not shown yet: a grid until the component reports its size.
            v.set_geometry(64, 16);
        }
        v.render(m);
        let cells: Vec<CellState> = v.cells.iter().map(|c| cell_state(*c)).collect();
        update_model(&self.cells, cells);
        Some(MapOut {
            reading: m
                .position
                .and_then(|p| v.cell_of(p))
                .map_or(-1, |i| i as i32),
            scale: ss(v.scale_text(m)),
            legend: legend(m),
            summary: ss(m.summary()),
            live: m.position.is_some(),
        })
    }

    pub fn geometry(&self, c: i32, r: i32) -> bool {
        self.view.borrow_mut().set_geometry(c, r)
    }

    pub fn describe(&self, m: Option<&SectorMap>, i: i32) -> SharedString {
        m.map(|m| ss(self.view.borrow().describe(m, i.max(0) as usize)))
            .unwrap_or_default()
    }

    pub fn zoom_in(&self, m: Option<&SectorMap>, i: i32) -> bool {
        m.is_some_and(|m| self.view.borrow_mut().zoom_in(m, i.max(0) as usize))
    }

    pub fn zoom_out(&self, m: Option<&SectorMap>) -> bool {
        m.is_some_and(|m| self.view.borrow_mut().zoom_out(m))
    }

    pub fn zoom_reset(&self) -> bool {
        self.view.borrow_mut().reset()
    }
}

/// Strings for a Slint list.
pub fn strings(v: impl IntoIterator<Item = String>) -> ModelRc<slint::SharedString> {
    ModelRc::new(VecModel::from(v.into_iter().map(ss).collect::<Vec<_>>()))
}
