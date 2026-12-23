// SPDX-License-Identifier: GPL-3.0-or-later
//! The disc library behind the "Disc library" page (docs/ARCHIVE.md): runs a
//! batch (`archive run` / `archive retry`, one drive or several at once)
//! through the CLI library, turns its events into the app's progress updates
//! and live sector map, keeps the view-model of the page's drive cards and
//! queue ([`BatchView`]), writes each disc's work log in the app's format,
//! reads presets and batch reports, and reads, searches and exports the
//! catalogue. No toolkit here: every state and text the page shows is made here,
//! so another front end (or a remote client of a batch service) can reuse it.
//!
//! Provenance: original code over the CLI library (`drivesalvage::archive`)
//! and the archive crate (`drivesalvage-archive`).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use drivesalvage::archive::{BatchEvent, OnDuplicate, ProtectionPolicy, RunArgs, Summary};
use drivesalvage::optical::{self, Event};
use drivesalvage_archive::batch::{self as reports, BatchReport, Counts, Outcome};
use drivesalvage_archive::preset::{self as presets, Preset};
use drivesalvage_archive::{catalogue, export, Catalogue, Entry, Library};
use serde_json::Value;

use crate::sectormap::{Cell, Delta, OpticalFeed, SectorMap};
use crate::{log, session_gaps, Result, Settings, Update};

/// What the page starts.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchOptions {
    pub library: PathBuf,
    /// One drive, or several read at once.
    pub drives: Vec<PathBuf>,
    pub on_duplicate: OnDuplicate,
    pub protection: ProtectionPolicy,
    /// Stop after this many discs (all drives together).
    pub max_discs: Option<u32>,
    /// A drive stops (needs attention) after this many failed loads or
    /// reads in a row.
    pub max_failures: Option<u32>,
    /// The preset the settings came from, and its read options (retry
    /// strategy, drive state) when it has its own.
    pub preset: Option<String>,
    pub preset_read_options: Option<Vec<String>>,
    /// The batch's name (batch report).
    pub name: Option<String>,
    /// Only discs on the "needs another pass" list (`archive retry`), or
    /// only `only_disc`.
    pub retry: bool,
    pub only_disc: Option<String>,
}

impl BatchOptions {
    pub fn new(library: PathBuf, drives: Vec<PathBuf>) -> BatchOptions {
        BatchOptions {
            library,
            drives,
            on_duplicate: OnDuplicate::Auto,
            protection: ProtectionPolicy::CopyAsIs,
            max_discs: None,
            max_failures: Some(drivesalvage::archive::engine::DEFAULT_MAX_FAILURES),
            preset: None,
            preset_read_options: None,
            name: None,
            retry: false,
            only_disc: None,
        }
    }
}

/// The batch's settings: passes, extraction, drive-state options and the
/// time budget from the app's settings, the rest from the options. The tray
/// always opens after a disc: that is how the batch knows the next one is in.
pub fn run_args(o: &BatchOptions, s: &Settings) -> RunArgs {
    let mut a = RunArgs::new(
        o.drives.first().cloned().unwrap_or_default(),
        o.library.clone(),
    );
    a.drives = o.drives.clone();
    a.passes = s.passes.clamp(1, 99);
    // `Settings::read_args` starts with `--passes N`; RunArgs has its own.
    a.read_options = match &o.preset_read_options {
        Some(r) => r.clone(),
        None => s.read_args().into_iter().skip(2).collect(),
    };
    a.disc_seconds = u64::from(s.archive_minutes) * 60;
    a.extract = s.extract;
    a.eject = true;
    a.sound = s.archive_sound;
    a.names = s.archive_names;
    // The alert settings decide which alerts go where (none by default).
    a.alerts = Some(crate::alerts::dir());
    // The page shows its own desktop notifications.
    a.alerts_desktop = false;
    a.on_duplicate = o.on_duplicate;
    a.protection = o.protection;
    a.max_discs = o.max_discs.filter(|n| *n > 0);
    a.max_failures = o.max_failures.filter(|n| *n > 0);
    a.preset = o.preset.clone();
    a.name = o.name.clone().filter(|n| !n.trim().is_empty());
    a.retry_only = o.retry || o.only_disc.is_some();
    a.only_disc = o.only_disc.clone();
    a
}

/// The library's presets (none for a new folder).
pub fn presets(root: &Path) -> Result<Vec<Preset>> {
    if !Library::is_library(root) {
        return Ok(Vec::new());
    }
    presets::list(&Library::open(root, false)?)
}

