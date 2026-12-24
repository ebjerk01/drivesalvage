// SPDX-License-Identifier: GPL-3.0-or-later
//! SCSI data tapes (LTO, DDS, DLT, AIT, ...) for the desktop app's "Data
//! tapes & archives" page: the tape drives the kernel lists (sysfs, nothing
//! is opened), a drive's identity, cartridge, density and TapeAlert flags
//! (`drivesalvage tape identify`, read-only: log page 12h only, never 2Eh,
//! which clears the flags), `tape read` as a logged job with live counts,
//! and the tape movements (rewind, load, unload) behind the tape-motion
//! opt-in (`Effect::TapeMotion`, off by default). Nothing here writes to a
//! tape. Not the camcorder tapes of [`crate::tape`].
//!
//! Provenance: original code over the CLI library (`drivesalvage::scsitape`)
//! and the Linux sysfs ABI (`/sys/bus/scsi/devices/H:C:T:L/{type,vendor,
//! model,rev}`, the st driver's `scsi_tape/nstN` and sg's
//! `scsi_generic/sgN` entries; SCSI peripheral device type 1 is a
//! sequential-access device, SPC-4 Table 51).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drivesalvage::scsitape::{self, ReadOpts, TapeReadReport};
pub use drivesalvage::scsitape::{Motion, ReadProgress};
use drivesalvage_transport::Transport;
use serde_json::json;

use crate::jobs::{self, Ctx};
use crate::{human, Result};

/// A tape drive as sysfs lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    /// The non-rewinding node, `/dev/nstN`.
    pub node: PathBuf,
    /// Its SCSI generic node, when the sg driver is loaded.
    pub sg: Option<PathBuf>,
    pub vendor: String,
    pub model: String,
    pub revision: String,
    /// `H:C:T:L`.
    pub address: String,
}

impl Drive {
    /// "HP Ultrium 5-SCSI".
    pub fn name(&self) -> String {
        let s = format!("{} {}", self.vendor.trim(), self.model.trim());
        let s = s.trim();
        if s.is_empty() {
            "Tape drive".into()
        } else {
            s.to_owned()
        }
    }
}

fn attr(p: &Path) -> String {
    fs::read_to_string(p)
        .map(|s| s.trim().chars().take(64).collect())
        .unwrap_or_default()
}

/// The first `PREFIX<number>` entry of `dir` (`nst0`, not `nst0a`).
fn numbered(dir: &Path, prefix: &str) -> Option<String> {
    let mut v: Vec<(u32, String)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_str()?.to_owned();
            let k: u32 = n.strip_prefix(prefix)?.parse().ok()?;
            Some((k, n))
        })
        .collect();
    v.sort();
    v.into_iter().next().map(|(_, n)| n)
}

/// The tape drives under `root` (`/`, or a fake tree for tests): every
/// SCSI device of type 1 with a non-rewinding st node, sorted by node.
pub fn list_in(root: &Path) -> Vec<Drive> {
    let mut v: Vec<(u32, Drive)> = fs::read_dir(root.join("sys/bus/scsi/devices"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let d = e.path();
            if attr(&d.join("type")) != "1" {
                return None;
            }
            let nst = numbered(&d.join("scsi_tape"), "nst")?;
            let n: u32 = nst[3..].parse().ok()?;
            Some((
                n,
                Drive {
                    node: PathBuf::from("/dev").join(&nst),
                    sg: numbered(&d.join("scsi_generic"), "sg")
                        .map(|s| PathBuf::from("/dev").join(s)),
                    vendor: attr(&d.join("vendor")),
                    model: attr(&d.join("model")),
                    revision: attr(&d.join("rev")),
                    address: e.file_name().to_string_lossy().into_owned(),
                },
            ))
        })
        .collect();
    v.sort_by_key(|(n, _)| *n);
    v.into_iter().map(|(_, d)| d).collect()
}

/// The tape drives of this machine (or of `DRIVESALVAGE_UI_SYSROOT`).
pub fn list() -> Vec<Drive> {
    list_in(&crate::disks::sys_root())
}

/// A TapeAlert flag that is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub flag: u16,
    pub name: String,
    /// "critical", "warning" or "information".
    pub severity: String,
}

