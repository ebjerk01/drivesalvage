// SPDX-License-Identifier: GPL-3.0-or-later
//! The background service's core: the job queue (kept across restarts),
//! the disc watcher, the batch runner, the live state of each drive, and
//! the API's commands. No socket here ([`super::server`] serves it), so the
//! whole service runs in-process in tests with fake drives.
//!
//! - **Watcher**: while no batch runs and intake is on, every
//!   `poll_seconds` it asks each drive whether a disc is in (TEST UNIT
//!   READY, the batch engine's own check). A disc in a drive that was empty
//!   since the last batch (or since the service started) queues a batch on
//!   every drive of the service; that batch ends when no new disc arrives
//!   for `idle_minutes`. Polling, not udev: it needs no extra permission,
//!   sees vhba and real drives alike, and costs one command per drive and
//!   poll.
//! - **Runner**: takes queued jobs one after the other and runs them with
//!   [`runner::run_drives`]; the library lock keeps the app and the service
//!   from running batches on one library at once.
//! - **State** (`service-state.json`): the queue, the last jobs, "intake
//!   paused" and the limits. A job that was running when the service
//!   stopped is queued again at the next start (its disc's project
//!   resumes).
//!
//! Provenance: original code over the archive engine.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use drivesalvage_archive::batch::{self, Counts, Outcome};
use drivesalvage_archive::preset::{self, Preset};
use drivesalvage_archive::{clock, search, Catalogue, Library};

use super::api::{code, ApiError, Request, StartArgs, API_VERSION, COMMANDS};
use super::config::ServiceConfig;
use crate::archive::runner::{self, DriveMaker};
use crate::archive::{engine, event_line, BatchControl, BatchEvent, BatchHooks, RunArgs};
use crate::optical;

/// Jobs kept in the history.
const HISTORY: usize = 100;
/// The most jobs waiting.
const MAX_QUEUE: usize = 100;
/// A job requeued by this many restarts in a row fails instead.
const MAX_RESTARTS: u32 = 3;
/// Lines a subscriber may fall behind before it is dropped.
const SUB_BACKLOG: usize = 1024;

/// Makes a drive for a batch (on its worker's thread).
pub type MakeDrive = Arc<dyn Fn(&Path) -> DriveMaker<'static> + Send + Sync>;
/// Asks or does something with one drive.
pub type DriveFn<T> = Arc<dyn Fn(&Path) -> Result<T, String> + Send + Sync>;
/// Lists the optical drives (of a vendor).
pub type ListDrives = Arc<dyn Fn(Option<&str>) -> Vec<PathBuf> + Send + Sync>;
/// Adjusts a batch's settings.
pub type Tune = Arc<dyn Fn(&mut RunArgs) + Send + Sync>;

/// What the service needs from the system (tests give fakes).
#[derive(Clone)]
pub struct Env {
    /// A drive for a batch, made on its worker's thread.
    pub drive: MakeDrive,
    /// Whether a disc is in the drive (the watcher).
    pub present: DriveFn<bool>,
    /// Opens the tray.
    pub eject: DriveFn<String>,
    /// Every optical drive (of a vendor), for "all drives".
    pub all_drives: ListDrives,
    pub state_file: PathBuf,
    /// The alert settings folder.
    pub alerts_dir: PathBuf,
    /// Adjusts a batch's settings last (tests: short polls).
    pub tune: Option<Tune>,
    /// The service's log (standard error: the journal).
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl Env {
    /// Real (and vhba) drives on Linux, with the default paths.
    #[cfg(target_os = "linux")]
    pub fn linux() -> Env {
        use engine::LinuxDrive;
        let timeout_s = optical::DEFAULT_TIMEOUT_S;
        Env {
            drive: Arc::new(move |p: &Path| {
                let path = p.to_path_buf();
                Box::new(move || Box::new(LinuxDrive { path, timeout_s }) as Box<dyn engine::Drive>)
                    as DriveMaker<'static>
            }),
            present: Arc::new(move |p: &Path| {
                let mut d = LinuxDrive {
                    path: p.to_path_buf(),
                    timeout_s: 10,
                };
                engine::disc_present(&mut d)
            }),
            eject: Arc::new(move |p: &Path| {
                let mut d = LinuxDrive {
                    path: p.to_path_buf(),
                    timeout_s,
                };
                engine::Drive::eject(&mut d)
            }),
            all_drives: Arc::new(engine::optical_drives),
            state_file: super::config::state_file(),
            alerts_dir: drivesalvage_notify::config::dir(),
            tune: None,
            log: Arc::new(|m: &str| {
                eprintln!("{} drivesalvage service: {m}", clock::now_rfc3339())
            }),
        }
    }
}

/// A queued, running or finished batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    /// `run` or `retry`.
    pub kind: String,
    /// `disc` (a disc was inserted) or `api` (asked for).
    pub source: String,
    #[serde(default)]
    pub drives: Vec<PathBuf>,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub disc: Option<String>,
    #[serde(default)]
    pub limits: Option<Preset>,
    /// `queued`, `running`, `done`, `stopped`, `failed` or `cancelled`.
    pub state: String,
    pub created: String,
    #[serde(default)]
    pub started: Option<String>,
    #[serde(default)]
    pub ended: Option<String>,
    /// The batch's id (its report).
    #[serde(default)]
    pub batch: Option<String>,
    /// How it ended, or why it failed.
    #[serde(default)]
    pub result: Option<String>,
    /// Times a restart of the service put it back in the queue.
    #[serde(default)]
    pub restarts: u32,
}

