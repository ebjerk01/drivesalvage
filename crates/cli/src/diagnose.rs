// SPDX-License-Identifier: GPL-3.0-or-later
//! `diagnose`, `firmware` and `db`: the community database (M3), drive
//! diagnosis and firmware identification (M12.1).
//!
//! Live runs send only what `identify` + `logs` (ATA, NVMe) or `optical
//! identify` send, through the same allow-listed, read-only transport; IDENTIFY
//! is sent once for both. Everything else (the database, the rules, carving
//! update packages) is offline, in `drivesalvage-diag`.
//!
//! Provenance: original code.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

use drivesalvage_diag::carve::{self, Options, Progress, Report as CarveReport};
use drivesalvage_diag::db::Severity;
use drivesalvage_diag::db::{Db, DbError};
use drivesalvage_diag::engine::{self, Applies, Diagnosis, State};
use drivesalvage_diag::facts::{self, DriveFacts};
use drivesalvage_diag::firmware::{self, Candidate, FirmwareReport, MatchReport, Verdict};
use drivesalvage_transport::Transport;

use crate::args::Interface;
use crate::collect;
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

/// Largest saved JSON document accepted by `--from-json`.
const MAX_JSON: u64 = 64 << 20;
/// Largest update package `hash-package` reads (it is held in memory).
const MAX_PACKAGE: u64 = 2 << 30;
/// Placeholder for the device in commands suggested from saved inputs.
const DEVICE_PLACEHOLDER: &str = "/dev/DEVICE";

/// How `hash-package` reports progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressMode {
    /// A status line per second on stderr.
    Text,
    /// JSON Lines on stdout, ending with a result line.
    Jsonl,
    None,
}

/// The device class to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Ata,
    Nvme,
    Optical,
}

/// A drive to look at: a device, or saved JSON outputs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Target {
    pub device: Option<PathBuf>,
    pub from_json: Vec<PathBuf>,
    pub kind: Option<Kind>,
    pub timeout_s: u32,
}

/// `diagnose`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnoseArgs {
    pub target: Target,
    pub json: bool,
}

/// `firmware hash-package`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashArgs {
    pub package: PathBuf,
    pub json: bool,
    pub extract: Option<PathBuf>,
    pub force: bool,
    pub all: bool,
    pub db_entry: bool,
    pub min_size: Option<u64>,
    pub max_depth: Option<u32>,
    pub progress: ProgressMode,
}

/// `firmware match`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArgs {
    pub target: Target,
    pub packages: Vec<PathBuf>,
    pub hashes: Vec<String>,
    pub json: bool,
}

/// `firmware ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirmwareCmd {
    Identify(DiagnoseArgs),
    HashPackage(HashArgs),
    Match(MatchArgs),
}

/// `db ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbCmd {
    List { kind: Option<String>, json: bool },
    Show { id: String, json: bool },
    Validate { dir: Option<PathBuf>, json: bool },
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{}", msg.into(), crate::args::HELP),
        code: 2,
    }
}

// ------------------------------------------------------------------ parsing

fn parse_kind(s: &str) -> Result<Kind, String> {
    match s {
        "ata" | "sata" | "sat" => Ok(Kind::Ata),
        "nvme" => Ok(Kind::Nvme),
        "optical" | "mmc" | "cd" => Ok(Kind::Optical),
        o => Err(format!(
            "unknown --type '{o}' (expected ata, nvme or optical)"
        )),
    }
}

/// Parses `diagnose`-style target options; returns the words it did not use.
fn parse_target<'a>(
    cmd: &str,
    args: &'a [String],
    t: &mut Target,
    json: &mut bool,
) -> Result<Vec<&'a str>, String> {
    let mut rest = Vec::new();
    let mut it = args.iter().map(String::as_str).peekable();
    let mut from_json = false;
    t.timeout_s = 30;
    while let Some(w) = it.next() {
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (w, None),
        };
        let takes_value = matches!(flag, "--type" | "--timeout");
        let value = if takes_value {
            match inline {
                Some(v) => v.to_string(),
                None => it
                    .next()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{cmd}: {flag} needs a value"))?,
            }
        } else {
            String::new()
        };
        match flag {
            "--json" => *json = true,
            "--type" => t.kind = Some(parse_kind(&value)?),
            "--timeout" => {
                let v = value;
                t.timeout_s = v
                    .parse::<u32>()
                    .ok()
                    .filter(|s| (1..=3600).contains(s))
                    .ok_or_else(|| format!("{cmd}: --timeout '{v}' (expected 1-3600 seconds)"))?;
            }
            "--from-json" => {
                from_json = true;
                if let Some(v) = inline {
                    t.from_json.push(PathBuf::from(v));
                }
                // Every following non-option word is another file.
                while let Some(n) = it.peek() {
                    if n.starts_with("--") {
                        break;
                    }
                    t.from_json.push(PathBuf::from(*n));
                    it.next();
                }
            }
            w if w.starts_with("--") || (w.starts_with('-') && w.len() > 1) => rest.push(w),
            w => {
                if t.device.replace(PathBuf::from(w)).is_some() {
                    return Err(format!("{cmd}: only one device may be given"));
                }
            }
        }
    }
    if from_json && t.from_json.is_empty() {
        return Err(format!("{cmd}: --from-json needs at least one FILE"));
    }
    match (&t.device, t.from_json.is_empty()) {
        (Some(_), false) => {
            return Err(format!(
                "{cmd}: give a DEVICE or --from-json FILE..., not both"
            ))
        }
        (None, true) => return Err(format!("{cmd}: missing <DEVICE> (or --from-json FILE...)")),
        _ => {}
    }
    Ok(rest)
}