/// What `tape identify` found, for people.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DriveView {
    /// "TANDBERG LTO-4 HH".
    pub name: String,
    /// TEST UNIT READY: "ready", or why not.
    pub ready: String,
    /// A cartridge is loaded and ready.
    pub loaded: bool,
    /// Label and value, in reading order.
    pub props: Vec<(String, String)>,
    /// TapeAlert flags set (log page 12h); `None`: the drive has no page
    /// 12h (page 2Eh is never read here: reading it clears the flags).
    pub alerts: Option<Vec<Alert>>,
    /// Notes and steps that failed.
    pub notes: Vec<String>,
}

/// Identify the drive and its cartridge on an open transport. Read-only
/// commands only.
pub fn identify_on<T: Transport>(t: &mut T) -> Result<DriveView> {
    let r = scsitape::identify(t, false).map_err(|e| format!("{}: {}", e.step, e.error))?;
    let i = &r.inquiry;
    let mut props: Vec<(String, String)> = Vec::new();
    let mut p = |k: &str, v: String| {
        if !v.trim().is_empty() {
            props.push((k.to_owned(), v));
        }
    };
    p("Vendor", i.vendor.trim().to_owned());
    p("Product", i.product.trim().to_owned());
    p("Revision", i.revision.trim().to_owned());
    if let Some(s) = &r.serial {
        p("Serial", s.clone());
    }
    p("Status", r.ready.clone());
    let loaded = r.ready == "ready";
    if let Some(m) = &r.mode {
        if let Some(d) = m.density_code {
            p(
                "Density",
                format!("{} ({d:02X}h)", m.density_name.unwrap_or("unknown")),
            );
        }
        match m.block_len {
            Some(0) => p("Block size", "variable".into()),
            Some(n) => p("Block size", format!("{n} bytes (fixed)")),
            None => {}
        }
        if let Some(c) = &m.compression {
            p(
                "Compression",
                format!(
                    "{}{}",
                    if c.enabled { "on" } else { "off" },
                    if c.capable { "" } else { " (not capable)" }
                ),
            );
        }
        if m.write_protected {
            p("Write protect", "on".into());
        }
    }
    if let Some(b) = &r.block_limits {
        p(
            "Block limits",
            format!("{} to {} bytes", b.min_block_len, b.max_block_len),
        );
    }
    if !r.densities_medium.is_empty() {
        let names: Vec<String> = r
            .densities_medium
            .iter()
            .map(|d| {
                let mut s = d.name.trim().to_owned();
                if d.capacity_mb > 0 {
                    s.push_str(&format!(
                        ", {}",
                        human::bytes(u64::from(d.capacity_mb) * 1_000_000)
                    ));
                }
                s
            })
            .collect();
        p("Medium", names.join("; "));
    }
    if let Some(pos) = &r.position {
        p(
            "Position",
            match pos.block {
                Some(0) => "at the beginning of the tape".into(),
                Some(b) => format!("logical object {b} of partition {}", pos.partition),
                None => "unknown".into(),
            },
        );
    }
    for a in r.attributes.iter().take(16) {
        p(&format!("Cartridge {}", a.name), a.value.clone());
    }
    if let Some(b) = r.lifetime_written_bytes {
        p("Written (lifetime)", human::bytes(b));
    }
    if let Some(b) = r.lifetime_read_bytes {
        p("Read (lifetime)", human::bytes(b));
    }
    let alerts = r.tapealert.as_ref().map(|v| {
        v.iter()
            .map(|f| Alert {
                flag: f.flag,
                name: f.name.to_owned(),
                severity: f.severity.to_owned(),
            })
            .collect()
    });
    let mut notes = r.notes.clone();
    notes.extend(r.errors.iter().map(|e| format!("{}: {}", e.step, e.error)));
    Ok(DriveView {
        name: format!("{} {}", i.vendor.trim(), i.product.trim())
            .trim()
            .to_owned(),
        ready: r.ready.clone(),
        loaded,
        props,
        alerts,
        notes,
    })
}

#[cfg(target_os = "linux")]
fn open(node: &Path) -> Result<drivesalvage_transport::linux::LinuxDevice> {
    use drivesalvage_transport::linux::{DeviceKind, LinuxDevice};
    LinuxDevice::open(node, DeviceKind::Tape)
        .map_err(|e| human::error(&format!("cannot open {}: {e}", node.display())))
}

/// Identify the drive at `node` (`/dev/nstN` or its `/dev/sgN`).
#[cfg(target_os = "linux")]
pub fn identify(node: &Path) -> Result<DriveView> {
    let mut d = open(node)?;
    identify_on(&mut d)
}