/// What the service keeps across restarts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Queued and running jobs, in order.
    pub queue: Vec<Job>,
    /// Finished jobs, oldest first.
    pub history: Vec<Job>,
    pub intake_paused: bool,
    /// Limits for every disc from now on (a partial preset).
    pub limits: Option<Preset>,
    /// The last batch's `batch_ended` line.
    pub last_batch: Option<Value>,
    /// Job numbers given so far.
    pub counter: u64,
}

impl State {
    /// Reads the state; a missing file is empty, a damaged one is set aside
    /// (`.bad`) and reported. Jobs that were running are queued again.
    pub fn load(path: &Path) -> (State, Option<String>) {
        let mut note = None;
        let mut s = match std::fs::read(path) {
            Ok(b) => match serde_json::from_slice::<State>(&b) {
                Ok(s) => s,
                Err(e) => {
                    let bad = path.with_extension("json.bad");
                    let _ = std::fs::rename(path, &bad);
                    note = Some(format!(
                        "{} was damaged ({e}); kept as {} and started empty",
                        path.display(),
                        bad.display()
                    ));
                    State::default()
                }
            },
            Err(_) => State::default(),
        };
        let mut failed = Vec::new();
        for j in &mut s.queue {
            if j.state == "running" {
                j.restarts += 1;
                j.state = "queued".into();
                j.started = None;
                if j.restarts > MAX_RESTARTS {
                    j.state = "failed".into();
                    j.result = Some(format!(
                        "stopped by {MAX_RESTARTS} restarts of the service in a row"
                    ));
                    j.ended = Some(clock::now_rfc3339());
                    failed.push(j.clone());
                }
            }
        }
        s.queue.retain(|j| j.state == "queued");
        s.history.extend(failed);
        (s, note)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        drivesalvage_archive::fsutil::write_json(path, self)
    }

    fn finish(&mut self, mut j: Job) {
        self.queue.retain(|q| q.id != j.id);
        j.ended.get_or_insert_with(clock::now_rfc3339);
        self.history.push(j);
        let n = self.history.len();
        if n > HISTORY {
            self.history.drain(..n - HISTORY);
        }
    }
}

/// One drive as the service sees it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DriveLive {
    pub path: PathBuf,
    /// `idle` (no batch), `waiting`, `working`, `stopping`, `attention` or
    /// `done`.
    pub state: String,
    /// The disc being worked on.
    pub disc: Option<String>,
    pub step: String,
    /// Read progress: sectors done, total, failed.
    pub progress: Option<[u64; 3]>,
    pub attention: Option<String>,
    /// The last disc: its label and outcome.
    pub last: Option<String>,
    /// Discs this drive did in the current batch.
    pub discs: u32,
    pub model: Option<String>,
}

/// The running batch.
struct Running {
    job: String,
    stop: AtomicBool,
    control: BatchControl,
    args: RunArgs,
    batch: Mutex<Option<String>>,
    counts: Mutex<Counts>,
    started: String,
    /// When each drive's read progress was last sent.
    sent: Mutex<Vec<Option<Instant>>>,
    /// Per drive: the batch took the disc in it and did not get it out
    /// (no eject, or the tray did not open).
    holds: Mutex<Vec<bool>>,
}

/// Fans event lines out to subscribers; one that falls behind is dropped
/// (it reconnects and reads `status`).
#[derive(Default)]
struct Hub {
    subs: Mutex<Vec<SyncSender<Arc<str>>>>,
}

