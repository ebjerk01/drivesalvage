// SPDX-License-Identifier: GPL-3.0-or-later
//! The batch engine of `archive run` and `archive retry`: wait for a disc,
//! identify it, check the library for it, back it up, verify, extract the
//! files, catalogue it, eject, and wait for the next one.
//!
//! Each disc is backed up with the same engine and steps as the desktop app's
//! Disc backup page: `optical read` into a `.dsr` recovery project (raw
//! 2352-byte sectors on CD, session by session on a multi-session CD; 2048-byte
//! sectors on DVD and BD), `dsr merge`, `dsr export` (BIN/CUE, CloneCD for a
//! multi-session CD, ISO otherwise), a SHA-256 of the image, `disc files` and
//! `disc extract`. What is added here is the batch around it: a per-disc time
//! budget (a disc that runs out goes on the "needs another pass" list instead
//! of holding up the queue), duplicate detection before reading, and the
//! catalogue.
//!
//! A batch can use several drives at once ([`super::runner`]): each drive
//! has its own worker (wait, identify, read, eject), and the workers share
//! one library, its lock and catalogue. Decisions about a disc (is it new, a
//! copy, already being read in another drive) are made one at a time under
//! a mutex, and catalogue writes are serialized, so the same disc inserted
//! in two drives is read once and no index row is lost.
//!
//! At intake each disc gets a copy-protection check ([`super::protect`]):
//! standard MMC information only, never decryption. With
//! [`ProtectionPolicy::Skip`] a protected disc is refused and ejected.
//!
//! Waiting for a disc polls TEST UNIT READY (MMC-6 6.44; sense 02/3A "medium
//! not present", 02/04 "becoming ready", 06/28 "medium may have changed",
//! SPC-4 Annex F), already on the read-only allow-list. Identification uses
//! the same commands as `optical identify` plus READ (10) of the first 1 MiB of
//! the first data track. Ejecting uses the kernel's cdrom eject (CDROMEJECT on
//! the `/dev/srN` node), as the app does when UDisks2 refuses; it is not an
//! allow-listed SCSI command of ours and is off with `--no-eject`.
//!
//! Provenance: original code over this crate's `optical`, `dsr` and `disc`
//! commands and the `drivesalvage-archive` catalogue.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

use drivesalvage_archive::batch::{BatchReport, DriveUsed, Outcome};
use drivesalvage_archive::fingerprint::{parse_pvd, Fingerprint, TocTrack, Volume};
use drivesalvage_archive::model::{
    Damage, DiscRecord, Protection, ProtectionStatus, Session, State, FORMAT,
};
use drivesalvage_archive::preset::Preset;
use drivesalvage_archive::{catalogue, clock, fsutil, library::safe_label, Library};
use drivesalvage_core::mmc::MediaFamily;
use drivesalvage_transport::{MmcCommand, Transport, TransportError};

use crate::optical::{self, DriveReport};
use crate::{disc, dsr, Done};

/// Sectors hashed for the fingerprint (1 MiB of 2048-byte sectors).
pub const FINGERPRINT_SECTORS: u32 = 512;

/// What to do with a disc that is already in the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnDuplicate {
    /// Re-read a copy that needs another pass; skip a complete one.
    #[default]
    Auto,
    /// Always skip.
    Skip,
    /// Archive it again as a separate copy.
    Copy,
}

impl OnDuplicate {
    pub fn name(self) -> &'static str {
        match self {
            OnDuplicate::Auto => "auto",
            OnDuplicate::Skip => "skip",
            OnDuplicate::Copy => "copy",
        }
    }

    pub fn parse(s: &str) -> Result<OnDuplicate, String> {
        match s {
            "auto" => Ok(OnDuplicate::Auto),
            "skip" => Ok(OnDuplicate::Skip),
            "copy" => Ok(OnDuplicate::Copy),
            o => Err(format!("--duplicates: '{o}' (expected auto, skip or copy)")),
        }
    }
}

/// What to do with a disc the copy-protection check finds protected.
/// Nothing is ever decrypted: either way the drive's sectors are copied as
/// they come, or not at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProtectionPolicy {
    /// Copy as is (today's behaviour): the sectors exactly as the drive
    /// returns them; the record says the disc is protected.
    #[default]
    CopyAsIs,
    /// Refuse it: record it as refused in the batch report, eject, go on.
    Skip,
}

impl ProtectionPolicy {
    pub fn name(self) -> &'static str {
        match self {
            ProtectionPolicy::CopyAsIs => "copy",
            ProtectionPolicy::Skip => "skip",
        }
    }

    pub fn parse(s: &str) -> Result<ProtectionPolicy, String> {
        match s {
            "copy" | "copy-as-is" => Ok(ProtectionPolicy::CopyAsIs),
            "skip" => Ok(ProtectionPolicy::Skip),
            o => Err(format!("--protection: '{o}' (expected copy or skip)")),
        }
    }
}

/// Failed loads or reads in a row after which a drive stops and needs a
/// person (`--max-failures`).
pub const DEFAULT_MAX_FAILURES: u32 = 3;

/// The settings of a batch run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    /// The drives of the batch (one worker each), at least one.
    pub drives: Vec<PathBuf>,
    pub library: PathBuf,
    /// Read passes per disc (1 forward + retries).
    pub passes: u32,
    /// More `optical read` options (retry strategy, drive state).
    pub read_options: Vec<String>,
    /// Time budget per disc in seconds (0: none).
    pub disc_seconds: u64,
    pub extract: bool,
    pub eject: bool,
    pub on_duplicate: OnDuplicate,
    /// Stop after this many discs (all drives together).
    pub max_discs: Option<u32>,
    /// Stop a drive (it needs attention) after this many failed loads or
    /// reads in a row; `None`: never.
    pub max_failures: Option<u32>,
    /// Stop (each drive) when no new disc arrives for this long.
    pub wait_seconds: Option<u64>,
    /// `archive retry`: only discs on the "needs another pass" list (or
    /// this one).
    pub retry_only: bool,
    pub only_disc: Option<String>,
    /// Command timeout in seconds.
    pub timeout_s: u32,
    /// Milliseconds between drive polls.
    pub poll_ms: u64,
    /// What to do with a copy-protected disc.
    pub protection: ProtectionPolicy,
    /// A sound (the terminal bell; the app's own sound) when a disc is done
    /// or a drive needs attention.
    pub sound: bool,
    /// The batch's name and notes (batch report).
    pub name: Option<String>,
    pub notes: Option<String>,
    /// The preset the settings came from (batch report).
    pub preset: Option<String>,
    /// Alerts (docs/ALERTS.md): the alert settings folder; `None` sends
    /// none (`--alert`).
    pub alerts: Option<PathBuf>,
    /// Desktop alerts too (when they are on in the alert settings); the
    /// desktop app turns this off: it shows its own notifications.
    pub alerts_desktop: bool,
    /// Name audio CDs from MusicBrainz after archiving (opt-in, network;
    /// `--names`), and another server than musicbrainz.org (a mirror, tests).
    pub names: bool,
    pub names_server: Option<String>,
    /// A robot loader feeds the drives (`--loader SPEC`, docs/LOADER.md).
    pub loader: Option<String>,
}

impl RunArgs {
    pub fn new(drive: PathBuf, library: PathBuf) -> RunArgs {
        RunArgs {
            drives: vec![drive],
            library,
            passes: optical::DEFAULT_PASSES,
            read_options: Vec::new(),
            disc_seconds: 20 * 60,
            extract: true,
            eject: true,
            on_duplicate: OnDuplicate::Auto,
            max_discs: None,
            max_failures: Some(DEFAULT_MAX_FAILURES),
            wait_seconds: None,
            retry_only: false,
            only_disc: None,
            timeout_s: optical::DEFAULT_TIMEOUT_S,
            poll_ms: 1000,
            protection: ProtectionPolicy::CopyAsIs,
            sound: false,
            name: None,
            notes: None,
            preset: None,
            alerts: None,
            alerts_desktop: true,
            names: false,
            names_server: None,
            loader: None,
        }
    }

    /// The first drive (the only one of a single-drive batch).
    pub fn drive(&self) -> &Path {
        self.drives.first().map_or(Path::new(""), PathBuf::as_path)
    }

    /// Applies the settings a preset names; checks each value.
    pub fn apply_preset(&mut self, p: &Preset) -> Result<(), String> {
        if let Some(n) = p.passes {
            if !(1..=99).contains(&n) {
                return Err(format!("preset {}: passes must be 1 to 99", p.name));
            }
            self.passes = n;
        }
        if let Some(o) = &p.read_options {
            self.read_options = o.clone();
        }
        if let Some(m) = p.minutes {
            if !(0.0..=100_000.0).contains(&m) {
                return Err(format!("preset {}: minutes must be 0 to 100000", p.name));
            }
            self.disc_seconds = (m * 60.0).round() as u64;
        }
        if let Some(d) = &p.duplicates {
            self.on_duplicate = OnDuplicate::parse(d)?;
        }
        if let Some(v) = p.extract {
            self.extract = v;
        }
        if let Some(v) = p.eject {
            self.eject = v;
        }
        if let Some(v) = p.sound {
            self.sound = v;
        }
        if let Some(n) = p.max_discs {
            self.max_discs = (n > 0).then_some(n);
        }
        if let Some(n) = p.max_failures {
            self.max_failures = (n > 0).then_some(n);
        }
        if let Some(n) = p.wait_seconds {
            self.wait_seconds = (n > 0).then_some(n);
        }
        if let Some(v) = &p.protection {
            self.protection = ProtectionPolicy::parse(v)?;
        }
        // The read options must be valid for `optical read`.
        let probe = self.read_args("/dev/sr0", Path::new("x.dsr"), "raw");
        crate::optical::parse(&probe).map_err(|e| format!("preset {}: {e}", p.name))?;
        Ok(())
    }

    /// Every setting a preset can hold, as this batch has it.
    pub fn to_preset(&self, name: &str) -> Preset {
        Preset {
            name: name.to_owned(),
            description: None,
            passes: Some(self.passes),
            read_options: Some(self.read_options.clone()),
            minutes: Some(self.disc_seconds as f64 / 60.0),
            duplicates: Some(self.on_duplicate.name().into()),
            extract: Some(self.extract),
            eject: Some(self.eject),
            sound: Some(self.sound),
            max_discs: Some(self.max_discs.unwrap_or(0)),
            max_failures: Some(self.max_failures.unwrap_or(0)),
            wait_seconds: Some(self.wait_seconds.unwrap_or(0)),
            protection: Some(self.protection.name().into()),
        }
    }