/// `diagnose ...`.
pub fn parse_diagnose(args: &[String]) -> Result<Option<DiagnoseArgs>, String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(None);
    }
    let mut t = Target::default();
    let mut json = false;
    let rest = parse_target("diagnose", args, &mut t, &mut json)?;
    if let Some(f) = rest.first() {
        return Err(format!("diagnose: unknown option '{f}'"));
    }
    Ok(Some(DiagnoseArgs { target: t, json }))
}

/// `firmware ...`.
pub fn parse_firmware(args: &[String]) -> Result<Option<FirmwareCmd>, String> {
    let sub = args.first().map(String::as_str);
    if args.iter().any(|a| a == "-h" || a == "--help") || sub.is_none() {
        return if sub.is_none() {
            Err("firmware: missing subcommand (identify, hash-package or match)".into())
        } else {
            Ok(None)
        };
    }
    let rest = &args[1..];
    match sub {
        Some("identify") => {
            let mut t = Target::default();
            let mut json = false;
            let r = parse_target("firmware identify", rest, &mut t, &mut json)?;
            if let Some(f) = r.first() {
                return Err(format!("firmware identify: unknown option '{f}'"));
            }
            Ok(Some(FirmwareCmd::Identify(DiagnoseArgs {
                target: t,
                json,
            })))
        }
        Some("match") => {
            // --package and --sha256 first, the rest is a target.
            let mut packages = Vec::new();
            let mut hashes = Vec::new();
            let mut other = Vec::new();
            let mut it = rest.iter();
            while let Some(w) = it.next() {
                match w.as_str() {
                    "--package" => packages.push(PathBuf::from(
                        it.next().ok_or("firmware match: --package needs a FILE")?,
                    )),
                    "--sha256" => {
                        let h = it
                            .next()
                            .ok_or("firmware match: --sha256 needs a value")?
                            .to_ascii_lowercase();
                        if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return Err(format!(
                                "firmware match: --sha256 '{h}' is not 64 hex digits"
                            ));
                        }
                        hashes.push(h);
                    }
                    _ => other.push(w.clone()),
                }
            }
            let mut t = Target::default();
            let mut json = false;
            let r = parse_target("firmware match", &other, &mut t, &mut json)?;
            if let Some(f) = r.first() {
                return Err(format!("firmware match: unknown option '{f}'"));
            }
            Ok(Some(FirmwareCmd::Match(MatchArgs {
                target: t,
                packages,
                hashes,
                json,
            })))
        }
        Some("hash-package") => {
            let mut a = HashArgs {
                package: PathBuf::new(),
                json: false,
                extract: None,
                force: false,
                all: false,
                db_entry: false,
                min_size: None,
                max_depth: None,
                progress: ProgressMode::Text,
            };
            let mut package = None;
            let mut it = rest.iter();
            while let Some(w) = it.next() {
                let mut value = |f: &str| {
                    it.next()
                        .cloned()
                        .ok_or_else(|| format!("firmware hash-package: {f} needs a value"))
                };
                match w.as_str() {
                    "--json" => a.json = true,
                    "--force" => a.force = true,
                    "--all" => a.all = true,
                    "--db-entry" => a.db_entry = true,
                    "--extract" => a.extract = Some(PathBuf::from(value("--extract")?)),
                    "--min-size" => a.min_size = Some(crate::args::parse_u64("--min-size", &value("--min-size")?)?),
                    "--max-depth" => {
                        let v = value("--max-depth")?;
                        a.max_depth = Some(v.parse::<u32>().ok().filter(|d| *d <= 16).ok_or_else(|| {
                            format!("firmware hash-package: --max-depth '{v}' (expected 0-16)")
                        })?);
                    }
                    "--progress" => {
                        a.progress = match value("--progress")?.as_str() {
                            "text" => ProgressMode::Text,
                            "jsonl" => ProgressMode::Jsonl,
                            "none" => ProgressMode::None,
                            o => return Err(format!("firmware hash-package: --progress '{o}' (expected text, jsonl or none)")),
                        }
                    }
                    f if f.starts_with('-') && f.len() > 1 => {
                        return Err(format!("firmware hash-package: unknown option '{f}'"))
                    }
                    p => {
                        if package.replace(PathBuf::from(p)).is_some() {
                            return Err("firmware hash-package: only one FILE may be given".into());
                        }
                    }
                }
            }
            a.package = package.ok_or("firmware hash-package: missing <FILE>")?;
            if a.force && a.extract.is_none() {
                return Err("firmware hash-package: --force only applies to --extract".into());
            }
            Ok(Some(FirmwareCmd::HashPackage(a)))
        }
        Some(o) => Err(format!(
            "firmware: unknown subcommand '{o}' (expected identify, hash-package or match)"
        )),
        None => unreachable!(),
    }
}

/// `db ...`.
pub fn parse_db(args: &[String]) -> Result<Option<DbCmd>, String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(None);
    }
    let json = args.iter().any(|a| a == "--json");
    let mut kind = None;
    let mut pos = Vec::new();
    let mut it = args.iter().skip(1);
    while let Some(w) = it.next() {
        match w.as_str() {
            "--json" => {}
            "--kind" => kind = Some(it.next().ok_or("db list: --kind needs a value")?.clone()),
            f if f.starts_with('-') => return Err(format!("db: unknown option '{f}'")),
            p => pos.push(p.to_string()),
        }
    }
    match args.first().map(String::as_str) {
        Some("list") if pos.is_empty() => Ok(Some(DbCmd::List { kind, json })),
        Some("show") if pos.len() == 1 && kind.is_none() => Ok(Some(DbCmd::Show {
            id: pos.remove(0),
            json,
        })),
        Some("validate") if pos.len() <= 1 && kind.is_none() => Ok(Some(DbCmd::Validate {
            dir: pos.pop().map(PathBuf::from),
            json,
        })),
        Some(s @ ("list" | "show" | "validate")) => {
            Err(format!("db {s}: wrong arguments (see --help)"))
        }
        Some(o) => Err(format!(
            "db: unknown subcommand '{o}' (expected list, show or validate)"
        )),
        None => Err("db: missing subcommand (list, show or validate)".into()),
    }
}