/// Fills the settings and options from a preset (what it does not name
/// stays as it is). Checks the preset first.
pub fn apply_preset(p: &Preset, s: &mut Settings, o: &mut BatchOptions) -> Result<()> {
    let mut a = run_args(o, s);
    a.apply_preset(p)?;
    s.passes = a.passes;
    s.archive_minutes = (a.disc_seconds / 60) as u32;
    s.extract = a.extract;
    s.archive_sound = a.sound;
    o.on_duplicate = a.on_duplicate;
    o.protection = a.protection;
    o.max_discs = a.max_discs;
    o.max_failures = a.max_failures;
    o.preset = Some(p.name.clone());
    o.preset_read_options = p.read_options.clone();
    Ok(())
}

/// Saves the current settings as a preset of the library (`replace`: one
/// of that name may be replaced).
pub fn save_preset(
    o: &BatchOptions,
    s: &Settings,
    name: &str,
    description: &str,
    replace: bool,
) -> Result<Preset> {
    let lib = Library::open(&o.library, true)?;
    let mut p = run_args(o, s).to_preset(name.trim());
    p.description = (!description.trim().is_empty()).then(|| description.trim().to_owned());
    presets::save(&lib, &p, replace)?;
    Ok(p)
}

pub fn delete_preset(root: &Path, name: &str) -> Result<Preset> {
    presets::delete(&Library::open(root, false)?, name)
}

/// The library's batch reports, newest first.
pub fn batches(root: &Path) -> Result<Vec<BatchReport>> {
    if !Library::is_library(root) {
        return Ok(Vec::new());
    }
    let mut v = reports::list(&Library::open(root, false)?)?;
    v.sort_by(|a, b| b.started.cmp(&a.started));
    Ok(v)
}

/// One batch report (its id, or a unique start of it).
pub fn report(root: &Path, id: &str) -> Result<BatchReport> {
    reports::load(&Library::open(root, false)?, id)
}

/// Where a report's readable page is.
pub fn report_html(root: &Path, id: &str) -> PathBuf {
    root.join("batches").join(format!("{id}.html"))
}

/// Turns batch events into the page's updates: progress, a new sector map
/// per disc and its changes (at most every 150 ms).
pub struct Live {
    passes: u32,
    sessions: Vec<(i64, i64)>,
    unit: u64,
    map: Option<SectorMap>,
    feed: Option<OpticalFeed>,
    deltas: Vec<Delta>,
    pass_start: Instant,
    last: Option<Instant>,
}

impl Default for Live {
    fn default() -> Self {
        Live {
            passes: 1,
            sessions: Vec::new(),
            unit: 2048,
            map: None,
            feed: None,
            deltas: Vec::new(),
            pass_start: Instant::now(),
            last: None,
        }
    }
}

/// The session a read step reads: "Read disc" is the first, "Read session N
/// of M" the Nth.
fn read_step(step: &str) -> Option<usize> {
    if step == "Read disc" {
        return Some(0);
    }
    let n: usize = step
        .strip_prefix("Read session ")?
        .split(' ')
        .next()?
        .parse()
        .ok()?;
    n.checked_sub(1)
}

impl Live {
    fn flush(&mut self, out: &mut dyn FnMut(Update)) {
        if self.deltas.is_empty() {
            return;
        }
        if let Some(m) = &mut self.map {
            m.apply(&self.deltas);
        }
        out(Update::Map(std::mem::take(&mut self.deltas)));
    }

    /// The updates one event makes.
    pub fn event(&mut self, e: &BatchEvent, out: &mut dyn FnMut(Update)) {
        match e {
            BatchEvent::Found {
                medium,
                sectors,
                sessions,
                passes,
                ..
            } => {
                self.unit = if medium == "cd" { 2352 } else { 2048 };
                self.passes = (*passes).max(1);
                self.sessions = sessions.clone();
                self.feed = None;
                self.deltas.clear();
                let mut m = SectorMap::new(0..*sectors, self.unit, "sector");
                for g in session_gaps(sessions) {
                    m.set(g, Cell::Gap);
                }
                out(Update::MapReset(Box::new(m.clone())));
                self.map = Some(m);
            }
            BatchEvent::Step { step, .. } => {
                self.flush(out);
                if let Some(n) = read_step(step) {
                    let start = self.sessions.get(n).map_or(0, |s| s.0);
                    let mut f = OpticalFeed::new(self.passes, optical::DEFAULT_CHUNK, start);
                    if let Some(m) = &self.map {
                        f.seed(m);
                    }
                    self.feed = Some(f);
                } else if let Some(mut f) = self.feed.take() {
                    // The read ended: what is still unread is unreadable.
                    self.deltas.extend(f.finish());
                    self.flush(out);
                }
                out(Update::Step(step.clone()));
            }
            BatchEvent::Read { event, .. } => {
                if let Some(f) = &mut self.feed {
                    self.deltas.extend(f.event(event));
                }
                match event {
                    Event::PassStart { .. } => self.pass_start = Instant::now(),
                    Event::Progress {
                        done,
                        total,
                        failed,
                        ..
                    } => {
                        if self
                            .last
                            .is_none_or(|t| t.elapsed().as_millis() >= 150 || done == total)
                        {
                            self.flush(out);
                            let speed =
                                *done as f64 / self.pass_start.elapsed().as_secs_f64().max(0.001);
                            out(Update::Progress {
                                done: *done,
                                total: *total,
                                failed: *failed,
                                speed: speed * self.unit as f64,
                                eta: total.saturating_sub(*done) as f64 / speed.max(0.001),
                            });
                            self.last = Some(Instant::now());
                        }
                    }
                    Event::PassEnd(_) => self.flush(out),
                    Event::Failed { .. } => {}
                }
            }
            BatchEvent::Done { .. } | BatchEvent::Skipped { .. } | BatchEvent::Failed { .. } => {
                self.flush(out);
                self.feed = None;
            }
            BatchEvent::Refused { .. } | BatchEvent::Attention { .. } => {
                self.flush(out);
                self.feed = None;
            }
            BatchEvent::Waiting { .. }
            | BatchEvent::Decision { .. }
            | BatchEvent::Ejected { .. }
            | BatchEvent::BatchStarted { .. }
            | BatchEvent::DriveFound { .. }
            | BatchEvent::Protection { .. }
            | BatchEvent::DriveDone { .. }
            | BatchEvent::Named { .. }
            | BatchEvent::Loader { .. }
            | BatchEvent::BatchEnded { .. } => {}
        }
    }
}