    /// The settings for the batch report.
    pub fn settings_json(&self) -> Value {
        json!({
            "passes": self.passes,
            "read_options": self.read_options,
            "budget_seconds": self.disc_seconds,
            "duplicates": self.on_duplicate.name(),
            "extract": self.extract,
            "eject": self.eject,
            "sound": self.sound,
            "max_discs": self.max_discs,
            "max_failures": self.max_failures,
            "wait_seconds": self.wait_seconds,
            "protection": self.protection.name(),
            "retry_only": self.retry_only,
            "only_disc": self.only_disc,
            "alerts": self.alerts.is_some(),
            "names": self.names,
            "loader": self.loader,
        })
    }

    /// The `optical read` options of a pass over `project` (range optional).
    pub fn read_args(&self, device: &str, project: &Path, mode: &str) -> Vec<String> {
        let mut a: Vec<String> = ["read", device, "--project"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        a.push(project.to_string_lossy().into_owned());
        a.extend(["--mode".into(), mode.into(), "--passes".into()]);
        a.push(self.passes.to_string());
        a.extend(self.read_options.iter().cloned());
        a
    }
}

/// A drive the batch can open, poll and eject.
pub trait Drive {
    fn path(&self) -> &Path;
    /// Opens it for commands; the kernel's transfer limit, if known.
    fn open(&mut self) -> Result<(Box<dyn Transport>, Option<usize>), String>;
    /// Opens the tray. Returns how.
    fn eject(&mut self) -> Result<String, String>;
}

/// The drive's identity for the batch report: INQUIRY vendor, product and
/// revision, and the unit serial number (VPD page 80h) when it has one.
pub fn drive_info<D: Drive + ?Sized>(drive: &mut D) -> DriveUsed {
    let mut u = DriveUsed {
        path: drive.path().to_string_lossy().into_owned(),
        ..DriveUsed::default()
    };
    if let Ok((mut dev, _)) = drive.open() {
        if let Ok(r) = optical::probe::probe(&mut *dev) {
            u.vendor = r.inquiry.vendor.trim().to_owned();
            u.model = r.inquiry.product.trim().to_owned();
            u.firmware = r.inquiry.revision.trim().to_owned();
            u.serial = r
                .serial
                .clone()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
        }
    }
    u
}

/// Every optical drive (`/dev/srN`) the kernel lists, sorted; with `vendor`,
/// only those whose INQUIRY vendor (sysfs) is that one. Nothing is sent to a
/// drive.
#[cfg(target_os = "linux")]
pub fn optical_drives(vendor: Option<&str>) -> Vec<PathBuf> {
    let mut v: Vec<(u32, PathBuf)> = fs::read_dir("/sys/class/block")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let n: u32 = name.strip_prefix("sr")?.parse().ok()?;
            if let Some(want) = vendor {
                let have = fs::read_to_string(e.path().join("device/vendor")).ok()?;
                if !have.trim().eq_ignore_ascii_case(want.trim()) {
                    return None;
                }
            }
            Some((n, Path::new("/dev").join(&name)))
        })
        .collect();
    v.sort();
    v.into_iter().map(|(_, p)| p).collect()
}

/// A real (or vhba) drive on Linux.
#[cfg(target_os = "linux")]
pub struct LinuxDrive {
    pub path: PathBuf,
    pub timeout_s: u32,
}

#[cfg(target_os = "linux")]
impl Drive for LinuxDrive {
    fn path(&self) -> &Path {
        &self.path
    }

    fn open(&mut self) -> Result<(Box<dyn Transport>, Option<usize>), String> {
        let d = optical::open_device(&self.path, self.timeout_s)?;
        let max = d.max_transfer_bytes();
        // Commands run on an I/O thread with a stall watchdog: a drive that
        // stops answering is reported (and shown in the app's status line,
        // crate::stall::current) instead of freezing the batch.
        let w = crate::stall::watch(
            d,
            Duration::from_secs(u64::from(self.timeout_s)),
            None,
            drivesalvage_transport::linux::sigint_received,
            crate::stall::Sink::Stderr,
        )?;
        Ok((Box::new(w), max))
    }