// --------------------------------------------------------------- collection

fn envelope(command: &str, interface: Option<&str>, device: &str, result: Value) -> Value {
    let mut v = json!({
        "tool": TOOL, "version": VERSION, "command": command, "device": device, "result": result,
    });
    if let Some(i) = interface {
        v["interface"] = json!(i);
    }
    v
}

fn to_value<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// Runs identify + logs on a disk (IDENTIFY once) and returns the JSON
/// documents `identify --json` and `logs --json` would print.
pub fn collect_disk<T: Transport>(
    t: &mut T,
    kind: Kind,
    nsid: Option<u32>,
    device: &str,
) -> Result<Vec<(String, Value)>, String> {
    let iface = match kind {
        Kind::Ata => Interface::Ata,
        Kind::Nvme => Interface::Nvme,
        Kind::Optical => return collect_optical(t, device),
    };
    if iface == Interface::Scsi {
        return Err("diagnose does not read SCSI disks yet; use identify/logs --type scsi".into());
    }
    let fail = |e: collect::StepError| {
        format!(
            "{} failed: {}. The drive does not answer the identify command, so nothing can be \
             diagnosed from it. Possible reasons: a SCSI/SAS disk or a USB bridge without ATA \
             passthrough (SAT) (try --type, another bridge, or save `smartctl --json -x` \
             output and use --from-json), no root rights, a drive stuck busy, or a dead \
             controller",
            e.step, e.error
        )
    };
    let n = iface.name();
    Ok(match iface {
        Interface::Ata => {
            let id = collect::ata_identify(t).map_err(fail)?;
            let logs = collect::ata_logs_for(t, id.identify.clone());
            vec![
                (
                    "identify".into(),
                    envelope("identify", Some(n), device, to_value(&id)),
                ),
                (
                    "logs".into(),
                    envelope("logs", Some(n), device, to_value(&logs)),
                ),
            ]
        }
        Interface::Scsi => Vec::new(),
        Interface::Nvme => {
            let id = collect::nvme_identify(t, nsid).map_err(fail)?;
            let logs = collect::nvme_logs_for(t, id.controller.clone());
            vec![
                (
                    "identify".into(),
                    envelope("identify", Some(n), device, to_value(&id)),
                ),
                (
                    "logs".into(),
                    envelope("logs", Some(n), device, to_value(&logs)),
                ),
            ]
        }
    })
}

/// Runs `optical identify`'s queries and returns its JSON document.
pub fn collect_optical<T: Transport + ?Sized>(
    t: &mut T,
    device: &str,
) -> Result<Vec<(String, Value)>, String> {
    let mut r = crate::optical::probe::probe(t)?;
    r.usb_id = crate::optical::usb_id_of(Path::new(device));
    Ok(vec![(
        "optical identify".into(),
        envelope("optical identify", None, device, to_value(&r)),
    )])
}

/// Reads saved JSON documents.
pub fn read_documents(paths: &[PathBuf]) -> Result<Vec<(String, Value)>, String> {
    paths
        .iter()
        .map(|p| {
            let text = crate::files::read_regular_text("JSON input", p, MAX_JSON)?;
            let v: Value = serde_json::from_str(&text)
                .map_err(|e| format!("{}: not JSON: {e}", p.display()))?;
            Ok((p.display().to_string(), v))
        })
        .collect()
}

/// The facts of a target: saved JSON, or a live, read-only run.
pub fn target_facts(t: &Target) -> Result<(DriveFacts, String), String> {
    if !t.from_json.is_empty() {
        let docs = read_documents(&t.from_json)?;
        return Ok((
            facts::from_documents(&docs)?,
            DEVICE_PLACEHOLDER.to_string(),
        ));
    }
    let dev = t.device.as_ref().ok_or("no device")?;
    live_facts(dev, t.kind, t.timeout_s).map(|f| (f, dev.display().to_string()))
}

#[cfg(target_os = "linux")]
fn sysfs_info(dev: &Path) -> (Option<u8>, bool) {
    let real = std::fs::canonicalize(dev).unwrap_or_else(|_| dev.to_path_buf());
    let name = real
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    let class = if name.starts_with("sg") {
        "scsi_generic"
    } else {
        "block"
    };
    let base = PathBuf::from(format!("/sys/class/{class}/{name}"));
    let scsi_type = std::fs::read_to_string(base.join("device/type"))
        .ok()
        .and_then(|s| s.trim().parse::<u8>().ok());
    let usb = std::fs::canonicalize(&base).is_ok_and(|p| p.to_string_lossy().contains("/usb"));
    (scsi_type, usb)
}

