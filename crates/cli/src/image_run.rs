// SPDX-License-Identifier: GPL-3.0-or-later
//! `image` without `--dry-run`: image a source with the native engine (default)
//! or with external GNU ddrescue (`--engine ddrescue`).
//!
//! Provenance: original code over `drivesalvage-image` (written from the public
//! GNU ddrescue manual and Linux man pages) and, for the SMART snapshots of a
//! device source, the same read-only collection as `drivesalvage logs`.
//!
//! # Safety
//!
//! - **Device gate.** A block-device source is refused before anything else
//!   happens unless `--allow-device-source` is given: reading a real drive needs
//!   the owner's explicit approval. Image files need no gate.
//! - Every pre-check of the dry run runs first, and any refusal stops the run.
//! - The native engine opens the source `O_RDONLY` (optionally `O_DIRECT`) and
//!   only reads it. The destination is opened without truncation; the pre-checks
//!   already refused an existing destination without a matching mapfile.
//! - For a device source, SMART data is read before and after (allow-listed,
//!   read-only commands, as `drivesalvage logs`) and kept in the case log.
//! - Ctrl-C, SIGTERM and SIGHUP stop the run at the next read; the mapfile is
//!   saved and the exit status is 128 + the signal number.
//! - `--wait-reconnect` (opt-in, device sources only): the source's identity is
//!   read at the start with the read-only identify commands (as `drivesalvage
//!   identify`); without a usable identity the run is refused unless
//!   `--reconnect-by-link`. While waiting, only disks of the source's exact size
//!   are identified; one is taken back only on an exact identity match, after
//!   every pre-check passed again with it as the source (see
//!   `drivesalvage_image::reconnect`). The identity, every step and every
//!   ignored disk go to the case log.
//! - `--read-timeout` (opt-in, sd device sources only): the kernel's SCSI command
//!   timeout of the source disk is written in sysfs for the run (a host setting;
//!   nothing is sent to the drive), moved to the new node after a reconnect, and
//!   restored on every way out (see `drivesalvage_image::scsi_timeout`). Each
//!   change is in the case log; a failed restore is a WARNING and exit status 1.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use drivesalvage_image::engine::{EngineEvent, EventKind};
use drivesalvage_image::plan::{shell_quote, PlanRecord};
use drivesalvage_image::reconnect::DEFAULT_MAX_RECONNECTS;
use drivesalvage_image::safety::{dev_major, dev_minor, parse_dev, NodeKind};
use drivesalvage_image::scsi_timeout::{SysfsTimeout, TimeoutAttr, TimeoutChange, TimeoutGuard};
use drivesalvage_image::stats::human_bytes;
use drivesalvage_image::{
    prepare, rescue_with, AtomicMapfile, BlockSource, Candidate, CaseEvent, CaseLog, DeviceFinder,
    Domain, DriveIdentity, IdentityMethod, ImagePlan, MapStats, Mapfile, MonotonicClock, Observer,
    PreadSource, PreflightReport, Probe, Progress, Reconnect, ReconnectOptions, Reconnector,
    Rescue, RescueOptions, RunEnd, SmartPhase, SmartSnapshot,
};

use crate::args::{ImageArgs, ImageEngine, ProgressMode};
use crate::files::read_regular_text;
use crate::imaging::{case_log_blocker, plan_for};
use crate::{to_json, Done, TOOL, VERSION};

/// Shown when a device source is given without the gate flag.
pub const DEVICE_GATE: &str = "is a block device. Reading a real drive needs the owner's \
     explicit approval: add --allow-device-source to confirm. Check the plan first with --dry-run";

/// Exit status after an interruption by `sig` (as a shell reports it).
fn interrupted_code(sig: Option<i32>) -> u8 {
    u8::try_from(128 + sig.unwrap_or(2)).unwrap_or(130)
}

#[derive(Serialize)]
struct RunStartedRecord<'a> {
    engine: &'static str,
    source: String,
    dest: String,
    mapfile: String,
    tool_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_options: Option<&'a RescueOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ddrescue_plan: Option<&'a PlanRecord>,
}

#[derive(Serialize)]
struct OverrideNote {
    note: String,
    option: &'static str,
}

#[derive(Serialize, Clone)]
struct PassOutcome {
    pass: &'static str,
    argv: Vec<String>,
    exit_code: Option<i32>,
    signal: Option<i32>,
}

/// How the run ended, for the case log and the JSON output.
#[derive(Serialize)]
struct RunResult {
    engine: &'static str,
    /// finished, interrupted or failed.
    end: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<Progress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ddrescue_passes: Option<Vec<PassOutcome>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    map_stats: Option<MapStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    direct_io_note: Option<String>,
    /// `--read-timeout`: every change of the host setting, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    host_settings: Vec<TimeoutChange>,
}

impl RunResult {
    fn new(engine: &'static str, end: &'static str) -> Self {
        RunResult {
            engine,
            end,
            error: None,
            progress: None,
            ddrescue_passes: None,
            map_stats: None,
            direct_io_note: None,
            host_settings: Vec::new(),
        }
    }
}

#[derive(Serialize)]
struct RunOutput<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    dry_run: bool,
    preflight: &'a PreflightReport,
    refused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'a RunResult>,
    notes: &'a [String],
}

/// Progress and events: to the terminal (text or JSON Lines) and the case log.
struct CliObserver<'a> {
    mode: ProgressMode,
    live: &'a mut dyn Write,
    log: Option<&'a mut CaseLog>,
    log_errors: Vec<String>,
    /// `--progress jsonl`: the live map feed (docs/PROGRESS.md), buffered and
    /// written to `live`.
    map: Option<crate::mapfeed::MapFeed<Vec<u8>>>,
}

fn rate(r: f64) -> String {
    format!("{}/s", human_bytes(r.max(0.0) as u64))
}

fn duration(s: f64) -> String {
    let s = s.max(0.0) as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// One status line, like ddrescue's screen (manual chapter 5).
pub fn progress_line(p: &Progress) -> String {
    let mut extra = String::new();
    if p.timeouts > 0 {
        let _ = write!(extra, " | timeouts {}", p.timeouts);
    }
    if p.reconnects > 0 {
        let _ = write!(extra, " | reconnects {}", p.reconnects);
    }
    format!(
        "{:?} pass {} {} @0x{:X} | rescued {} ({:.2}%) | non-tried {} | non-trimmed {} | \
         non-scraped {} | bad {} in {} area(s) | read errors {}{extra} | {} (avg {}) | run {} | \
         left {}",
        p.phase,
        p.pass,
        p.direction.word(),
        p.pos,
        human_bytes(p.rescued),
        p.pct_rescued,
        human_bytes(p.non_tried),
        human_bytes(p.non_trimmed),
        human_bytes(p.non_scraped),
        human_bytes(p.bad_sector),
        p.bad_areas,
        p.read_errors,
        rate(p.current_rate),
        rate(p.average_rate),
        duration(p.run_time_s),
        p.remaining_s.map_or("?".into(), duration),
    )
}

impl CliObserver<'_> {
    fn log(&mut self, event: CaseEvent, data: &impl Serialize) {
        if let Some(l) = self.log.as_deref_mut() {
            if let Err(e) = l.record(event, data) {
                self.log_errors.push(e.to_string());
            }
        }
    }
}

impl Observer for CliObserver<'_> {
    fn map_change(&mut self, start: u64, end: u64, status: drivesalvage_image::BlockStatus) {
        if let Some(m) = self.map.as_mut() {
            m.change(start as i64, end as i64, status.as_char());
            let out = m.take_output();
            if !out.is_empty() {
                let _ = self.live.write_all(&out);
                let _ = self.live.flush();
            }
        }
    }

    fn progress(&mut self, p: &Progress) {
        if let Some(m) = self.map.as_mut() {
            // Pending map changes go out at least with each progress line.
            m.flush();
            let out = m.take_output();
            let _ = self.live.write_all(&out);
        }
        let _ = match self.mode {
            ProgressMode::Text => writeln!(self.live, "{}", progress_line(p)),
            ProgressMode::Jsonl => writeln!(
                self.live,
                "{}",
                serde_json::json!({"type": "progress", "progress": p})
            ),
            ProgressMode::None => Ok(()),
        };
        let _ = self.live.flush();
    }

    fn event(&mut self, e: &EngineEvent) {
        let _ = match self.mode {
            ProgressMode::Text => writeln!(self.live, "== {}", e.message),
            ProgressMode::Jsonl => writeln!(
                self.live,
                "{}",
                serde_json::json!({"type": "event", "event": e})
            ),
            ProgressMode::None => Ok(()),
        };
        let _ = self.live.flush();
        match e.kind {
            EventKind::PassStarted => self.log(CaseEvent::PassStarted, e),
            EventKind::PassFinished => self.log(CaseEvent::PassFinished, e),
            EventKind::ReadTimedOut => self.log(CaseEvent::ReadTimeout, e),
            k if k.is_reconnect() => self.log(CaseEvent::Reconnect, e),
            // Start and stop are logged by the caller, with more detail.
            _ => {}
        }
    }
}