    fn eject(&mut self) -> Result<String, String> {
        let node = block_node(&self.path);
        let kernel = drivesalvage_transport::linux::eject_tray(&node);
        if self.tray_opened() {
            return Ok(format!("kernel cdrom eject on {}", node.display()));
        }
        // udev's cdrom_id locks the tray of optical drives (so that the eject
        // button asks the system first), and the kernel's eject does not
        // always undo that lock: the drive then refuses with MEDIUM REMOVAL
        // PREVENTED (seen on vhba drives, 2026-12-22). util-linux eject(1),
        // which udisks also runs, opens it.
        let tool = std::process::Command::new("eject")
            .arg(&node)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output();
        match tool {
            Ok(o) if o.status.success() && self.tray_opened() => Ok(format!(
                "eject(1) on {} (the kernel's eject was refused)",
                node.display()
            )),
            Ok(o) => Err(format!(
                "the drive did not open its tray (kernel eject: {}; eject(1): {})",
                kernel.err().map_or("no error".into(), |e| e.to_string()),
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Err(e) => Err(format!(
                "the drive did not open its tray (kernel eject: {}; eject(1) not run: {e})",
                kernel.err().map_or("no error".into(), |e| e.to_string())
            )),
        }
    }
}

#[cfg(target_os = "linux")]
impl LinuxDrive {
    /// Whether the drive reports no medium (tray open or empty) within 5 s.
    fn tray_opened(&mut self) -> bool {
        for _ in 0..20 {
            if matches!(poll(self), Ok(Poll::Empty(_))) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        false
    }
}

/// The `/dev/srN` block node of a drive given as `/dev/sgN` (from sysfs);
/// other paths unchanged.
#[cfg(target_os = "linux")]
fn block_node(path: &Path) -> PathBuf {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Some(name) = real.file_name().and_then(|n| n.to_str()) else {
        return path.to_path_buf();
    };
    if !name.starts_with("sg") {
        return path.to_path_buf();
    }
    let dir = Path::new("/sys/class/scsi_generic")
        .join(name)
        .join("device/block");
    fs::read_dir(dir)
        .ok()
        .and_then(|mut d| d.next())
        .and_then(|e| e.ok())
        .map(|e| Path::new("/dev").join(e.file_name()))
        .unwrap_or_else(|| path.to_path_buf())
}

/// What the batch reports as it goes.
#[derive(Debug, Clone)]
pub enum BatchEvent {
    /// Waiting for a disc; `state` in plain words.
    Waiting { state: String },
    /// A disc is in the drive and readable.
    Found {
        label: String,
        medium: String,
        profile: Option<String>,
        bytes: u64,
        /// Sectors on the medium (LBA 0..sectors) and its sessions'
        /// `[start, end)`, for a live sector map.
        sectors: u64,
        sessions: Vec<(i64, i64)>,
        /// Passes the read will make (1 for an audio CD).
        passes: u32,
    },
    /// What will be done with it.
    Decision {
        id: String,
        action: &'static str,
        matched: Option<String>,
        reason: String,
        folder: Option<PathBuf>,
    },
    /// A backup step started.
    Step { id: String, step: String },
    /// A read progress event.
    Read { id: String, event: optical::Event },
    /// A disc is finished and catalogued.
    Done {
        id: String,
        label: String,
        folder: PathBuf,
        state: State,
        verdict: String,
        files: u64,
    },
    /// A disc was not archived.
    Skipped {
        label: String,
        matched: Option<String>,
        reason: String,
        /// `duplicate` (in the library, or being read in another drive) or
        /// `skipped` (blank, not on the retry list).
        outcome: Outcome,
    },
    /// The tray opened (or could not).
    Ejected { how: Result<String, String> },
    /// A disc failed (the batch goes on).
    Failed { label: String, error: String },
    /// The batch started (no drive): its id, name and drives.
    BatchStarted {
        batch: String,
        name: Option<String>,
        kind: &'static str,
        drives: Vec<PathBuf>,
    },
    /// The drive's identity (each drive, once, at the start).
    DriveFound { info: DriveUsed },
    /// The copy-protection check of the disc in the drive.
    Protection {
        label: String,
        protection: Protection,
        /// The disc is refused (`--protection skip`).
        refused: bool,
    },
    /// The disc was not read because of the copy-protection policy.
    Refused {
        label: String,
        id: String,
        reason: String,
    },
    /// The drive stopped and needs a person (failures in a row, or it
    /// stopped answering). The other drives go on.
    Attention { reason: String },
    /// The drive's worker ended (`reason` in plain words).
    DriveDone { reason: String, attention: bool },
    /// MusicBrainz names of an archived audio CD (`--names`): `status` is
    /// `named`, `needs-a-name` (several releases match; choose later with
    /// `audio names --library`), `not-found` or `error`.
    Named {
        id: String,
        status: String,
        title: Option<String>,
        matches: usize,
        /// Why the lookup failed (`error`).
        error: Option<String>,
    },
    /// A robot loader could not do something (`--loader`); with
    /// `needs_person` someone has to go to the robot.
    Loader {
        op: String,
        kind: String,
        error: String,
        needs_person: bool,
    },
    /// The batch ended (no drive): the stable "batch ended" event that
    /// alerts and other programs hook onto (docs/ARCHIVE.md).
    BatchEnded {
        report: Box<BatchReport>,
        library: PathBuf,
        path: PathBuf,
    },
}

/// Version of the `batch_ended` line's format; raised only when a field
/// changes meaning or goes away (new fields may be added).
pub const BATCH_ENDED_VERSION: u32 = 1;

/// The `batch_ended` line (without `drive`): see docs/ARCHIVE.md.
pub fn batch_ended_json(r: &BatchReport, library: &Path, path: &Path) -> Value {
    let attention: Vec<Value> = r
        .drives
        .iter()
        .filter_map(|d| {
            d.attention
                .as_ref()
                .map(|a| json!({"drive": d.path, "reason": a}))
        })
        .collect();
    json!({
        "type": "batch_ended",
        "event_version": BATCH_ENDED_VERSION,
        "batch": r.id,
        "name": r.name,
        "kind": r.kind,
        "library": library,
        "started": r.started,
        "ended": r.ended,
        "reason": r.reason,
        "discs": r.counts.total(),
        "counts": r.counts,
        "needs_another_pass": r.needs_another_pass,
        "attention": attention,
        "drives": r.drives.iter().map(|d| json!({"path": d.path, "name": d.name(), "discs": d.discs})).collect::<Vec<_>>(),
        "report": path,
        "report_html": path.with_extension("html"),
        "software": r.software,
    })
}

impl BatchEvent {
    /// The JSON line of `--progress jsonl` (docs/ARCHIVE.md).
    pub fn to_json(&self) -> Value {
        match self {
            BatchEvent::Waiting { state } => json!({"type":"waiting","state":state}),
            BatchEvent::Found {
                label,
                medium,
                profile,
                bytes,
                sectors,
                sessions,
                passes,
            } => {
                json!({"type":"disc","label":label,"medium":medium,"profile":profile,"bytes":bytes,"sectors":sectors,"sessions":sessions,"passes":passes})
            }
            BatchEvent::Decision {
                id,
                action,
                matched,
                reason,
                folder,
            } => {
                json!({"type":"decision","id":id,"action":action,"matched":matched,"reason":reason,"folder":folder})
            }
            BatchEvent::Step { id, step } => json!({"type":"step","id":id,"step":step}),
            BatchEvent::Read { id, event } => {
                let mut v = optical::event_json(event.clone());
                v["id"] = json!(id);
                v
            }
            BatchEvent::Done {
                id,
                label,
                folder,
                state,
                verdict,
                files,
            } => {
                json!({"type":"disc_done","id":id,"label":label,"folder":folder,"state":state,"verdict":verdict,"files":files})
            }
            BatchEvent::Skipped {
                label,
                matched,
                reason,
                outcome,
            } => {
                json!({"type":"skipped","label":label,"matched":matched,"reason":reason,"outcome":outcome.name()})
            }
            BatchEvent::Ejected { how } => match how {
                Ok(h) => json!({"type":"ejected","how":h}),
                Err(e) => json!({"type":"eject_failed","error":e}),
            },
            BatchEvent::Failed { label, error } => {
                json!({"type":"disc_failed","label":label,"error":error})
            }
            BatchEvent::BatchStarted {
                batch,
                name,
                kind,
                drives,
            } => {
                json!({"type":"batch_started","batch":batch,"name":name,"kind":kind,"drives":drives})
            }
            BatchEvent::DriveFound { info } => json!({
                "type":"drive_found","vendor":info.vendor,"model":info.model,
                "firmware":info.firmware,"serial":info.serial
            }),
            BatchEvent::Protection {
                label,
                protection,
                refused,
            } => json!({
                "type":"protection","label":label,"status":protection.status,
                "system":protection.system,"how":protection.how,"refused":refused
            }),
            BatchEvent::Refused { label, id, reason } => {
                json!({"type":"refused","label":label,"id":id,"reason":reason})
            }
            BatchEvent::Attention { reason } => json!({"type":"attention","reason":reason}),
            BatchEvent::DriveDone { reason, attention } => {
                json!({"type":"drive_done","reason":reason,"attention":attention})
            }
            BatchEvent::Named {
                id,
                status,
                title,
                matches,
                error,
            } => {
                json!({"type":"names","id":id,"status":status,"title":title,"matches":matches,"error":error})
            }
            BatchEvent::Loader {
                op,
                kind,
                error,
                needs_person,
            } => {
                json!({"type":"loader","op":op,"kind":kind,"error":error,"needs_person":needs_person})
            }
            BatchEvent::BatchEnded {
                report,
                library,
                path,
            } => batch_ended_json(report, library, path),
        }
    }

    /// One line for people (`--progress text`).
    pub fn text(&self) -> Option<String> {
        Some(match self {
            BatchEvent::Waiting { state } => format!("Waiting for a disc ({state})"),
            BatchEvent::Found {
                label,
                medium,
                profile,
                bytes,
                ..
            } => format!(
                "Disc: {label} ({}, {})",
                profile.clone().unwrap_or_else(|| medium.to_uppercase()),
                drivesalvage_archive::export::human(*bytes)
            ),
            BatchEvent::Decision {
                id, reason, folder, ..
            } => match folder {
                Some(f) => format!("{id}: {reason} → {}", f.display()),
                None => format!("{id}: {reason}"),
            },
            BatchEvent::Step { id, step } => format!("{id}: {step}"),
            BatchEvent::Read { .. } => return None,
            BatchEvent::Done {
                id, state, verdict, ..
            } => format!("{id}: {} · {verdict}", state.describe()),
            BatchEvent::Skipped { label, reason, .. } => format!("Skipped {label}: {reason}"),
            BatchEvent::Ejected { how } => match how {
                Ok(_) => "Tray opened: insert the next disc".into(),
                Err(e) => format!("Could not open the tray ({e}); take the disc out by hand"),
            },
            BatchEvent::Failed { label, error } => format!("{label} failed: {error}"),
            BatchEvent::BatchStarted { batch, drives, .. } => format!(
                "Batch {batch} on {}",
                drives
                    .iter()
                    .map(|d| d.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            BatchEvent::DriveFound { info } => format!("Drive: {}", info.name()),
            BatchEvent::Protection {
                protection,
                refused,
                ..
            } => {
                if protection.status != ProtectionStatus::Protected {
                    return None;
                }
                format!(
                    "{}{}",
                    protection.line(),
                    if *refused {
                        ": refused (--protection skip)"
                    } else {
                        ": copied as is (drivesalvage never decrypts)"
                    }
                )
            }
            BatchEvent::Refused { label, reason, .. } => format!("Refused {label}: {reason}"),
            BatchEvent::Attention { reason } => format!("The drive needs attention: {reason}"),
            BatchEvent::DriveDone { reason, .. } => format!("Drive finished ({reason})"),
            BatchEvent::Named {
                id,
                status,
                title,
                matches,
                error,
            } => match (status.as_str(), title) {
                (_, Some(t)) => format!("{id}: named \"{t}\" (MusicBrainz)"),
                ("needs-a-name", _) => format!(
                    "{id}: {matches} releases match in MusicBrainz; choose one later \
                     (audio names --library LIB --review)"
                ),
                ("not-found", _) => format!("{id}: not in MusicBrainz"),
                _ => format!(
                    "{id}: no names from MusicBrainz ({})",
                    error.as_deref().unwrap_or("no answer")
                ),
            },
            BatchEvent::Loader {
                op,
                error,
                needs_person,
                ..
            } => format!(
                "Loader ({op}): {error}{}",
                if *needs_person {
                    "; someone has to go to the robot"
                } else {
                    ""
                }
            ),
            BatchEvent::BatchEnded { report, path, .. } => format!(
                "Batch {} ended ({}): {} · report {}",
                report.id,
                report.reason.as_deref().unwrap_or(""),
                report.counts_line(),
                path.with_extension("html").display()
            ),
        })
    }
}

impl BatchEvent {
    /// The event of a `--progress jsonl` line ([`BatchEvent::to_json`]),
    /// for a client that follows a batch from another process (the
    /// background service's event stream). Read progress comes back as
    /// `Progress` only; lines of other types, and lines that do not parse,
    /// give `None`.
    pub fn from_json(v: &Value) -> Option<BatchEvent> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let st = |k: &str| s(k).unwrap_or_default();
        let u = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
        let path = |k: &str| s(k).map(PathBuf::from);
        let id = st("id");
        Some(match v.get("type")?.as_str()? {
            "waiting" => BatchEvent::Waiting { state: st("state") },
            "disc" => BatchEvent::Found {
                label: st("label"),
                medium: st("medium"),
                profile: s("profile"),
                bytes: u("bytes"),
                sectors: u("sectors"),
                sessions: serde_json::from_value(v.get("sessions")?.clone()).unwrap_or_default(),
                passes: u32::try_from(u("passes")).unwrap_or(1),
            },
            "decision" => BatchEvent::Decision {
                id,
                action: match v.get("action").and_then(Value::as_str) {
                    Some("improve") => "improve",
                    Some("copy") => "copy",
                    _ => "new",
                },
                matched: s("matched"),
                reason: st("reason"),
                folder: path("folder"),
            },
            "step" => BatchEvent::Step {
                id,
                step: st("step"),
            },
            "progress" => BatchEvent::Read {
                id,
                event: optical::Event::Progress {
                    pass: u32::try_from(u("pass")).unwrap_or(0),
                    lba: v.get("lba").and_then(Value::as_i64).unwrap_or(0),
                    done: u("done"),
                    total: u("total"),
                    failed: u("failed"),
                },
            },
            "disc_done" => BatchEvent::Done {
                id,
                label: st("label"),
                folder: path("folder").unwrap_or_default(),
                state: serde_json::from_value(v.get("state")?.clone()).ok()?,
                verdict: st("verdict"),
                files: u("files"),
            },
            "skipped" => BatchEvent::Skipped {
                label: st("label"),
                matched: s("matched"),
                reason: st("reason"),
                outcome: serde_json::from_value(v.get("outcome")?.clone()).ok()?,
            },
            "ejected" => BatchEvent::Ejected { how: Ok(st("how")) },
            "eject_failed" => BatchEvent::Ejected {
                how: Err(st("error")),
            },
            "disc_failed" => BatchEvent::Failed {
                label: st("label"),
                error: st("error"),
            },
            "batch_started" => BatchEvent::BatchStarted {
                batch: st("batch"),
                name: s("name"),
                kind: if s("kind").as_deref() == Some("retry") {
                    "retry"
                } else {
                    "run"
                },
                drives: serde_json::from_value(v.get("drives")?.clone()).unwrap_or_default(),
            },
            "drive_found" => BatchEvent::DriveFound {
                info: DriveUsed {
                    path: st("drive"),
                    vendor: st("vendor"),
                    model: st("model"),
                    firmware: st("firmware"),
                    serial: s("serial"),
                    ..DriveUsed::default()
                },
            },
            "protection" => BatchEvent::Protection {
                label: st("label"),
                protection: Protection {
                    status: serde_json::from_value(v.get("status")?.clone()).ok()?,
                    system: s("system"),
                    how: st("how"),
                },
                refused: v.get("refused").and_then(Value::as_bool).unwrap_or(false),
            },
            "refused" => BatchEvent::Refused {
                label: st("label"),
                id,
                reason: st("reason"),
            },
            "attention" => BatchEvent::Attention {
                reason: st("reason"),
            },
            "drive_done" => BatchEvent::DriveDone {
                reason: st("reason"),
                attention: v.get("attention").and_then(Value::as_bool).unwrap_or(false),
            },
            "names" => BatchEvent::Named {
                id,
                status: st("status"),
                title: s("title"),
                matches: usize::try_from(u("matches")).unwrap_or(0),
                error: s("error"),
            },
            "loader" => BatchEvent::Loader {
                op: st("op"),
                kind: st("kind"),
                error: st("error"),
                needs_person: v
                    .get("needs_person")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            "batch_ended" => {
                let report = path("report").unwrap_or_default();
                let mut r = std::fs::read(&report)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<BatchReport>(&b).ok())
                    .unwrap_or_else(|| BatchReport::new(st("batch"), "run", st("software")));
                r.id = st("batch");
                r.reason = s("reason");
                BatchEvent::BatchEnded {
                    report: Box::new(r),
                    library: path("library").unwrap_or_default(),
                    path: report,
                }
            }
            _ => return None,
        })
    }
}

/// One disc of the summary.
#[derive(Debug, Clone, Serialize)]
pub struct DiscLine {
    pub id: String,
    pub label: String,
    pub folder: PathBuf,
    pub state: State,
    pub verdict: String,
    /// The drive that read it.
    pub drive: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protection: Option<Protection>,
}

/// A disc not archived.
#[derive(Debug, Clone, Serialize)]
pub struct SkipLine {
    pub label: String,
    pub matched: Option<String>,
    pub reason: String,
}

/// What a batch run did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Summary {
    pub library: PathBuf,
    /// The batch's id and its report (`LIB/batches/ID.json`).
    pub batch: String,
    pub report: PathBuf,
    pub archived: Vec<DiscLine>,
    /// Not read: already in the library (or being read in another drive),
    /// blank, not on the retry list.
    pub skipped: Vec<SkipLine>,
    pub failed: Vec<SkipLine>,
    /// Not read because of the copy-protection policy.
    pub refused: Vec<SkipLine>,
    /// Every drive, with why it needs attention if it does.
    pub drives: Vec<DriveUsed>,
    /// Why the run ended.
    pub ended: String,
    /// Discs on the library's "needs another pass" list now.
    pub needs_another_pass: Vec<String>,
}

/// Writes one event to a disc folder's work log, in the desktop app's format
/// (`worklog.jsonl` and `worklog.txt`).
pub fn folder_log(folder: &Path, event: &str, data: Value) {
    use std::io::Write;
    let t = clock::now_rfc3339();
    let lines = [
        (
            "worklog.jsonl",
            json!({"timestamp":t,"event":event,"data":data}).to_string(),
        ),
        ("worklog.txt", format!("{t} {event}: {data}")),
    ];
    for (name, line) in lines {
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(folder.join(name))
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Callbacks of one drive's worker.
pub struct Hooks<'a> {
    /// Stop between steps (and inside reads); the disc keeps its project.
    pub stop: &'a dyn Fn() -> bool,
    pub events: &'a mut dyn FnMut(BatchEvent),
    /// Work-log writer: (disc folder, event, data). [`folder_log`] by default;
    /// the app also indexes job starts and ends.
    pub log: &'a mut dyn FnMut(&Path, &str, Value),
}

/// Names a disc after identification (a title for its record), e.g. from an
/// online database of audio CDs. Called from the drive's worker thread;
/// `None` keeps the label.
pub type Namer<'a> = &'a (dyn Fn(&Identity, &DriveReport) -> Option<String> + Sync);

/// Callbacks of a batch run (every drive). They are called on the thread
/// that runs the batch, never on a worker thread.
pub struct BatchHooks<'a> {
    /// Stop: every drive stops between steps (and inside reads).
    pub stop: &'a dyn Fn() -> bool,
    /// Every event, with the index of its drive in [`RunArgs::drives`]
    /// (`None` for the batch's own events: started, ended).
    pub events: &'a mut dyn FnMut(Option<usize>, BatchEvent),
    /// Work-log writer: (disc folder, event, data).
    pub log: &'a mut dyn FnMut(&Path, &str, Value),
    /// Optional disc naming (see [`Namer`]).
    pub namer: Option<Namer<'a>>,
    /// Optional live control of a running batch (the background service):
    /// stop one drive, hold intake, change limits for the next disc.
    pub control: Option<&'a BatchControl>,
    /// A robot loader already opened (tests, a service that keeps it open);
    /// otherwise [`RunArgs::loader`] is opened.
    pub loader: Option<Box<dyn drivesalvage_loader::Loader>>,
}

impl<'a> BatchHooks<'a> {
    /// Hooks with no namer and no live control.
    pub fn new(
        stop: &'a dyn Fn() -> bool,
        events: &'a mut dyn FnMut(Option<usize>, BatchEvent),
        log: &'a mut dyn FnMut(&Path, &str, Value),
    ) -> BatchHooks<'a> {
        BatchHooks {
            stop,
            events,
            log,
            namer: None,
            control: None,
            loader: None,
        }
    }
}

/// Live control of a running batch, shared with the drives' workers
/// (`Sync`). Every change takes effect at the next disc; nothing that is
/// being read is cut short except by a stop.
#[derive(Debug, Default)]
pub struct BatchControl {
    stopped: Mutex<std::collections::BTreeSet<usize>>,
    hold: std::sync::atomic::AtomicBool,
    limits: Mutex<Option<Preset>>,
}

impl BatchControl {
    /// Stops drive `idx` (its index in [`RunArgs::drives`]) like the
    /// batch's stop, for that drive only; the other drives go on.
    pub fn stop_drive(&self, idx: usize) {
        self.stopped
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(idx);
    }

    pub fn drive_stopped(&self, idx: usize) -> bool {
        self.stopped
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&idx)
    }

    /// Holds intake: the drives finish the disc they have and take no new
    /// one until it is released (the time without a disc does not count).
    pub fn set_hold(&self, on: bool) {
        self.hold.store(on, Ordering::SeqCst);
    }

    pub fn held(&self) -> bool {
        self.hold.load(Ordering::SeqCst)
    }

    /// Limits for the next disc on (a partial preset: passes, minutes,
    /// duplicates, protection, extract, max discs, max failures, wait);
    /// `None` returns to the batch's own settings. Checked first.
    pub fn set_limits(&self, base: &RunArgs, p: Option<Preset>) -> Result<(), String> {
        if let Some(p) = &p {
            base.clone().apply_preset(p)?;
        }
        *self.limits.lock().unwrap_or_else(|e| e.into_inner()) = p;
        Ok(())
    }

    pub fn limits(&self) -> Option<Preset> {
        self.limits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// What a poll of the drive found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Poll {
    Ready,
    Changed,
    Empty(String),
}

fn poll<D: Drive + ?Sized>(drive: &mut D) -> Result<Poll, String> {
    let (mut dev, _) = drive.open()?;
    match dev.mmc_in(&MmcCommand::test_unit_ready(), &mut []) {
        Ok(_) => Ok(Poll::Ready),
        Err(TransportError::Sense { key, asc, ascq }) => Ok(match (key & 0xf, asc, ascq) {
            (6, 0x28, _) => Poll::Changed,
            (6, _, _) => Poll::Changed,
            (2, 0x3a, 2) => Poll::Empty("tray open".into()),
            (2, 0x3a, _) => Poll::Empty("no disc".into()),
            (2, 0x04, _) => Poll::Empty("disc spinning up".into()),
            _ => Poll::Empty(format!("not ready, sense {key:x}/{asc:02x}/{ascq:02x}")),
        }),
        Err(e) => Err(optical::probe::describe(&e)),
    }
}

/// Whether a disc is in the drive and ready (or just changed): one TEST
/// UNIT READY. For a watcher that starts a batch when a disc goes in.
pub fn disc_present<D: Drive + ?Sized>(drive: &mut D) -> Result<bool, String> {
    Ok(matches!(poll(drive)?, Poll::Ready | Poll::Changed))
}

pub(crate) enum Wait {
    Disc,
    Stopped,
    TimedOut,
}

/// Waits until a disc is ready. With `need_change`, the disc that was just
/// done must leave first (the tray opens, the drive reports a medium change,
/// or the TOC differs from `last`).
pub(crate) fn wait_for_disc<D: Drive + ?Sized>(
    drive: &mut D,
    a: &RunArgs,
    hooks: &mut Hooks,
    mut need_change: bool,
    last_layout: Option<&str>,
) -> Result<Wait, String> {
    let start = Instant::now();
    let mut shown = String::new();
    let mut errors = 0;
    let mut polls = 0u64;
    loop {
        if (hooks.stop)() {
            return Ok(Wait::Stopped);
        }
        if a.wait_seconds
            .is_some_and(|s| start.elapsed() >= Duration::from_secs(s))
        {
            return Ok(Wait::TimedOut);
        }
        polls += 1;
        let state = match poll(drive) {
            Ok(Poll::Ready) if !need_change => return Ok(Wait::Disc),
            Ok(Poll::Ready) => {
                // The same disc still in: every few polls, compare its TOC.
                if polls.is_multiple_of(5) {
                    if let (Some(l), Ok(Some(now))) = (last_layout, quick_layout(drive)) {
                        if now != l {
                            return Ok(Wait::Disc);
                        }
                    }
                }
                "take the finished disc out".to_owned()
            }
            Ok(Poll::Changed) => {
                need_change = false;
                "disc changed".to_owned()
            }
            Ok(Poll::Empty(s)) => {
                need_change = false;
                errors = 0;
                s
            }
            Err(e) => {
                errors += 1;
                if errors > 30 {
                    return Err(format!("the drive stopped answering: {e}"));
                }
                e
            }
        };
        if state != shown {
            (hooks.events)(BatchEvent::Waiting {
                state: state.clone(),
            });
            shown = state;
        }
        std::thread::sleep(Duration::from_millis(a.poll_ms));
    }
}

/// The TOC layout part of the fingerprint, from a fresh probe.
pub(crate) fn quick_layout<D: Drive + ?Sized>(drive: &mut D) -> Result<Option<String>, String> {
    let (mut dev, _) = drive.open()?;
    let r = optical::probe::probe(&mut *dev)?;
    let Ok(kind) = medium(&r) else {
        return Ok(None);
    };
    let (tracks, leadouts) = toc_tracks(&r);
    let fp = Fingerprint::new(
        kind,
        r.blocks().unwrap_or(0),
        &tracks,
        &leadouts,
        None,
        None,
    );
    Ok(Some(fp.layout))
}

/// The medium for a backup (`cd`, `dvd`, `bd`), or why not (the app's rules).
pub fn medium(report: &DriveReport) -> Result<&'static str, String> {
    if !report.ready {
        return Err("Insert a disc".into());
    }
    // READ DISC INFORMATION disc status 0 (MMC-6 6.22.3.1.4): nothing recorded.
    if report.disc.as_ref().is_some_and(|d| d.disc_status & 3 == 0) {
        return Err("Blank disc: nothing to archive".into());
    }
    if report.summary.media != MediaFamily::Cd
        && !report.capacity.is_some_and(|c| c.block_len == 2048)
    {
        return Err("Disc has no readable 2048-byte capacity".into());
    }
    match report.summary.media {
        MediaFamily::Cd => Ok("cd"),
        MediaFamily::Dvd => Ok("dvd"),
        MediaFamily::Bd => Ok("bd"),
        _ => Err("Unsupported disc medium".into()),
    }
}

/// The TOC's tracks (with their sessions) and each session's lead-out.
pub fn toc_tracks(r: &DriveReport) -> (Vec<TocTrack>, Vec<i64>) {
    let Some(toc) = r.toc.as_ref() else {
        return (Vec::new(), Vec::new());
    };
    let session_of = |n: u8| {
        r.raw_toc_sessions
            .iter()
            .find(|s| s.first_track.is_some_and(|f| f <= n) && s.last_track.is_some_and(|l| n <= l))
            .map_or(1, |s| s.number)
    };
    let tracks = toc
        .tracks
        .iter()
        .map(|t| TocTrack {
            number: t.number,
            session: session_of(t.number),
            start: t.start_lba,
            data: t.control.data,
        })
        .collect();
    let mut leadouts: Vec<i64> = r
        .raw_toc_sessions
        .iter()
        .filter_map(|s| s.lead_out_lba)
        .collect();
    if leadouts.is_empty() {
        leadouts.extend(toc.lead_out_lba);
    }
    (tracks, leadouts)
}

/// Readable `[first track start, lead-out)` of each session (the app's
/// rule); empty when the drive did not report them completely.
pub fn drive_sessions(report: &DriveReport) -> Vec<(i64, i64)> {
    let Some(toc) = report.toc.as_ref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for s in &report.raw_toc_sessions {
        let start = s
            .first_track
            .and_then(|f| toc.tracks.iter().find(|t| t.number == f))
            .map(|t| t.start_lba);
        match (start, s.lead_out_lba) {
            (Some(a), Some(b)) if a < b => out.push((a, b)),
            _ => return Vec::new(),
        }
    }
    out
}

/// What identification learned.
#[derive(Debug, Clone)]
pub struct Identity {
    pub kind: &'static str,
    pub fingerprint: Fingerprint,
    pub label: String,
    pub volume: Option<Volume>,
    pub tracks: Vec<TocTrack>,
    pub sessions: Vec<(i64, i64)>,
    pub content: &'static str,
    pub profile: Option<String>,
    pub sectors: u64,
    pub drive: String,
}

/// Identifies the disc: TOC, volume descriptor and a hash of the first user
/// data (READ (10) only; stops at the first sector that fails).
pub fn identify(dev: &mut dyn Transport, r: &DriveReport) -> Result<Identity, String> {
    let kind = medium(r)?;
    let (tracks, leadouts) = toc_tracks(r);
    let sectors = r.blocks().unwrap_or(0);
    // The first data track (DVD and BD: LBA 0).
    let data_start = if kind == "cd" {
        tracks.iter().find(|t| t.data).map(|t| t.start)
    } else {
        Some(0)
    };
    let read = |dev: &mut dyn Transport, lba: i64, n: u16| -> Option<Vec<u8>> {
        let lba = u32::try_from(lba).ok()?;
        let mut buf = vec![0u8; usize::from(n) * 2048];
        dev.mmc_in(&MmcCommand::read10(lba, n), &mut buf).ok()?;
        Some(buf)
    };
    let mut volume = None;
    let mut data = None;
    if let Some(start) = data_start {
        volume = read(dev, start + 16, 1).and_then(|s| parse_pvd(&s));
        let want = FINGERPRINT_SECTORS.min(u32::try_from(sectors).unwrap_or(u32::MAX));
        let mut h = Vec::with_capacity(want as usize * 2048);
        let mut done = 0u32;
        let mut complete = true;
        while done < want {
            let n = (want - done).min(16) as u16;
            match read(dev, start + i64::from(done), n) {
                Some(b) => h.extend_from_slice(&b),
                None => {
                    complete = false;
                    break;
                }
            }
            done += u32::from(n);
        }
        if done > 0 || complete {
            data = Some((fsutil::sha256(&h), h.len() as u32 / 2048, complete));
        }
    }
    let fingerprint = Fingerprint::new(kind, sectors, &tracks, &leadouts, volume.as_ref(), data);
    let content = match (
        tracks.iter().any(|t| t.data),
        tracks.iter().any(|t| !t.data),
    ) {
        (true, false) | (false, false) => "data",
        (false, true) => "audio",
        (true, true) => "mixed",
    };
    let label = volume
        .as_ref()
        .map(|v| v.id.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if content == "audio" {
                "Audio CD".into()
            } else {
                "Disc".into()
            }
        });
    Ok(Identity {
        kind,
        fingerprint,
        label,
        volume,
        sessions: if kind == "cd" {
            drive_sessions(r)
        } else {
            Vec::new()
        },
        tracks,
        content,
        profile: r
            .configuration
            .as_ref()
            .map(|c| c.current_profile_name.to_owned())
            .filter(|p| !p.is_empty()),
        sectors,
        drive: r.drive_id(),
    })
}