#[cfg(not(target_os = "linux"))]
pub fn identify(_node: &Path) -> Result<DriveView> {
    Err("tape drives are only supported on Linux".into())
}

/// The read options the page offers (those of `tape read`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOptions {
    /// A new or empty folder.
    pub out: PathBuf,
    /// Rewind first (needs `allow_motion`).
    pub rewind: bool,
    /// The tape-motion opt-in (`--allow-tape-motion`).
    pub allow_motion: bool,
    pub retries: u32,
    /// Bad blocks in a row before the rest of a tape file is spaced over.
    pub max_errors: u32,
    /// Bytes per READ; `None`: the drive's maximum block, up to 16 MiB.
    pub buffer: Option<u32>,
    /// Variable blocks even when the drive is set to a fixed block size.
    pub variable: bool,
    /// Stop after this many tape files (`None`: all).
    pub max_files: Option<u32>,
}

impl Default for ReadOptions {
    fn default() -> Self {
        let d = ReadOpts::default();
        ReadOptions {
            out: PathBuf::new(),
            rewind: false,
            allow_motion: false,
            retries: d.retries,
            max_errors: d.max_errors,
            buffer: None,
            variable: false,
            max_files: None,
        }
    }
}

/// Buffer sizes the page offers: `None` is the drive's maximum.
pub const BUFFERS: &[(Option<u32>, &str)] = &[
    (None, "The drive's largest block (up to 16 MiB)"),
    (Some(64 << 10), "64 KiB"),
    (Some(256 << 10), "256 KiB"),
    (Some(1 << 20), "1 MiB"),
    (Some(4 << 20), "4 MiB"),
    (Some(16 << 20), "16 MiB"),
];

impl ReadOptions {
    /// The equivalent command line (for the work log).
    pub fn argv(&self, node: &Path) -> Vec<String> {
        let mut a = vec![
            "tape".to_owned(),
            "read".into(),
            node.display().to_string(),
            self.out.display().to_string(),
            "--retries".into(),
            self.retries.to_string(),
            "--max-errors".into(),
            self.max_errors.to_string(),
        ];
        if let Some(b) = self.buffer {
            a.extend(["--buffer".into(), b.to_string()]);
        }
        if self.variable {
            a.push("--variable".into());
        }
        if let Some(m) = self.max_files {
            a.extend(["--max-files".into(), m.to_string()]);
        }
        if self.rewind {
            a.push("--rewind".into());
        }
        if self.allow_motion {
            a.push("--allow-tape-motion".into());
        }
        a
    }

    fn opts(&self) -> ReadOpts {
        ReadOpts {
            out: self.out.clone(),
            max_files: self.max_files,
            buffer: self.buffer,
            retries: self.retries.min(100),
            max_errors: self.max_errors.clamp(1, 1_000_000),
            variable: self.variable,
            rewind: self.rewind,
            allow_tape_motion: self.allow_motion,
            ..ReadOpts::default()
        }
    }

    /// Why the read cannot start, if it cannot (no device is opened).
    pub fn blocker(&self) -> Option<String> {
        if self.out.as_os_str().is_empty() {
            return Some("Choose a folder for the tape files".into());
        }
        if self.rewind && !self.allow_motion {
            return Some(
                "Rewinding moves the tape: turn on \"Allow tape motion\" first, or read from where the tape is"
                    .into(),
            );
        }
        match fs::read_dir(&self.out).map(|mut d| d.next().is_some()) {
            Ok(true) => Some(format!(
                "{} is not empty: tape files go into a new or empty folder",
                self.out.display()
            )),
            Ok(false) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(format!("cannot use {}: {e}", self.out.display())),
        }
    }
}

/// One tape file as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TapeFile {
    pub index: u32,
    /// `file-0000.bin`, in the output folder.
    pub image: String,
    pub blocks: u64,
    pub bytes: u64,
    pub bad_blocks: u64,
    /// "tar", "cpio", "mtf", "ltfs", "unknown", ...
    pub format: String,
    /// "tar (POSIX ustar)".
    pub detail: String,
    /// "filemark", "end of data", ...
    pub ended_by: String,
}

impl TapeFile {
    /// The Archives tab can open it (an archive format `unpack` reads).
    pub fn opens(&self) -> bool {
        matches!(
            self.format.as_str(),
            "tar" | "cpio" | "gzip" | "bzip2" | "xz" | "zstd" | "ltfs" | "mtf"
        )
    }
}