/// SMART data and logs of a device source, as `drivesalvage logs --json`.
#[cfg(target_os = "linux")]
fn smart_snapshot(dev: &Path) -> Result<SmartSnapshot, String> {
    use crate::args::{Interface, Op, Target};
    use drivesalvage_transport::linux::{DeviceKind, LinuxDevice};

    let kind = DeviceKind::from_path(dev)
        .ok_or_else(|| format!("cannot tell whether {} is ATA or NVMe", dev.display()))?;
    let iface = match kind {
        DeviceKind::AtaSat => Interface::Ata,
        DeviceKind::Nvme => Interface::Nvme,
        DeviceKind::Mmc => {
            return Err(format!(
                "{} is an optical drive: no SMART data (use drivesalvage optical)",
                dev.display()
            ))
        }
        DeviceKind::Tape => {
            return Err(format!(
                "{} is a tape drive: use drivesalvage tape",
                dev.display()
            ))
        }
    };
    let mut d = LinuxDevice::open(dev, kind)
        .map_err(|e| format!("cannot open {} read-only: {e}", dev.display()))?;
    let nsid = d.nvme_namespace_id();
    let outcome = crate::collect::execute(&mut d, Op::Logs, iface, nsid);
    let t = Target {
        op: Op::Logs,
        device: dev.to_path_buf(),
        json: true,
        interface: Some(iface),
    };
    let (text, _) = crate::finish(&t, iface, &outcome);
    let v = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    SmartSnapshot::from_logs_output(SystemTime::now(), v)
}

#[cfg(not(target_os = "linux"))]
fn smart_snapshot(_dev: &Path) -> Result<SmartSnapshot, String> {
    Err("SMART snapshots are only implemented on Linux".into())
}

fn record_smart(log: &mut Option<CaseLog>, notes: &mut Vec<String>, src: &Path, phase: SmartPhase) {
    let what = match phase {
        SmartPhase::Before => "before",
        SmartPhase::After => "after",
    };
    match smart_snapshot(src) {
        Ok(s) => {
            if let Some(l) = log.as_mut() {
                if let Err(e) = l.record_smart(phase, &s) {
                    notes.push(format!("case log: {e}"));
                }
            }
            notes.push(format!("SMART snapshot {what} imaging: taken"));
        }
        Err(e) => {
            let msg = format!("SMART snapshot {what} imaging not taken: {e}");
            if let Some(l) = log.as_mut() {
                let _ = l.record(CaseEvent::Note, &msg);
            }
            notes.push(msg);
        }
    }
}

/// The rescue domain from `--input-position`, `--size` and `--domain-mapfile`.
fn domain(a: &ImageArgs, size: u64) -> Result<Option<Domain>, String> {
    let r = &a.run;
    let mut dom = (r.input_position.is_some() || r.size.is_some())
        .then(|| Domain::span(r.input_position.unwrap_or(0), r.size, size));
    if let Some(p) = &r.domain_mapfile {
        let text = read_regular_text("domain mapfile", p, 1 << 30)?;
        let m =
            Mapfile::parse(&text).map_err(|e| format!("{}: invalid mapfile: {e}", p.display()))?;
        let d = Domain::from_finished(&m);
        dom = Some(match dom {
            Some(x) => x.intersect(&d),
            None => d,
        });
    }
    Ok(dom)
}

fn native_options(a: &ImageArgs, sector: u32, dom: Option<Domain>) -> RescueOptions {
    let r = &a.run;
    let d = RescueOptions::default();
    RescueOptions {
        sector_size: sector,
        cluster_sectors: r.cluster_size.unwrap_or(0),
        skip_initial: r.skip_size.and_then(|s| s.0),
        skip_max: r.skip_size.and_then(|s| s.1),
        min_read_rate: r.min_read_rate,
        retry_passes: r.retry_passes.unwrap_or(d.retry_passes),
        reverse: r.reverse,
        unidirectional: r.unidirectional,
        no_trim: r.no_trim,
        no_sweep: r.no_sweep,
        no_scrape: r.no_scrape,
        domain: dom,
        sparse: r.sparse,
        mapfile_interval: r
            .mapfile_interval
            .map_or(d.mapfile_interval, Duration::from_secs),
        read_timeout: r.read_timeout.map(|s| Duration::from_secs(u64::from(s))),
        command_line: std::env::args()
            .map(|s| shell_quote(OsStr::new(&s)))
            .collect::<Vec<_>>()
            .join(" "),
        ..d
    }
}

/// What a reconnecting native run needs besides the arguments.
struct ReconnectSetup<'a> {
    identity: DriveIdentity,
    options: ReconnectOptions,
    probe: &'a dyn Probe,
    host: &'a dyn Host,
    guard: &'a RefCell<Option<TimeoutGuard>>,
}

/// The native engine's source: read(2), or SG_IO READ (16) with a
/// per-command timeout (`--command-timeout`).
enum NativeSource {
    Pread(PreadSource),
    #[cfg(target_os = "linux")]
    Sg(
        crate::sg_source::SgSource<
            drivesalvage_transport::Watched<drivesalvage_transport::linux::LinuxDevice>,
        >,
    ),
}

impl NativeSource {
    fn open(a: &ImageArgs, sector: u32) -> std::io::Result<NativeSource> {
        match a.run.command_timeout_ms {
            #[cfg(target_os = "linux")]
            Some(ms) => Ok(NativeSource::Sg(crate::sg_source::open(
                &a.source,
                sector,
                ms,
                stall_sink(a),
            )?)),
            #[cfg(not(target_os = "linux"))]
            Some(_) => Err(std::io::Error::other("--command-timeout needs Linux")),
            None => Ok(NativeSource::Pread(PreadSource::open(
                &a.source,
                sector,
                a.run.idirect,
            )?)),
        }
    }

    fn direct_fallback(&self) -> Option<&str> {
        match self {
            NativeSource::Pread(p) => p.direct_fallback(),
            #[cfg(target_os = "linux")]
            NativeSource::Sg(_) => None,
        }
    }
}

impl BlockSource for NativeSource {
    fn size(&self) -> u64 {
        match self {
            NativeSource::Pread(p) => p.size(),
            #[cfg(target_os = "linux")]
            NativeSource::Sg(s) => s.size(),
        }
    }

    fn sector_size(&self) -> u32 {
        match self {
            NativeSource::Pread(p) => p.sector_size(),
            #[cfg(target_os = "linux")]
            NativeSource::Sg(s) => s.sector_size(),
        }
    }

    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), drivesalvage_image::ReadError> {
        match self {
            NativeSource::Pread(p) => p.read_at(pos, buf),
            #[cfg(target_os = "linux")]
            NativeSource::Sg(s) => s.read_at(pos, buf),
        }
    }

    fn reopen(&mut self, path: &Path) -> std::io::Result<()> {
        match self {
            NativeSource::Pread(p) => p.reopen(path),
            #[cfg(target_os = "linux")]
            NativeSource::Sg(s) => {
                let sector = s.sector_size();
                let ms = s.timeout_ms();
                let n = crate::sg_source::open(path, sector, ms, s.stall_sink())?;
                if n.size() != s.size() {
                    return Err(std::io::Error::other(format!(
                        "{} has another size than the source",
                        path.display()
                    )));
                }
                *s = n;
                Ok(())
            }
        }
    }
}

/// Stall reports of SG_IO reads: JSON lines with `--progress jsonl`, else
/// standard error ([`crate::stall`]).
fn stall_sink(a: &ImageArgs) -> crate::stall::Sink {
    if a.run.progress == crate::args::ProgressMode::Jsonl {
        crate::stall::Sink::Jsonl
    } else {
        crate::stall::Sink::Stderr
    }
}