fn checked(done: Done) -> Result<Value, String> {
    if done.code != 0 {
        let msg = if done.err.trim().is_empty() {
            done.out
        } else {
            done.err
        };
        return Err(msg.trim().to_owned());
    }
    serde_json::from_str(&done.out).map_err(|e| e.to_string())
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// How a read ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadEnd {
    Finished,
    /// The time budget ran out.
    Budget,
    /// Stopped by the user.
    Stopped,
}

/// One disc's run, with the work-log helpers.
struct DiscRun<'h, 'a> {
    hooks: &'h mut Hooks<'a>,
    folder: PathBuf,
    id: String,
    /// The drive's path, for the read commands' log.
    device: String,
}

impl DiscRun<'_, '_> {
    fn log(&mut self, event: &str, data: Value) {
        (self.hooks.log)(&self.folder, event, data);
    }

    fn step(&mut self, name: &str, argv: &[String]) -> Result<Instant, String> {
        if (self.hooks.stop)() {
            return Err("Stopped; the disc's project is kept and resumes".into());
        }
        (self.hooks.events)(BatchEvent::Step {
            id: self.id.clone(),
            step: name.into(),
        });
        self.log("step-start", json!({"step":name,"command":argv}));
        Ok(Instant::now())
    }

    fn end(&mut self, name: &str, t: Instant, result: &Value) {
        self.log(
            "step-end",
            json!({"step":name,"seconds":t.elapsed().as_secs_f64(),"result":result}),
        );
    }

