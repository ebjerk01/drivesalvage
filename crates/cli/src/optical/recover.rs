// SPDX-License-Identifier: GPL-3.0-or-later
//! `optical recover`: one disc, several drives, one recovery project.
//!
//! 1. The first drive reads the whole disc once (a fast forward pass, no
//!    retries), into the project.
//! 2. The project is merged; what is not recovered is the bad set.
//! 3. Each further drive retries only the bad set (`--passes` retry passes,
//!    with the retry strategy given), then the project is merged again and the
//!    bad set shrinks.
//! 4. The report says what each drive contributed: sectors recovered after its
//!    turn that were not before, and from the final merge its reads and the
//!    recovered sectors whose result rests on its data.
//!
//! Every sample keeps its drive identity, so `dsr merge` votes across drives
//! (each source one equal share). Sectors not readable in the read mode (wrong
//! mode) are not retried by later drives either. A drive that fails (no disc,
//! another read mode than the project) is reported and the next one is used.
//!
//! Provenance: original code over `optical read` and `dsr merge`.

use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

use drivesalvage_dsr::{MergeOptions, Project};
use drivesalvage_image::{BlockStatus, Mapfile};
use drivesalvage_merge::DriveStats;
use drivesalvage_transport::Transport;

use super::{parse as parse_optical, read_with_map, Event, MapObserver, OpticalCmd, SectorMark};
use crate::args::ProgressMode;
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

/// Default retry passes of each further drive.
pub const DEFAULT_RETRY_PASSES: u32 = 3;

/// `optical recover`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoverArgs {
    pub project: PathBuf,
    pub drives: Vec<PathBuf>,
    /// Retry passes of each drive after the first.
    pub passes: u32,
    /// `optical read` options for every drive (mode, chunk, timeout, retry
    /// strategy, C2 options).
    pub read_opts: Vec<String>,
    pub timeout_s: u32,
    pub json: bool,
    pub progress: ProgressMode,
}

/// Options passed on to `optical read` (with a value, or a switch).
const WITH_VALUE: [&str; 10] = [
    "--stall-grace",
    "--mode",
    "--skip-max",
    "--gap-time",
    "--agree",
    "--chunk",
    "--retry-budget",
    "--c2-order",
    "--c2-shift",
    "--range",
];
const SWITCHES: [&str; 9] = [
    "--no-skip",
    "--fua-retries",
    "--vary-retries",
    "--no-raw-fallback",
    "--no-c2",
    "--c2-block",
    "--read12",
    "--reverse-retries",
    "--omnidrive",
];

/// Parses the words after `optical recover`. `Ok(None)` means help.
pub fn parse(args: &[String]) -> Result<Option<RecoverArgs>, String> {
    let mut it = args.iter().map(String::as_str);
    let (mut project, mut drives, mut opts) = (None, Vec::new(), Vec::new());
    let (mut passes, mut json, mut progress) = (DEFAULT_RETRY_PASSES, false, ProgressMode::Text);
    let mut timeout_s = super::DEFAULT_TIMEOUT_S;
    while let Some(w) = it.next() {
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v.to_string())),
            _ => (w, None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match &inline {
                Some(v) => Ok(v.clone()),
                None => it
                    .next()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{name} needs a value")),
            }
        };
        match flag {
            "-h" | "--help" => return Ok(None),
            "--json" => json = true,
            "--project" => project = Some(PathBuf::from(value("--project")?)),
            "--drive" => drives.push(PathBuf::from(value("--drive")?)),
            "--passes" => {
                passes = value("--passes")?
                    .parse()
                    .ok()
                    .filter(|n| (1..=1000).contains(n))
                    .ok_or("--passes must be 1 to 1000")?
            }
            "--timeout" => {
                timeout_s = value("--timeout")?
                    .parse()
                    .ok()
                    .filter(|n| (1..=3600).contains(n))
                    .ok_or("--timeout must be 1 to 3600 seconds")?;
                opts.extend(["--timeout".to_string(), timeout_s.to_string()]);
            }
            "--progress" => {
                progress = match value("--progress")?.as_str() {
                    "text" => ProgressMode::Text,
                    "jsonl" => ProgressMode::Jsonl,
                    "none" => ProgressMode::None,
                    o => {
                        return Err(format!(
                            "unknown --progress '{o}' (expected text, jsonl or none)"
                        ))
                    }
                }
            }
            f if WITH_VALUE.contains(&f) => {
                let v = value(f)?;
                opts.extend([f.to_string(), v]);
            }
            f if SWITCHES.contains(&f) && inline.is_none() => opts.push(f.to_string()),
            f => return Err(format!("optical recover: unknown option '{f}'")),
        }
    }
    let project = project.ok_or("optical recover: missing --project <DIR.dsr>")?;
    if drives.is_empty() {
        return Err("optical recover: give at least one --drive <DEVICE>".into());
    }
    for (i, d) in drives.iter().enumerate() {
        if drives[..i].contains(d) {
            return Err(format!("--drive {} is given twice", d.display()));
        }
    }
    let a = RecoverArgs {
        project,
        drives,
        passes,
        read_opts: opts,
        timeout_s,
        json,
        progress,
    };
    // Check the read options now, not after the first drive.
    read_args(&a, 0, Path::new("/dev/null"), None)?;
    Ok(Some(a))
}