impl Hub {
    fn publish(&self, v: &Value) {
        let line: Arc<str> = v.to_string().into();
        lock(&self.subs).retain(|s| match s.try_send(line.clone()) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        });
    }

    fn subscribe(&self) -> Receiver<Arc<str>> {
        let (tx, rx) = mpsc::sync_channel(SUB_BACKLOG);
        lock(&self.subs).push(tx);
        rx
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

struct Inner {
    env: Env,
    cfg_path: Option<PathBuf>,
    cfg: Mutex<ServiceConfig>,
    state: Mutex<State>,
    live: Mutex<Vec<DriveLive>>,
    /// Per drive: a disc in it starts a batch (it was empty since the last
    /// batch, or since the start).
    armed: Mutex<BTreeMap<PathBuf, bool>>,
    running: Mutex<Option<Arc<Running>>>,
    hub: Hub,
    wake: (Mutex<u64>, Condvar),
    shutdown: AtomicBool,
    started: String,
}

/// The background service (cheap to clone: one shared core).
#[derive(Clone)]
pub struct Service(Arc<Inner>);

impl Service {
    /// The service with `cfg` (re-read from `cfg_path` before each batch
    /// and poll, when given) and the state in `env.state_file`.
    pub fn new(env: Env, cfg_path: Option<PathBuf>, cfg: ServiceConfig) -> Service {
        let (state, note) = State::load(&env.state_file);
        if let Some(n) = note {
            (env.log)(&n);
        }
        let s = Service(Arc::new(Inner {
            env,
            cfg_path,
            cfg: Mutex::new(cfg),
            state: Mutex::new(state),
            live: Mutex::new(Vec::new()),
            armed: Mutex::new(BTreeMap::new()),
            running: Mutex::new(None),
            hub: Hub::default(),
            wake: (Mutex::new(0), Condvar::new()),
            shutdown: AtomicBool::new(false),
            started: clock::now_rfc3339(),
        }));
        s.save();
        s.refresh_drives();
        s
    }

    fn log(&self, m: &str) {
        (self.0.env.log)(m);
    }

    /// The settings, re-read from their file when it changed.
    pub fn config(&self) -> ServiceConfig {
        if let Some(p) = &self.0.cfg_path {
            match ServiceConfig::load(p) {
                Ok(c) => *lock(&self.0.cfg) = c,
                Err(e) => self.log(&format!("settings: {e}; keeping the last good ones")),
            }
        }
        lock(&self.0.cfg).clone()
    }

    /// The service's drives.
    pub fn drives(&self, cfg: &ServiceConfig) -> Vec<PathBuf> {
        if cfg.drives.is_empty() {
            (self.0.env.all_drives)(cfg.drive_vendor.as_deref())
        } else {
            cfg.drives.clone()
        }
    }

    fn refresh_drives(&self) -> Vec<PathBuf> {
        let drives = self.drives(&self.config());
        let mut live = lock(&self.0.live);
        let old = std::mem::take(&mut *live);
        for p in &drives {
            live.push(
                old.iter()
                    .find(|d| &d.path == p)
                    .cloned()
                    .unwrap_or(DriveLive {
                        path: p.clone(),
                        state: "idle".into(),
                        ..DriveLive::default()
                    }),
            );
        }
        drives
    }

    fn save(&self) {
        if let Err(e) = lock(&self.0.state).save(&self.0.env.state_file) {
            self.log(&format!("cannot save the queue: {e}"));
        }
    }

    fn wake(&self) {
        let (m, c) = &self.0.wake;
        *lock(m) += 1;
        c.notify_all();
    }

    /// Sleeps up to `d`, or until woken or shut down.
    fn nap(&self, d: Duration) {
        let (m, c) = &self.0.wake;
        let g = lock(m);
        let n = *g;
        let _ = c.wait_timeout_while(g, d, |v| *v == n && !self.0.shutdown.load(Ordering::SeqCst));
    }

    fn publish(&self, v: Value) {
        self.0.hub.publish(&v);
    }

    fn service_event(&self, event: &str, mut data: Value) {
        data["type"] = "service".into();
        data["event"] = event.into();
        data["time"] = clock::now_rfc3339().into();
        self.publish(data);
    }

    /// A stream of event lines (the batch's JSONL lines with `job`, and
    /// `service` lines).
    pub fn subscribe(&self) -> Receiver<Arc<str>> {
        self.0.hub.subscribe()
    }

    pub fn is_shut_down(&self) -> bool {
        self.0.shutdown.load(Ordering::SeqCst)
    }

    /// Starts the runner and the watcher.
    pub fn start_threads(&self) -> Vec<JoinHandle<()>> {
        let r = self.clone();
        let w = self.clone();
        vec![
            std::thread::Builder::new()
                .name("service-runner".into())
                .spawn(move || r.runner())
                .expect("a thread"),
            std::thread::Builder::new()
                .name("service-watcher".into())
                .spawn(move || w.watcher())
                .expect("a thread"),
        ]
    }

    /// Stops: the running batch stops between steps (its job is queued
    /// again for the next start); the threads end.
    pub fn shutdown(&self) {
        // The batch sees it through its stop check; its own stop flag stays
        // for a person's stop (which ends the job instead of keeping it).
        self.0.shutdown.store(true, Ordering::SeqCst);
        self.wake();
    }

    fn runner(&self) {
        while !self.is_shut_down() {
            let job = {
                let mut st = lock(&self.0.state);
                if st.intake_paused {
                    None
                } else if let Some(j) = st.queue.iter_mut().find(|j| j.state == "queued") {
                    j.state = "running".into();
                    j.started = Some(clock::now_rfc3339());
                    Some(j.clone())
                } else {
                    None
                }
            };
            match job {
                Some(j) => {
                    self.save();
                    self.run_job(j);
                }
                None => self.nap(Duration::from_secs(1)),
            }
        }
    }

    fn watcher(&self) {
        while !self.is_shut_down() {
            let cfg = self.config();
            self.nap(Duration::from_secs(cfg.poll_seconds.clamp(1, 3600)));
            if self.is_shut_down() {
                break;
            }
            let drives = self.refresh_drives();
            let busy = {
                let st = lock(&self.0.state);
                st.intake_paused || !st.queue.is_empty()
            } || lock(&self.0.running).is_some();
            if busy || cfg.library.is_none() {
                continue;
            }
            let mut found = None;
            for d in &drives {
                let here = (self.0.env.present)(d);
                let mut armed = lock(&self.0.armed);
                let a = armed.entry(d.clone()).or_insert(true);
                match here {
                    Ok(true) if *a => found = found.or(Some(d.clone())),
                    Ok(false) => *a = true,
                    _ => {}
                }
            }
            if let Some(d) = found {
                self.log(&format!("a disc in {}: starting a batch", d.display()));
                let _ = self.enqueue(StartArgs::default(), "disc");
            }
        }
    }

    /// Queues a job; the same caller id gives the same job.
    fn enqueue(&self, a: StartArgs, source: &str) -> Result<(Job, bool), ApiError> {
        let mut st = lock(&self.0.state);
        if let Some(id) = &a.job {
            if let Some(j) = st
                .queue
                .iter()
                .chain(st.history.iter())
                .find(|j| &j.id == id)
            {
                return Ok((j.clone(), false));
            }
        }
        if st.queue.len() >= MAX_QUEUE {
            return Err(ApiError::new(
                code::BUSY,
                format!("{MAX_QUEUE} batches are waiting already"),
            ));
        }
        st.counter += 1;
        let id = a
            .job
            .clone()
            .unwrap_or_else(|| format!("job-{}", st.counter));
        let j = Job {
            id,
            kind: if a.retry || a.disc.is_some() {
                "retry".into()
            } else {
                "run".into()
            },
            source: source.into(),
            drives: a.drives,
            preset: a.preset,
            name: a.name,
            disc: a.disc,
            limits: a.limits,
            state: "queued".into(),
            created: clock::now_rfc3339(),
            started: None,
            ended: None,
            batch: None,
            result: None,
            restarts: 0,
        };
        st.queue.push(j.clone());
        drop(st);
        self.save();
        self.service_event("job_queued", json!({"job": j}));
        self.wake();
        Ok((j, true))
    }

    /// The batch settings of a job.
    fn job_args(&self, j: &Job, cfg: &ServiceConfig) -> Result<RunArgs, String> {
        let lib = cfg.library.clone().ok_or(
            "no library is set: `drivesalvage service config set library DIR` (or the app's \
             settings)",
        )?;
        let drives = if j.drives.is_empty() {
            self.drives(cfg)
        } else {
            j.drives.clone()
        };
        if drives.is_empty() {
            return Err("no optical drive found".into());
        }
        let mut a = RunArgs::new(drives[0].clone(), lib.clone());
        a.drives = drives;
        if let Some(name) = j.preset.as_ref().or(cfg.preset.as_ref()) {
            let l = Library::open(&lib, false).map_err(|e| format!("preset {name}: {e}"))?;
            let p = preset::get(&l, name)?;
            a.apply_preset(&p)?;
            a.preset = Some(p.name);
        }
        a.wait_seconds = Some((cfg.idle_minutes * 60.0).round().max(1.0) as u64);
        if let Some(p) = &j.limits {
            a.apply_preset(p)?;
        }
        a.retry_only = j.kind == "retry";
        a.only_disc = j.disc.clone();
        a.name = j
            .name
            .clone()
            .or_else(|| (j.source == "disc").then(|| "Background: discs as they come".to_owned()));
        a.alerts = cfg.alerts.then(|| self.0.env.alerts_dir.clone());
        a.names = cfg.names;
        a.loader = cfg.loader.clone();
        if let Some(t) = &self.0.env.tune {
            t(&mut a);
        }
        Ok(a)
    }

    fn end_job(&self, mut j: Job, state: &str, result: String) {
        j.state = state.into();
        j.result = Some(result);
        j.ended = Some(clock::now_rfc3339());
        lock(&self.0.state).finish(j.clone());
        self.save();
        self.service_event("job_ended", json!({"job": j}));
    }

    fn run_job(&self, mut j: Job) {
        let cfg = self.config();
        let a = match self.job_args(&j, &cfg) {
            Ok(a) => a,
            Err(e) => {
                self.log(&format!("{}: {e}", j.id));
                self.disarm(&self.drives(&cfg));
                return self.end_job(j, "failed", e);
            }
        };
        let (paused, limits) = {
            let st = lock(&self.0.state);
            (st.intake_paused, st.limits.clone())
        };
        let run = Arc::new(Running {
            job: j.id.clone(),
            stop: AtomicBool::new(false),
            control: BatchControl::default(),
            args: a.clone(),
            batch: Mutex::new(None),
            counts: Mutex::new(Counts::default()),
            started: clock::now_rfc3339(),
            sent: Mutex::new(vec![None; a.drives.len()]),
            holds: Mutex::new(vec![false; a.drives.len()]),
        });
        run.control.set_hold(paused);
        if run.control.set_limits(&a, limits).is_err() {
            self.log("the saved limits do not fit this batch; ignored");
        }
        {
            let mut live = lock(&self.0.live);
            for d in live.iter_mut() {
                if a.drives.contains(&d.path) {
                    *d = DriveLive {
                        path: d.path.clone(),
                        state: "waiting".into(),
                        model: d.model.clone(),
                        ..DriveLive::default()
                    };
                }
            }
        }
        *lock(&self.0.running) = Some(run.clone());
        self.log(&format!(
            "{}: batch on {} into {}",
            j.id,
            a.drives
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            a.library.display()
        ));
        self.service_event("job_started", json!({"job": j}));
        // A desktop automount or gvfs-cdda holding a drive makes raw reads
        // fail as "busy": say so in the log (never released unattended).
        for d in &a.drives {
            let c = crate::desktop::claim(d, false);
            for m in c.probe.iter().chain(&c.still_used) {
                self.log(&format!("{}: {m}", j.id));
            }
        }
        let makers: Vec<DriveMaker> = a.drives.iter().map(|d| (self.0.env.drive)(d)).collect();
        let stop = || run.stop.load(Ordering::SeqCst) || self.is_shut_down();
        let mut events = |d: Option<usize>, e: BatchEvent| self.on_event(&run, d, e);
        let mut log = |f: &Path, ev: &str, v: Value| engine::folder_log(f, ev, v);
        let mut hooks = BatchHooks::new(&stop, &mut events, &mut log);
        hooks.control = Some(&run.control);
        let r = runner::run_drives(&a, makers, &mut hooks);
        *lock(&self.0.running) = None;
        // A disc the batch handled and that is still in its drive starts no
        // new batch until the drive was empty; a disc that came after the
        // drive stopped waiting does.
        let held: Vec<PathBuf> = a
            .drives
            .iter()
            .zip(lock(&run.holds).iter())
            .filter(|(_, h)| **h)
            .map(|(d, _)| d.clone())
            .collect();
        self.disarm(&held);
        {
            let mut live = lock(&self.0.live);
            for d in live.iter_mut().filter(|d| a.drives.contains(&d.path)) {
                if d.state != "attention" {
                    d.state = "idle".into();
                }
                d.disc = None;
                d.progress = None;
            }
        }
        j.batch = lock(&run.batch).clone();
        match r {
            // Stopped by the service's own stop: the job goes on at the
            // next start.
            Ok(_) if self.is_shut_down() && !run.stop.load(Ordering::SeqCst) => {
                j.state = "running".into();
                {
                    let mut st = lock(&self.0.state);
                    if let Some(q) = st.queue.iter_mut().find(|q| q.id == j.id) {
                        *q = j.clone();
                    }
                }
                self.save();
            }
            Ok(s) if s.ended == "stopped" => self.end_job(j, "stopped", s.ended),
            Ok(s) => self.end_job(j, "done", s.ended),
            Err(e) => {
                self.log(&format!("{}: {e}", j.id));
                self.end_job(j, "failed", e);
            }
        }
        self.wake();
    }

    /// Drives just used: a disc still in them does not start a batch until
    /// the drive was empty.
    fn disarm(&self, drives: &[PathBuf]) {
        let mut armed = lock(&self.0.armed);
        for d in drives {
            armed.insert(d.clone(), false);
        }
    }

    fn on_event(&self, run: &Running, d: Option<usize>, e: BatchEvent) {
        let path = d.and_then(|i| run.args.drives.get(i)).cloned();
        if let BatchEvent::Read { event, .. } = &e {
            // Read progress at most every 250 ms per drive; single sector
            // failures are in the disc's own log.
            let optical::Event::Progress {
                done,
                total,
                failed,
                ..
            } = event
            else {
                return;
            };
            let Some(i) = d else { return };
            {
                let mut sent = lock(&run.sent);
                let Some(t) = sent.get_mut(i) else { return };
                if t.is_some_and(|t| t.elapsed() < Duration::from_millis(250)) && done != total {
                    return;
                }
                *t = Some(Instant::now());
            }
            let _ = self.live_mut(path.as_deref(), |l| {
                l.progress = Some([*done, *total, *failed]);
            });
        } else {
            self.track(run, path.as_deref(), &e);
        }
        let mut v = event_line(&run.args, d, &e);
        v["job"] = run.job.clone().into();
        if let BatchEvent::BatchEnded { .. } = &e {
            lock(&self.0.state).last_batch = Some(v.clone());
            self.save();
        }
        self.publish(v);
    }

    fn live_mut(&self, path: Option<&Path>, f: impl FnOnce(&mut DriveLive)) -> Option<()> {
        let path = path?;
        let mut live = lock(&self.0.live);
        let l = live.iter_mut().find(|l| l.path == path)?;
        f(l);
        Some(())
    }

    fn track(&self, run: &Running, path: Option<&Path>, e: &BatchEvent) {
        if let Some(i) = path.and_then(|p| run.args.drives.iter().position(|d| d == p)) {
            match e {
                BatchEvent::Found { .. } => lock(&run.holds)[i] = true,
                BatchEvent::Ejected { how: Ok(_) } => lock(&run.holds)[i] = false,
                _ => {}
            }
        }
        let count = |o: Outcome| lock(&run.counts).add(o);
        match e {
            BatchEvent::BatchStarted { batch, .. } => *lock(&run.batch) = Some(batch.clone()),
            BatchEvent::Done { state, .. } => count(Outcome::of_state(*state)),
            BatchEvent::Skipped { outcome, .. } => count(*outcome),
            BatchEvent::Refused { .. } => count(Outcome::Refused),
            BatchEvent::Failed { .. } => count(Outcome::Failed),
            _ => {}
        }
        let stopping = path.is_some_and(|p| {
            run.args
                .drives
                .iter()
                .position(|d| d == p)
                .is_some_and(|i| run.control.drive_stopped(i))
        });
        self.live_mut(path, |l| match e {
            BatchEvent::DriveFound { info } => {
                let m = format!("{} {}", info.vendor, info.model);
                l.model = Some(m.trim().to_owned()).filter(|m| !m.is_empty());
            }
            BatchEvent::Waiting { state } => {
                l.state = if stopping { "stopping" } else { "waiting" }.into();
                l.disc = None;
                l.progress = None;
                l.step = state.clone();
            }
            BatchEvent::Found { label, .. } => {
                l.state = "working".into();
                l.disc = Some(label.clone());
                l.progress = None;
                l.step = "Identifying".into();
            }
            BatchEvent::Step { step, .. } => {
                l.step = step.clone();
                l.progress = None;
            }
            BatchEvent::Decision { reason, .. } => l.step = reason.clone(),
            BatchEvent::Done { label, state, .. } => {
                l.discs += 1;
                l.last = Some(format!("{label}: {}", state.describe()));
                l.disc = None;
                l.progress = None;
            }
            BatchEvent::Skipped { label, outcome, .. } => {
                l.discs += 1;
                l.last = Some(format!("{label}: {}", outcome.describe().to_lowercase()));
            }
            BatchEvent::Refused { label, .. } => {
                l.discs += 1;
                l.last = Some(format!("{label}: refused (copy protection)"));
            }
            BatchEvent::Failed { label, error } => {
                l.discs += 1;
                l.last = Some(format!("{label}: failed ({error})"));
            }
            BatchEvent::Attention { reason } => {
                l.state = "attention".into();
                l.attention = Some(reason.clone());
            }
            BatchEvent::DriveDone { reason, attention } => {
                if !*attention {
                    l.state = "done".into();
                }
                l.disc = None;
                l.progress = None;
                l.step = format!("Ended: {reason}");
            }
            _ => {}
        });
    }

    /// What `status` answers.
    pub fn status(&self) -> Value {
        let cfg = lock(&self.0.cfg).clone();
        let st = lock(&self.0.state).clone();
        let running = lock(&self.0.running).clone();
        let batch = running.map(|r| {
            json!({
                "job": r.job,
                "batch": *lock(&r.batch),
                "name": r.args.name,
                "kind": if r.args.retry_only { "retry" } else { "run" },
                "started": r.started,
                "drives": r.args.drives,
                "counts": *lock(&r.counts),
                "stopping": r.stop.load(Ordering::SeqCst),
                "limits": r.control.limits(),
            })
        });
        let recent: Vec<&Job> = st.history.iter().rev().take(10).collect();
        json!({
            "api_version": API_VERSION,
            "version": crate::VERSION,
            "pid": std::process::id(),
            "started": self.0.started,
            "library": cfg.library,
            "preset": cfg.preset,
            "intake": if st.intake_paused { "paused" } else { "on" },
            "alerts": cfg.alerts,
            "names": cfg.names,
            "loader": cfg.loader,
            "idle_minutes": cfg.idle_minutes,
            "drives": *lock(&self.0.live),
            "batch": batch,
            "queue": st.queue,
            "recent": recent,
            "last_batch": st.last_batch,
            "limits": st.limits,
        })
    }

    fn library(&self) -> Result<Library, ApiError> {
        let lib = lock(&self.0.cfg)
            .library
            .clone()
            .ok_or_else(|| ApiError::new(code::NOT_READY, "no library is set"))?;
        if !Library::is_library(&lib) {
            return Err(ApiError::new(
                code::NOT_FOUND,
                "the library has no discs yet",
            ));
        }
        Library::open(&lib, false).map_err(|e| ApiError::new(code::FAILED, e))
    }

    fn drive_index(&self, drive: &Path) -> Result<(), ApiError> {
        if lock(&self.0.live).iter().any(|l| l.path == drive) {
            Ok(())
        } else {
            Err(ApiError::new(
                code::NOT_FOUND,
                format!("{} is not one of the service's drives", drive.display()),
            ))
        }
    }

    /// Executes one request (everything but `subscribe`, which the server
    /// handles).
    pub fn handle(&self, r: Request) -> Result<Value, ApiError> {
        match r {
            Request::Hello => Ok(json!({
                "api_version": API_VERSION,
                "tool": crate::TOOL,
                "version": crate::VERSION,
                "commands": COMMANDS,
            })),
            Request::Status => Ok(self.status()),
            Request::Start(a) => {
                let cfg = self.config();
                if cfg.library.is_none() {
                    return Err(ApiError::new(code::NOT_READY, "no library is set"));
                }
                for d in &a.drives {
                    self.drive_index(d)?;
                }
                if let Some(p) = &a.limits {
                    RunArgs::new(PathBuf::from("/dev/null"), PathBuf::new())
                        .apply_preset(p)
                        .map_err(ApiError::bad)?;
                }
                let (j, created) = self.enqueue(a, "api")?;
                Ok(json!({"job": j, "created": created}))
            }
            Request::Stop { job, clear_queue } => {
                let running = lock(&self.0.running).clone();
                let mut stopping = false;
                if let Some(r) = &running {
                    if job.as_ref().is_none_or(|j| *j == r.job) {
                        r.stop.store(true, Ordering::SeqCst);
                        stopping = true;
                    }
                }
                let mut cancelled = Vec::new();
                {
                    let mut st = lock(&self.0.state);
                    let take: Vec<Job> = st
                        .queue
                        .iter()
                        .filter(|q| {
                            q.state == "queued"
                                && (clear_queue || job.as_ref().is_some_and(|j| *j == q.id))
                        })
                        .cloned()
                        .collect();
                    for mut q in take {
                        q.state = "cancelled".into();
                        q.result = Some("cancelled".into());
                        cancelled.push(q.id.clone());
                        st.finish(q);
                    }
                    if let Some(j) = &job {
                        let known = stopping
                            || cancelled.contains(j)
                            || st.history.iter().any(|h| &h.id == j);
                        if !known {
                            return Err(ApiError::new(code::NOT_FOUND, format!("no job {j}")));
                        }
                    }
                }
                self.save();
                if stopping || !cancelled.is_empty() {
                    self.service_event(
                        "stop",
                        json!({"job": running.map(|r| r.job.clone()), "cancelled": cancelled}),
                    );
                }
                self.wake();
                Ok(json!({"stopping": stopping, "cancelled": cancelled}))
            }
            Request::StopDrive { drive } => {
                self.drive_index(&drive)?;
                let running = lock(&self.0.running).clone();
                let i = running
                    .as_ref()
                    .and_then(|r| r.args.drives.iter().position(|d| *d == drive));
                match (running, i) {
                    (Some(r), Some(i)) => {
                        r.control.stop_drive(i);
                        self.live_mut(Some(&drive), |l| {
                            if l.state != "done" {
                                l.state = "stopping".into();
                            }
                        });
                        self.service_event("drive_stop", json!({"drive": drive, "job": r.job}));
                        Ok(json!({"drive": drive, "stopping": true}))
                    }
                    _ => Ok(json!({"drive": drive, "stopping": false,
                                   "note": "no batch is using this drive"})),
                }
            }
            Request::Eject { drive } => {
                self.drive_index(&drive)?;
                let working = lock(&self.0.live)
                    .iter()
                    .any(|l| l.path == drive && l.state == "working");
                if working {
                    return Err(ApiError::new(
                        code::BUSY,
                        "the drive is working on a disc; stop it first (stop_drive)",
                    ));
                }
                match (self.0.env.eject)(&drive) {
                    Ok(how) => Ok(json!({"drive": drive, "ejected": true, "how": how})),
                    Err(e) => Err(ApiError::new(code::FAILED, e)),
                }
            }
            Request::Pause | Request::Resume => {
                let paused = matches!(r, Request::Pause);
                let changed = {
                    let mut st = lock(&self.0.state);
                    let c = st.intake_paused != paused;
                    st.intake_paused = paused;
                    c
                };
                if let Some(run) = lock(&self.0.running).as_ref() {
                    run.control.set_hold(paused);
                }
                if changed {
                    self.save();
                    self.service_event(
                        "intake",
                        json!({"intake": if paused { "paused" } else { "on" }}),
                    );
                }
                self.wake();
                Ok(json!({"intake": if paused { "paused" } else { "on" }, "changed": changed}))
            }
            Request::Batches { limit } => {
                let l = match self.library() {
                    Ok(l) => l,
                    Err(e) if e.code == code::NOT_FOUND => return Ok(json!([])),
                    Err(e) => return Err(e),
                };
                let v = batch::list(&l).map_err(|e| ApiError::new(code::FAILED, e))?;
                let rows: Vec<Value> = v
                    .iter()
                    .rev()
                    .take(limit)
                    .map(|r| {
                        json!({
                            "id": r.id, "name": r.name, "kind": r.kind, "title": r.title(),
                            "started": r.started, "ended": r.ended, "reason": r.reason,
                            "discs": r.counts.total(), "counts": r.counts,
                            "summary": r.counts_line(),
                            "report_html": batch::dir(&l).join(format!("{}.html", r.id)),
                        })
                    })
                    .collect();
                Ok(json!(rows))
            }
            Request::Batch { id } => {
                let l = self.library()?;
                let r = batch::load(&l, &id).map_err(|e| ApiError::new(code::NOT_FOUND, e))?;
                let mut v = serde_json::to_value(&r).unwrap_or_default();
                v["report_html"] = json!(batch::dir(&l).join(format!("{}.html", r.id)));
                Ok(v)
            }
            Request::Search { words, kind, limit } => {
                let l = match self.library() {
                    Ok(l) => l,
                    Err(e) if e.code == code::NOT_FOUND => return Ok(json!([])),
                    Err(e) => return Err(e),
                };
                let cat = Catalogue::load(&l).map_err(|e| ApiError::new(code::FAILED, e))?;
                let kind = kind
                    .as_deref()
                    .and_then(drivesalvage_archive::model::Kind::parse);
                let hits = search::search(&cat.entries, &words, kind);
                let rows: Vec<Value> = hits
                    .iter()
                    .take(limit)
                    .map(|h| {
                        json!({
                            "id": h.id, "name": h.name, "folder": h.folder,
                            "whole_disc": h.whole_disc, "files_total": h.files.len(),
                            "files": h.files.iter().take(50).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                Ok(json!(rows))
            }
            Request::Limits { set, clear } => {
                let running = lock(&self.0.running).clone();
                if set.is_some() || clear {
                    let base = running.as_ref().map_or_else(
                        || RunArgs::new(PathBuf::from("/dev/null"), PathBuf::new()),
                        |r| r.args.clone(),
                    );
                    let new = if clear { None } else { set };
                    if let Some(p) = &new {
                        base.clone().apply_preset(p).map_err(ApiError::bad)?;
                    }
                    if let Some(r) = &running {
                        r.control
                            .set_limits(&base, new.clone())
                            .map_err(ApiError::bad)?;
                    }
                    let changed = {
                        let mut st = lock(&self.0.state);
                        let c = st.limits != new;
                        st.limits = new.clone();
                        c
                    };
                    if changed {
                        self.save();
                        self.service_event("limits", json!({"limits": new}));
                    }
                }
                Ok(json!({"limits": lock(&self.0.state).limits}))
            }
            Request::Subscribe => Err(ApiError::bad(
                "subscribe needs a connection of its own (the server handles it)",
            )),
        }
    }
}