    /// Reads the disc into the project: per session on a multi-session CD.
    fn read(
        &mut self,
        dev: &mut dyn Transport,
        max: Option<usize>,
        a: &RunArgs,
        ident: &Identity,
        project: &Path,
    ) -> Result<(ReadEnd, f64), String> {
        let device = self.device.clone();
        let (sector_size, mode) = if ident.kind == "cd" {
            (2352u32, "raw")
        } else {
            (2048, "cooked")
        };
        if !project.exists() {
            let mut init = args(&["init", &project.to_string_lossy(), "--sector-size"]);
            init.extend([
                sector_size.to_string(),
                "--medium".into(),
                ident.kind.into(),
                "--json".into(),
            ]);
            let t = self.step("Initialize project", &init)?;
            let v = checked(dsr::run(&init))?;
            self.end("Initialize project", t, &v);
        } else {
            let p =
                drivesalvage_dsr::Project::open_read_only(project).map_err(|e| e.to_string())?;
            let m = p.manifest();
            if m.medium.kind != ident.kind
                || m.medium.sector_size != sector_size
                || m.medium.lba_range != Some([0, ident.sectors as i64])
            {
                return Err("The disc in the drive does not match this disc's project \
                            (medium or capacity differ)"
                    .into());
            }
        }
        let ranges: Vec<Option<String>> = if ident.sessions.len() > 1 {
            self.log(
                "sessions",
                json!({"read_ranges":ident.sessions,"note":"gaps between sessions are not read"}),
            );
            ident
                .sessions
                .iter()
                .map(|(a, b)| Some(format!("{a}..{b}")))
                .collect()
        } else {
            vec![None]
        };
        let deadline =
            (a.disc_seconds > 0).then(|| Instant::now() + Duration::from_secs(a.disc_seconds));
        let budget = Cell::new(false);
        let user_stop = self.hooks.stop;
        let stop = || {
            if user_stop() {
                return true;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                budget.set(true);
                return true;
            }
            false
        };
        let started = Instant::now();
        for (n, range) in ranges.iter().enumerate() {
            let mut argv = a.read_args(&device, project, mode);
            // The reader cannot verify audio sectors (no EDC), so every retry
            // pass would read the whole disc again, sector by sector: one pass.
            if ident.content == "audio" {
                if let Some(i) = argv.iter().position(|w| w == "--passes") {
                    argv[i + 1] = "1".into();
                }
            }
            if let Some(r) = range {
                argv.extend(["--range".into(), r.clone()]);
            }
            argv.push("--json".into());
            let name = if ranges.len() > 1 {
                format!("Read session {} of {}", n + 1, ranges.len())
            } else {
                "Read disc".to_owned()
            };
            let t = self.step(&name, &argv)?;
            let Some(optical::OpticalCmd::Read(parsed)) = optical::parse(&argv)? else {
                return Err("invalid read settings".into());
            };
            let id = self.id.clone();
            let folder = self.folder.clone();
            let mut milestone = 0;
            let events = &mut *self.hooks.events;
            let log = &mut *self.hooks.log;
            let done = optical::read_with(dev, &parsed, max, &stop, &mut |e| {
                let record = match &e {
                    optical::Event::PassStart {
                        pass,
                        forward,
                        retries,
                    } => {
                        milestone = 0;
                        Some((
                            "pass-start",
                            json!({"pass":pass,"forward":forward,"retries":retries}),
                        ))
                    }
                    optical::Event::Progress {
                        pass,
                        done,
                        total,
                        failed,
                        ..
                    } => {
                        let pct = done.saturating_mul(20) / (*total).max(1);
                        (pct > milestone).then(|| {
                            milestone = pct;
                            (
                                "progress",
                                json!({"pass":pass,"done":done,"total":total,"failed":failed}),
                            )
                        })
                    }
                    optical::Event::Failed { pass, lba, sense } => Some((
                        "failure-range",
                        json!({"pass":pass,"start":lba,"end":lba+1,"sense":sense}),
                    )),
                    optical::Event::PassEnd(r) => Some(("pass-end", json!(r))),
                };
                if let Some((ev, data)) = record {
                    log(&folder, ev, data);
                }
                events(BatchEvent::Read {
                    id: id.clone(),
                    event: e,
                });
            });
            if !done.err.is_empty() {
                self.log("read-message", json!(done.err));
            }
            if done.code == 130 || (done.code != 0 && (budget.get() || user_stop())) {
                let end = if user_stop() {
                    ReadEnd::Stopped
                } else {
                    ReadEnd::Budget
                };
                self.log(
                    "read-stopped",
                    json!({"reason": if end == ReadEnd::Stopped { "stopped by the user" } else { "time budget reached" }, "budget_seconds": a.disc_seconds}),
                );
                return Ok((end, started.elapsed().as_secs_f64()));
            }
            let v = checked(done)?;
            self.end(&name, t, &v);
        }
        Ok((ReadEnd::Finished, started.elapsed().as_secs_f64()))
    }
}

/// Unrecovered sectors of a raw image (byte 0 = `first_lba`, 2352-byte
/// sectors) inside `ranges`, from its mapfile.
fn unrecovered_in(map: &Path, first_lba: i64, ranges: &[(i64, i64)]) -> Result<u64, String> {
    use drivesalvage_image::{BlockStatus, Mapfile};
    let m = Mapfile::load(map).map_err(|e| format!("{}: {e}", map.display()))?;
    let mut n = 0u64;
    for b in m
        .blocks
        .iter()
        .filter(|b| b.status != BlockStatus::Finished)
    {
        let lo = first_lba + (b.pos / 2352) as i64;
        let hi = first_lba + b.end().div_ceil(2352) as i64;
        for &(a, z) in ranges {
            n += (hi.min(z) - lo.max(a)).max(0) as u64;
        }
    }
    Ok(n)
}