fn run_native(
    a: &ImageArgs,
    plan: &ImagePlan,
    stop: &AtomicBool,
    live: &mut dyn Write,
    log: &mut Option<CaseLog>,
    notes: &mut Vec<String>,
    reconnect: Option<ReconnectSetup<'_>>,
) -> RunResult {
    let mut result = RunResult::new("native", "failed");
    let sector = plan.options.sector_size.unwrap_or(512);
    let mut src = match NativeSource::open(a, sector) {
        Ok(s) => s,
        Err(e) => {
            result.error = Some(format!("cannot open {} read-only: {e}", a.source.display()));
            return result;
        }
    };
    let initial = if fs::metadata(&a.mapfile).is_ok_and(|m| m.is_file()) {
        match Mapfile::load(&a.mapfile) {
            Ok(m) => Some(m),
            Err(e) => {
                result.error = Some(format!("{}: {e}", a.mapfile.display()));
                return result;
            }
        }
    } else {
        None
    };
    let dom = match domain(a, src.size()) {
        Ok(d) => d,
        Err(e) => {
            result.error = Some(e);
            return result;
        }
    };
    let opts = native_options(a, sector, dom);
    let mut dest = match fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&a.dest)
    {
        Ok(f) => f,
        Err(e) => {
            result.error = Some(format!("cannot open {}: {e}", a.dest.display()));
            return result;
        }
    };
    let record = RunStartedRecord {
        engine: "native",
        source: a.source.display().to_string(),
        dest: a.dest.display().to_string(),
        mapfile: a.mapfile.display().to_string(),
        tool_version: VERSION,
        native_options: Some(&opts),
        ddrescue_plan: None,
    };
    if let Some(l) = log.as_mut() {
        if let Err(e) = l.record(CaseEvent::RunStarted, &record) {
            notes.push(format!("case log: {e}"));
        }
    }
    let mut store = AtomicMapfile::new(&a.mapfile);
    let clock = MonotonicClock::default();
    let mut obs = CliObserver {
        mode: a.run.progress,
        live,
        log: log.as_mut(),
        log_errors: Vec::new(),
        map: (a.run.progress == ProgressMode::Jsonl).then(|| {
            crate::mapfeed::MapFeed::new(
                Vec::new(),
                "byte",
                0,
                src.size() as i64,
                u64::from(sector),
            )
        }),
    };
    let mut finder = reconnect.as_ref().map(|s| LinuxFinder {
        a,
        probe: s.probe,
        host: s.host,
        guard: s.guard,
        changes: Vec::new(),
    });
    let mut rc = match (&reconnect, finder.as_mut()) {
        (Some(s), Some(f)) => {
            match Reconnector::new(
                f,
                s.identity.clone(),
                src.size(),
                a.source.clone(),
                s.options,
            ) {
                Ok(r) => Some(r),
                Err(e) => {
                    result.error = Some(format!("--wait-reconnect: {e}"));
                    return result;
                }
            }
        }
        _ => None,
    };
    let r = rescue_with(
        Rescue {
            source: &mut src,
            sink: &mut dest,
            store: &mut store,
            observer: &mut obs,
            clock: &clock,
            stop,
        },
        rc.as_mut().map(|r| r as &mut dyn Reconnect),
        initial.as_ref(),
        &opts,
    );
    drop(rc);
    if let Some(m) = obs.map.as_mut() {
        m.flush();
        let out = m.take_output();
        let _ = obs.live.write_all(&out);
    }
    if let NativeSource::Sg(s) = &src {
        notes.push(format!(
            "SG_IO reads: {} READ (16) commands, {} timed out after {} ms, {} retried after a \
             reset, {} retried after ABORTED COMMAND, {} medium errors, {} recovered errors",
            s.commands,
            s.timeouts,
            a.run.command_timeout_ms.unwrap_or(0),
            s.retried_unit_attentions,
            s.retried_aborted,
            s.medium_errors,
            s.recovered
        ));
        if let Some(l) = &s.last_sense {
            notes.push(format!("last sense: {l}"));
        }
        for st in s.stalls() {
            notes.push(format!("drive stall: {}", st.describe()));
            if st.abandoned() {
                notes.push(crate::stall::advice().to_string());
            }
        }
    }
    notes.extend(obs.log_errors.drain(..).map(|e| format!("case log: {e}")));
    if let Some(f) = finder {
        result.host_settings = f.changes;
    }
    result.direct_io_note = src.direct_fallback().map(str::to_owned);
    match r {
        Ok(rep) => {
            result.end = match rep.end {
                RunEnd::Finished => "finished",
                RunEnd::Interrupted => "interrupted",
            };
            result.map_stats = Some(MapStats::compute(&rep.map));
            result.progress = Some(rep.progress);
        }
        Err(e) => result.error = Some(e.to_string()),
    }
    result
}

fn run_ddrescue(
    a: &ImageArgs,
    plan: &ImagePlan,
    stop: &AtomicBool,
    log: &mut Option<CaseLog>,
    notes: &mut Vec<String>,
) -> RunResult {
    let record = plan.record();
    if let Some(l) = log.as_mut() {
        let started = RunStartedRecord {
            engine: "ddrescue",
            source: a.source.display().to_string(),
            dest: a.dest.display().to_string(),
            mapfile: a.mapfile.display().to_string(),
            tool_version: VERSION,
            native_options: None,
            ddrescue_plan: Some(&record),
        };
        if let Err(e) = l.record(CaseEvent::RunStarted, &started) {
            notes.push(format!("case log: {e}"));
        }
    }
    let mut passes = Vec::new();
    let mut result = RunResult::new("ddrescue", "finished");
    for p in &record.passes {
        if stop.load(Ordering::SeqCst) {
            result.end = "interrupted";
            break;
        }
        let argv: Vec<String> = p.argv.iter().map(|s| s.to_string_lossy().into()).collect();
        if let Some(l) = log.as_mut() {
            let _ = l.record(
                CaseEvent::PassStarted,
                &serde_json::json!({"engine": "ddrescue", "pass": p.name, "argv": argv}),
            );
        }
        let status = Process::new(&p.argv[0]).args(&p.argv[1..]).status();
        let outcome = match status {
            Ok(st) => {
                use std::os::unix::process::ExitStatusExt;
                PassOutcome {
                    pass: p.name,
                    argv,
                    exit_code: st.code(),
                    signal: st.signal(),
                }
            }
            Err(e) => {
                result.end = "failed";
                result.error = Some(format!("cannot run {}: {e}", p.argv[0].to_string_lossy()));
                break;
            }
        };
        if let Some(l) = log.as_mut() {
            let _ = l.record(CaseEvent::PassFinished, &outcome);
        }
        let ok = outcome.exit_code == Some(0);
        passes.push(outcome);
        if !ok {
            if stop.load(Ordering::SeqCst) {
                result.end = "interrupted";
            } else {
                result.end = "failed";
                result.error = Some(format!("ddrescue pass {} failed", p.name));
            }
            break;
        }
    }
    if let Ok(m) = Mapfile::load(&a.mapfile) {
        let s = MapStats::compute(&m);
        if let Some(l) = log.as_mut() {
            let _ = l.record(CaseEvent::MapStats, &s);
        }
        result.map_stats = Some(s);
    }
    result.ddrescue_passes = Some(passes);
    result
}

fn render(report: &PreflightReport, result: Option<&RunResult>, notes: &[String]) -> String {
    let mut o = String::from("Pre-flight checks:\n");
    let _ = write!(o, "{report}");
    let Some(r) = result else {
        let _ = writeln!(
            o,
            "\nResult: REFUSED ({} check(s) refused). Nothing was read.",
            report.refusals().count()
        );
        for n in notes {
            let _ = writeln!(o, "Note: {n}");
        }
        return o;
    };
    if report.resume {
        o.push_str("\nResuming from the existing mapfile.\n");
    }
    let _ = writeln!(
        o,
        "\nImaging ({} engine): {}",
        r.engine,
        match r.end {
            "finished" => "FINISHED",
            "interrupted" => "INTERRUPTED; run the same command again to resume",
            _ => "FAILED",
        }
    );
    if let Some(e) = &r.error {
        let _ = writeln!(o, "Error: {e}");
    }
    if let Some(p) = &r.progress {
        let _ = writeln!(o, "{}", progress_line(p));
    }
    if let Some(s) = &r.map_stats {
        let _ = writeln!(
            o,
            "Mapfile: rescued {} of {}, bad sector {} in {} area(s), not yet tried/trimmed/\
             scraped {}",
            human_bytes(s.rescued),
            human_bytes(s.domain_size),
            human_bytes(s.bad_sector),
            s.bad_areas,
            human_bytes(s.non_tried + s.non_trimmed + s.non_scraped)
        );
    }
    if let Some(n) = &r.direct_io_note {
        let _ = writeln!(o, "Direct I/O: {n}");
    }
    for h in &r.host_settings {
        let _ = writeln!(o, "Host setting ({}): {}", h.attribute, h.detail);
    }
    for n in notes {
        let _ = writeln!(o, "Note: {n}");
    }
    o
}

/// `image` (not a dry run). `live` receives progress: text lines (stderr in
/// `main`) or JSON Lines (stdout in `main`).
pub fn run(a: &ImageArgs, probe: &dyn Probe, stop: &AtomicBool, live: &mut dyn Write) -> Done {
    run_on(a, probe, &LinuxHost, stop, live)
}