#[cfg(target_os = "linux")]
fn live_facts(dev: &Path, kind: Option<Kind>, timeout_s: u32) -> Result<DriveFacts, String> {
    use drivesalvage_transport::linux::{DeviceKind, LinuxDevice};
    let (scsi_type, usb) = sysfs_info(dev);
    let kind = match kind {
        Some(k) => k,
        None => match (DeviceKind::from_path(dev), scsi_type) {
            (Some(DeviceKind::Mmc), _) | (_, Some(5)) => Kind::Optical,
            (Some(DeviceKind::Nvme), _) => Kind::Nvme,
            (Some(DeviceKind::AtaSat), _) => Kind::Ata,
            (Some(DeviceKind::Tape), _) | (None, _) => {
                return Err(format!(
                    "cannot tell what kind of device {} is; use --type ata|nvme|optical",
                    dev.display()
                ))
            }
        },
    };
    let name = dev.display().to_string();
    let docs = match kind {
        Kind::Optical => {
            let mut d = crate::optical::open_device(dev, timeout_s)?;
            collect_optical(&mut d, &name)?
        }
        Kind::Ata | Kind::Nvme => {
            let dk = if kind == Kind::Ata {
                DeviceKind::AtaSat
            } else {
                DeviceKind::Nvme
            };
            let mut d = LinuxDevice::open(dev, dk).map_err(|e| {
                let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
                    " (passthrough needs root: CAP_SYS_RAWIO / CAP_SYS_ADMIN)"
                } else {
                    ""
                };
                format!("cannot open {} read-only: {e}{hint}", dev.display())
            })?;
            let nsid = d.nvme_namespace_id();
            collect_disk(&mut d, kind, nsid, &name)?
        }
    };
    let mut f = facts::from_documents(&docs)?;
    f.inputs = vec![name];
    if kind != Kind::Optical {
        f.usb = Some(usb);
        if usb {
            f.usb_id = crate::optical::usb_id_of(dev);
        }
    }
    Ok(f)
}

#[cfg(not(target_os = "linux"))]
fn live_facts(dev: &Path, _: Option<Kind>, _: u32) -> Result<DriveFacts, String> {
    Err(format!(
        "{}: device access is only implemented on Linux; use --from-json",
        dev.display()
    ))
}

// ---------------------------------------------------------------- rendering

fn sev(s: Severity) -> &'static str {
    match s {
        Severity::Info => "info",
        Severity::Warning => "WARNING",
        Severity::Critical => "CRITICAL",
    }
}

fn human_bytes(b: u64) -> String {
    let units = ["bytes", "KB", "MB", "GB", "TB", "PB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1000.0 && u + 1 < units.len() {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} bytes")
    } else {
        format!("{v:.1} {} ({b} bytes)", units[u])
    }
}

fn indent(o: &mut String, prefix: &str, text: &str) {
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let _ = writeln!(o, "{prefix}{text}");
}

fn render_firmware(o: &mut String, r: &FirmwareReport) {
    line(
        o,
        "Firmware revision",
        format!("{:?} ({})", r.revision, r.revision_source),
    );
    if let Some(d) = &r.optical_firmware_date {
        line(o, "Firmware date", d);
    }
    if let Some(s) = &r.nvme_slots {
        if let Some(n) = s.slot_count {
            line(
                o,
                "Firmware slots",
                format!(
                    "{n}{}{}",
                    if s.slot1_read_only == Some(true) {
                        ", slot 1 read-only"
                    } else {
                        ""
                    },
                    if s.activation_without_reset == Some(true) {
                        ", activation without reset"
                    } else {
                        ""
                    }
                ),
            );
        }
        for sl in &s.slots {
            let mut tags = Vec::new();
            if s.active_slot == Some(sl.slot) {
                tags.push("active");
            }
            if s.next_reset_slot == Some(sl.slot) {
                tags.push("next reset");
            }
            let t = if tags.is_empty() {
                String::new()
            } else {
                format!(" ({})", tags.join(", "))
            };
            line(
                o,
                &format!("  Slot {}", sl.slot),
                format!("{}{t}", sl.revision),
            );
        }
    }
    if let Some(d) = r.ata_download_microcode {
        line(
            o,
            "DOWNLOAD MICROCODE",
            if d.supported {
                format!(
                    "supported{}{}{}",
                    if d.dma_supported { ", DMA" } else { "" },
                    if d.segmented_supported {
                        ", segmented"
                    } else {
                        ""
                    },
                    match (d.min_blocks, d.max_blocks) {
                        (Some(a), Some(b)) => format!(", {a}-{b} blocks per segment"),
                        _ => String::new(),
                    }
                )
            } else {
                "not supported".into()
            },
        );
    }
    for k in &r.known_images {
        line(
            o,
            "Known image",
            format!(
                "{} revision {} sha256 {}{}{}",
                k.id,
                k.revision,
                k.sha256,
                if k.running { " (running)" } else { "" },
                if k.in_other_slot {
                    " (in another slot)"
                } else {
                    ""
                }
            ),
        );
    }
    for n in &r.notes {
        indent(o, "  - ", n);
    }
}