/// What the export, file report and extraction found.
struct Finished {
    export: String,
    image: String,
    image_sha256: String,
    failed: u64,
    clean: bool,
    verdict: String,
    damage: Damage,
}

impl DiscRun<'_, '_> {
    /// Merge, export, hash, file report, extraction and its check: the backup
    /// page's steps after the read.
    fn finish(&mut self, label: &str, project: &Path, extract: bool) -> Result<Finished, String> {
        let folder = self.folder.clone();
        let p = drivesalvage_dsr::Project::open_read_only(project).map_err(|e| e.to_string())?;
        let raw = match (p.manifest().medium.kind.as_str(), p.sector_size()) {
            ("cd", 2352) => true,
            ("cd" | "dvd" | "bd", 2048) => false,
            _ => return Err("unsupported project medium".into()),
        };
        let previous = p
            .manifest()
            .resolved
            .as_ref()
            .and_then(|r| {
                r.summary["sectors"]
                    .as_u64()
                    .zip(r.summary["recovered"].as_u64())
            })
            .map(|(n, r)| n.saturating_sub(r));
        let sessions: Vec<(i64, i64)> = p
            .manifest()
            .layout
            .as_ref()
            .map(|l| {
                l.sessions
                    .iter()
                    .filter_map(|s| {
                        let start = l
                            .tracks
                            .iter()
                            .filter(|t| t.session == s.number)
                            .map(|t| t.start)
                            .min()?;
                        let end = s.leadout.or_else(|| {
                            l.tracks
                                .iter()
                                .filter(|t| t.session == s.number)
                                .map(|t| t.end)
                                .max()
                        })?;
                        (start < end).then_some((start, end))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let multi = raw && sessions.len() > 1;
        // Audio sectors carry no EDC/ECC, so the merge can never verify one:
        // each is a "best guess" and the export counts it as not recovered.
        // On an audio-only CD a sector counts as read when a read returned it.
        let audio_only = raw
            && p.manifest().layout.as_ref().is_some_and(|l| {
                !l.tracks.is_empty() && l.tracks.iter().all(|t| t.mode == "audio")
            });
        drop(p);
        let project_s = project.to_string_lossy().into_owned();
        let a = args(&["merge", &project_s, "--json"]);
        let t = self.step("Merge samples", &a)?;
        let v = checked(dsr::run(&a))?;
        self.end("Merge samples", t, &v);
        let summary = &v["result"]["summary"];
        let unread_audio =
            summary["no_data"].as_u64().unwrap_or(0) + summary["untried"].as_u64().unwrap_or(0);
        let label = safe_label(label);
        let taken = [
            "iso", "map", "cue", "bin", "bin.map", "img", "img.map", "ccd", "sha256",
        ]
        .iter()
        .any(|x| folder.join(format!("{label}.{x}")).exists())
            || folder.join("files").exists()
            || folder.join("file-report.json").exists();
        let output = if taken {
            let mut n = 0;
            loop {
                let name = if n == 0 {
                    format!("export-{}", clock::stamp(&clock::now()))
                } else {
                    format!("export-{}-{n}", clock::stamp(&clock::now()))
                };
                let p = folder.join(&name);
                match fs::create_dir(&p) {
                    Ok(()) => break p,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
                    Err(e) => return Err(format!("{}: {e}", p.display())),
                }
            }
        } else {
            folder.clone()
        };
        let out = |name: String| output.join(name);
        let (mut image, mut image_map, mut step, format) = if multi {
            (
                out(format!("{label}.ccd")),
                out(format!("{label}.img.map")),
                "Export CloneCD image",
                Some("ccd"),
            )
        } else if raw {
            (
                out(format!("{label}.cue")),
                out(format!("{label}.bin.map")),
                "Export BIN/CUE",
                Some("cue"),
            )
        } else {
            (
                out(format!("{label}.iso")),
                out(format!("{label}.map")),
                "Export ISO",
                None,
            )
        };
        let export_args = |image: &Path, map: &Path, format: Option<&str>| {
            let mut a = args(&[
                "export",
                &project_s,
                "-o",
                &image.to_string_lossy(),
                "--map",
                &map.to_string_lossy(),
            ]);
            if let Some(f) = format {
                a.extend(args(&["--format", f]));
            }
            a.push("--json".into());
            a
        };
        let mut a = export_args(&image, &image_map, format);
        let mut t = self.step(step, &a)?;
        let mut d = dsr::run(&a);
        if multi && d.code != 0 {
            self.log(
                "export-fallback",
                json!({"format":"ccd","error":d.err,"next":"image"}),
            );
            for f in [&image, &out(format!("{label}.img")), &image_map] {
                let _ = fs::remove_file(f);
            }
            image = out(format!("{label}.img"));
            image_map = out(format!("{label}.img.map"));
            step = "Export raw image";
            a = export_args(&image, &image_map, Some("image"));
            t = self.step(step, &a)?;
            d = dsr::run(&a);
        }
        let v = checked(d)?;
        self.end(step, t, &v);
        let bin = if multi {
            out(format!("{label}.img"))
        } else {
            out(format!("{label}.bin"))
        };
        let r = &v["result"];
        let failed_all = r["not_recovered"]
            .as_u64()
            .ok_or("missing export statistics")?;
        let sectors = r["sectors"].as_u64().ok_or("missing sector count")?;
        let not_user_data = r["not_user_data"].as_u64().unwrap_or(0);
        let first_lba = r["first_lba"].as_i64().unwrap_or(0);
        let failed = if audio_only {
            unread_audio.min(sectors)
        } else if multi {
            unrecovered_in(&image_map, first_lba, &sessions)?
        } else {
            failed_all
        };
        self.log(
            "sectors",
            json!({"recovered": sectors.saturating_sub(failed), "failed": failed, "previous_failed": previous}),
        );
        // SHA-256 of the data file, as the backup page writes it.
        let hashed = if raw { bin.clone() } else { image.clone() };
        let hashed_name = hashed
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let t = self.step("SHA-256", &args(&["sha256sum", &hashed.to_string_lossy()]))?;
        let digest = fsutil::sha256_file(&hashed, self.hooks.stop)?;
        fsutil::write_atomic(
            &out(format!("{label}.sha256")),
            format!("{digest}  {hashed_name}\n").as_bytes(),
        )?;
        self.end("SHA-256", t, &json!(digest));
        let export = folder_rel(&folder, &output);
        let image_name = image
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut damage = Damage {
            unreadable_sectors: failed,
            ..Damage::default()
        };
        let data_sectors = sectors
            .saturating_sub(failed_all)
            .saturating_sub(not_user_data);
        let (view, view_args) = if !raw {
            (image.clone(), Vec::new())
        } else if data_sectors > 0 {
            let mut v = Vec::new();
            if multi {
                if let Some((s, _)) = sessions.last() {
                    v.extend(["--session-start".to_owned(), s.to_string()]);
                }
            }
            v.extend([
                "--raw".to_owned(),
                "--first-lba".into(),
                first_lba.to_string(),
            ]);
            (bin.clone(), v)
        } else {
            // An audio CD: the BIN/CUE is the archive.
            let kind = if audio_only {
                "audio CD, saved as BIN/CUE; audio sectors carry no checksum to verify"
            } else {
                "no data tracks; saved as BIN/CUE"
            };
            let mut verdict = if failed == 0 {
                format!("All {sectors} sectors read ({kind})")
            } else {
                format!("{failed} of {sectors} sectors unreadable ({kind})")
            };
            if let Some(before) = previous.filter(|b| *b != failed) {
                verdict.push_str(&format!(" · {before} before this pass"));
            }
            return Ok(Finished {
                export,
                image: image_name,
                image_sha256: digest,
                failed,
                clean: failed == 0,
                verdict,
                damage,
            });
        };
        let i = view.to_string_lossy().into_owned();
        let m = image_map.to_string_lossy().into_owned();
        let mut a = args(&["files", &i, "--map", &m]);
        a.extend(view_args.iter().cloned());
        a.push("--json".into());
        let t = self.step("File report", &a)?;
        let d = disc::run(&a);
        if d.code != 0 {
            self.log("file-report-warning", json!({"error":d.err,"code":d.code}));
        }
        let v: Value =
            serde_json::from_str(&d.out).map_err(|e| format!("file report: {e}: {}", d.err))?;
        fsutil::write_atomic(&out("file-report.json".into()), d.out.as_bytes())?;
        self.end("File report", t, &json!(v["report"]["summary"]));
        let report = &v["report"];
        let s = &report["summary"];
        let n = |k: &str| s[k].as_u64().unwrap_or(0);
        let has_listing = !report["listing"].is_null();
        damage.damaged_files = n("damaged_files");
        damage.missing_bytes = n("bad_bytes_in_files");
        damage.unknown_files = n("unknown_files");
        damage.lost_areas = n("lost_areas");
        let clean = has_listing
            && damage.damaged_files == 0
            && ["unknown_files", "lost_areas", "unreadable_directories"]
                .iter()
                .all(|k| n(k) == 0);
        let mut verdict = if !has_listing {
            "File system unreadable; file integrity unknown".to_owned()
        } else if clean {
            let mut v = format!("All {} intact", plural(n("intact_files"), "file", "files"));
            if failed > 0 {
                v.push_str(&format!(
                    " · {}, all outside the files",
                    plural(failed, "unreadable sector", "unreadable sectors")
                ));
            }
            v
        } else {
            let mut parts = Vec::new();
            if damage.damaged_files > 0 {
                parts.push(format!(
                    "{} ({} missing)",
                    plural(damage.damaged_files, "file damaged", "files damaged"),
                    drivesalvage_archive::export::human(damage.missing_bytes)
                ));
            }
            if damage.unknown_files > 0 {
                parts.push(format!(
                    "{} of unknown state",
                    plural(damage.unknown_files, "file", "files")
                ));
            }
            if damage.lost_areas > 0 {
                parts.push(plural(
                    damage.lost_areas,
                    "file system area lost",
                    "file system areas lost",
                ));
            }
            if failed > 0 {
                parts.push(plural(failed, "unreadable sector", "unreadable sectors"));
            }
            if parts.is_empty() {
                "Damage found".into()
            } else {
                parts.join(", ")
            }
        };
        if let Some(before) = previous.filter(|b| *b != failed) {
            verdict.push_str(&format!(" · {before} unreadable before this pass"));
        }
        if multi {
            verdict.push_str(&format!(" · {} sessions", sessions.len()));
        }
        if extract && has_listing {
            let dest = out("files".into());
            let mut a = args(&["extract", &i, "--map", &m, "-o", &dest.to_string_lossy()]);
            a.extend(view_args.iter().cloned());
            a.push("--json".into());
            let t = self.step("Extract intact files", &a)?;
            let d = disc::run(&a);
            if d.code == 0 {
                fsutil::write_atomic(&out("extract-report.json".into()), d.out.as_bytes())?;
                self.end("Extract intact files", t, &json!({"code":0}));
                // Verify: every intact file has a copy of its size.
                let t = self.step("Verify extracted files", &[])?;
                let bad = verify_copies(&output, report);
                self.end("Verify extracted files", t, &json!({"mismatches":bad}));
                if !bad.is_empty() {
                    verdict.push_str(&format!(
                        " · {} not copied correctly",
                        plural(bad.len() as u64, "file", "files")
                    ));
                }
            } else {
                self.log("extract-failed", json!({"error":d.err,"code":d.code}));
                verdict.push_str(" · the files could not be extracted (see the work log)");
            }
        }
        Ok(Finished {
            export,
            image: image_name,
            image_sha256: digest,
            failed,
            clean,
            verdict,
            damage,
        })
    }
}

/// "20 minutes", "90 s".
pub fn budget_text(s: u64) -> String {
    if s >= 120 && s.is_multiple_of(60) {
        format!("{} minutes", s / 60)
    } else {
        format!("{s} s")
    }
}

fn folder_rel(folder: &Path, output: &Path) -> String {
    match output.strip_prefix(folder) {
        Ok(p) if p.as_os_str().is_empty() => ".".into(),
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => output.to_string_lossy().into_owned(),
    }
}

/// Intact files of the report whose extracted copy is missing or has another
/// size.
fn verify_copies(export: &Path, report: &Value) -> Vec<String> {
    let mut bad = Vec::new();
    for e in report["entries"].as_array().into_iter().flatten() {
        if e["kind"] != "file"
            || e["status"] != "intact"
            || e["xa"]["form2_sectors"].as_u64().unwrap_or(0) > 0
        {
            continue;
        }
        let p = catalogue::files_path(export, e);
        let ok = fs::metadata(&p).is_ok_and(|m| Some(m.len()) == e["size"].as_u64());
        if !ok {
            bad.push(e["path"].as_str().unwrap_or("?").to_owned());
        }
    }
    bad
}

/// What the drives of a batch share: the settings, the library, the decision
/// gate (with the discs being worked on), the catalogue writer's guard and
/// the disc count.
pub(crate) struct Shared<'a> {
    pub a: &'a RunArgs,
    pub lib: &'a Library,
    /// Discs a drive is working on now; decisions are made holding it.
    pub busy: Mutex<Vec<Busy>>,
    /// Held while the catalogue's entry and index files are written.
    pub cat: Mutex<()>,
    /// Discs taken so far (all drives), for `max_discs`.
    pub taken: AtomicU32,
    pub namer: Option<Namer<'a>>,
    pub control: Option<&'a BatchControl>,
    /// The robot loader (`--loader`), shared by the drives; held only for
    /// a move. `loader_drives[i]` is the robot's number of drive `i`.
    pub loader: Option<Mutex<Box<dyn drivesalvage_loader::Loader>>>,
    pub loader_drives: Vec<u32>,
}

/// A disc a drive is working on.
pub(crate) struct Busy {
    pub drive: usize,
    pub path: PathBuf,
    pub id: String,
    pub fingerprint: Fingerprint,
}

impl Shared<'_> {
    /// Rewrites a disc's catalogue entry and the index (the entry is built
    /// outside the guard).
    pub fn update_catalogue(&self, folder: &Path) -> Result<drivesalvage_archive::Entry, String> {
        catalogue::update_guarded(self.lib, folder, &|| false, &self.cat)
    }

    /// The settings for the next disc: the batch's, with the live limits
    /// ([`BatchControl::set_limits`]) applied. With a loader the robot
    /// moves the discs, so the tray is not opened.
    pub fn disc_args(&self) -> RunArgs {
        let mut a = self.a.clone();
        if let Some(p) = self.control.and_then(BatchControl::limits) {
            let keep = a.clone();
            if a.apply_preset(&p).is_err() {
                a = keep;
            }
        }
        if self.loader.is_some() {
            a.eject = false;
        }
        a
    }

    /// Drive `idx` was stopped on its own.
    pub fn drive_stopped(&self, idx: usize) -> bool {
        self.control.is_some_and(|c| c.drive_stopped(idx))
    }

    /// Intake is held.
    pub fn held(&self) -> bool {
        self.control.is_some_and(BatchControl::held)
    }

    /// Gives back a disc taken with [`Shared::take_disc`] that never came
    /// (the loader had none).
    pub fn untake_disc(&self) {
        let mut n = self.taken.load(Ordering::SeqCst);
        while n > 0 {
            match self
                .taken
                .compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(now) => n = now,
            }
        }
    }

    fn max_discs(&self) -> Option<u32> {
        match self.control.and_then(BatchControl::limits) {
            Some(p) if p.max_discs.is_some() => p.max_discs.filter(|n| *n > 0),
            _ => self.a.max_discs,
        }
    }

    /// Takes one disc of `max_discs`; `false` when the limit is reached.
    pub fn take_disc(&self) -> bool {
        let Some(max) = self.max_discs() else {
            self.taken.fetch_add(1, Ordering::SeqCst);
            return true;
        };
        let mut n = self.taken.load(Ordering::SeqCst);
        while n < max {
            match self
                .taken
                .compare_exchange(n, n + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(now) => n = now,
            }
        }
        false
    }

    pub fn limit_reached(&self) -> bool {
        self.max_discs()
            .is_some_and(|m| self.taken.load(Ordering::SeqCst) >= m)
    }

    fn release(&self, drive: usize) {
        self.busy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|b| b.drive != drive);
    }
}