/// [`run`] with the given host (identify, sysfs, sleeping); tests use fakes.
fn run_on(
    a: &ImageArgs,
    probe: &dyn Probe,
    host: &dyn Host,
    stop: &AtomicBool,
    live: &mut dyn Write,
) -> Done {
    // The device gate comes before everything else.
    let node = probe
        .stat(&a.source)
        .ok()
        .filter(|n| n.kind == NodeKind::BlockDevice);
    let is_device = node.is_some();
    if is_device && !a.run.allow_device_source {
        return Done::fail(format!("refused: {} {DEVICE_GATE}", a.source.display()));
    }
    if !is_device && (a.run.wait_reconnect.is_some() || a.run.read_timeout.is_some()) {
        return Done::fail(format!(
            "refused: --wait-reconnect and --read-timeout need a block-device source; {} is \
             not one",
            a.source.display()
        ));
    }
    let (plan, report) = prepare(plan_for(a), probe);
    let refused = report.is_refused();
    let mut notes = Vec::new();
    let mut log = None;
    if let Some(p) = &a.case_log {
        match case_log_blocker(&report) {
            Some(why) => notes.push(format!("case log {} not written: {why}", p.display())),
            None => match CaseLog::open(p) {
                Ok(l) => log = Some(l),
                Err(e) if refused => notes.push(format!("case log {}: {e}", p.display())),
                Err(e) => {
                    return Done::fail(format!(
                        "cannot open the case log {}: {e}; not imaging without it",
                        p.display()
                    ))
                }
            },
        }
    }
    if let Some(l) = log.as_mut() {
        let mut write = || -> io::Result<()> {
            l.record(CaseEvent::Preflight, &report)?;
            let overrides = [
                (
                    a.run.reconnect_by_link,
                    "--reconnect-by-link",
                    "a reappearing source may be matched by its /dev/disk/by-id link names \
                     and size when it cannot be identified",
                ),
                (
                    a.allow_unverified_placement,
                    "--allow-unverified-placement",
                    "outputs whose physical disk could not be resolved were allowed",
                ),
                (
                    a.run.allow_zfs_member,
                    "--allow-zfs-member",
                    "a source in (or labelled for) a ZFS pool was allowed",
                ),
                (
                    is_device && a.run.allow_device_source,
                    "--allow-device-source",
                    "the operator approved reading a block device",
                ),
            ];
            for (set, option, what) in overrides {
                if set {
                    let note = OverrideNote {
                        note: format!("operator override: {what}"),
                        option,
                    };
                    l.record(CaseEvent::Note, &note)?;
                }
            }
            Ok(())
        };
        if let Err(e) = write() {
            notes.push(format!("case log: {e}"));
        }
    }
    if refused {
        return finish(a, &report, None, &notes, 1);
    }

    // Opt-in: the identity for --wait-reconnect, then the --read-timeout
    // setting. Either can still refuse the run; nothing has been read yet.
    let mut reconnect = None;
    if let Some(secs) = a.run.wait_reconnect {
        match capture_identity(a, probe, host) {
            Ok((identity, size)) => {
                if let Some(l) = log.as_mut() {
                    let rec = serde_json::json!({
                        "source": a.source.display().to_string(),
                        "size": size,
                        "identity": identity,
                        "wait_s": secs,
                        "max_reconnects": a.run.max_reconnects.unwrap_or(DEFAULT_MAX_RECONNECTS),
                    });
                    if let Err(e) = l.record(CaseEvent::SourceIdentity, &rec) {
                        notes.push(format!("case log: {e}"));
                    }
                }
                notes.push(format!(
                    "--wait-reconnect: the source is {identity} ({size} bytes)"
                ));
                reconnect = Some((
                    identity,
                    ReconnectOptions {
                        max_wait: Duration::from_secs(secs),
                        max_reconnects: a.run.max_reconnects.unwrap_or(DEFAULT_MAX_RECONNECTS),
                        poll_interval: Duration::from_secs(1),
                    },
                ));
            }
            Err(why) => return refuse_late(a, &report, &mut log, notes, why),
        }
    }
    let guard = RefCell::new(None);
    let mut host_settings = Vec::new();
    if let (Some(secs), Some(n)) = (a.run.read_timeout, node) {
        let applied = host
            .disk_name(n.rdev)
            .and_then(|d| TimeoutGuard::apply(host.timeout_attr(), &d, secs));
        match applied {
            Ok((g, change)) => {
                log_host_setting(&mut log, &mut notes, &change);
                host_settings.push(change);
                *guard.borrow_mut() = Some(g);
            }
            Err(e) => {
                let why = format!(
                    "--read-timeout: {e}. It needs root and a SCSI disk (sd: SATA, USB, UAS) \
                     source; NVMe disks have no per-disk timeout"
                );
                return refuse_late(a, &report, &mut log, notes, why);
            }
        }
    }

    if is_device {
        record_smart(&mut log, &mut notes, &a.source, SmartPhase::Before);
    }
    let mut result = match a.run.engine {
        ImageEngine::Native => {
            let setup = reconnect.map(|(identity, options)| ReconnectSetup {
                identity,
                options,
                probe,
                host,
                guard: &guard,
            });
            run_native(a, &plan, stop, live, &mut log, &mut notes, setup)
        }
        ImageEngine::Ddrescue => run_ddrescue(a, &plan, stop, &mut log, &mut notes),
    };
    // Restore --read-timeout before anything else (on a panic, the guard's
    // Drop restores it).
    let moved = std::mem::take(&mut result.host_settings);
    for change in &moved {
        log_host_setting(&mut log, &mut notes, change);
    }
    host_settings.extend(moved);
    let mut restore_failed = false;
    if let Some(g) = guard.into_inner() {
        let change = g.restore();
        log_host_setting(&mut log, &mut notes, &change);
        if change.is_failure() {
            restore_failed = true;
            notes.push(change.detail.clone());
        }
        host_settings.push(change);
    }
    result.host_settings = host_settings;
    if is_device {
        record_smart(&mut log, &mut notes, &a.source, SmartPhase::After);
    }
    if let Some(l) = log.as_mut() {
        if let Err(e) = l.record(CaseEvent::RunStopped, &result) {
            notes.push(format!("case log: {e}"));
        }
    }
    let code = match result.end {
        "finished" if restore_failed => 1,
        "finished" => 0,
        "interrupted" => interrupted_code(drivesalvage_image::signal::received()),
        _ => 1,
    };
    finish(a, &report, Some(&result), &notes, code)
}

fn log_host_setting(log: &mut Option<CaseLog>, notes: &mut Vec<String>, c: &TimeoutChange) {
    if let Some(l) = log.as_mut() {
        if let Err(e) = l.record(CaseEvent::HostSetting, c) {
            notes.push(format!("case log: {e}"));
        }
    }
}

/// Refuse after the pre-checks passed but before anything was read: the reason
/// goes to the case log and the result.
fn refuse_late(
    a: &ImageArgs,
    report: &PreflightReport,
    log: &mut Option<CaseLog>,
    mut notes: Vec<String>,
    why: String,
) -> Done {
    let mut result = RunResult::new(
        match a.run.engine {
            ImageEngine::Native => "native",
            ImageEngine::Ddrescue => "ddrescue",
        },
        "failed",
    );
    result.error = Some(format!("refused before reading: {why}"));
    if let Some(l) = log.as_mut() {
        if let Err(e) = l.record(CaseEvent::RunStopped, &result) {
            notes.push(format!("case log: {e}"));
        }
    }
    finish(a, report, Some(&result), &notes, 1)
}

/// The source's identity for `--wait-reconnect`, and its size.
fn capture_identity(
    a: &ImageArgs,
    probe: &dyn Probe,
    host: &dyn Host,
) -> Result<(DriveIdentity, u64), String> {
    let node = probe
        .stat(&a.source)
        .map_err(|e| format!("cannot stat {}: {e}", a.source.display()))?;
    // The disks that can come back are whole disks (sysfs /sys/block).
    let part = host.sysfs().join(format!(
        "dev/block/{}:{}/partition",
        dev_major(node.rdev),
        dev_minor(node.rdev)
    ));
    if part.exists() {
        return Err(format!(
            "--wait-reconnect needs a whole-disk source (such as /dev/sdb or /dev/nvme0n1); {} \
             is a partition. Image the whole disk, with --input-position and --size for a part \
             of it",
            a.source.display()
        ));
    }
    let size = probe
        .device_size(node.rdev)
        .map_err(|e| format!("cannot read the size of {}: {e}", a.source.display()))?;
    let strong = match host.identity_method(&a.source) {
        Some(m) => host
            .identify(&a.source, m)
            .and_then(|id| match id.unusable() {
                Some(why) => Err(why),
                None => Ok(id),
            }),
        None => Err("it is neither an ATA/SCSI nor an NVMe disk".to_string()),
    };
    match strong {
        Ok(id) => Ok((id, size)),
        Err(e) if a.run.reconnect_by_link => {
            let id = host
                .identify(&a.source, IdentityMethod::ByIdLink)
                .and_then(|id| id.unusable().map_or(Ok(id), Err));
            match id {
                Ok(id) => Ok((id, size)),
                Err(why) => Err(format!(
                    "--wait-reconnect: cannot identify the source ({e}), and \
                     --reconnect-by-link found nothing to match by: {why}"
                )),
            }
        }
        Err(e) => Err(format!(
            "--wait-reconnect: cannot identify the source {} ({e}). Without its identity a disk \
             that appears later cannot be told from another one. Run as root (identify needs \
             CAP_SYS_RAWIO), or add --reconnect-by-link to match it by its /dev/disk/by-id link \
             names and size instead (weaker)",
            a.source.display()
        )),
    }
}