/// What a tape read found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOutcome {
    pub out: PathBuf,
    pub drive: String,
    pub files: Vec<TapeFile>,
    pub blocks: u64,
    pub bytes: u64,
    pub bad_blocks: u64,
    /// Why the read stopped.
    pub end: String,
    pub stopped_on_error: bool,
    pub notes: Vec<String>,
    /// "mtf" or "ltfs" when the whole folder is one archive (open the
    /// folder, not a single tape file).
    pub whole: Option<&'static str>,
}

impl ReadOutcome {
    fn from(r: &TapeReadReport, out: &Path) -> ReadOutcome {
        let files: Vec<TapeFile> = r
            .files
            .iter()
            .map(|f| TapeFile {
                index: f.index,
                image: f.image.clone(),
                blocks: f.blocks,
                bytes: f.bytes,
                bad_blocks: f.bad_blocks.len() as u64,
                format: f.format.format.to_owned(),
                detail: f.format.detail.clone(),
                ended_by: f.ended_by.clone(),
            })
            .collect();
        let whole = if files.iter().any(|f| f.format == "mtf") {
            Some("mtf")
        } else if files.iter().any(|f| f.format == "ltfs") {
            Some("ltfs")
        } else {
            None
        };
        ReadOutcome {
            out: out.to_owned(),
            drive: r.drive.clone(),
            files,
            blocks: r.blocks,
            bytes: r.bytes,
            bad_blocks: r.bad_blocks,
            end: r.end.clone(),
            stopped_on_error: r.stopped_on_error,
            notes: r.notes.clone(),
            whole,
        }
    }

    /// One line for the job's end.
    pub fn verdict(&self) -> String {
        let files = match self.files.len() {
            1 => "1 tape file".to_owned(),
            n => format!("{n} tape files"),
        };
        let bad = match self.bad_blocks {
            0 => "no bad blocks".to_owned(),
            1 => "1 bad block".to_owned(),
            n => format!("{n} bad blocks"),
        };
        format!("{files}, {}, {bad}; {}", human::bytes(self.bytes), self.end)
    }
}

/// What a running tape read reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapeEvent {
    /// A step for the job's log.
    Step(String),
    /// A line of the read's own log (a bad block, a finished tape file).
    Line(String),
    /// The counts so far.
    Progress(ReadProgress),
}

/// Lines of the CLI's live log, as events.
struct Lines<'a> {
    buf: Vec<u8>,
    ev: &'a mut dyn FnMut(TapeEvent),
}