/// Frees the drive's busy entry however the disc ends.
struct BusyGuard<'s, 'a> {
    sh: &'s Shared<'a>,
    drive: usize,
}

impl Drop for BusyGuard<'_, '_> {
    fn drop(&mut self) {
        self.sh.release(self.drive);
    }
}

/// Why a disc was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotRead {
    /// Already in the library, or being read in another drive.
    Duplicate,
    /// Not on the retry list (`archive retry`).
    NotWanted,
    /// Blank: nothing to archive (not the drive's fault).
    Blank,
    /// The disc could not be identified (no readable capacity, unsupported
    /// medium): a failed load.
    Unreadable,
    /// Refused by the copy-protection policy.
    Refused,
}

/// What happened to one disc.
pub(crate) enum DiscResult {
    Archived(DiscLine),
    /// Stopped by the user mid-read (the record says interrupted).
    Stopped(DiscLine),
    NotRead {
        line: SkipLine,
        why: NotRead,
        /// The disc's id (or the one it would get).
        id: Option<String>,
        protection: Option<Protection>,
    },
    /// The disc could not be finished (a read or export error).
    Failed {
        label: String,
        id: Option<String>,
        error: String,
        protection: Option<Protection>,
    },
}

/// Identifies, checks, decides and archives the disc in drive `idx`. Ejects
/// it when done (and `a.eject`), right after the read so the next disc can
/// go in while the files are extracted.
pub(crate) fn archive_one<D: Drive + ?Sized>(
    sh: &Shared,
    idx: usize,
    drive: &mut D,
    hooks: &mut Hooks,
) -> Result<DiscResult, String> {
    let a = &sh.disc_args();
    let lib = sh.lib;
    let device = drive.path().to_path_buf();
    let (mut dev, max) = drive.open()?;
    let report = optical::probe::probe(&mut *dev)?;
    let ident = match identify(&mut *dev, &report) {
        Ok(i) => i,
        Err(e) => {
            drop(dev);
            eject(a, drive, hooks);
            let why = if e.starts_with("Blank disc") {
                NotRead::Blank
            } else {
                NotRead::Unreadable
            };
            return Ok(DiscResult::NotRead {
                line: SkipLine {
                    label: "disc".into(),
                    matched: None,
                    reason: e,
                },
                why,
                id: None,
                protection: None,
            });
        }
    };
    let bytes = if ident.content == "audio" {
        ident.sectors * 2352
    } else {
        ident.sectors * 2048
    };
    (hooks.events)(BatchEvent::Found {
        label: ident.label.clone(),
        medium: ident.kind.into(),
        profile: ident.profile.clone(),
        bytes,
        sectors: ident.sectors,
        sessions: ident.sessions.clone(),
        passes: if ident.content == "audio" {
            1
        } else {
            a.passes
        },
    });
    // Copy protection: standard MMC information only, never decryption.
    let protection = super::protect::check(&mut *dev, &report, &ident);
    let refuse =
        a.protection == ProtectionPolicy::Skip && protection.status == ProtectionStatus::Protected;
    (hooks.events)(BatchEvent::Protection {
        label: ident.label.clone(),
        protection: protection.clone(),
        refused: refuse,
    });
    if refuse {
        drop(dev);
        let reason = format!(
            "{}; refused by the copy-protection policy (--protection skip). Nothing was read",
            protection.line()
        );
        (hooks.events)(BatchEvent::Refused {
            label: ident.label.clone(),
            id: ident.fingerprint.stem().to_owned(),
            reason: reason.clone(),
        });
        eject(a, drive, hooks);
        return Ok(DiscResult::NotRead {
            line: SkipLine {
                label: ident.label.clone(),
                matched: None,
                reason,
            },
            why: NotRead::Refused,
            id: Some(ident.fingerprint.stem().to_owned()),
            protection: Some(protection),
        });
    }
    let title = sh.namer.and_then(|n| n(&ident, &report));
    let not_read = |reason: String, matched: Option<String>, why: NotRead| DiscResult::NotRead {
        line: SkipLine {
            label: ident.label.clone(),
            matched: matched.clone(),
            reason,
        },
        why,
        id: matched,
        protection: Some(protection.clone()),
    };
    // Decide, one drive at a time: being read in another drive? Already in
    // the library?
    let gate = sh.busy.lock().unwrap_or_else(|p| p.into_inner());
    let mut gate = gate;
    if a.on_duplicate != OnDuplicate::Copy {
        if let Some(b) = gate
            .iter()
            .find(|b| b.drive != idx && b.fingerprint.same_disc(&ident.fingerprint))
        {
            let why = format!(
                "the same disc is being read in {} right now ({}); skipped",
                b.path.display(),
                b.id
            );
            let id = b.id.clone();
            drop(gate);
            drop(dev);
            eject(a, drive, hooks);
            return Ok(not_read(why, Some(id), NotRead::Duplicate));
        }
    }
    let matches = lib.matches(&ident.fingerprint)?;
    let pending = matches.iter().find(|(_, r)| r.state.needs_pass());
    let wanted_only = |id: &str| a.only_disc.as_deref().is_none_or(|o| id.starts_with(o));
    let (folder, mut record, action, reason) = match (pending, matches.first()) {
        (Some((f, r)), _) if a.on_duplicate != OnDuplicate::Skip && wanted_only(&r.id) => (
            f.clone(),
            r.clone(),
            "improve",
            format!(
                "already archived as {}, {}: reading it again",
                r.id,
                r.state.describe()
            ),
        ),
        _ if a.retry_only => {
            let why = match matches.first() {
                Some((_, r)) if !r.state.needs_pass() => {
                    format!("{} is complete; nothing to retry", r.id)
                }
                Some((_, r)) => format!("not the disc asked for ({} is)", r.id),
                None => "not in the library".to_owned(),
            };
            drop(gate);
            drop(dev);
            eject(a, drive, hooks);
            return Ok(not_read(
                why,
                matches.first().map(|m| m.1.id.clone()),
                NotRead::NotWanted,
            ));
        }
        (_, Some((_, r))) if a.on_duplicate != OnDuplicate::Copy => {
            let why = format!(
                "already archived as {} ({}); skipped",
                r.id,
                r.state.describe()
            );
            let id = r.id.clone();
            drop(gate);
            drop(dev);
            eject(a, drive, hooks);
            return Ok(not_read(why, Some(id), NotRead::Duplicate));
        }
        (_, first) => {
            let id = lib.new_id(&ident.fingerprint)?;
            let folder = lib.new_disc_folder(&ident.label)?;
            let now = clock::now_rfc3339();
            let r = DiscRecord {
                format: FORMAT,
                id: id.clone(),
                fingerprint: ident.fingerprint.clone(),
                label: ident.label.clone(),
                title: title.clone(),
                notes: None,
                medium: ident.kind.into(),
                profile: ident.profile.clone(),
                content: ident.content.into(),
                sectors: ident.sectors,
                sector_size: if ident.kind == "cd" { 2352 } else { 2048 },
                size_bytes: bytes,
                sessions: ident
                    .sessions
                    .iter()
                    .enumerate()
                    .map(|(i, &(start, end))| Session {
                        number: i as u8 + 1,
                        start,
                        end,
                    })
                    .collect(),
                tracks: ident.tracks.clone(),
                volume: ident.volume.clone(),
                archived: now.clone(),
                updated: now,
                drives: Vec::new(),
                state: State::Interrupted,
                verdict:
                    "Being archived (if this stays, the run was cut off: insert the disc again)"
                        .into(),
                damage: Damage::default(),
                runs: 0,
                read_seconds: 0.0,
                copy_of: first.map(|(_, r)| r.id.clone()),
                export: None,
                image: None,
                image_sha256: None,
                protection: Some(protection.clone()),
            };
            lib.save_record(&folder, &r)?;
            // In the catalogue (and on the retry list) from the start, so a
            // run cut off by a crash or power loss still lists the disc.
            sh.update_catalogue(&folder)?;
            let why = match first {
                Some((_, o)) => format!("another copy of {}: archiving it separately", o.id),
                None => "new disc".to_owned(),
            };
            (folder, r, if first.is_some() { "copy" } else { "new" }, why)
        }
    };
    gate.push(Busy {
        drive: idx,
        path: device.clone(),
        id: record.id.clone(),
        fingerprint: ident.fingerprint.clone(),
    });
    drop(gate);
    let _busy = BusyGuard { sh, drive: idx };
    // A known result is kept over an unknown one of a later read.
    if protection.status != ProtectionStatus::Unknown || record.protection.is_none() {
        record.protection = Some(protection.clone());
    }
    if record.title.is_none() {
        record.title = title;
    }
    (hooks.events)(BatchEvent::Decision {
        id: record.id.clone(),
        action,
        matched: matches.first().map(|m| m.1.id.clone()),
        reason: reason.clone(),
        folder: Some(folder.clone()),
    });
    let mut run = DiscRun {
        hooks,
        folder: folder.clone(),
        id: record.id.clone(),
        device: device.to_string_lossy().into_owned(),
    };
    run.log(
        "job-start",
        json!({"kind":"disc-archive","label":record.label,"id":record.id,"device":device,"action":action,"version":env!("CARGO_PKG_VERSION"),"passes":a.passes,"read_options":a.read_options,"budget_seconds":a.disc_seconds}),
    );
    run.log("disc", json!(report));
    run.log("fingerprint", json!(ident.fingerprint));
    run.log("protection", json!(protection));
    let id = record.id.clone();
    let result = archive_disc(sh, a, drive, &mut run, dev, max, &ident, record);
    let event = match &result {
        Ok((l, false)) => json!({"label":l.label,"result":l.verdict,"state":l.state}),
        Ok((_, true)) => json!({"label":ident.label,"error":"stopped","cancelled":true}),
        Err(e) => json!({"label":ident.label,"error":e,"cancelled":(run.hooks.stop)()}),
    };
    if result.is_err() {
        run.log("error", event.clone());
    }
    run.log("job-end", event);
    Ok(match result {
        Ok((l, false)) => DiscResult::Archived(l),
        Ok((l, true)) => DiscResult::Stopped(l),
        Err(e) => DiscResult::Failed {
            label: ident.label.clone(),
            id: Some(id),
            error: e,
            protection: Some(protection),
        },
    })
}