/// What `--wait-reconnect` and `--read-timeout` need from the system.
pub(crate) trait Host {
    /// How to identify `path`, from its name (`None`: neither ATA nor NVMe).
    fn identity_method(&self, path: &Path) -> Option<IdentityMethod>;
    /// Read the identity of `path` (read-only, allow-listed commands, or the
    /// by-id links).
    fn identify(&self, path: &Path, method: IdentityMethod) -> Result<DriveIdentity, String>;
    /// The sysfs mount point.
    fn sysfs(&self) -> PathBuf;
    /// Where the device nodes are.
    fn dev_dir(&self) -> PathBuf;
    /// The `timeout` attribute access.
    fn timeout_attr(&self) -> Box<dyn TimeoutAttr>;
    /// Sleep.
    fn sleep(&self, d: Duration);

    /// The whole disk's kernel name for block device `rdev` (the parent disk of
    /// a partition).
    fn disk_name(&self, rdev: u64) -> io::Result<String> {
        let dir = fs::canonicalize(self.sysfs().join("dev/block").join(format!(
            "{}:{}",
            dev_major(rdev),
            dev_minor(rdev)
        )))?;
        let disk = if dir.join("partition").exists() {
            dir.parent().map(Path::to_path_buf).unwrap_or(dir)
        } else {
            dir
        };
        disk.file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other(format!("no disk name in {}", disk.display())))
    }
}

/// The real system.
#[derive(Debug)]
pub(crate) struct LinuxHost;

impl Host for LinuxHost {
    fn identity_method(&self, path: &Path) -> Option<IdentityMethod> {
        identity_method_of(path)
    }

    fn identify(&self, path: &Path, method: IdentityMethod) -> Result<DriveIdentity, String> {
        match method {
            IdentityMethod::ByIdLink => by_id_identity(Path::new("/dev/disk/by-id"), path),
            // A disk node that does not answer ATA IDENTIFY may be a native
            // SCSI disk: identify it by its VPD 80h/83h identity instead.
            IdentityMethod::AtaIdentify => identify_device(path, IdentityMethod::AtaIdentify)
                .or_else(|ata| {
                    identify_device(path, IdentityMethod::ScsiVpd)
                        .map_err(|scsi| format!("{ata}; as a SCSI disk: {scsi}"))
                }),
            m => identify_device(path, m),
        }
    }

    fn sysfs(&self) -> PathBuf {
        PathBuf::from("/sys")
    }

    fn dev_dir(&self) -> PathBuf {
        PathBuf::from("/dev")
    }