/// What a drive's card says it is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveState {
    /// Before its first poll.
    Starting,
    /// Waiting for a disc (the tray is open, or empty).
    Waiting,
    /// A disc is in: identifying, reading, checking, extracting.
    Working,
    /// The drive's part of the batch ended.
    Finished,
    /// It stopped and needs a person; the other drives go on.
    Attention,
}

/// One drive's card.
#[derive(Debug, Clone, PartialEq)]
pub struct DriveCard {
    pub path: PathBuf,
    /// "VENDOR MODEL" once known.
    pub model: Option<String>,
    pub state: DriveState,
    /// The disc in it (its label).
    pub disc: Option<String>,
    /// What it does now, in plain words.
    pub step: String,
    /// Sectors read, of, failed (the current pass).
    pub progress: Option<(u64, u64, u64)>,
    pub attention: Option<String>,
    /// Discs this drive finished (any outcome).
    pub discs: u32,
    /// The last disc's outcome line ("WEDDING: complete").
    pub last: Option<String>,
}

impl DriveCard {
    fn new(path: PathBuf) -> DriveCard {
        DriveCard {
            path,
            model: None,
            state: DriveState::Starting,
            disc: None,
            step: "Starting".into(),
            progress: None,
            attention: None,
            discs: 0,
            last: None,
        }
    }

    /// "/dev/sr1 · VENDOR MODEL".
    pub fn title(&self) -> String {
        match &self.model {
            Some(m) => format!("{} · {m}", self.path.display()),
            None => self.path.display().to_string(),
        }
    }

    /// The card's headline.
    pub fn status(&self) -> String {
        match self.state {
            DriveState::Starting => "Starting".into(),
            DriveState::Waiting => "Insert the next disc".into(),
            DriveState::Working => match &self.disc {
                Some(l) => format!("Archiving {l}"),
                None => "Reading the disc".into(),
            },
            DriveState::Finished => "Finished".into(),
            DriveState::Attention => "Needs attention".into(),
        }
    }

    /// The line under it: the step, the read progress, or why it stopped.
    pub fn detail(&self) -> String {
        if let Some(a) = &self.attention {
            return a.clone();
        }
        let mut t = self.step.clone();
        if let (DriveState::Working, Some((done, total, failed))) = (self.state, self.progress) {
            t = format!("{t} · {done} of {total} sectors");
            if failed > 0 {
                t.push_str(&format!(" · {failed} failed"));
            }
        }
        if let Some(l) = &self.last {
            t.push_str(&format!("\nLast: {l}"));
        }
        t
    }

    /// The read's progress, 0 to 1.
    pub fn fraction(&self) -> Option<f64> {
        match (self.state, self.progress) {
            (DriveState::Working, Some((d, t, _))) if t > 0 => Some(d as f64 / t as f64),
            _ => None,
        }
    }
}

/// A row of the batch's queue.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueRow {
    pub outcome: Outcome,
    pub title: String,
    pub subtitle: String,
    /// The disc's folder (archived discs).
    pub folder: Option<PathBuf>,
}

/// What an event changed, for the page to redraw and announce.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Effect {
    /// This drive's card changed.
    pub card: Option<usize>,
    /// A queue row was added (the last of [`BatchView::rows`]).
    pub row: bool,
    /// The catalogue changed: reload it.
    pub reload: bool,
    /// A disc is done or a drive needs attention: the sound, and a desktop
    /// notification (title, body).
    pub notify: Option<(String, String)>,
    /// A short message (the tray did not open).
    pub toast: Option<String>,
}