/// What [`name_disc`] did.
struct Naming {
    event: BatchEvent,
    /// The catalogue entry, rewritten when the disc got a title.
    entry: Option<drivesalvage_archive::Entry>,
}

impl Naming {
    fn to_json(&self) -> Value {
        self.event.to_json()
    }
}

/// Looks an archived audio CD up in MusicBrainz (`crate::audio_names`) and
/// keeps the names in its folder; one match becomes the record's title
/// (unless it has one).
fn name_disc(sh: &Shared, a: &RunArgs, folder: &Path, record: &mut DiscRecord) -> Naming {
    let mut c = drivesalvage_audio::musicbrainz::Client::default();
    if let Some(s) = &a.names_server {
        c.server = s.clone();
    }
    let id = record.id.clone();
    let event = |status: &str, title: Option<String>, matches: usize, error| BatchEvent::Named {
        id: id.clone(),
        status: status.into(),
        title,
        matches,
        error,
    };
    let n = match crate::audio_names::name_library_disc(sh.lib, &record.id, &c, None, false, false)
    {
        Ok(n) => n,
        Err(e) => {
            return Naming {
                event: event("error", None, 0, Some(e)),
                entry: None,
            }
        }
    };
    let title = n.release.as_ref().map(|r| r.summary());
    let mut entry = None;
    if let (Some(t), None) = (&title, &record.title) {
        record.title = Some(t.clone());
        record.updated = clock::now_rfc3339();
        if sh.lib.save_record(folder, record).is_ok() {
            entry = sh.update_catalogue(folder).ok();
        }
    }
    Naming {
        event: event(&n.status, title, n.candidates.len(), None),
        entry,
    }
}

pub(crate) fn eject<D: Drive + ?Sized>(a: &RunArgs, drive: &mut D, hooks: &mut Hooks) {
    if a.eject {
        let how = drive.eject();
        (hooks.events)(BatchEvent::Ejected { how });
    }
}

/// Reads, ejects, finishes and catalogues one disc. The flag is set when the
/// user stopped it (its record says interrupted; the project resumes).
#[allow(clippy::too_many_arguments)]
fn archive_disc<D: Drive + ?Sized>(
    sh: &Shared,
    a: &RunArgs,
    drive: &mut D,
    run: &mut DiscRun,
    mut dev: Box<dyn Transport>,
    max: Option<usize>,
    ident: &Identity,
    mut record: DiscRecord,
) -> Result<(DiscLine, bool), String> {
    let lib = sh.lib;
    let save = |record: &mut DiscRecord, folder: &Path| -> Result<(), String> {
        record.updated = clock::now_rfc3339();
        lib.save_record(folder, record)?;
        sh.update_catalogue(folder).map(|_| ())
    };
    let folder = run.folder.clone();
    let project = folder.join("disc.dsr");
    let read = run.read(&mut *dev, max, a, ident, &project);
    drop(dev);
    let (end, seconds) = match read {
        Ok(r) => r,
        Err(e) => {
            record.verdict = format!("The read failed: {e}");
            save(&mut record, &folder)?;
            return Err(e);
        }
    };
    record.runs += 1;
    record.read_seconds += seconds;
    if !record.drives.contains(&ident.drive) {
        record.drives.push(ident.drive.clone());
    }
    let drive_path = drive.path().to_path_buf();
    let line = |record: &DiscRecord| DiscLine {
        id: record.id.clone(),
        label: record.label.clone(),
        folder: folder.clone(),
        state: record.state,
        verdict: record.verdict.clone(),
        drive: drive_path.clone(),
        image: record.image.clone(),
        image_sha256: record.image_sha256.clone(),
        protection: record.protection.clone(),
    };
    if end == ReadEnd::Stopped {
        record.state = State::Interrupted;
        record.verdict = "Stopped during the read; `archive retry` (or inserting it again) \
                          continues where it stopped"
            .into();
        save(&mut record, &folder)?;
        return Ok((line(&record), true));
    }
    eject(a, drive, run.hooks);
    let fin = match run.finish(&record.label, &project, a.extract) {
        Ok(f) => f,
        Err(e) => {
            record.verdict = format!("Reading worked, but the export failed: {e}");
            save(&mut record, &folder)?;
            return Err(e);
        }
    };
    record.export = Some(fin.export);
    record.image = Some(fin.image);
    record.image_sha256 = Some(fin.image_sha256);
    record.damage = fin.damage;
    record.verdict = fin.verdict;
    record.state = match (end, fin.clean) {
        (_, true) => State::Complete,
        (ReadEnd::Budget, false) => State::Interrupted,
        _ => State::Damaged,
    };
    if end == ReadEnd::Budget {
        record.verdict.push_str(&format!(
            " · the time budget ({}) ran out{}",
            budget_text(a.disc_seconds),
            if fin.clean {
                ""
            } else {
                ": needs another pass"
            }
        ));
    }
    let _ = fin.failed;
    record.updated = clock::now_rfc3339();
    lib.save_record(&folder, &record)?;
    let mut entry = sh.update_catalogue(&folder)?;
    // MusicBrainz names (opt-in, network): an audio CD is named once it is
    // archived and catalogued. Several matching releases are kept as "needs
    // a name" for the user to choose later; a failed lookup is logged and
    // the disc stays as it is.
    if a.names && record.content != "data" && crate::audio_names::names_of(&folder).is_none() {
        let n = name_disc(sh, a, &folder, &mut record);
        run.log("names", n.to_json());
        if let Some(e) = n.entry {
            entry = e;
        }
        (run.hooks.events)(n.event);
    }
    (run.hooks.events)(BatchEvent::Done {
        id: record.id.clone(),
        label: record.label.clone(),
        folder: folder.clone(),
        state: record.state,
        verdict: record.verdict.clone(),
        files: entry.file_count,
    });
    Ok((line(&record), false))
}