    fn timeout_attr(&self) -> Box<dyn TimeoutAttr> {
        Box::new(SysfsTimeout::default())
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

#[cfg(target_os = "linux")]
fn identity_method_of(path: &Path) -> Option<IdentityMethod> {
    use drivesalvage_transport::linux::DeviceKind;
    match DeviceKind::from_path(path)? {
        DeviceKind::AtaSat => Some(IdentityMethod::AtaIdentify),
        DeviceKind::Nvme => Some(IdentityMethod::NvmeIdentify),
        DeviceKind::Mmc | DeviceKind::Tape => None,
    }
}

#[cfg(not(target_os = "linux"))]
fn identity_method_of(_path: &Path) -> Option<IdentityMethod> {
    None
}

/// IDENTIFY DEVICE, or NVMe Identify Controller and Namespace: the same
/// read-only, allow-listed commands as `drivesalvage identify`.
#[cfg(target_os = "linux")]
fn identify_device(path: &Path, method: IdentityMethod) -> Result<DriveIdentity, String> {
    use drivesalvage_transport::linux::{DeviceKind, LinuxDevice};
    let kind = match method {
        IdentityMethod::AtaIdentify | IdentityMethod::ScsiVpd => DeviceKind::AtaSat,
        _ => DeviceKind::Nvme,
    };
    let mut d = LinuxDevice::open(path, kind)
        .map_err(|e| format!("cannot open {} read-only: {e}", path.display()))?;
    // Do not keep a sick drive busy for the default 30 s.
    d.set_timeout_ms(10_000);
    let step = |e: crate::collect::StepError| format!("{}: {}", e.step, e.error);
    if method == IdentityMethod::ScsiVpd {
        return scsi_vpd_identity(&mut d).map_err(step);
    }
    if method == IdentityMethod::AtaIdentify {
        let r = crate::collect::ata_identify(&mut d).map_err(step)?;
        Ok(DriveIdentity {
            method,
            model: r.identify.model,
            serial: r.identify.serial,
            reported_bytes: Some(r.identify.capacity_bytes),
            namespace: None,
            links: Vec::new(),
        })
    } else {
        let nsid = d.nvme_namespace_id();
        let r = crate::collect::nvme_identify(&mut d, nsid).map_err(step)?;
        Ok(DriveIdentity {
            method,
            model: r.controller.model,
            serial: r.controller.serial,
            reported_bytes: r.namespace.and_then(|n| n.size_bytes),
            namespace: r.namespace_id,
            links: Vec::new(),
        })
    }
}

/// The VPD identity of a SCSI disk: INQUIRY vendor and product, VPD 80h
/// serial, VPD 83h logical unit designators and the READ CAPACITY size.
pub(crate) fn scsi_vpd_identity<T: drivesalvage_transport::Transport>(
    d: &mut T,
) -> Result<DriveIdentity, crate::collect::StepError> {
    use crate::scsidisk;
    use drivesalvage_core::scsi::vpd;
    let q = scsidisk::inquiry(d)?;
    let mut errors = Vec::new();
    let pages = scsidisk::vpd_pages(d, &mut errors);
    let get = |d: &mut T, page: u8, len: u16| {
        pages
            .contains(&page)
            .then(|| {
                scsidisk::send(
                    d,
                    &drivesalvage_transport::scsi::inquiry_vpd(page, len),
                    usize::from(len),
                    "INQUIRY VPD",
                )
                .ok()
            })
            .flatten()
    };
    let serial = get(d, vpd::UNIT_SERIAL, 252)
        .and_then(|b| vpd::unit_serial(&b).ok().flatten())
        .unwrap_or_default();
    let links = get(d, vpd::DEVICE_ID, 1024)
        .and_then(|b| vpd::DeviceIdentification::parse(&b).ok())
        .map(|i| i.lu_identity())
        .unwrap_or_default();
    let reported_bytes = scsidisk::capacity(d, q.version, &mut errors).map(|c| c.bytes);
    Ok(DriveIdentity {
        method: IdentityMethod::ScsiVpd,
        model: q.model(),
        serial,
        reported_bytes,
        namespace: None,
        links,
    })
}

#[cfg(not(target_os = "linux"))]
fn identify_device(_path: &Path, _method: IdentityMethod) -> Result<DriveIdentity, String> {
    Err("identify is only implemented on Linux".into())
}

/// The `/dev/disk/by-id` names (in `by_id`) of the whole disk at `path`.
fn by_id_identity(by_id: &Path, path: &Path) -> Result<DriveIdentity, String> {
    let target = fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut links = Vec::new();
    for e in fs::read_dir(by_id)
        .map_err(|e| format!("{}: {e}", by_id.display()))?
        .flatten()
    {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.contains("-part") {
            continue;
        }
        if fs::canonicalize(e.path()).is_ok_and(|t| t == target) {
            links.push(name);
        }
    }
    links.sort();
    Ok(DriveIdentity {
        method: IdentityMethod::ByIdLink,
        model: String::new(),
        serial: String::new(),
        reported_bytes: None,
        namespace: None,
        links,
    })
}

/// The system side of the reconnect handler.
struct LinuxFinder<'a> {
    a: &'a ImageArgs,
    probe: &'a dyn Probe,
    host: &'a dyn Host,
    guard: &'a RefCell<Option<TimeoutGuard>>,
    /// `--read-timeout` changes made while reconnecting.
    changes: Vec<TimeoutChange>,
}

/// Whether a `/sys/block` name is a disk this tool can identify: `sdX` or an
/// NVMe namespace `nvmeXnY`.
fn is_candidate_name(name: &str) -> bool {
    if name.starts_with("sd") && name.len() > 2 {
        return name[2..].chars().all(|c| c.is_ascii_lowercase());
    }
    let Some(rest) = name.strip_prefix("nvme") else {
        return false;
    };
    match rest.split_once('n') {
        Some((c, ns)) => {
            !c.is_empty()
                && !ns.is_empty()
                && c.chars().all(|x| x.is_ascii_digit())
                && ns.chars().all(|x| x.is_ascii_digit())
        }
        None => false,
    }
}

impl DeviceFinder for LinuxFinder<'_> {
    fn candidates(&mut self) -> io::Result<Vec<Candidate>> {
        let sys = self.host.sysfs().join("block");
        let mut out = Vec::new();
        for e in fs::read_dir(&sys)?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !is_candidate_name(&name) {
                continue;
            }
            let dir = sys.join(&name);
            let size = fs::read_to_string(dir.join("size"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .and_then(|s| s.checked_mul(512));
            let dev = fs::read_to_string(dir.join("dev"))
                .ok()
                .and_then(|s| parse_dev(&s));
            if let (Some(size), Some(dev)) = (size, dev) {
                out.push(Candidate {
                    path: self.host.dev_dir().join(&name),
                    dev,
                    size,
                });
            }
        }
        Ok(out)
    }

    fn identify(&mut self, path: &Path, method: IdentityMethod) -> Result<DriveIdentity, String> {
        self.host.identify(path, method)
    }

    fn recheck(&mut self, path: &Path) -> Result<String, String> {
        let again = ImageArgs {
            source: path.to_path_buf(),
            ..self.a.clone()
        };
        let (_, report) = prepare(plan_for(&again), self.probe);
        let list = |it: &mut dyn Iterator<Item = &drivesalvage_image::Check>| {
            it.map(|c| format!("{}: {}", c.name, c.detail))
                .collect::<Vec<_>>()
                .join("; ")
        };
        if report.is_refused() {
            return Err(list(&mut report.refusals()));
        }
        let warnings = report.warnings().count();
        Ok(if warnings == 0 {
            format!("{} checks, no warning", report.checks.len())
        } else {
            format!(
                "{} checks, {warnings} warning(s): {}",
                report.checks.len(),
                list(&mut report.warnings())
            )
        })
    }

    fn adopted(&mut self, path: &Path) -> Result<Vec<String>, String> {
        let mut guard = self.guard.borrow_mut();
        let Some(g) = guard.as_mut() else {
            return Ok(Vec::new());
        };
        let rdev = self
            .probe
            .stat(path)
            .map_err(|e| format!("cannot stat {}: {e}", path.display()))?
            .rdev;
        let disk = self.host.disk_name(rdev).map_err(|e| {
            format!(
                "--read-timeout: cannot find the disk of {}: {e}",
                path.display()
            )
        })?;
        let changes = g
            .move_to(&disk)
            .map_err(|e| format!("--read-timeout: {e}"))?;
        let out = changes.iter().map(|c| c.detail.clone()).collect();
        self.changes.extend(changes);
        Ok(out)
    }

    fn sleep(&mut self, d: Duration) {
        self.host.sleep(d);
    }
}

fn finish(
    a: &ImageArgs,
    report: &PreflightReport,
    result: Option<&RunResult>,
    notes: &[String],
    code: u8,
) -> Done {
    let out = RunOutput {
        tool: TOOL,
        version: VERSION,
        command: "image",
        dry_run: false,
        preflight: report,
        refused: report.is_refused(),
        result,
        notes,
    };
    let text = if a.run.progress == ProgressMode::Jsonl {
        let mut v = serde_json::to_value(&out).unwrap_or_default();
        v["type"] = "result".into();
        v.to_string()
    } else if a.json {
        to_json(&out)
    } else {
        render(report, result, notes)
    };
    Done {
        out: text,
        err: String::new(),
        code: if report.is_refused() { 1 } else { code },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::ImageRun;
    use crate::testutil::TempDir;
    use drivesalvage_image::caselog::read_entries;
    use drivesalvage_image::fault::pattern;
    use drivesalvage_image::LinuxProbe;

    fn args(tmp: &TempDir, run: ImageRun) -> ImageArgs {
        ImageArgs {
            source: tmp.join("source.img"),
            dest: tmp.join("disk.img"),
            mapfile: tmp.join("disk.map"),
            case_log: Some(tmp.join("case.jsonl")),
            allow_unverified_placement: false,
            json: false,
            run,
        }
    }

    fn quiet() -> ImageRun {
        ImageRun {
            progress: ProgressMode::None,
            ..ImageRun::default()
        }
    }

    fn setup(tag: &str) -> (TempDir, Vec<u8>) {
        let tmp = TempDir::new(tag);
        let data = pattern(3 << 20);
        fs::write(tmp.join("source.img"), &data).unwrap();
        (tmp, data)
    }

    #[test]
    fn native_run_on_an_image_file() {
        let (tmp, data) = setup("run-native");
        let mut live = Vec::new();
        let a = args(
            &tmp,
            ImageRun {
                progress: ProgressMode::Jsonl,
                ..ImageRun::default()
            },
        );
        let d = run(
            &a,
            &LinuxProbe::default(),
            &AtomicBool::new(false),
            &mut live,
        );
        assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
        assert_eq!(fs::read(tmp.join("disk.img")).unwrap(), data);
        assert_eq!(fs::read(tmp.join("source.img")).unwrap(), data);
        let map = Mapfile::load(&tmp.join("disk.map")).unwrap();
        assert_eq!(map.blocks.len(), 1);
        assert_eq!(map.current.phase, drivesalvage_image::Phase::Finished);
        // JSON Lines: events and progress, then the result line.
        let live = String::from_utf8(live).unwrap();
        let lines: Vec<serde_json::Value> = live
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(lines.iter().any(|l| l["type"] == "progress"));
        assert!(lines
            .iter()
            .any(|l| l["type"] == "event" && l["event"]["kind"] == "pass-started"));
        // The live map: a full line first, and applied in order it ends all '+'.
        let maps: Vec<_> = live
            .lines()
            .filter_map(crate::mapfeed::parse_line)
            .collect();
        assert!(
            maps[0].0 && maps[0].1 == vec![(0, 3 << 20, '?')],
            "{:?}",
            maps[0]
        );
        let mut cells = std::collections::BTreeMap::new();
        for (_, runs) in &maps {
            for &(s, n, c) in runs {
                crate::mapfeed::paint(&mut cells, s, s + n, c);
            }
        }
        assert_eq!(
            cells.into_iter().collect::<Vec<_>>(),
            vec![(0, (3 << 20, '+'))]
        );
        let result: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(result["type"], "result");
        assert_eq!(result["result"]["end"], "finished");
        assert_eq!(result["result"]["progress"]["rescued"], 3 << 20);
        // The case log: preflight, run start, passes, run stop.
        let e = read_entries(&tmp.join("case.jsonl")).unwrap();
        let kinds: Vec<&str> = e.iter().map(|x| x["event"].as_str().unwrap()).collect();
        assert_eq!(kinds[..2], ["preflight", "run-started"]);
        assert!(kinds.contains(&"pass-started") && kinds.contains(&"pass-finished"));
        assert_eq!(*kinds.last().unwrap(), "run-stopped");
        assert_eq!(e.last().unwrap()["data"]["end"], "finished");
    }

    #[test]
    fn interrupted_then_resumed() {
        let (tmp, data) = setup("run-resume");
        let a = args(&tmp, quiet());
        // Stop is already requested: the run saves the mapfile and stops before
        // its first read.
        let d = run(
            &a,
            &LinuxProbe::default(),
            &AtomicBool::new(true),
            &mut io::sink(),
        );
        assert_eq!(d.code, 130, "{}", d.out);
        assert!(d.out.contains("INTERRUPTED"), "{}", d.out);
        let map = Mapfile::load(&tmp.join("disk.map")).unwrap();
        assert!(!map.has_progress());
        // Resuming is accepted by the pre-checks and completes the image.
        let d = run(
            &a,
            &LinuxProbe::default(),
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert_eq!(d.code, 0, "{}", d.out);
        assert_eq!(fs::read(tmp.join("disk.img")).unwrap(), data);
        // A third run finds nothing to do and reads nothing new.
        let d = run(
            &a,
            &LinuxProbe::default(),
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert_eq!(d.code, 0, "{}", d.out);
        assert!(d.out.contains("Resuming"), "{}", d.out);
        assert_eq!(fs::read(tmp.join("disk.img")).unwrap(), data);
    }

    #[test]
    fn refusals_stop_before_reading() {
        let (tmp, _) = setup("run-refuse");
        // An existing dest without a mapfile.
        fs::write(tmp.join("disk.img"), b"precious").unwrap();
        let a = args(&tmp, quiet());
        let d = run(
            &a,
            &LinuxProbe::default(),
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert_eq!(d.code, 1);
        assert!(d.out.contains("[REFUSE] overwrite"), "{}", d.out);
        assert!(d.out.contains("Nothing was read"), "{}", d.out);
        assert_eq!(fs::read(tmp.join("disk.img")).unwrap(), b"precious");
        assert!(!tmp.join("disk.map").exists());
    }

    /// A probe that says the source is a block device.
    struct DeviceProbe;

    impl Probe for DeviceProbe {
        fn stat(&self, path: &Path) -> io::Result<drivesalvage_image::safety::NodeInfo> {
            assert!(
                path.starts_with("/fake"),
                "stat of a real path: {}",
                path.display()
            );
            Ok(drivesalvage_image::safety::NodeInfo {
                kind: NodeKind::BlockDevice,
                dev: 5,
                ino: 1,
                rdev: drivesalvage_image::safety::makedev(8, 16),
                len: 0,
                allocated: 0,
            })
        }
        fn device_size(&self, _: u64) -> io::Result<u64> {
            unreachable!("the gate must refuse first")
        }
        fn logical_block_size(&self, _: u64) -> io::Result<u32> {
            unreachable!("the gate must refuse first")
        }
        fn backing_disks(&self, _: u64) -> io::Result<std::collections::BTreeSet<u64>> {
            unreachable!("the gate must refuse first")
        }
        fn free_bytes(&self, _: &Path) -> io::Result<u64> {
            unreachable!("the gate must refuse first")
        }
        fn mounts(&self) -> io::Result<Vec<drivesalvage_image::safety::MountEntry>> {
            unreachable!("the gate must refuse first")
        }
    }

    #[test]
    fn device_source_needs_the_gate() {
        let tmp = TempDir::new("run-gate");
        let a = ImageArgs {
            source: "/fake/dev/sdx".into(),
            ..args(&tmp, quiet())
        };
        for engine in [ImageEngine::Native, ImageEngine::Ddrescue] {
            let a = ImageArgs {
                run: ImageRun {
                    engine,
                    ..a.run.clone()
                },
                ..a.clone()
            };
            let d = run(&a, &DeviceProbe, &AtomicBool::new(false), &mut io::sink());
            assert_eq!(d.code, 1);
            assert!(d.err.contains("--allow-device-source"), "{}", d.err);
            assert!(!tmp.join("disk.img").exists() && !tmp.join("disk.map").exists());
            assert!(!tmp.join("case.jsonl").exists());
        }
    }

    // ---- --wait-reconnect and --read-timeout ---------------------------------

    use drivesalvage_image::safety::{makedev, MountEntry, NodeInfo};
    use std::collections::{BTreeSet, HashMap};
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    const DEV_SIZE: u64 = 1 << 30;

    fn sdx() -> u64 {
        makedev(8, 16)
    }
    fn sdy() -> u64 {
        makedev(8, 48)
    }

    /// `/fake/dev/sdx` (the source) and `/fake/dev/sdy` (where it comes back),
    /// both 1 GiB; temp files are stat'ed for real and live on disk 8:32.
    struct FakeSys {
        tmp_dev: u64,
        mounts: Vec<MountEntry>,
    }

    impl FakeSys {
        fn new(tmp: &TempDir) -> FakeSys {
            FakeSys {
                tmp_dev: fs::metadata(tmp.path()).unwrap().dev(),
                mounts: Vec::new(),
            }
        }
    }

    fn nf() -> io::Error {
        io::Error::new(io::ErrorKind::NotFound, "fake: unknown")
    }

    impl Probe for FakeSys {
        fn stat(&self, path: &Path) -> io::Result<NodeInfo> {
            let rdev = match path.to_str() {
                Some("/fake/dev/sdx") => sdx(),
                Some("/fake/dev/sdx1") => makedev(8, 17),
                Some("/fake/dev/sdy") => sdy(),
                _ if path.starts_with("/fake") => return Err(nf()),
                _ => {
                    assert!(!path.starts_with("/dev"), "touched {}", path.display());
                    return fs::metadata(path).map(|m| NodeInfo::from_metadata(&m));
                }
            };
            Ok(NodeInfo {
                kind: NodeKind::BlockDevice,
                dev: 5,
                ino: rdev,
                rdev,
                len: 0,
                allocated: 0,
            })
        }
        fn device_size(&self, dev: u64) -> io::Result<u64> {
            [sdx(), sdy(), makedev(8, 17)]
                .contains(&dev)
                .then_some(DEV_SIZE)
                .ok_or_else(nf)
        }
        fn logical_block_size(&self, _: u64) -> io::Result<u32> {
            Ok(512)
        }
        fn backing_disks(&self, dev: u64) -> io::Result<BTreeSet<u64>> {
            if dev == self.tmp_dev {
                return Ok(BTreeSet::from([makedev(8, 32)]));
            }
            if dev == makedev(8, 49) {
                return Ok(BTreeSet::from([sdy()]));
            }
            if dev == makedev(8, 17) {
                return Ok(BTreeSet::from([sdx()]));
            }
            if [sdx(), sdy()].contains(&dev) {
                return Ok(BTreeSet::from([dev]));
            }
            Err(nf())
        }
        fn free_bytes(&self, _: &Path) -> io::Result<u64> {
            Ok(1 << 50)
        }
        fn mounts(&self) -> io::Result<Vec<MountEntry>> {
            Ok(self.mounts.clone())
        }
    }

    /// A fake sysfs tree under the temp dir: `block/<disk>/{size,dev,
    /// device/timeout}` and `dev/block/MAJ:MIN` links.
    fn sysfs_disk(sys: &Path, name: &str, dev: u64, timeout: Option<u32>) {
        let d = sys.join("block").join(name);
        fs::create_dir_all(d.join("device")).unwrap();
        fs::write(d.join("size"), format!("{}\n", DEV_SIZE / 512)).unwrap();
        let mm = format!(
            "{}:{}",
            drivesalvage_image::safety::dev_major(dev),
            drivesalvage_image::safety::dev_minor(dev)
        );
        fs::write(d.join("dev"), format!("{mm}\n")).unwrap();
        if let Some(t) = timeout {
            fs::write(d.join("device/timeout"), format!("{t}\n")).unwrap();
        }
        fs::create_dir_all(sys.join("dev/block")).unwrap();
        let link = sys.join("dev/block").join(&mm);
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&d, link).unwrap();
    }

    fn timeout_of(sys: &Path, name: &str) -> String {
        fs::read_to_string(sys.join("block").join(name).join("device/timeout"))
            .unwrap()
            .trim()
            .to_string()
    }

    struct FakeHost {
        sys: PathBuf,
        ids: HashMap<PathBuf, DriveIdentity>,
        links: Option<DriveIdentity>,
    }

    impl Host for FakeHost {
        fn identity_method(&self, _: &Path) -> Option<IdentityMethod> {
            Some(IdentityMethod::AtaIdentify)
        }
        fn identify(&self, path: &Path, m: IdentityMethod) -> Result<DriveIdentity, String> {
            if m == IdentityMethod::ByIdLink {
                return self.links.clone().ok_or_else(|| "no links".into());
            }
            self.ids
                .get(path)
                .cloned()
                .ok_or_else(|| "IDENTIFY DEVICE: Operation not permitted".into())
        }
        fn sysfs(&self) -> PathBuf {
            self.sys.clone()
        }
        fn dev_dir(&self) -> PathBuf {
            PathBuf::from("/fake/dev")
        }
        fn timeout_attr(&self) -> Box<dyn TimeoutAttr> {
            Box::new(SysfsTimeout {
                sysfs: self.sys.clone(),
            })
        }
        fn sleep(&self, _: Duration) {}
    }

    fn me() -> DriveIdentity {
        drivesalvage_image::fault::FakeFinder::ata("LS 240G S300", "AA000000000000008078", DEV_SIZE)
    }

    fn device_args(tmp: &TempDir) -> ImageArgs {
        let mut a = args(tmp, quiet());
        a.source = "/fake/dev/sdx".into();
        a.run.allow_device_source = true;
        a
    }

    fn host(tmp: &TempDir, ids: &[(&str, DriveIdentity)]) -> FakeHost {
        let sys = tmp.join("sys");
        sysfs_disk(&sys, "sdx", sdx(), Some(30));
        FakeHost {
            sys,
            ids: ids
                .iter()
                .map(|(p, id)| (PathBuf::from(p), id.clone()))
                .collect(),
            links: None,
        }
    }

    fn events(tmp: &TempDir) -> Vec<serde_json::Value> {
        read_entries(&tmp.join("case.jsonl")).unwrap()
    }

    fn kinds(e: &[serde_json::Value]) -> Vec<String> {
        e.iter()
            .map(|x| x["event"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn reconnect_options_need_a_device_source() {
        let (tmp, _) = setup("run-rc-file");
        for (w, t) in [(Some(600), None), (None, Some(5))] {
            let mut a = args(&tmp, quiet());
            a.run.wait_reconnect = w;
            a.run.read_timeout = t;
            let d = run(
                &a,
                &LinuxProbe::default(),
                &AtomicBool::new(false),
                &mut io::sink(),
            );
            assert_eq!(d.code, 1);
            assert!(d.err.contains("need a block-device source"), "{}", d.err);
            assert!(!tmp.join("disk.map").exists() && !tmp.join("case.jsonl").exists());
        }
    }

    #[test]
    fn an_unidentifiable_source_is_refused_before_reading() {
        let tmp = TempDir::new("run-rc-noid");
        let probe = FakeSys::new(&tmp);
        let h = host(&tmp, &[]);
        let mut a = device_args(&tmp);
        a.run.wait_reconnect = Some(600);
        a.run.read_timeout = Some(5);
        let d = run_on(&a, &probe, &h, &AtomicBool::new(false), &mut io::sink());
        assert_eq!(d.code, 1, "{}", d.out);
        assert!(d.out.contains("refused before reading"), "{}", d.out);
        assert!(d.out.contains("--reconnect-by-link"), "{}", d.out);
        assert!(d.out.contains("Operation not permitted"), "{}", d.out);
        assert!(!tmp.join("disk.img").exists() && !tmp.join("disk.map").exists());
        // The timeout was never touched.
        assert_eq!(timeout_of(&h.sys, "sdx"), "30");
        let e = events(&tmp);
        assert_eq!(kinds(&e), ["preflight", "note", "run-stopped"]);
        assert_eq!(e[2]["data"]["end"], "failed");

        // With --reconnect-by-link but no link either: still refused.
        a.run.reconnect_by_link = true;
        let d = run_on(&a, &probe, &h, &AtomicBool::new(false), &mut io::sink());
        assert_eq!(d.code, 1);
        assert!(d.out.contains("found nothing to match by"), "{}", d.out);

        // A partition cannot come back as a whole disk: refused up front.
        let part = h.sys.join("block/sdx/sdx1");
        fs::create_dir_all(&part).unwrap();
        fs::write(part.join("partition"), "1\n").unwrap();
        std::os::unix::fs::symlink(&part, h.sys.join("dev/block/8:17")).unwrap();
        let h = FakeHost {
            ids: HashMap::from([(PathBuf::from("/fake/dev/sdx1"), me())]),
            ..h
        };
        let mut a = device_args(&tmp);
        a.source = "/fake/dev/sdx1".into();
        a.run.wait_reconnect = Some(600);
        let d = run_on(&a, &probe, &h, &AtomicBool::new(false), &mut io::sink());
        assert_eq!(d.code, 1, "{}", d.out);
        assert!(d.out.contains("needs a whole-disk source"), "{}", d.out);
    }

    #[test]
    fn read_timeout_is_set_logged_and_restored_when_the_run_fails() {
        let tmp = TempDir::new("run-rc-timeout");
        let probe = FakeSys::new(&tmp);
        let h = host(&tmp, &[("/fake/dev/sdx", me())]);
        let mut a = device_args(&tmp);
        a.run.wait_reconnect = Some(60);
        a.run.read_timeout = Some(5);
        a.json = true;
        // The fake node cannot be opened: the run fails right after the
        // setting was made, and it must be restored anyway.
        let d = run_on(&a, &probe, &h, &AtomicBool::new(false), &mut io::sink());
        assert_eq!(d.code, 1, "{}", d.out);
        assert_eq!(timeout_of(&h.sys, "sdx"), "30");
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert!(v["result"]["error"]
            .as_str()
            .unwrap()
            .contains("cannot open /fake/dev/sdx"));
        let hs = v["result"]["host_settings"].as_array().unwrap();
        assert_eq!(hs.len(), 2);
        assert_eq!(hs[0]["action"], "set");
        assert_eq!(hs[0]["before"], 30);
        assert_eq!(hs[0]["after"], 5);
        assert_eq!(hs[1]["action"], "restored");
        let e = events(&tmp);
        let k = kinds(&e);
        let id = k.iter().position(|x| x == "source-identity").unwrap();
        assert_eq!(e[id]["data"]["identity"]["serial"], "AA000000000000008078");
        assert_eq!(e[id]["data"]["size"], DEV_SIZE);
        assert_eq!(k.iter().filter(|x| *x == "host-setting").count(), 2);
        assert_eq!(k.last().unwrap(), "run-stopped");

        // Not root (the attribute cannot be written): refused, nothing changed.
        let mut a = device_args(&tmp);
        a.run.read_timeout = Some(5);
        let nvme = TempDir::new("run-rc-nvme");
        let h2 = FakeHost {
            sys: nvme.join("sys"),
            ..host(&nvme, &[])
        };
        fs::remove_file(h2.sys.join("block/sdx/device/timeout")).unwrap();
        let d = run_on(&a, &probe, &h2, &AtomicBool::new(false), &mut io::sink());
        assert_eq!(d.code, 1);
        assert!(d.out.contains("--read-timeout"), "{}", d.out);
        assert!(
            d.out.contains("NVMe disks have no per-disk timeout"),
            "{}",
            d.out
        );
    }

    #[test]
    fn the_finder_lists_disks_rechecks_and_moves_the_timeout() {
        let tmp = TempDir::new("run-rc-finder");
        let mut probe = FakeSys::new(&tmp);
        let h = host(&tmp, &[]);
        sysfs_disk(&h.sys, "sdy", sdy(), Some(30));
        sysfs_disk(&h.sys, "nvme0n1", makedev(259, 0), None);
        for other in ["loop0", "sr0", "dm-0", "md0", "nvme0c0n1"] {
            sysfs_disk(&h.sys, other, makedev(7, 0), None);
        }
        let a = device_args(&tmp);
        let (g, _) = TimeoutGuard::apply(h.timeout_attr(), "sdx", 5).unwrap();
        let guard = RefCell::new(Some(g));
        let mut f = LinuxFinder {
            a: &a,
            probe: &probe,
            host: &h,
            guard: &guard,
            changes: Vec::new(),
        };
        let mut c: Vec<_> = f
            .candidates()
            .unwrap()
            .into_iter()
            .map(|c| (c.path, c.size))
            .collect();
        c.sort();
        assert_eq!(
            c,
            [
                (PathBuf::from("/fake/dev/nvme0n1"), DEV_SIZE),
                (PathBuf::from("/fake/dev/sdx"), DEV_SIZE),
                (PathBuf::from("/fake/dev/sdy"), DEV_SIZE),
            ]
        );
        let ok = f.recheck(Path::new("/fake/dev/sdy")).unwrap();
        assert!(ok.contains("checks"), "{ok}");
        // The old node is gone; the source is back as sdy.
        fs::remove_dir_all(h.sys.join("block/sdx")).unwrap();
        let notes = f.adopted(Path::new("/fake/dev/sdy")).unwrap();
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("sdx is gone"));
        assert_eq!(timeout_of(&h.sys, "sdy"), "5");
        assert_eq!(f.changes.len(), 2);
        drop(f);
        let r = guard.into_inner().unwrap().restore();
        assert_eq!(r.action, "restored");
        assert_eq!(timeout_of(&h.sys, "sdy"), "30");

        // A filesystem of the reappeared disk was mounted (an automounter):
        // the re-check refuses it.
        probe.mounts = vec![MountEntry {
            dev: makedev(8, 49),
            mount_point: "/media/x".into(),
            read_only: false,
        }];
        let guard = RefCell::new(None);
        let mut f = LinuxFinder {
            a: &a,
            probe: &probe,
            host: &h,
            guard: &guard,
            changes: Vec::new(),
        };
        let e = f.recheck(Path::new("/fake/dev/sdy")).unwrap_err();
        assert!(e.contains("source-mounts") && e.contains("/media/x"), "{e}");
        assert!(f.adopted(Path::new("/fake/dev/sdy")).unwrap().is_empty());
    }

    #[test]
    fn candidate_names_and_by_id_links() {
        for ok in ["sda", "sdb", "sdaa", "nvme0n1", "nvme12n3"] {
            assert!(is_candidate_name(ok), "{ok}");
        }
        for no in [
            "sd",
            "sda1",
            "nvme0",
            "nvme0n",
            "nvme0c0n1",
            "loop0",
            "sr0",
            "dm-0",
        ] {
            assert!(!is_candidate_name(no), "{no}");
        }
        let tmp = TempDir::new("run-rc-byid");
        let disk = tmp.join("sdb");
        let part = tmp.join("sdb1");
        fs::write(&disk, b"").unwrap();
        fs::write(&part, b"").unwrap();
        let by_id = tmp.join("by-id");
        fs::create_dir(&by_id).unwrap();
        for (name, target) in [
            ("usb-JMicron_Generic_0123-0:0", &disk),
            ("ata-LS_240G_S300_AA000000000000008078", &disk),
            ("usb-JMicron_Generic_0123-0:0-part1", &part),
        ] {
            std::os::unix::fs::symlink(target, by_id.join(name)).unwrap();
        }
        let id = by_id_identity(&by_id, &disk).unwrap();
        assert_eq!(
            id.links,
            [
                "ata-LS_240G_S300_AA000000000000008078",
                "usb-JMicron_Generic_0123-0:0"
            ]
        );
        assert!(id.unusable().is_none());
    }

    #[test]
    fn ddrescue_engine_on_an_image_file() {
        let ok = Process::new("ddrescue")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!("GNU ddrescue not found; skipping");
            return;
        }
        let (tmp, data) = setup("run-ddrescue");
        let a = args(
            &tmp,
            ImageRun {
                engine: ImageEngine::Ddrescue,
                ..ImageRun::default()
            },
        );
        let d = run(
            &a,
            &LinuxProbe::default(),
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert_eq!(d.code, 0, "{}", d.out);
        assert_eq!(fs::read(tmp.join("disk.img")).unwrap(), data);
        let e = read_entries(&tmp.join("case.jsonl")).unwrap();
        let kinds: Vec<&str> = e.iter().map(|x| x["event"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            [
                "preflight",
                "run-started",
                "pass-started",
                "pass-finished",
                "pass-started",
                "pass-finished",
                "map-stats",
                "run-stopped"
            ]
        );
        // Our parser reads ddrescue's mapfile.
        let m = Mapfile::load(&tmp.join("disk.map")).unwrap();
        assert_eq!(m.blocks.len(), 1);
    }
}