/// The `optical read` of drive `i`: a fast pass for the first drive (or while
/// nothing is known), retries of `bad` for the others.
fn read_args(
    a: &RecoverArgs,
    i: usize,
    dev: &Path,
    bad: Option<&[Range<i64>]>,
) -> Result<super::ReadArgs, String> {
    let fast = bad.is_none();
    let passes = if fast { 1 } else { a.passes };
    let mut v: Vec<String> = vec![
        "read".into(),
        "--project".into(),
        a.project.display().to_string(),
        "--json".into(),
        "--passes".into(),
        passes.to_string(),
    ];
    v.extend(a.read_opts.iter().cloned());
    v.push("--".into());
    v.push(dev.display().to_string());
    match parse_optical(&v).map_err(|e| format!("drive {}: {e}", i + 1))? {
        Some(OpticalCmd::Read(mut r)) => {
            r.strategy.only = bad.map(<[_]>::to_vec);
            Ok(r)
        }
        _ => Err("optical recover: bad read options".into()),
    }
}

/// One drive's turn.
#[derive(Debug, Clone, Serialize)]
pub struct DriveTurn {
    /// 1-based, in `--drive` order.
    pub index: usize,
    pub device: String,
    /// `fast` (whole disc, no retries) or `retry` (the bad set only).
    pub role: &'static str,
    /// Bad ranges this drive was given (`retry`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub given: Vec<[i64; 2]>,
    /// Its `optical read` result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Recovered sectors in the merged project before and after its turn.
    pub recovered_before: u64,
    pub recovered_after: u64,
}

/// Result of `optical recover`.
#[derive(Debug, Clone, Serialize)]
pub struct RecoverReport {
    pub project: String,
    pub turns: Vec<DriveTurn>,
    /// Sectors in the merged range.
    pub sectors: u64,
    pub recovered: u64,
    /// Not recovered after every drive (wrong-mode sectors included).
    pub bad_ranges: Vec<[i64; 2]>,
    /// From the final merge: reads and contributions per drive.
    pub drives: Vec<DriveStats>,
    pub interrupted: bool,
}

struct Merged {
    sectors: u64,
    recovered: u64,
    bad: Vec<Range<i64>>,
    drives: Vec<DriveStats>,
    first: i64,
    statuses: Vec<BlockStatus>,
}

/// The `--agree N` among the read options (checked when parsed).
fn agree_of(a: &RecoverArgs) -> Option<u32> {
    a.read_opts
        .windows(2)
        .rev()
        .find(|w| w[0] == "--agree")
        .and_then(|w| w[1].parse().ok())
}

/// Merges the project and reads back its bad ranges.
fn merge(dir: &Path, agree: Option<u32>) -> Result<Merged, String> {
    let mut p = Project::open(dir).map_err(|e| format!("project {}: {e}", dir.display()))?;
    let m = p
        .merge(&MergeOptions {
            agree_reads: agree,
            ..MergeOptions::default()
        })
        .map_err(|e| format!("merge: {e}"))?;
    let tf = m
        .resolved
        .file("mapfile")
        .ok_or("merge: the resolution has no mapfile")?;
    let path = p.path_of(&tf.path).map_err(|e| e.to_string())?;
    let map = Mapfile::load(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let ss = u64::from(m.resolved.sector_size);
    let first = m.resolved.first_lba;
    let mut statuses = Vec::new();
    let mut bad: Vec<Range<i64>> = Vec::new();
    for b in &map.blocks {
        let (a, n) = ((b.pos / ss) as i64, (b.size / ss) as i64);
        statuses.extend(std::iter::repeat_n(b.status, n as usize));
        if b.status != BlockStatus::Finished && n > 0 {
            let r = first + a..first + a + n;
            match bad.last_mut() {
                Some(l) if l.end == r.start => l.end = r.end,
                _ => bad.push(r),
            }
        }
    }
    Ok(Merged {
        sectors: m.summary.sectors,
        recovered: m.summary.recovered(),
        bad,
        drives: m.drives,
        first,
        statuses,
    })
}

/// Sends the merged project's state as a full map.
fn send_map(map: &mut dyn MapObserver, m: &Merged) {
    let end = m.first + m.statuses.len() as i64;
    map.range(m.first, end, 0);
    let marks: Vec<SectorMark> = m
        .statuses
        .iter()
        .map(|s| match s {
            BlockStatus::Finished => SectorMark::Recovered,
            BlockStatus::NonTried => SectorMark::Untried,
            _ => SectorMark::Bad,
        })
        .collect();
    map.marks(m.first, &marks);
}

fn pairs(v: &[Range<i64>]) -> Vec<[i64; 2]> {
    v.iter().map(|r| [r.start, r.end]).collect()
}

/// A drive for [`recover_with`]: its device path (for the report and the
/// sample source), its transport and the kernel's transfer limit.
pub struct DriveSlot<'a, T: Transport + ?Sized> {
    pub device: PathBuf,
    pub dev: &'a mut T,
    pub max_transfer: Option<usize>,
}