/// The page's view of a running batch: one card per drive, the queue of
/// discs and the totals.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchView {
    pub batch: Option<String>,
    pub cards: Vec<DriveCard>,
    pub rows: Vec<QueueRow>,
    pub counts: Counts,
}

impl BatchView {
    pub fn new(drives: &[PathBuf]) -> BatchView {
        BatchView {
            batch: None,
            cards: drives.iter().cloned().map(DriveCard::new).collect(),
            rows: Vec::new(),
            counts: Counts::default(),
        }
    }

    /// Several drives: the page shows cards (one drive keeps its simple
    /// "Insert the next disc" view).
    pub fn multi(&self) -> bool {
        self.cards.len() > 1
    }

    /// Every drive is waiting for a disc.
    pub fn all_waiting(&self) -> bool {
        self.cards.iter().all(|c| c.state == DriveState::Waiting)
    }

    fn row(&mut self, outcome: Outcome, title: &str, subtitle: String, folder: Option<PathBuf>) {
        self.counts.add(outcome);
        self.rows.push(QueueRow {
            outcome,
            title: title.to_owned(),
            subtitle,
            folder,
        });
    }

    /// Applies one batch event (`drive`: its card; `None`: the batch's).
    pub fn event(&mut self, drive: Option<usize>, e: &BatchEvent) -> Effect {
        let mut fx = Effect {
            card: drive.filter(|d| *d < self.cards.len()),
            ..Effect::default()
        };
        // Several drives: say which drive a row came from.
        let from = match (self.multi(), fx.card) {
            (true, Some(d)) => format!(" · {}", self.cards[d].path.display()),
            _ => String::new(),
        };
        let mut done = false;
        match e {
            BatchEvent::BatchStarted { batch, .. } => self.batch = Some(batch.clone()),
            BatchEvent::BatchEnded { .. } => {}
            BatchEvent::DriveFound { info } => {
                if let Some(c) = fx.card.map(|d| &mut self.cards[d]) {
                    let m = format!("{} {}", info.vendor, info.model);
                    c.model = (!m.trim().is_empty()).then(|| m.trim().to_owned());
                }
            }
            BatchEvent::Waiting { state } => {
                if let Some(c) = fx.card.map(|d| &mut self.cards[d]) {
                    c.state = DriveState::Waiting;
                    c.disc = None;
                    c.progress = None;
                    c.step = state.clone();
                }
            }
            BatchEvent::Found { label, .. } => {
                if let Some(c) = fx.card.map(|d| &mut self.cards[d]) {
                    c.state = DriveState::Working;
                    c.disc = Some(label.clone());
                    c.progress = None;
                    c.step = "Identifying".into();
                }
            }
            BatchEvent::Protection { protection, .. } => {
                if let Some(c) = fx.card.map(|d| &mut self.cards[d]) {
                    c.step = protection.line();
                }
            }
            BatchEvent::Decision { reason, .. } => {
                if let Some(c) = fx.card.map(|d| &mut self.cards[d]) {
                    c.step = reason.clone();
                }
                // The disc is in the catalogue from now on.
                fx.reload = true;
            }
            BatchEvent::Step { step, .. } => {
                if let Some(c) = fx.card.map(|d| &mut self.cards[d]) {
                    c.step = step.clone();
                    c.progress = None;
                }
            }
            BatchEvent::Read {
                event:
                    Event::Progress {
                        done,
                        total,
                        failed,
                        ..
                    },
                ..
            } => {
                if let Some(c) = fx.card.map(|d| &mut self.cards[d]) {
                    c.progress = Some((*done, *total, *failed));
                }
            }
            BatchEvent::Read { .. } => fx.card = None,
            BatchEvent::Done {
                label,
                state,
                verdict,
                folder,
                files,
                ..
            } => {
                let o = Outcome::of_state(*state);
                self.row(
                    o,
                    label,
                    format!("{} · {files} files · {verdict}{from}", state.describe()),
                    Some(folder.clone()),
                );
                fx.notify = Some((
                    format!("{label} archived"),
                    format!("{verdict}. Insert the next disc."),
                ));
                fx.reload = true;
                done = true;
            }
            BatchEvent::Skipped {
                label,
                reason,
                outcome,
                ..
            } => {
                self.row(*outcome, label, format!("{reason}{from}"), None);
                done = true;
            }
            BatchEvent::Refused { label, reason, .. } => {
                self.row(Outcome::Refused, label, format!("{reason}{from}"), None);
                done = true;
            }
            BatchEvent::Failed { label, error } => {
                self.row(
                    Outcome::Failed,
                    label,
                    format!("{}{from}", crate::human::error(error)),
                    None,
                );
                done = true;
            }
            BatchEvent::Ejected { how: Err(err) } => {
                fx.toast = Some(format!(
                    "The tray did not open: {err}. Eject the disc by hand."
                ));
            }
            BatchEvent::Ejected { how: Ok(_) } => {}
            // A disc got its name: the catalogue shows it.
            BatchEvent::Named { .. } => fx.reload = true,
            BatchEvent::Loader { error, .. } => {
                fx.toast = Some(format!("Disc loader: {error}"));
            }
            BatchEvent::Attention { reason } => {
                if let Some(c) = fx.card.map(|d| &mut self.cards[d]) {
                    c.state = DriveState::Attention;
                    c.attention = Some(reason.clone());
                    c.progress = None;
                    fx.notify = Some((
                        format!("{} needs attention", c.path.display()),
                        reason.clone(),
                    ));
                }
            }
            BatchEvent::DriveDone { reason, attention } => {
                if let Some(c) = fx.card.map(|d| &mut self.cards[d]) {
                    if !*attention {
                        c.state = DriveState::Finished;
                    }
                    c.disc = None;
                    c.progress = None;
                    c.step = format!("Ended: {reason}");
                }
            }
        }
        if done {
            fx.row = true;
            if let Some(c) = fx.card.map(|d| &mut self.cards[d]) {
                c.discs += 1;
                let r = self.rows.last().expect("a row");
                c.last = Some(format!(
                    "{}: {}",
                    r.title,
                    r.outcome.describe().to_lowercase()
                ));
                c.disc = None;
                c.progress = None;
            }
        }
        fx
    }