/// Human-readable diagnosis.
pub fn render_diagnosis(device: &str, d: &Diagnosis) -> String {
    let f = &d.facts;
    let mut o = String::new();
    line(&mut o, "Device", format!("{device} ({})", f.class.name()));
    line(
        &mut o,
        "Drive",
        format!(
            "{}{}",
            if f.model.is_empty() {
                "(no model string)"
            } else {
                &f.model
            },
            if f.serial.is_empty() {
                String::new()
            } else {
                format!(", serial {}", f.serial)
            }
        ),
    );
    if let Some(c) = f.capacity_bytes {
        line(&mut o, "Capacity", human_bytes(c));
    }
    if let Some(h) = f.power_on_hours {
        line(&mut o, "Power-on hours", h);
    }
    if f.usb == Some(true) {
        match &d.usb_bridge {
            Some(b) => {
                line(&mut o, "Connection", format!("USB, through the {b}"));
                for n in &d.usb_bridge_notes {
                    indent(&mut o, "      ", n);
                }
            }
            None => line(
                &mut o,
                "Connection",
                match &f.usb_id {
                    Some(u) => format!("USB (through a bridge, USB {u}, not in the database)"),
                    None => "USB (through a bridge)".to_string(),
                },
            ),
        }
    }
    let verdict = match d.state {
        State::NoProblemFound => "NO PROBLEM FOUND",
        State::Degraded => "DEGRADED",
        State::Failing => "FAILING",
        State::FirmwareFailure => "FIRMWARE FAILURE",
        State::NoMedium => "NO DISC",
    };
    line(&mut o, "Verdict", verdict);
    indent(&mut o, "", &d.summary);
    if let Some(c) = &d.controller {
        line(
            &mut o,
            "Controller (guess)",
            format!("{} ({:?} confidence: {})", c.name, c.confidence, c.basis)
                .to_lowercase()
                .replacen(&c.name.to_lowercase(), &c.name, 1),
        );
    }
    if !d.identities.is_empty() {
        o.push_str("\nKnown failure identity:\n");
        for i in &d.identities {
            indent(
                &mut o,
                &format!("  [{}] ", sev(i.severity)),
                &format!("{} (matched on {})", i.meaning, i.matched_on),
            );
        }
    }
    if !d.findings.is_empty() {
        o.push_str("\nFindings:\n");
        let mut fs: Vec<_> = d.findings.iter().collect();
        fs.sort_by_key(|x| std::cmp::Reverse(x.severity));
        for x in fs {
            indent(&mut o, &format!("  [{}] ", sev(x.severity)), &x.title);
            indent(&mut o, "      ", &x.detail);
        }
    }
    let fm: Vec<_> = d
        .failure_modes
        .iter()
        .filter(|m| m.applies != Applies::Fixed)
        .collect();
    if !fm.is_empty() {
        o.push_str("\nKnown issues of this model (database):\n");
        for m in fm {
            let how = match m.applies {
                Applies::Affected => "this firmware is affected",
                _ => "check the firmware revision",
            };
            indent(
                &mut o,
                &format!("  [{}] ", sev(m.severity)),
                &format!("{} ({how})", m.title),
            );
            indent(&mut o, "      ", &m.explanation);
        }
    }
    if let Some(op) = &d.optical {
        o.push('\n');
        if let Some(n) = &op.drive {
            line(&mut o, "Database entry", n);
        }
        if let Some(m) = &op.matched_by {
            line(&mut o, "Matched", m);
        }
        if op.c2_unreliable {
            line(
                &mut o,
                "C2 pointers",
                "unreliable on this drive: it can return wrong audio without C2 errors; \
                 verify audio rips with AccurateRip or a second drive",
            );
        }
        if let Some(b) = &op.usb_bridge {
            line(&mut o, "USB bridge", b);
            for n in &op.usb_bridge_notes {
                indent(&mut o, "      ", n);
            }
        }
        if let Some(c) = &op.chipset {
            line(&mut o, "Chipset", c);
        }
        if let Some(off) = op.read_offset {
            line(
                &mut o,
                "Read offset",
                format!("{off:+} samples (AccurateRip)"),
            );
        }
        for q in &op.quirks {
            line(&mut o, "Quirk", q);
        }
        for s in &op.special_firmware {
            if s.candidate_hardware || s.status != drivesalvage_diag::special::Status::Unknown {
                line(&mut o, &s.name, crate::optical::special::status_word(s));
                indent(&mut o, "      ", &s.reason);
            }
        }
    }
    o.push('\n');
    render_firmware(&mut o, &d.firmware);
    o.push_str("\nWhat can be recovered:\n");
    for r in &d.recoverable {
        indent(&mut o, "  - ", r);
    }
    o.push_str("\nNext steps:\n");
    for (k, s) in d.next_steps.iter().enumerate() {
        indent(&mut o, &format!("  {}. ", k + 1), &s.text);
        if let Some(c) = &s.command {
            let _ = writeln!(o, "     $ {c}");
        }
    }
    if !d.do_not.is_empty() {
        o.push_str("\nDo not:\n");
        for x in &d.do_not {
            indent(&mut o, "  - ", x);
        }
    }
    if !f.missing.is_empty() {
        o.push_str("\nNot available:\n");
        for m in &f.missing {
            indent(&mut o, "  - ", m);
        }
    }
    if !d.db_entries_used.is_empty() {
        o.push('\n');
        line(
            &mut o,
            "Sources",
            format!(
                "{} citation(s) from the community database{}; `--json` lists them",
                d.db_entries_used.len(),
                if d.uses_seed_data {
                    " (seed data from public sources, not yet verified on real drives)"
                } else {
                    ""
                }
            ),
        );
    }
    o
}

// ------------------------------------------------------------------ running

#[derive(Serialize)]
struct Out<'a, T: Serialize> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    device: &'a str,
    inputs: &'a [String],
    result: &'a T,
}

fn out_json<T: Serialize>(
    command: &'static str,
    device: &str,
    inputs: &[String],
    result: &T,
) -> String {
    to_json(&Out {
        tool: TOOL,
        version: VERSION,
        command,
        device,
        inputs,
        result,
    })
}

/// Exit status of a diagnosis: 0 when nothing points to a fault (or no
/// disc), 1 for degraded, failing and firmware failure.
fn diagnosis_code(d: &Diagnosis) -> u8 {
    u8::from(matches!(
        d.state,
        State::Degraded | State::Failing | State::FirmwareFailure
    ))
}

/// `diagnose` on facts already collected.
pub fn diagnose_facts(f: &DriveFacts, device: &str, json: bool) -> Done {
    let d = engine::diagnose(f, Db::builtin(), device);
    let out = if json {
        out_json("diagnose", device, &f.inputs, &d)
    } else {
        render_diagnosis(device, &d)
    };
    Done {
        out,
        err: String::new(),
        code: diagnosis_code(&d),
    }
}