impl std::io::Write for Lines<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(b);
        while let Some(i) = self.buf.iter().position(|&c| c == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            let s = String::from_utf8_lossy(&line).trim().to_owned();
            let s = s.strip_prefix("tape: ").unwrap_or(&s).to_owned();
            if !s.is_empty() {
                (self.ev)(TapeEvent::Line(s));
            }
        }
        if self.buf.len() > 4096 {
            self.buf.clear();
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn emit(c: &std::cell::RefCell<&mut dyn FnMut(TapeEvent)>, e: TapeEvent) {
    let mut g = c.borrow_mut();
    (*g)(e)
}

/// The read itself on an open transport, inside a job.
pub fn read_on<T: Transport>(
    t: &mut T,
    o: &ReadOptions,
    stop: &dyn Fn() -> bool,
    ev: &mut dyn FnMut(TapeEvent),
) -> Result<ReadOutcome> {
    let opts = o.opts();
    let mut last = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let mut pending: Option<ReadProgress> = None;
    let r = {
        let ev_cell: std::cell::RefCell<&mut dyn FnMut(TapeEvent)> = std::cell::RefCell::new(ev);
        let mut to_ev = |e: TapeEvent| emit(&ev_cell, e);
        let mut lines = Lines {
            buf: Vec::new(),
            ev: &mut to_ev,
        };
        let r = scsitape::read_with_progress(t, &opts, stop, &mut lines, &mut |p| {
            // At most ~10 a second; a finished tape file at once.
            if p.file_blocks == 0 || last.elapsed().as_millis() >= 100 {
                last = std::time::Instant::now();
                pending = None;
                emit(&ev_cell, TapeEvent::Progress(*p));
            } else {
                pending = Some(*p);
            }
        });
        drop(lines);
        if let Some(p) = pending {
            emit(&ev_cell, TapeEvent::Progress(p));
        }
        r
    };
    let mut r = r?;
    for s in drivesalvage::stall::entries(t) {
        r.notes.push(format!("drive stall: {}", s.describe()));
    }
    Ok(ReadOutcome::from(&r, &o.out))
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Read the tape in `node` into `o.out`, as a logged job (`tape-read`; its
/// work log is in the app's job folder, the tape files in `o.out`). `stop`
/// ends the read after the current command; the map and report are
/// written either way.
#[cfg(target_os = "linux")]
pub fn read(
    node: &Path,
    o: &ReadOptions,
    stop: &Arc<AtomicBool>,
    ev: &mut dyn FnMut(TapeEvent),
) -> Result<ReadOutcome> {
    if let Some(b) = o.blocker() {
        return Err(b);
    }
    let folder = jobs::state_job_folder("tape-read")?;
    let argv = o.argv(node);
    jobs::run(
        "tape-read",
        &file_name(&o.out),
        &folder,
        json!({"device": node, "output": o.out, "rewind": o.rewind}),
        stop,
        &mut |_| {},
        |c: &mut Ctx<'_>| {
            ev(TapeEvent::Step("Read the tape".into()));
            let t0 = c.step("Read the tape", &argv)?;
            let d = open(node)?;
            let flag = Arc::clone(stop);
            let mut w = drivesalvage::stall::watch(
                d,
                std::time::Duration::from_millis(u64::from(
                    drivesalvage_transport::linux::DEFAULT_TIMEOUT_MS,
                )),
                None,
                move || flag.load(Ordering::SeqCst),
                drivesalvage::stall::Sink::Quiet,
            )?;
            let flag = Arc::clone(stop);
            let r = read_on(&mut w, o, &move || flag.load(Ordering::Relaxed), ev)?;
            c.end(
                "Read the tape",
                t0,
                &json!({
                    "files": r.files.len(),
                    "blocks": r.blocks,
                    "bytes": r.bytes,
                    "bad_blocks": r.bad_blocks,
                    "end": r.end,
                    "stopped_on_error": r.stopped_on_error,
                }),
            )?;
            Ok(r)
        },
        ReadOutcome::verdict,
    )
}

#[cfg(not(target_os = "linux"))]
pub fn read(
    _node: &Path,
    _o: &ReadOptions,
    _stop: &Arc<AtomicBool>,
    _ev: &mut dyn FnMut(TapeEvent),
) -> Result<ReadOutcome> {
    Err("tape drives are only supported on Linux".into())
}

/// A tape movement for people.
pub fn motion_name(m: Motion) -> &'static str {
    match m {
        Motion::Rewind => "Rewind",
        Motion::Load => "Load",
        Motion::Unload => "Unload",
    }
}

/// Move the tape on an open transport: only with `allowed` (the page's
/// "Allow tape motion" switch, off by default).
pub fn motion_on<T: Transport>(t: &mut T, m: Motion, allowed: bool) -> Result<String> {
    scsitape::move_tape(t, m, allowed)
}

/// Rewind, load or unload the tape in `node`, as a logged job
/// (`tape-motion`). Refused without `allowed`, before the device is opened.
#[cfg(target_os = "linux")]
pub fn motion(node: &Path, m: Motion, allowed: bool) -> Result<String> {
    if !allowed {
        return Err(format!(
            "{} moves the tape: turn on \"Allow tape motion\" first",
            motion_name(m)
        ));
    }
    let folder = jobs::state_job_folder("tape-motion")?;
    let what = motion_name(m).to_ascii_lowercase();
    let argv = vec![
        "tape".to_owned(),
        what.clone(),
        node.display().to_string(),
        "--allow-tape-motion".into(),
    ];
    jobs::run(
        "tape-motion",
        motion_name(m),
        &folder,
        json!({"device": node, "motion": what}),
        &AtomicBool::new(false),
        &mut |_| {},
        |c| {
            let t0 = c.step(motion_name(m), &argv)?;
            let mut d = open(node)?;
            let r = motion_on(&mut d, m, allowed)?;
            c.end(motion_name(m), t0, &json!({"result": r}))?;
            Ok(r)
        },
        |r| r.clone(),
    )
}

#[cfg(not(target_os = "linux"))]
pub fn motion(_node: &Path, _m: Motion, _allowed: bool) -> Result<String> {
    Err("tape drives are only supported on Linux".into())
}

#[cfg(test)]
#[path = "datatape_tests.rs"]
mod tests;