    /// "3 archived · 1 needs another pass · 1 already in the library".
    pub fn totals(&self) -> String {
        let c = &self.counts;
        if c.total() == 0 {
            return "No discs yet".into();
        }
        let mut parts = vec![format!("{} archived", c.done + c.done_with_errors)];
        for (n, what) in [
            (c.done_with_errors, "with damage"),
            (c.needs_another_pass, "need another pass"),
            (c.duplicates, "already in the library"),
            (c.skipped, "skipped"),
            (c.refused, "refused (copy-protected)"),
            (c.failed, "failed"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        parts.join(" · ")
    }
}

/// The batch report as the page shows it: a headline, property lines,
/// the drives and one row per disc.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportView {
    pub title: String,
    pub headline: String,
    pub properties: Vec<(String, String)>,
    /// Title, subtitle and whether it needs attention.
    pub drives: Vec<(String, String, bool)>,
    pub discs: Vec<QueueRow>,
}

pub fn report_view(r: &BatchReport) -> ReportView {
    let mut properties = vec![
        ("Batch".to_owned(), r.id.clone()),
        (
            "Time".to_owned(),
            match &r.ended {
                Some(e) => format!("{} to {e}", r.started),
                None => format!("{} (still running, or it was cut short)", r.started),
            },
        ),
    ];
    if let Some(why) = &r.reason {
        properties.push(("Ended".into(), why.clone()));
    }
    if let Some(p) = &r.preset {
        properties.push(("Preset".into(), p.clone()));
    }
    if let Some(n) = &r.notes {
        properties.push(("Notes".into(), n.clone()));
    }
    if !r.needs_another_pass.is_empty() {
        properties.push(("Needs another pass".into(), r.needs_another_pass.join(", ")));
    }
    properties.push(("Software".into(), r.software.clone()));
    let drives = r
        .drives
        .iter()
        .map(|d| {
            let mut sub = format!("{} disc(s)", d.discs);
            if !d.firmware.is_empty() {
                sub.push_str(&format!(" · firmware {}", d.firmware));
            }
            if let Some(s) = &d.serial {
                sub.push_str(&format!(" · serial {s}"));
            }
            if let Some(a) = &d.attention {
                sub.push_str(&format!("\nNeeds attention: {a}"));
            }
            let model = format!("{} {}", d.vendor, d.model);
            (
                match model.trim() {
                    "" => d.path.clone(),
                    m => format!("{} · {m}", d.path),
                },
                sub,
                d.attention.is_some(),
            )
        })
        .collect();
    let discs = r
        .discs
        .iter()
        .map(|d| {
            let mut sub = vec![d.outcome.describe().to_owned()];
            if !d.text.is_empty() {
                sub.push(d.text.clone());
            }
            if let Some(p) = &d.protection {
                sub.push(p.status.describe().to_owned());
            }
            if let Some(h) = &d.image_sha256 {
                sub.push(format!("image SHA-256 {}…", &h[..h.len().min(16)]));
            }
            sub.push(d.drive.clone());
            QueueRow {
                outcome: d.outcome,
                title: d.label.clone(),
                subtitle: sub.join(" · "),
                folder: d.folder.as_ref().map(PathBuf::from),
            }
        })
        .collect();
    ReportView {
        title: r.title(),
        headline: r.counts_line(),
        properties,
        drives,
        discs,
    }
}

/// "Batch 20261222-101500 · Box 3 · 12 discs" for a list of past batches.
pub fn report_line(r: &BatchReport) -> (String, String) {
    let mut sub = format!("{} · {}", r.started, r.counts_line());
    if r.drives.iter().any(|d| d.attention.is_some()) {
        sub.push_str(" · a drive needed attention");
    }
    (r.title(), sub)
}

/// Runs a batch until `stop`, the end of the list (retry), its limits or an
/// error. Each disc's work log goes to its folder (and the app's job index);
/// `update` gets progress and the sector map (one drive only: several
/// drives show their progress on their cards), `events` every batch event
/// but read progress, which comes at most every 250 ms per drive.
pub fn batch(
    o: &BatchOptions,
    s: &Settings,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
    events: &mut dyn FnMut(Option<usize>, &BatchEvent),
) -> Result<Summary> {
    let a = run_args(o, s);
    let one = a.drives.len() == 1;
    let mut live = Live::default();
    let mut last: Vec<Option<Instant>> = vec![None; a.drives.len()];
    let mut on_event = |d: Option<usize>, e: BatchEvent| {
        if one {
            live.event(&e, update);
        }
        if let BatchEvent::Read { event, .. } = &e {
            let Event::Progress { done, total, .. } = event else {
                return;
            };
            let Some(t) = d.and_then(|d| last.get_mut(d)) else {
                return;
            };
            if t.is_some_and(|t| t.elapsed().as_millis() < 250) && done != total {
                return;
            }
            *t = Some(Instant::now());
        }
        events(d, &e);
    };
    let mut write_log = |folder: &Path, event: &str, data: Value| {
        let _ = log(Some(folder), event, data);
    };
    drivesalvage::api::archive_batch(&a, stop, &mut on_event, &mut write_log)
}

/// The catalogue of the library at `root` (empty for a new folder).
pub fn load(root: &Path) -> Result<Vec<Entry>> {
    if !Library::is_library(root) {
        return Ok(Vec::new());
    }
    let lib = Library::open(root, false)?;
    Ok(Catalogue::load(&lib)?.entries)
}

/// Sets a disc's title and notes (empty clears them) and updates its entry.
pub fn save_note(root: &Path, id: &str, title: &str, notes: &str) -> Result<Entry> {
    let lib = Library::open(root, false)?;
    let _lock = lib.lock("the app's notes")?;
    let (folder, mut r) = lib.find(id)?;
    r.title = (!title.trim().is_empty()).then(|| title.trim().to_owned());
    r.notes = (!notes.trim().is_empty()).then(|| notes.trim_end().to_owned());
    lib.save_record(&folder, &r)?;
    catalogue::update(&lib, &folder, &|| false)
}

/// Writes the offline HTML index into `dir` (inside the library, its file
/// links work). Refuses a folder that is not empty unless `force`.
pub fn export_html(root: &Path, dir: &Path, force: bool) -> Result<usize> {
    let lib = Library::open(root, false)?;
    let entries = Catalogue::load(&lib)?.entries;
    export::html(&lib, &entries, dir, force)
}

/// Rebuilds the catalogue from the disc folders.
pub fn rebuild(root: &Path, stop: &AtomicBool) -> Result<catalogue::Rebuilt> {
    let lib = Library::open(root, false)?;
    let _lock = lib.lock("the app's rebuild")?;
    let stop = || stop.load(std::sync::atomic::Ordering::Relaxed);
    catalogue::rebuild(&lib, false, &stop)
}

/// "CD · 12 files · 3.4 MB · complete".
pub fn disc_line(e: &Entry) -> String {
    let mut parts = vec![e
        .record
        .profile
        .clone()
        .unwrap_or_else(|| e.record.medium.to_uppercase())];
    if e.record.content == "audio" {
        parts.push(format!("{} audio tracks", e.audio_tracks.len()));
    } else {
        parts.push(format!("{} files", e.file_count));
    }
    parts.push(crate::human::bytes(e.total_bytes.max(e.record.size_bytes)));
    if let Some(d) = &e.first_date {
        parts.push(match &e.last_date {
            Some(l) if l != d => format!("{d} to {l}"),
            _ => d.clone(),
        });
    }
    parts.push(e.record.state.describe().to_owned());
    if let Some(c) = &e.record.copy_of {
        parts.push(format!("copy of {c}"));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_steps() {
        assert_eq!(read_step("Read disc"), Some(0));
        assert_eq!(read_step("Read session 2 of 3"), Some(1));
        assert_eq!(read_step("Read session 0 of 3"), None);
        assert_eq!(read_step("Merge samples"), None);
    }

    #[test]
    fn a_disc_read_becomes_a_map() {
        let mut live = Live::default();
        let mut ups = Vec::new();
        let mut out = |u: Update| ups.push(u);
        live.event(
            &BatchEvent::Found {
                label: "X".into(),
                medium: "cd".into(),
                profile: None,
                bytes: 0,
                sectors: 100,
                sessions: vec![(0, 40), (60, 100)],
                passes: 1,
            },
            &mut out,
        );
        live.event(
            &BatchEvent::Step {
                id: "a".into(),
                step: "Read session 1 of 2".into(),
            },
            &mut out,
        );
        // One progress event per chunk, as the reader sends them.
        let chunk = i64::from(optical::DEFAULT_CHUNK);
        let mut ends: Vec<i64> = (1..)
            .map(|n| n * chunk - 1)
            .take_while(|l| *l < 39)
            .collect();
        ends.push(39);
        for lba in ends {
            live.event(
                &BatchEvent::Read {
                    id: "a".into(),
                    event: Event::Progress {
                        pass: 1,
                        lba,
                        done: lba as u64 + 1,
                        total: 40,
                        failed: 0,
                    },
                },
                &mut out,
            );
        }
        live.event(
            &BatchEvent::Step {
                id: "a".into(),
                step: "Merge samples".into(),
            },
            &mut out,
        );
        let mut map = None;
        for u in &ups {
            match u {
                Update::MapReset(m) => map = Some((**m).clone()),
                Update::Map(d) => map.as_mut().unwrap().apply(d),
                _ => {}
            }
        }
        let map = map.unwrap();
        assert_eq!(map.count(Cell::Gap), 20);
        assert_eq!(map.count(Cell::Good), 40);
        assert!(ups
            .iter()
            .any(|u| matches!(u, Update::Progress { done: 40, .. })));
    }

    #[test]
    fn settings_become_batch_options() {
        let s = Settings {
            passes: 5,
            archive_minutes: 3,
            extract: false,
            ..Settings::default()
        };
        let mut o = BatchOptions::new("/lib".into(), vec!["/dev/sr9".into()]);
        o.on_duplicate = OnDuplicate::Skip;
        o.only_disc = Some("abc".into());
        let a = run_args(&o, &s);
        assert_eq!((a.passes, a.disc_seconds, a.extract), (5, 180, false));
        assert!(a.eject && a.retry_only && a.read_options.is_empty());
        assert_eq!(a.only_disc.as_deref(), Some("abc"));
        assert_eq!(a.drives, [PathBuf::from("/dev/sr9")]);
        assert_eq!(a.max_failures, Some(3));
        o.drives.push("/dev/sr10".into());
        o.max_discs = Some(0);
        o.protection = ProtectionPolicy::Skip;
        let a = run_args(&o, &s);
        assert_eq!((a.drives.len(), a.max_discs), (2, None));
        assert_eq!(a.protection, ProtectionPolicy::Skip);
    }

    #[test]
    fn presets_fill_the_settings() {
        let dir = std::env::temp_dir().join(format!("ds-ui-presets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Settings::default();
        let mut o = BatchOptions::new(dir.clone(), vec!["/dev/sr0".into()]);
        assert!(presets(&dir).unwrap().is_empty());
        s.passes = 7;
        s.archive_minutes = 45;
        o.protection = ProtectionPolicy::Skip;
        o.max_discs = Some(20);
        let p = save_preset(&o, &s, "Scratched CDs", "slow", false).unwrap();
        assert_eq!(p.description.as_deref(), Some("slow"));
        assert!(save_preset(&o, &s, "scratched cds", "", false).is_err());
        let list = presets(&dir).unwrap();
        assert_eq!(list.len(), 1);
        let mut s2 = Settings::default();
        let mut o2 = BatchOptions::new(dir.clone(), vec!["/dev/sr0".into()]);
        apply_preset(&list[0], &mut s2, &mut o2).unwrap();
        assert_eq!((s2.passes, s2.archive_minutes), (7, 45));
        assert_eq!(o2.protection, ProtectionPolicy::Skip);
        assert_eq!(o2.max_discs, Some(20));
        assert_eq!(o2.preset.as_deref(), Some("Scratched CDs"));
        let bad = Preset {
            name: "bad".into(),
            passes: Some(0),
            ..Preset::default()
        };
        assert!(apply_preset(&bad, &mut s2, &mut o2).is_err());
        delete_preset(&dir, "Scratched CDs").unwrap();
        assert!(presets(&dir).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn found(label: &str) -> BatchEvent {
        BatchEvent::Found {
            label: label.into(),
            medium: "dvd".into(),
            profile: None,
            bytes: 0,
            sectors: 100,
            sessions: vec![(0, 100)],
            passes: 1,
        }
    }

    #[test]
    fn drive_cards_and_totals() {
        use drivesalvage_archive::State;
        let drives: Vec<PathBuf> = vec!["/dev/sr1".into(), "/dev/sr2".into()];
        let mut v = BatchView::new(&drives);
        assert!(v.multi());
        v.event(
            None,
            &BatchEvent::BatchStarted {
                batch: "20261222-101500".into(),
                name: None,
                kind: "run",
                drives: drives.clone(),
            },
        );
        assert_eq!(v.batch.as_deref(), Some("20261222-101500"));
        for d in 0..2 {
            v.event(
                Some(d),
                &BatchEvent::Waiting {
                    state: "no disc".into(),
                },
            );
        }
        assert!(v.all_waiting());
        assert_eq!(v.cards[0].status(), "Insert the next disc");
        let fx = v.event(Some(0), &found("WEDDING"));
        assert_eq!(fx.card, Some(0));
        v.event(
            Some(0),
            &BatchEvent::Read {
                id: "a".into(),
                event: Event::Progress {
                    pass: 1,
                    lba: 49,
                    done: 50,
                    total: 100,
                    failed: 2,
                },
            },
        );
        assert_eq!(v.cards[0].status(), "Archiving WEDDING");
        assert_eq!(v.cards[0].fraction(), Some(0.5));
        assert!(v.cards[0].detail().contains("50 of 100 sectors · 2 failed"));
        let fx = v.event(
            Some(0),
            &BatchEvent::Done {
                id: "a".into(),
                label: "WEDDING".into(),
                folder: "/lib/discs/a".into(),
                state: State::Complete,
                verdict: "every file intact".into(),
                files: 3,
            },
        );
        assert!(fx.row && fx.reload && fx.notify.is_some());
        assert!(v.rows[0].subtitle.ends_with("· /dev/sr1"), "{:?}", v.rows);
        assert_eq!(v.cards[0].discs, 1);
        assert_eq!(v.cards[0].last.as_deref(), Some("WEDDING: done"));
        v.event(Some(1), &found("WEDDING"));
        v.event(
            Some(1),
            &BatchEvent::Skipped {
                label: "WEDDING".into(),
                matched: Some("a".into()),
                reason: "the same disc is being read in /dev/sr1 right now".into(),
                outcome: Outcome::Duplicate,
            },
        );
        v.event(
            Some(1),
            &BatchEvent::Attention {
                reason: "3 discs in a row could not be loaded".into(),
            },
        );
        v.event(
            Some(1),
            &BatchEvent::DriveDone {
                reason: "needs attention".into(),
                attention: true,
            },
        );
        assert_eq!(v.cards[1].state, DriveState::Attention);
        assert_eq!(v.cards[1].status(), "Needs attention");
        assert!(v.cards[1].detail().starts_with("3 discs in a row"));
        assert_eq!(v.totals(), "1 archived · 1 already in the library");
        let one = BatchView::new(&drives[..1]);
        assert!(!one.multi());
        assert_eq!(one.totals(), "No discs yet");
    }

    #[test]
    fn a_report_for_the_page() {
        use drivesalvage_archive::batch::{DriveUsed, ReportDisc};
        use drivesalvage_archive::State;
        let mut r = BatchReport::new("20261222-101500".into(), "run", "drivesalvage 1".into());
        r.name = Some("Box 3".into());
        r.ended = Some("2026-12-22T11:00:00Z".into());
        r.reason = Some("no new disc arrived".into());
        r.drives.push(DriveUsed {
            path: "/dev/sr1".into(),
            vendor: "DSTEST".into(),
            model: "VDRIVE".into(),
            firmware: "1.0".into(),
            serial: None,
            discs: 1,
            attention: Some("3 failed loads".into()),
        });
        r.push(ReportDisc {
            outcome: Outcome::Done,
            time: "2026-12-22T10:20:00Z".into(),
            drive: "/dev/sr1".into(),
            id: Some("a".into()),
            label: "WEDDING".into(),
            folder: Some("discs/a".into()),
            state: Some(State::Complete),
            text: "every file intact".into(),
            image: None,
            image_sha256: Some("ab".repeat(32)),
            matched: None,
            protection: None,
            seconds: 60.0,
        });
        let v = report_view(&r);
        assert!(v.title.contains("Box 3"), "{}", v.title);
        assert!(v.drives[0].2 && v.drives[0].1.contains("Needs attention"));
        assert!(v.discs[0].subtitle.contains("image SHA-256 abababab"));
        assert!(v.properties.iter().any(|p| p.0 == "Ended"));
        let (t, sub) = report_line(&r);
        assert_eq!(t, v.title);
        assert!(sub.contains("a drive needed attention"));
    }
}