/// `diagnose` on a transport (tests, the virtual drive, the app).
pub fn diagnose_disk_with<T: Transport>(
    t: &mut T,
    kind: Kind,
    nsid: Option<u32>,
    device: &str,
    json: bool,
) -> Done {
    match collect_disk(t, kind, nsid, device).and_then(|d| facts::from_documents(&d)) {
        Ok(mut f) => {
            f.inputs = vec![device.to_string()];
            diagnose_facts(&f, device, json)
        }
        Err(e) => Done::fail(e),
    }
}

/// `diagnose` of an optical drive on a transport.
pub fn diagnose_optical_with<T: Transport + ?Sized>(t: &mut T, device: &str, json: bool) -> Done {
    match collect_optical(t, device).and_then(|d| facts::from_documents(&d)) {
        Ok(mut f) => {
            f.inputs = vec![device.to_string()];
            diagnose_facts(&f, device, json)
        }
        Err(e) => Done::fail(e),
    }
}

/// `diagnose` with parsed arguments.
pub fn diagnose(a: &DiagnoseArgs) -> Done {
    match target_facts(&a.target) {
        Ok((f, dev)) => diagnose_facts(&f, &dev, a.json),
        Err(e) => Done::fail(e),
    }
}

/// `diagnose ...`: parse and run.
pub fn run_diagnose(args: &[String]) -> Done {
    match parse_diagnose(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some(a)) => diagnose(&a),
        Err(e) => usage(e),
    }
}

/// `firmware identify`.
pub fn firmware_identify(a: &DiagnoseArgs) -> Done {
    let (f, dev) = match target_facts(&a.target) {
        Ok(x) => x,
        Err(e) => return Done::fail(e),
    };
    let r = firmware::identify(&f, Db::builtin());
    let out = if a.json {
        #[derive(Serialize)]
        struct R<'a> {
            firmware: &'a FirmwareReport,
            facts: &'a DriveFacts,
        }
        out_json(
            "firmware identify",
            &dev,
            &f.inputs,
            &R {
                firmware: &r,
                facts: &f,
            },
        )
    } else {
        let mut o = String::new();
        line(&mut o, "Device", format!("{dev} ({})", f.class.name()));
        line(&mut o, "Drive", &f.model);
        render_firmware(&mut o, &r);
        o
    };
    Done::ok(out)
}

fn carve_options(a: &HashArgs) -> Options {
    let mut o = Options::default();
    if let Some(m) = a.min_size {
        o.min_size = m;
    }
    if let Some(d) = a.max_depth {
        o.max_depth = d;
    }
    o
}

/// Carves one package with progress and Ctrl-C handling.
fn carve_package(
    path: &Path,
    opts: Options,
    progress: ProgressMode,
    live: &mut dyn std::io::Write,
) -> Result<CarveReport, String> {
    let data = crate::files::read_regular("update package", path, MAX_PACKAGE)?;
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    // Live progress, at most four JSON lines or one text line a second.
    let mut last: Option<std::time::Instant> = None;
    let mut on_progress = |p: &Progress| {
        let every = match progress {
            ProgressMode::Jsonl => std::time::Duration::from_millis(250),
            ProgressMode::Text => std::time::Duration::from_secs(1),
            ProgressMode::None => return,
        };
        if last.is_some_and(|t| t.elapsed() < every) {
            return;
        }
        last = Some(std::time::Instant::now());
        let _ = if progress == ProgressMode::Jsonl {
            writeln!(
                live,
                "{}",
                json!({"type": "progress", "path": p.path, "nodes": p.nodes, "unpacked_bytes": p.unpacked_bytes})
            )
        } else {
            writeln!(
                live,
                "hash-package: {} members, {} bytes unpacked: {}",
                p.nodes, p.unpacked_bytes, p.path
            )
        };
        let _ = live.flush();
    };
    #[cfg(target_os = "linux")]
    let stop = {
        let _ = drivesalvage_transport::linux::catch_sigint();
        || drivesalvage_transport::linux::sigint_received()
    };
    #[cfg(not(target_os = "linux"))]
    let stop = || false;
    Ok(carve::carve(&name, &data, opts, &mut on_progress, &stop))
}

fn sanitize(name: &str) -> String {
    let base = name.rsplit(['!', '/', '\\']).next().unwrap_or(name);
    let s: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-@".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    if s.is_empty() || s.starts_with('.') {
        format!("x{s}")
    } else {
        s
    }
}

/// Writes the candidates into `dir`.
fn extract(
    r: &CarveReport,
    data_of: &dyn Fn(&str) -> Option<Vec<u8>>,
    dir: &Path,
    force: bool,
) -> Result<Vec<String>, String> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if !force => {
            return Err(format!(
                "refusing to use {}: it already exists{} (pass --force to write into it)",
                dir.display(),
                if m.is_dir() {
                    ""
                } else {
                    " and is not a directory"
                }
            ))
        }
        Ok(m) if !m.is_dir() => return Err(format!("{} is not a directory", dir.display())),
        Ok(_) => {}
        Err(_) => {
            std::fs::create_dir(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?
        }
    }
    let mut written = Vec::new();
    for (k, n) in r.candidates().enumerate() {
        let Some(bytes) = data_of(&n.path) else {
            continue;
        };
        let p = dir.join(format!("{:03}-{}", k + 1, sanitize(&n.path)));
        if force && p.is_file() {
            std::fs::remove_file(&p).map_err(|e| format!("cannot replace {}: {e}", p.display()))?;
        }
        crate::files::write_new("carved image", &p, &bytes)?;
        written.push(p.display().to_string());
    }
    Ok(written)
}