/// `optical recover` over any transports. `events` gets each drive's read
/// events with the drive's index (0-based); `map` sees each read's sector map
/// and, after each merge, the merged project's map.
pub fn recover_with<T: Transport + ?Sized>(
    drives: &mut [DriveSlot<'_, T>],
    a: &RecoverArgs,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(usize, Event),
    map: &mut dyn MapObserver,
) -> Done {
    let mut turns = Vec::new();
    let mut bad: Option<Vec<Range<i64>>> = None;
    let mut last: Option<Merged> = None;
    let mut interrupted = false;
    let mut failed = false;
    // A project with observations already: start from its merge.
    if a.project.join(drivesalvage_dsr::project::MANIFEST).exists() {
        if let Ok(m) = merge(&a.project, agree_of(a)) {
            bad = Some(m.bad.clone());
            last = Some(m);
        }
    }
    for (i, slot) in drives.iter_mut().enumerate() {
        let before = last.as_ref().map_or(0, |m| m.recovered);
        let device = slot.device.display().to_string();
        if stop() {
            interrupted = true;
            break;
        }
        if bad.as_ref().is_some_and(Vec::is_empty) {
            turns.push(DriveTurn {
                index: i + 1,
                device,
                role: "retry",
                given: Vec::new(),
                read: None,
                error: Some("not used: nothing left to recover".into()),
                recovered_before: before,
                recovered_after: before,
            });
            continue;
        }
        let ra = match read_args(a, i, &slot.device, bad.as_deref()) {
            Ok(r) => r,
            Err(e) => return Done::fail(e),
        };
        let d = read_with_map(
            &mut *slot.dev,
            &ra,
            slot.max_transfer,
            stop,
            &mut |e| events(i, e),
            map,
        );
        let read = serde_json::from_str::<Value>(&d.out)
            .ok()
            .map(|v| v["result"].clone());
        let mut error = (d.code != 0 && d.code != 130).then(|| d.err.trim().to_string());
        let merged = match merge(&a.project, agree_of(a)) {
            Ok(m) => {
                send_map(map, &m);
                Some(m)
            }
            Err(e) if error.is_none() && read.is_some() => {
                error = Some(e);
                None
            }
            Err(_) => None,
        };
        failed |= error.is_some();
        let after = merged.as_ref().map_or(before, |m| m.recovered);
        turns.push(DriveTurn {
            index: i + 1,
            device,
            role: if bad.is_none() { "fast" } else { "retry" },
            given: bad.as_deref().map(pairs).unwrap_or_default(),
            read,
            error,
            recovered_before: before,
            recovered_after: after,
        });
        if let Some(m) = merged {
            bad = Some(m.bad.clone());
            last = Some(m);
        }
        if d.code == 130 {
            interrupted = true;
            break;
        }
    }
    let report = RecoverReport {
        project: a.project.display().to_string(),
        turns,
        sectors: last.as_ref().map_or(0, |m| m.sectors),
        recovered: last.as_ref().map_or(0, |m| m.recovered),
        bad_ranges: last.as_ref().map(|m| pairs(&m.bad)).unwrap_or_default(),
        drives: last.map(|m| m.drives).unwrap_or_default(),
        interrupted,
    };
    let out = match (a.progress, a.json) {
        (ProgressMode::Jsonl, _) => {
            let mut v = serde_json::to_value(envelope(&report)).unwrap_or_default();
            v["type"] = "result".into();
            v.to_string()
        }
        (_, true) => to_json(&envelope(&report)),
        _ => render(&report),
    };
    Done {
        out,
        err: if interrupted {
            "interrupted; the project is synced, re-run to resume".into()
        } else {
            String::new()
        },
        code: if interrupted {
            130
        } else if failed {
            1
        } else {
            0
        },
    }
}

fn envelope(r: &RecoverReport) -> Value {
    json!({"tool": TOOL, "version": VERSION, "command": "optical recover", "result": r})
}

fn render(r: &RecoverReport) -> String {
    let mut o = String::new();
    line(&mut o, "Project", &r.project);
    for t in &r.turns {
        let what = match (t.role, &t.error) {
            (_, Some(e)) if t.read.is_none() => format!("failed: {e}"),
            ("fast", _) => format!("whole disc, {} recovered", t.recovered_after),
            _ => format!(
                "{} bad ranges, +{} recovered",
                t.given.len(),
                t.recovered_after.saturating_sub(t.recovered_before)
            ),
        };
        line(
            &mut o,
            &format!("Drive {} ({})", t.index, t.role),
            format!("{}: {what}", t.device),
        );
        if let (Some(e), Some(_)) = (&t.error, &t.read) {
            line(&mut o, "Warning", e);
        }
    }
    line(
        &mut o,
        "Recovered",
        format!("{} of {} sectors", r.recovered, r.sectors),
    );
    for b in r.bad_ranges.iter().take(20) {
        line(
            &mut o,
            "Bad range",
            format!("LBA {}..={} ({} sectors)", b[0], b[1] - 1, b[1] - b[0]),
        );
    }
    for d in &r.drives {
        line(
            &mut o,
            "Contribution",
            format!(
                "{}: {} reads ({} failed), data in {} recovered sectors, {} from it alone",
                d.drive, d.samples, d.failed_samples, d.contributed_sectors, d.sole_sectors
            ),
        );
    }
    o
}

#[cfg(target_os = "linux")]
pub(crate) fn recover_devices(a: &RecoverArgs) -> Done {
    use drivesalvage_transport::linux::{catch_sigint, sigint_received};
    // Every drive's commands run on its own I/O thread with a stall
    // watchdog (crate::stall).
    let grace = match stall_grace(&a.read_opts) {
        Ok(g) => g,
        Err(e) => return Done::fail(e),
    };
    let sink = if a.progress == ProgressMode::Jsonl {
        crate::stall::Sink::Jsonl
    } else {
        crate::stall::Sink::Stderr
    };
    let mut devs = Vec::new();
    for p in &a.drives {
        let d = match super::open_device(p, a.timeout_s) {
            Ok(d) => d,
            Err(e) => return Done::fail(e),
        };
        let max = d.max_transfer_bytes();
        let timeout = std::time::Duration::from_secs(u64::from(a.timeout_s));
        match crate::stall::watch(d, timeout, grace, sigint_received, sink) {
            Ok(w) => devs.push((p.clone(), max, w)),
            Err(e) => return Done::fail(e),
        }
    }
    if let Err(e) = catch_sigint() {
        return Done::fail(format!("cannot install the Ctrl-C handler: {e}"));
    }
    let mut slots: Vec<DriveSlot<'_, _>> = devs
        .iter_mut()
        .map(|(p, max, d)| DriveSlot {
            device: p.clone(),
            max_transfer: *max,
            dev: d,
        })
        .collect();
    let done = match a.progress {
        ProgressMode::Jsonl => {
            let mut feed = crate::mapfeed::MapFeed::new(std::io::stdout(), "lba", 0, 0, 0);
            let mut events = |i: usize, e: Event| {
                let mut v = super::event_json(e);
                v["drive"] = (i + 1).into();
                println!("{v}");
            };
            let d = recover_with(&mut slots, a, &sigint_received, &mut events, &mut feed);
            feed.flush();
            d
        }
        ProgressMode::None => recover_with(
            &mut slots,
            a,
            &sigint_received,
            &mut |_, _| {},
            &mut super::NoMap,
        ),
        ProgressMode::Text => {
            let mut text = super::stderr_events();
            let mut current = None;
            let mut events = |i: usize, e: Event| {
                if current != Some(i) {
                    current = Some(i);
                    eprintln!("== drive {}: {}", i + 1, a.drives[i].display());
                }
                text(e);
            };
            recover_with(
                &mut slots,
                a,
                &sigint_received,
                &mut events,
                &mut super::NoMap,
            )
        }
    };
    drop(slots);
    devs.iter()
        .fold(done, |d, (_, _, w)| crate::stall::finish(d, w))
}

#[cfg(target_os = "linux")]
/// `--stall-grace S` among the read options passed on to every drive.
fn stall_grace(read_opts: &[String]) -> Result<Option<u64>, String> {
    let mut it = read_opts.iter();
    while let Some(w) = it.next() {
        if let Some(v) = w.strip_prefix("--stall-grace=") {
            return crate::stall::parse_grace_option(v).map(Some);
        }
        if w == "--stall-grace" {
            let v = it.next().ok_or("--stall-grace needs a value")?;
            return crate::stall::parse_grace_option(v).map(Some);
        }
    }
    Ok(None)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn recover_devices(_: &RecoverArgs) -> Done {
    Done::fail("device access is only implemented on Linux")
}