/// The bytes of every candidate, by path (the report keeps hashes only; the
/// walk is deterministic, so a second run yields the same paths).
fn node_bytes(
    package: &[u8],
    name: &str,
    opts: Options,
) -> std::collections::HashMap<String, Vec<u8>> {
    carve::candidate_bytes(name, package, opts)
}

fn db_entry_yaml(r: &CarveReport) -> String {
    let mut o = String::from(
        "# Firmware hash entries for db/firmware/<vendor>.yaml. Edit every FILL-IN\n\
         # (db validate refuses them), keep only real firmware images, and cite the\n\
         # vendor page the package came from. Hashes only: never commit the image.\nschema: 1\nfirmware:\n",
    );
    for (k, n) in r.candidates().enumerate() {
        let _ = write!(
            o,
            "  - id: FILL-IN-{k}\n    vendor: FILL-IN\n    models: [\"FILL-IN\"]\n    revision: \"FILL-IN\"\n    sha256: \"{}\"\n    size: {}\n    package: {:?}\n    package_sha256: \"{}\"\n    carve_path: {:?}\n    seed: false\n    confidence: medium\n    sources:\n      - url: https://FILL-IN\n        title: \"FILL-IN: the vendor's download page\"\n        kind: vendor\n        accessed: FILL-IN\n",
            n.sha256, n.size, r.package, r.sha256, n.path
        );
    }
    o
}

/// `firmware hash-package`: progress goes to standard output for
/// `--progress jsonl` (JSON Lines, ending with the `"type": "result"` line),
/// otherwise to standard error.
pub fn hash_package(a: &HashArgs) -> Done {
    if a.progress == ProgressMode::Jsonl {
        hash_package_with(a, &mut std::io::stdout())
    } else {
        hash_package_with(a, &mut std::io::stderr())
    }
}

/// `firmware hash-package` with progress written to `live`.
pub fn hash_package_with(a: &HashArgs, live: &mut dyn std::io::Write) -> Done {
    let opts = carve_options(a);
    let mut out = String::new();
    let r = match carve_package(&a.package, opts, a.progress, live) {
        Ok(r) => r,
        Err(e) => return Done::fail(e),
    };
    let mut extracted = Vec::new();
    if let Some(dir) = &a.extract {
        let data = match crate::files::read_regular("update package", &a.package, MAX_PACKAGE) {
            Ok(d) => d,
            Err(e) => return Done::fail(e),
        };
        let all = node_bytes(&data, &r.package, opts);
        match extract(&r, &|p| all.get(p).cloned(), dir, a.force) {
            Ok(w) => extracted = w,
            Err(e) => return Done::fail(e),
        }
    }
    if a.db_entry {
        out.push_str(&db_entry_yaml(&r));
    } else if a.json || a.progress == ProgressMode::Jsonl {
        #[derive(Serialize)]
        struct R<'a> {
            #[serde(flatten)]
            report: &'a CarveReport,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            extracted: Vec<String>,
        }
        let line = out_json(
            "firmware hash-package",
            "",
            &[a.package.display().to_string()],
            &R {
                report: &r,
                extracted,
            },
        );
        if a.progress == ProgressMode::Jsonl {
            // One line, like `image --progress jsonl`.
            let mut v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            v["type"] = "result".into();
            let _ = writeln!(out, "{v}");
        } else {
            out.push_str(&line);
        }
    } else {
        line(
            &mut out,
            "Package",
            format!("{} ({})", r.package, human_bytes(r.size)),
        );
        line(&mut out, "SHA-256", &r.sha256);
        line(&mut out, "Members", format!("{} visited", r.nodes.len()));
        let cands: Vec<_> = r.candidates().collect();
        let _ = writeln!(out, "\nCandidate firmware images ({}):", cands.len());
        for n in &cands {
            let _ = writeln!(out, "  {}  {:>10}  {}", n.sha256, n.size, n.path);
            indent(&mut out, "      ", &n.reasons.join("; "));
        }
        if a.all {
            let _ = writeln!(out, "\nOther members:");
            for n in r.nodes.iter().filter(|n| !n.candidate) {
                let _ = writeln!(
                    out,
                    "  {}  {:>10}  {}  ({})",
                    n.sha256,
                    n.size,
                    n.path,
                    n.reasons.join("; ")
                );
            }
        }
        for p in &extracted {
            line(&mut out, "Extracted", p);
        }
        for w in &r.warnings {
            line(&mut out, "Warning", w);
        }
        if r.stopped {
            line(&mut out, "Stopped", "interrupted; the list is incomplete");
        }
        out.push_str("\nOnly hashes go into the database: `--db-entry` prints entries to edit (docs/DB.md).\n");
    }
    Done {
        out,
        err: String::new(),
        code: u8::from(r.stopped),
    }
}

/// `firmware match`.
pub fn firmware_match(a: &MatchArgs) -> Done {
    let (f, dev) = match target_facts(&a.target) {
        Ok(x) => x,
        Err(e) => return Done::fail(e),
    };
    let mut cands: Vec<Candidate> = a
        .hashes
        .iter()
        .map(|h| Candidate {
            sha256: h.clone(),
            size: None,
            origin: "--sha256".into(),
        })
        .collect();
    for p in &a.packages {
        match carve_package(
            p,
            Options::default(),
            ProgressMode::None,
            &mut std::io::sink(),
        ) {
            Ok(r) => cands.extend(r.candidates().map(|n| Candidate {
                sha256: n.sha256.clone(),
                size: Some(n.size),
                origin: n.path.clone(),
            })),
            Err(e) => return Done::fail(e),
        }
    }
    let m: MatchReport = firmware::match_candidates(&f, Db::builtin(), &cands);
    let out = if a.json {
        out_json("firmware match", &dev, &f.inputs, &m)
    } else {
        let mut o = String::new();
        line(&mut o, "Device", format!("{dev} ({})", f.class.name()));
        line(&mut o, "Drive", &f.model);
        render_firmware(&mut o, &m.firmware);
        if !m.candidates.is_empty() {
            o.push_str("\nCandidates:\n");
            for c in &m.candidates {
                let v = match c.verdict {
                    Verdict::RunningImage => "RUNNING",
                    Verdict::OtherRevision => "other revision",
                    Verdict::OtherModel => "OTHER MODEL",
                    Verdict::Unknown => "unknown",
                };
                let _ = writeln!(
                    o,
                    "  {}  {v:<14}  {}",
                    c.candidate.sha256, c.candidate.origin
                );
                indent(&mut o, "      ", &c.explanation);
            }
        }
        line(&mut o, "Conclusion", &m.conclusion);
        o
    };
    Done::ok(out)
}

/// `firmware ...`: parse and run.
pub fn run_firmware(args: &[String]) -> Done {
    match parse_firmware(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some(FirmwareCmd::Identify(a))) => firmware_identify(&a),
        Ok(Some(FirmwareCmd::HashPackage(a))) => hash_package(&a),
        Ok(Some(FirmwareCmd::Match(a))) => firmware_match(&a),
        Err(e) => usage(e),
    }
}

fn render_db_errors(errors: &[DbError]) -> String {
    errors.iter().map(|e| format!("  {e}\n")).collect()
}

/// `db ...`: parse and run.
pub fn run_db(args: &[String]) -> Done {
    let cmd = match parse_db(args) {
        Ok(None) => return Done::ok(crate::args::HELP.to_string()),
        Ok(Some(c)) => c,
        Err(e) => return usage(e),
    };
    let db = Db::builtin();
    match cmd {
        DbCmd::List { kind, json } => {
            let entries: Vec<_> = db
                .entries()
                .into_iter()
                .filter(|e| kind.as_deref().is_none_or(|k| e.kind == k))
                .collect();
            if json {
                return Done::ok(out_json("db list", "", &[], &entries));
            }
            let mut o = String::new();
            for e in &entries {
                let label: String = e.label.split_whitespace().collect::<Vec<_>>().join(" ");
                let label: String = label.chars().take(70).collect();
                let _ = writeln!(
                    o,
                    "{:<17} {:<28} {}{}",
                    e.kind,
                    e.id,
                    label,
                    if e.seed { " [seed]" } else { "" }
                );
            }
            let _ = writeln!(
                o,
                "\n{} entries in {} files (compiled in; db/ in the source tree)",
                entries.len(),
                db.files.len()
            );
            Done::ok(o)
        }
        DbCmd::Show { id, json } => {
            // The typed entry, so YAML keeps the schema's field order.
            fn find<T: Serialize>(
                kind: &'static str,
                list: &[T],
                id_of: fn(&T) -> &str,
                id: &str,
            ) -> Option<(&'static str, Value, String)> {
                let e = list.iter().find(|e| id_of(e) == id)?;
                Some((
                    kind,
                    to_value(e),
                    serde_yaml::to_string(e).unwrap_or_default(),
                ))
            }
            let hit = find("controllers", &db.controllers, |e| &e.id, &id)
                .or_else(|| find("identities", &db.identities, |e| &e.id, &id))
                .or_else(|| find("failure_modes", &db.failure_modes, |e| &e.id, &id))
                .or_else(|| find("firmware", &db.firmware, |e| &e.id, &id))
                .or_else(|| find("optical_chipsets", &db.optical_chipsets, |e| &e.id, &id))
                .or_else(|| find("optical_drives", &db.optical_drives, |e| &e.id, &id))
                .or_else(|| find("special_firmware", &db.special_firmware, |e| &e.id, &id))
                .or_else(|| find("usb_bridges", &db.usb_bridges, |e| &e.id, &id));
            match hit {
                None => Done::fail(format!("no database entry '{id}' (see db list)")),
                Some((kind, e, _)) if json => Done::ok(out_json(
                    "db show",
                    "",
                    &[],
                    &json!({"kind": kind, "file": db.origin(&id), "entry": e}),
                )),
                Some((kind, _, y)) => Done::ok(format!(
                    "# {kind} from db/{}\n{y}",
                    db.origin(&id).unwrap_or("?")
                )),
            }
        }
        DbCmd::Validate { dir, json } => {
            let (db2, mut errors, from) = match &dir {
                Some(d) => match Db::from_dir(d) {
                    Ok((db, e)) => (db, e, d.display().to_string()),
                    Err(e) => return Done::fail(e),
                },
                None => {
                    let (db, e) = Db::from_sources(Db::builtin_files().iter().copied());
                    (db, e, "the compiled-in database".to_string())
                }
            };
            errors.extend(db2.validate());
            let n = db2.len();
            let out = if json {
                out_json(
                    "db validate",
                    &from,
                    &db2.files,
                    &json!({"entries": n, "files": db2.files.len(), "errors": errors}),
                )
            } else if errors.is_empty() {
                format!(
                    "{from}: {n} entries in {} files, all valid\n",
                    db2.files.len()
                )
            } else {
                format!(
                    "{from}: {} problem(s):\n{}",
                    errors.len(),
                    render_db_errors(&errors)
                )
            };
            Done {
                out,
                err: String::new(),
                code: u8::from(!errors.is_empty()),
            }
        }
    }
}

#[cfg(test)]
mod tests;
