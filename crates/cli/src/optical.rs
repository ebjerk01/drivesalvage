// SPDX-License-Identifier: GPL-3.0-or-later
//! `optical identify`, `optical read` and `optical merge`: read-only recovery of
//! CDs, DVDs and BDs through MMC commands.
//!
//! # Design
//!
//! - **identify** ([`probe`]) sends INQUIRY first and stops unless the device is
//!   an MMC device (type 05h), then GET CONFIGURATION, MODE SENSE pages 2Ah and
//!   01h, TEST UNIT READY and, with a medium, READ CAPACITY, READ DISC
//!   INFORMATION, READ TOC formats 0/1 (and 2 on CD) and READ TRACK INFORMATION.
//!   It reads no sector.
//! - **read** ([`reader`]) runs identify, picks the read method, and appends every
//!   read attempt (data, C2 pointers, or failure with sense) to a
//!   `drivesalvage-merge` sample store: raw 2352-byte READ CD sectors with C2 on
//!   CD (`--mode raw`), drive-corrected 2048-byte READ (10)/(12) sectors on
//!   anything (`--mode cooked`). Pass 1 reads forward in chunks and jumps over
//!   failed ones (ddrescue-style skipping, `--no-skip` for single sectors at
//!   once); later passes fill the skipped gaps from both edges and re-read
//!   what the merge engine has not recovered, one sector at a time,
//!   optionally in reverse. Re-running appends
//!   new passes (resume). Ctrl-C stops between commands and syncs the store; a
//!   second Ctrl-C kills at once (the store still survives: a torn last record is
//!   dropped on the next open).
//! - **merge** runs the merge engine over the store ([`CdCheck`] for 2352-byte
//!   sectors, [`CookedCheck`] for 2048-byte ones) and writes the image, a GNU
//!   ddrescue mapfile and, optionally, a JSONL report; with `--user-data`, a
//!   2048-byte-per-sector image of the Mode 1 / Mode 2 Form 1 user data, which
//!   `drivesalvage disc files` reads. Outputs are never overwritten.
//!
//! # Safety
//!
//! Every command goes through the MMC allow-list of `drivesalvage-transport`
//! (reads only by default; no eject, lock or write commands; no CSS/AACS
//! handling: encrypted sectors are read as they come, or fail). The device is
//! opened `O_RDONLY | O_NONBLOCK`, which keeps the kernel's cdrom driver from
//! closing the tray or locking the door on open.
//!
//! Opt-in only, with `--allow-drive-state`: the read speed (`--read-speed`,
//! `--retry-speed`) and the page 01h Read Retry Count (`--drive-retries`; or
//! `--sweep-drive-retries` for the sweep and fill reads only) for the run, through the allow-listed drive-state commands (SET CD SPEED, SET
//! STREAMING, MODE SELECT (10) with SP = 0) and restored afterwards on every
//! path ([`drivestate`]). Implemented and tested against the virtual drive; not
//! yet run on a real drive.
//!
//! # Limits
//!
//! - Drives differ in C2 pointer layout: bit order and an offset between the flags
//!   and the data bytes. `--c2-order msb|lsb` and `--c2-shift N` set them (default
//!   MMC: MSB first, no shift); the method recorded in the store carries them, so
//!   samples from different settings stay distinguishable. A calibration command
//!   is future work.
//! - Without `--allow-drive-state` the read speed is whatever the drive chooses
//!   and its read retry count stays as found; identify reports page 01h so the
//!   retry count is visible.
//! - Cooked reads trust the drive's ECC. A drive with page 01h RC (read
//!   continuous) set may return fabricated data, so cooked reads are refused then.
//! - Raw DVD sectors (2064 bytes with ID and EDC) need vendor commands: they are
//!   read only from drives identified as OmniDrive, with `--omnidrive`
//!   ([`omni`]). Sub-channel is not stored yet (the allow-list permits it).
//! - Sectors a drive refuses with ILLEGAL REQUEST (Form 2 sectors in a cooked
//!   read, the gap between sessions) are *wrong mode*, not damage: never
//!   retried, reported apart, and in a cooked CD read taken from READ CD instead
//!   (`--no-raw-fallback` turns that off). See [`reader`].
//! - Audio sectors have no EDC: the checker cannot verify them. They count as
//!   *agreed* (recovered, not retried) once `--agree N` reads without C2
//!   errors (default 2, the "test and copy" rule) are identical and no clean
//!   read differs; until then they are voted (BestGuess) and retried every
//!   pass. `--agree 0` turns the rule off.
//!
//! # Real-drive checks (2026-12-19)
//!
//! ASUS BW-16D1HT (firmware 3.10), damaged DVD-R (UDF, 1 754 672 sectors), run as
//! an unprivileged user in the `cdrom` group (no root, no capabilities):
//!
//! - `identify` on `/dev/sr0` and `/dev/sg1` agreed with `sg_inq`,
//!   `sg_get_config` (current profile DVD-ROM 0010h; CD Read C2=1 CD-Text=1
//!   DAP=0; DVD Read Dual-R=1; Real-Time Streaming SCS=1 MP2A=1),
//!   `sg_readcap` (last LBA 1 754 671, 2048-byte blocks) and `sg_modes -p 1`
//!   (read retry count 32, RC=0). The drive's firmware-date feature (010Ch)
//!   holds "2119" in its century/year fields; it is shown as reported.
//! - `read --mode cooked --range 337600..337720 --passes 3`: 40 + 15 + 15
//!   commands, 7 min 9 s. Every failed read ended in HARDWARE ERROR 4h/3Eh/02h
//!   (timeout on logical unit) after about 9 s; nothing was ever returned for
//!   LBAs 337652..=337666. `merge`: 105 sectors recovered, each byte-identical
//!   to the ddrescue image of the same disc, and exactly 337652..=337666 marked
//!   bad, as in ddrescue's mapfile.
//! - `read --mode raw` on the DVD was refused before any READ CD was sent; a
//!   READ CD sent by hand (`sg_raw`) gets ILLEGAL REQUEST 24h/00h from this drive.
//! - Ctrl-C (SIGINT) during a cooked read of LBA 0..20000 stopped after the
//!   command in flight (exit 130, store synced); the next run resumed as pass 2
//!   and the merged image equalled the first 20 000 sectors of the ddrescue
//!   image byte for byte.
//!
//! Provenance: original code over `drivesalvage-transport` (MMC-6 commands),
//! `drivesalvage-core::mmc` (MMC-6 / SPC-4 parsers), `drivesalvage-merge` and
//! `drivesalvage-cdsector` (ECMA-130). No other tool's code was consulted.

pub(crate) mod drivestate;
pub mod omni;
pub mod probe;
pub(crate) mod reader;
pub mod recover;
pub mod special;

#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod recover_tests;
#[cfg(test)]
pub(crate) mod sim;
#[cfg(test)]
mod stall_tests;
#[cfg(test)]
mod tests;

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use drivesalvage_cdsector::{user_data, BitOrder, SECTOR_SIZE};
use drivesalvage_core::mmc::{disc_status_name, MediaFamily};
use drivesalvage_image::{Block, BlockStatus, CurrentStatus, Mapfile, Phase};
use drivesalvage_merge::{
    mapfile_status, merge_range, CdCheck, CookedCheck, ImageSink, MergeConfig, MergeRun, MergeSink,
    Merger, NoCheck, ReadSample, ReportSink, RunOptions, SampleStore, SectorCheck, SectorResult,
};
use drivesalvage_transport::mmc::C2Field;
use drivesalvage_transport::Transport;

use crate::files::{check_new_output, regular_input, write_new};
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

pub use drivestate::{DriveStateArgs, DriveStateReport, SpeedArg};
pub use probe::{DriveReport, ReadMethod};
pub use reader::{
    merge_config, Event, MapObserver, Mode, NoMap, PassReport, ReadReport, ReaderConfig,
    RetryStrategy, SectorMark, SpeedUsed, WRONG_MODE_SENSE,
};

/// Default passes of `optical read`.
pub const DEFAULT_PASSES: u32 = 3;
/// Default sectors per forward read: two DVD ECC blocks. Measured 2026-12-19 on
/// an ASUS BW-16D1HT with a DVD-R (60 000 sectors, cooked): 16 took 58.4 s,
/// 32 and 64 both 44.4 s, the same as a plain `dd` of the range, so 32 is
/// drive-bound while keeping the slow-down after a failed chunk small. Capped by
/// the kernel's transfer limit.
pub const DEFAULT_CHUNK: u32 = 32;
/// Transfer size used when the kernel does not report a limit.
pub const FALLBACK_TRANSFER: usize = 32 * 1024;
/// Default command timeout in seconds.
pub const DEFAULT_TIMEOUT_S: u32 = 30;

/// `--mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeArg {
    Auto,
    Raw,
    Cooked,
}

/// `optical identify`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentifyArgs {
    pub device: PathBuf,
    pub json: bool,
    pub timeout_s: u32,
}

/// `optical read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadArgs {
    pub device: PathBuf,
    /// The sample store; with `--project`, the project directory (for display).
    pub store: PathBuf,
    /// `--project DIR`: read into a `.dsr` recovery project instead of a bare store.
    pub project: Option<PathBuf>,
    pub mode: ModeArg,
    pub range: Option<Range<i64>>,
    pub passes: u32,
    pub reverse_retries: bool,
    pub chunk: Option<u32>,
    pub no_c2: bool,
    pub c2_block: bool,
    pub c2_order: BitOrder,
    pub c2_shift: isize,
    pub read12: bool,
    pub max_samples: Option<u32>,
    pub timeout_s: u32,
    pub json: bool,
    /// Opt-in drive-state changes (`--allow-drive-state` and its options).
    pub drive_state: DriveStateArgs,
    /// Wrong-mode handling, retry strategy, OmniDrive and progress options.
    pub strategy: ReadStrategy,
}

/// The read options added with the recovery engine upgrade.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadStrategy {
    /// `--no-raw-fallback`: cooked CD reads do not re-read refused sectors raw.
    pub no_raw_fallback: bool,
    /// `--fua-retries`, `--vary-retries`, `--retry-budget N`.
    pub retry: RetryStrategy,
    /// `--omnidrive`: READ DISC RAW on a drive identified as OmniDrive.
    pub omnidrive: bool,
    /// `--progress text|jsonl|none`.
    pub progress: crate::args::ProgressMode,
    /// Read only these LBA ranges (set by `optical recover`, no option).
    pub only: Option<Vec<Range<i64>>>,
    /// `--agree N`: identical reads without C2 errors that confirm an audio
    /// sector (default [`drivesalvage_merge::DEFAULT_AGREE_READS`], 0 off).
    pub agree: Option<u32>,
    /// `--no-skip`: a failed chunk is read sector by sector at once (no
    /// ddrescue-style skipping and gap filling).
    pub no_skip: bool,
    /// `--skip-max N`: the largest jump while skipping, in sectors.
    pub skip_max: Option<u32>,
    /// `--gap-time S`: most seconds per untried gap per pass.
    pub gap_time: Option<u64>,
    /// `--stall-grace S`: seconds past a command's timeout before the drive
    /// counts as not answering ([`crate::stall`]).
    pub stall_grace: Option<u64>,
}

/// `--agree N`: 0 (off) to 100 identical clean reads.
pub fn parse_agree(v: &str) -> Result<u32, String> {
    v.parse()
        .ok()
        .filter(|n| *n <= 100)
        .ok_or_else(|| format!("--agree must be 0 (off) to 100 reads, not '{v}'"))
}

/// `optical merge`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeArgs {
    pub store: PathBuf,
    pub out: PathBuf,
    pub map: PathBuf,
    pub report: Option<PathBuf>,
    pub user_data: bool,
    pub range: Option<Range<i64>>,
    pub no_address_check: bool,
    /// `--agree N` (see [`ReadStrategy::agree`]).
    pub agree: Option<u32>,
    pub json: bool,
}

/// A parsed `optical` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpticalCmd {
    Identify(IdentifyArgs),
    Read(ReadArgs),
    Merge(MergeArgs),
    Recover(recover::RecoverArgs),
}

/// `A..B` (end exclusive) or `A..=B` (end inclusive); `A` may be negative.
pub fn parse_range(s: &str) -> Result<Range<i64>, String> {
    let bad = || format!("--range: '{s}' is not FIRST..END or FIRST..=LAST");
    let (a, b, inclusive) = match s.split_once("..=") {
        Some((a, b)) => (a, b, true),
        None => {
            let (a, b) = s.split_once("..").ok_or_else(bad)?;
            (a, b, false)
        }
    };
    let a: i64 = a.trim().parse().map_err(|_| bad())?;
    let b: i64 = b.trim().parse().map_err(|_| bad())?;
    let end = if inclusive {
        b.checked_add(1).ok_or_else(bad)?
    } else {
        b
    };
    if end <= a {
        return Err(format!("--range: '{s}' is empty"));
    }
    Ok(a..end)
}

fn parse_num<T: std::str::FromStr>(flag: &str, v: &str) -> Result<T, String> {
    v.parse()
        .map_err(|_| format!("{flag}: '{v}' is not a valid number"))
}

/// Parses the words after `optical`. `Ok(None)` means help.
pub fn parse(args: &[String]) -> Result<Option<OpticalCmd>, String> {
    let mut it = args.iter().map(String::as_str);
    let sub = match it.next() {
        Some(s @ ("identify" | "read" | "merge")) => s,
        Some("recover") => return Ok(recover::parse(&args[1..])?.map(OpticalCmd::Recover)),
        Some("-h" | "--help") => return Ok(None),
        Some(s) => {
            return Err(format!(
                "optical: unknown subcommand '{s}' (expected identify, read, merge or recover)"
            ))
        }
        None => {
            return Err("optical: missing subcommand (identify, read, merge or recover)".into())
        }
    };
    let cmd = format!("optical {sub}");
    let mut pos: Vec<&str> = Vec::new();
    let mut json = false;
    let mut timeout_s = DEFAULT_TIMEOUT_S;
    let (mut store, mut out, mut map, mut report) = (None, None, None, None);
    let mut project: Option<PathBuf> = None;
    let mut mode = ModeArg::Auto;
    let mut range = None;
    let mut passes = DEFAULT_PASSES;
    let (mut reverse, mut no_c2, mut c2_block, mut read12) = (false, false, false, false);
    let (mut user_data, mut no_addr) = (false, false);
    let mut chunk = None;
    let mut c2_order = BitOrder::MsbFirst;
    let mut c2_shift: isize = 0;
    let mut max_samples = None;
    let mut drive_state = DriveStateArgs::default();
    let mut strategy = ReadStrategy::default();
    let mut only_positional = false;
    while let Some(w) = it.next() {
        if only_positional || !w.starts_with('-') || w == "-" {
            pos.push(w);
            continue;
        }
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v)),
            _ => (w, None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match inline {
                Some(v) => Ok(v.to_string()),
                None => it
                    .next()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{name} needs a value")),
            }
        };
        let switch = |name: &str| -> Result<bool, String> {
            match inline {
                Some(_) => Err(format!("{name} takes no value")),
                None => Ok(true),
            }
        };
        let read = sub == "read";
        let merge = sub == "merge";
        match flag {
            "--" => only_positional = true,
            "-h" | "--help" => return Ok(None),
            "--json" => json = switch("--json")?,
            "--timeout" if !merge => {
                timeout_s = parse_num("--timeout", &value("--timeout")?)?;
                if !(1..=3600).contains(&timeout_s) {
                    return Err("--timeout must be 1 to 3600 seconds".into());
                }
            }
            "--store" if read || merge => store = Some(PathBuf::from(value("--store")?)),
            "--project" if read => project = Some(PathBuf::from(value("--project")?)),
            "--range" if read || merge => range = Some(parse_range(&value("--range")?)?),
            "--mode" if read => {
                mode = match value("--mode")?.as_str() {
                    "auto" => ModeArg::Auto,
                    "raw" => ModeArg::Raw,
                    "cooked" => ModeArg::Cooked,
                    o => {
                        return Err(format!(
                            "unknown --mode '{o}' (expected raw, cooked or auto)"
                        ))
                    }
                }
            }
            "--passes" if read => {
                passes = parse_num("--passes", &value("--passes")?)?;
                if !(1..=1000).contains(&passes) {
                    return Err("--passes must be 1 to 1000".into());
                }
            }
            "--reverse-retries" if read => reverse = switch("--reverse-retries")?,
            "--chunk" if read => {
                let n: u32 = parse_num("--chunk", &value("--chunk")?)?;
                if !(1..=4096).contains(&n) {
                    return Err("--chunk must be 1 to 4096 sectors".into());
                }
                chunk = Some(n);
            }
            "--no-c2" if read => no_c2 = switch("--no-c2")?,
            "--c2-block" if read => c2_block = switch("--c2-block")?,
            "--c2-order" if read => {
                c2_order = match value("--c2-order")?.as_str() {
                    "msb" => BitOrder::MsbFirst,
                    "lsb" => BitOrder::LsbFirst,
                    o => return Err(format!("unknown --c2-order '{o}' (expected msb or lsb)")),
                }
            }
            "--c2-shift" if read => {
                c2_shift = parse_num("--c2-shift", &value("--c2-shift")?)?;
                if c2_shift.unsigned_abs() > 2352 {
                    return Err("--c2-shift must be within -2352..=2352".into());
                }
            }
            "--read12" if read => read12 = switch("--read12")?,
            "--max-samples" if read => {
                let n: u32 = parse_num("--max-samples", &value("--max-samples")?)?;
                if n == 0 {
                    return Err("--max-samples must be at least 1".into());
                }
                max_samples = Some(n);
            }
            "--allow-drive-state" if read => drive_state.allow = switch("--allow-drive-state")?,
            "--read-speed" if read => {
                drive_state.read_speed =
                    Some(SpeedArg::parse("--read-speed", &value("--read-speed")?)?)
            }
            "--retry-speed" if read => {
                drive_state.retry_speed =
                    Some(SpeedArg::parse("--retry-speed", &value("--retry-speed")?)?)
            }
            "--drive-retries" if read => {
                let n: u32 = parse_num("--drive-retries", &value("--drive-retries")?)?;
                drive_state.drive_retries =
                    Some(u8::try_from(n).map_err(|_| "--drive-retries must be 0 to 255")?);
            }
            "--sweep-drive-retries" if read => {
                let n: u32 = parse_num("--sweep-drive-retries", &value("--sweep-drive-retries")?)?;
                drive_state.sweep_retries =
                    Some(u8::try_from(n).map_err(|_| "--sweep-drive-retries must be 0 to 255")?);
            }
            "--no-raw-fallback" if read => strategy.no_raw_fallback = switch("--no-raw-fallback")?,
            "--fua-retries" if read => strategy.retry.fua = switch("--fua-retries")?,
            "--vary-retries" if read => strategy.retry.vary = switch("--vary-retries")?,
            "--retry-budget" if read => {
                let n: u32 = parse_num("--retry-budget", &value("--retry-budget")?)?;
                if !(1..=1_000_000).contains(&n) {
                    return Err("--retry-budget must be 1 to 1000000 reads per bad range".into());
                }
                strategy.retry.budget = Some(n);
            }
            "--omnidrive" if read => strategy.omnidrive = switch("--omnidrive")?,
            "--agree" if read || merge => strategy.agree = Some(parse_agree(&value("--agree")?)?),
            "--no-skip" if read => strategy.no_skip = switch("--no-skip")?,
            "--skip-max" if read => {
                let n: u32 = parse_num("--skip-max", &value("--skip-max")?)?;
                if !(1..=10_000_000).contains(&n) {
                    return Err("--skip-max must be 1 to 10000000 sectors".into());
                }
                strategy.skip_max = Some(n);
            }
            "--gap-time" if read => {
                let n: u64 = parse_num("--gap-time", &value("--gap-time")?)?;
                if !(1..=86_400).contains(&n) {
                    return Err("--gap-time must be 1 to 86400 seconds".into());
                }
                strategy.gap_time = Some(n);
            }
            "--stall-grace" if read => {
                strategy.stall_grace =
                    Some(crate::stall::parse_grace_option(&value("--stall-grace")?)?)
            }
            "--progress" if read => {
                strategy.progress = match value("--progress")?.as_str() {
                    "text" => crate::args::ProgressMode::Text,
                    "jsonl" => crate::args::ProgressMode::Jsonl,
                    "none" => crate::args::ProgressMode::None,
                    o => {
                        return Err(format!(
                            "unknown --progress '{o}' (expected text, jsonl or none)"
                        ))
                    }
                }
            }
            "-o" | "--output" if merge => out = Some(PathBuf::from(value("-o")?)),
            "--map" if merge => map = Some(PathBuf::from(value("--map")?)),
            "--report" if merge => report = Some(PathBuf::from(value("--report")?)),
            "--user-data" if merge => user_data = switch("--user-data")?,
            "--no-address-check" if merge => no_addr = switch("--no-address-check")?,
            f => return Err(format!("{cmd}: unknown option '{f}'")),
        }
    }
    if sub == "merge" {
        if let Some(p) = pos.first() {
            return Err(format!("{cmd}: unexpected argument '{p}'"));
        }
        return Ok(Some(OpticalCmd::Merge(MergeArgs {
            store: store.ok_or("optical merge: missing --store <FILE>")?,
            out: out.ok_or("optical merge: missing -o <IMAGE>")?,
            map: map.ok_or("optical merge: missing --map <MAPFILE>")?,
            report,
            user_data,
            range,
            no_address_check: no_addr,
            agree: strategy.agree,
            json,
        })));
    }
    let device = match pos.as_slice() {
        [d] => PathBuf::from(d),
        [] => return Err(format!("{cmd}: missing <DEVICE>")),
        _ => return Err(format!("{cmd}: only one <DEVICE> may be given")),
    };
    if sub == "identify" {
        return Ok(Some(OpticalCmd::Identify(IdentifyArgs {
            device,
            json,
            timeout_s,
        })));
    }
    if no_c2 && c2_block {
        return Err("--no-c2 and --c2-block exclude each other".into());
    }
    drive_state.check()?;
    if strategy.omnidrive && mode == ModeArg::Cooked {
        return Err("--omnidrive reads raw sectors; it excludes --mode cooked".into());
    }
    if strategy.omnidrive && read12 {
        return Err("--omnidrive excludes --read12".into());
    }
    let store = match (store, &project) {
        (Some(_), Some(_)) => return Err("--store and --project exclude each other".into()),
        (Some(s), None) => s,
        (None, Some(p)) => p.clone(),
        (None, None) => {
            return Err("optical read: missing --store <FILE> or --project <DIR.dsr>".into())
        }
    };
    Ok(Some(OpticalCmd::Read(ReadArgs {
        device,
        store,
        project,
        mode,
        range,
        passes,
        reverse_retries: reverse,
        chunk,
        no_c2,
        c2_block,
        c2_order,
        c2_shift,
        read12,
        max_samples,
        timeout_s,
        json,
        drive_state,
        strategy,
    })))
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{}", msg.into(), crate::args::HELP),
        code: 2,
    }
}

/// `optical ...`: parse and run.
pub fn run(args: &[String]) -> Done {
    // `--release-desktop` (read): ask udisks and gvfs to let go of the drive.
    let (args, release) = crate::desktop::take_flag(args);
    let args = &args[..];
    if release && args.first().map(String::as_str) != Some("read") {
        return usage("--release-desktop applies to optical read");
    }
    match parse(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some(OpticalCmd::Identify(a))) => identify_device(&a),
        Ok(Some(OpticalCmd::Read(a))) => {
            crate::desktop::check_devices(std::slice::from_ref(&a.device), release);
            read_device(&a)
        }
        Ok(Some(OpticalCmd::Merge(a))) => merge(&a),
        Ok(Some(OpticalCmd::Recover(a))) => recover::recover_devices(&a),
        Err(e) => usage(e),
    }
}

// ------------------------------------------------------------------ identify

#[derive(Serialize)]
struct IdentifyOut<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    device: String,
    result: &'a DriveReport,
    /// Database knowledge and special-firmware status (diag).
    firmware_status: special::FirmwareStatus,
}

fn yes(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

/// Human-readable identify report.
/// An LBA as minutes:seconds:frames of absolute time (`79:59:70`).
fn msf_text(lba: i64) -> String {
    let a = (lba + 150).max(0);
    format!("{:02}:{:02}:{:02}", a / 4500, (a / 75) % 60, a % 75)
}

pub fn render_identify(device: &Path, r: &DriveReport) -> String {
    let mut o = String::new();
    let i = &r.inquiry;
    line(&mut o, "Device", device.display());
    line(&mut o, "Drive", format!("{} {}", i.vendor, i.product));
    line(&mut o, "Firmware", &i.revision);
    if let Some(s) = &r.serial {
        line(&mut o, "Serial", s);
    }
    if let Some(v) = &i.vendor_specific {
        line(&mut o, "Vendor data", v);
    }
    if let Some(c) = &r.configuration {
        if let Some(d) = &c.firmware_date {
            line(&mut o, "Firmware date", d);
        }
        let profiles: Vec<&str> = c.profiles.iter().map(|p| p.name).collect();
        line(&mut o, "Profiles", profiles.join(", "));
        line(
            &mut o,
            "Current profile",
            format!("{} ({:04x}h)", c.current_profile_name, c.current_profile),
        );
        if let Some(cd) = c.cd_read {
            line(
                &mut o,
                "CD Read",
                format!(
                    "C2 pointers {}, CD-Text {}, DAP {}",
                    yes(cd.c2_flags),
                    yes(cd.cd_text),
                    yes(cd.dap)
                ),
            );
        }
        if let Some(d) = c.dvd_read {
            line(
                &mut o,
                "DVD Read",
                format!("DVD-R DL {}, DVD-RW DL {}", yes(d.dual_r), yes(d.dual_rw)),
            );
        }
        if c.bd_read.is_some() {
            line(&mut o, "BD Read", "yes");
        }
        if let Some(s) = c.real_time_streaming {
            line(
                &mut o,
                "Real-Time Streaming",
                format!(
                    "SET CD SPEED {}, page 2Ah speeds {}",
                    yes(s.set_cd_speed),
                    yes(s.mode_page_2a)
                ),
            );
        }
    }
    if let Some(p) = &r.capabilities_page {
        line(
            &mut o,
            "Page 2Ah",
            format!(
                "C2 pointers {}, CD-DA accurate {}, R-W {}, buffer {} KiB",
                yes(p.c2_pointers),
                yes(p.cdda_accurate),
                yes(p.rw_supported),
                p.buffer_kib
            ),
        );
    }
    if let Some(p) = &r.error_recovery {
        line(
            &mut o,
            "Page 01h",
            format!(
                "read retry count {}, TB {}, RC {}, PER {}, DCR {}",
                p.read_retry_count,
                yes(p.tb),
                yes(p.rc),
                yes(p.per),
                yes(p.dcr)
            ),
        );
    }
    let s = &r.summary;
    line(
        &mut o,
        "Raw read (READ CD)",
        format!(
            "{}; C2 pointers {}",
            yes(s.raw_cd_read),
            match s.c2_pointers {
                Some(b) => yes(b),
                None => "unknown",
            }
        ),
    );
    if !s.protection_features.is_empty() {
        line(
            &mut o,
            "Protection features",
            format!(
                "{} (reported only; drivesalvage does not decrypt)",
                s.protection_features.join(", ")
            ),
        );
    }
    if !r.ready {
        let why = r.not_ready.as_ref().map_or("not ready".to_string(), |n| {
            format!(
                "not ready (sense {:x}h/{:02x}h/{:02x}h{})",
                n.key,
                n.asc,
                n.ascq,
                n.description.map(|d| format!(": {d}")).unwrap_or_default()
            )
        });
        line(&mut o, "Medium", why);
    } else {
        let media = match s.media {
            MediaFamily::Cd => "CD",
            MediaFamily::Dvd => "DVD",
            MediaFamily::Bd => "BD",
            MediaFamily::HdDvd => "HD DVD",
            MediaFamily::None => "none",
            MediaFamily::Other => "other",
        };
        line(&mut o, "Medium", media);
        if let Some(c) = r
            .capacity
            .filter(|_| !r.disc.is_some_and(|d| d.disc_status == 0))
        {
            line(
                &mut o,
                "Capacity",
                format!(
                    "{} blocks of {} bytes (last LBA {})",
                    c.blocks(),
                    c.block_len,
                    c.last_lba
                ),
            );
        }
        if let Some(d) = r.disc {
            let (closed, open) = drivesalvage_burn::probe::session_counts(
                d.disc_status,
                d.last_session_state,
                d.sessions,
            );
            line(
                &mut o,
                "Disc",
                format!(
                    "{}, {closed} session{}{}{}{}",
                    match d.disc_status {
                        0 => "blank",
                        1 => "appendable",
                        _ => disc_status_name(d.disc_status),
                    },
                    if closed == 1 { "" } else { "s" },
                    if open && d.disc_status == 1 {
                        ", next session open"
                    } else {
                        ""
                    },
                    if d.disc_status != 0 {
                        format!(
                            ", tracks {}..{} in the last session",
                            d.first_track_last_session, d.last_track_last_session
                        )
                    } else {
                        String::new()
                    },
                    if d.erasable { ", erasable" } else { "" }
                ),
            );
            if let Some(lo) = d.last_possible_leadout.filter(|_| d.disc_status != 2) {
                line(
                    &mut o,
                    "Recordable",
                    format!(
                        "last possible lead-out at LBA {lo} ({lo} blocks, {})",
                        msf_text(lo)
                    ),
                );
            }
        }
        if let Some(a) = &r.atip {
            line(
                &mut o,
                "ATIP",
                format!(
                    "{}, lead-in {} ({}), lead-out {} ({} blocks), dye: {}",
                    if a.rewritable { "CD-RW" } else { "CD-R" },
                    a.code(),
                    a.manufacturer.unwrap_or("maker not in the list"),
                    msf_text(a.leadout_start_lba),
                    a.leadout_start_lba,
                    a.dye
                ),
            );
        }
        if let Some(t) = &r.toc {
            for (k, tr) in t.tracks.iter().enumerate() {
                let (start, end) = t
                    .track_range_in(k, &r.raw_toc_sessions, &r.tracks)
                    .unwrap_or((tr.start_lba, tr.start_lba));
                line(
                    &mut o,
                    &format!("Track {}", tr.number),
                    format!(
                        "LBA {start}..{end} ({} sectors), {}{}",
                        end - start,
                        if tr.control.data { "data" } else { "audio" },
                        r.tracks
                            .iter()
                            .find(|ti| ti.track == u16::from(tr.number))
                            .map(|ti| format!(
                                ", session {}, data mode {}",
                                ti.session, ti.data_mode
                            ))
                            .unwrap_or_default()
                    ),
                );
            }
            if let Some(l) = t.lead_out_lba {
                line(&mut o, "Lead-out", format!("LBA {l}"));
            }
        }
        for s in &r.raw_toc_sessions {
            line(
                &mut o,
                &format!("Session {}", s.number),
                format!(
                    "tracks {}..{}, lead-out LBA {}",
                    s.first_track.map_or("?".into(), |v| v.to_string()),
                    s.last_track.map_or("?".into(), |v| v.to_string()),
                    s.lead_out_lba.map_or("?".into(), |v| v.to_string())
                ),
            );
        }
        line(
            &mut o,
            "Read method (auto)",
            match s.auto_read_method {
                ReadMethod::Raw => "raw READ CD, 2352-byte sectors",
                ReadMethod::Cooked => "cooked READ (10), 2048-byte sectors",
                ReadMethod::None => "none",
            },
        );
    }
    for e in &r.errors {
        line(&mut o, "Failed step", format!("{}: {}", e.step, e.error));
    }
    o
}

/// The USB `vvvv:pppp` of the bridge or enclosure in front of the device
/// node `dev` (`/dev/sr0`, `/dev/sg1`), from sysfs; `None` when the device
/// is not on USB or the node is not a real device.
pub fn usb_id_of(dev: &Path) -> Option<String> {
    let name = crate::scsidisk::node_name(dev)?;
    crate::scsidisk::transport_path(Path::new("/sys"), &name)?
        .usb
        .map(|u| u.id.to_ascii_lowercase())
        .filter(|u| u.len() == 9)
}

/// `optical identify` on any transport.
pub fn identify_with<T: Transport + ?Sized>(dev: &mut T, a: &IdentifyArgs) -> Done {
    match probe::probe(dev) {
        Ok(mut r) => {
            r.usb_id = usb_id_of(&a.device);
            let out = if a.json {
                to_json(&IdentifyOut {
                    tool: TOOL,
                    version: VERSION,
                    command: "optical identify",
                    device: a.device.display().to_string(),
                    result: &r,
                    firmware_status: special::firmware_status(&r),
                })
            } else {
                let mut o = render_identify(&a.device, &r);
                special::render_status(&mut o, &special::firmware_status(&r));
                o
            };
            Done {
                out,
                err: String::new(),
                code: u8::from(!r.errors.is_empty()),
            }
        }
        Err(e) => Done::fail(e),
    }
}

#[cfg(target_os = "linux")]
pub fn open_device(
    path: &Path,
    timeout_s: u32,
) -> Result<drivesalvage_transport::linux::LinuxDevice, String> {
    use drivesalvage_transport::linux::{DeviceKind, LinuxDevice};
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let name = real
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if name.starts_with("sd") || name.starts_with("nvme") {
        return Err(format!(
            "{} is a disk node, not an optical drive (use /dev/srN or its /dev/sgN)",
            path.display()
        ));
    }
    let mut d = LinuxDevice::open(path, DeviceKind::Mmc).map_err(|e| {
        let hint = if e.kind() == io::ErrorKind::PermissionDenied {
            " (needs read access: the cdrom group, or root)"
        } else {
            ""
        };
        format!("cannot open {} read-only: {e}{hint}", path.display())
    })?;
    d.set_timeout_ms(timeout_s.saturating_mul(1000));
    Ok(d)
}

#[cfg(target_os = "linux")]
fn identify_device(a: &IdentifyArgs) -> Done {
    match open_device(&a.device, a.timeout_s) {
        Ok(mut d) => identify_with(&mut d, a),
        Err(e) => Done::fail(e),
    }
}

#[cfg(not(target_os = "linux"))]
fn identify_device(a: &IdentifyArgs) -> Done {
    Done::fail(format!(
        "{}: device access is only implemented on Linux",
        a.device.display()
    ))
}

// ---------------------------------------------------------------------- read

/// Chooses the read method, range and chunk size for `a` from the drive report.
/// `max_transfer` is the kernel's limit in bytes, if known. Returns the
/// configuration and warnings.
pub fn plan_read(
    r: &DriveReport,
    a: &ReadArgs,
    max_transfer: Option<usize>,
) -> Result<(ReaderConfig, Vec<String>), String> {
    let mut warnings = Vec::new();
    if !r.ready {
        let why = r.not_ready.as_ref().map_or(String::new(), |n| {
            format!(
                " (sense {:x}h/{:02x}h/{:02x}h{})",
                n.key,
                n.asc,
                n.ascq,
                n.description.map(|d| format!(": {d}")).unwrap_or_default()
            )
        });
        return Err(format!("no readable medium in the drive{why}"));
    }
    let s = &r.summary;
    let profile = r.configuration.as_ref().map_or("unknown".to_string(), |c| {
        format!("{} ({:04x}h)", c.current_profile_name, c.current_profile)
    });
    let omni = if a.strategy.omnidrive {
        omni::check(r)?;
        Some(omni::request(
            s.media,
            !a.no_c2 && s.c2_pointers != Some(false),
        )?)
    } else {
        None
    };
    let mode = match a.mode {
        _ if omni.is_some() => Mode::OmniRaw,
        ModeArg::Auto => match s.auto_read_method {
            ReadMethod::Raw => Mode::Raw,
            ReadMethod::Cooked => Mode::Cooked,
            ReadMethod::None => return Err("no readable medium in the drive".into()),
        },
        ModeArg::Raw => {
            if s.media != MediaFamily::Cd {
                return Err(format!(
                    "raw reads use READ CD, which MMC-6 6.19 defines for CD media only; the \
                     current profile is {profile}. Use --mode cooked."
                ));
            }
            if !s.raw_cd_read {
                warnings.push("the drive does not report the CD Read feature".into());
            }
            Mode::Raw
        }
        ModeArg::Cooked => Mode::Cooked,
    };
    if mode == Mode::Cooked && s.read_continuous {
        return Err(
            "the drive's error recovery page (01h) has RC (read continuous) set: it may return \
             unrecovered or fabricated data without an error, so cooked reads cannot be \
             trusted. drivesalvage does not change mode pages."
                .into(),
        );
    }
    if mode == Mode::Cooked && r.error_recovery.is_none() {
        warnings
            .push("could not read error recovery page 01h; RC (read continuous) unknown".into());
    }
    let c2 = match mode {
        Mode::Cooked | Mode::OmniRaw => C2Field::None,
        Mode::Raw if a.no_c2 => C2Field::None,
        Mode::Raw if s.c2_pointers == Some(true) => {
            if a.c2_block {
                C2Field::FlagsAndBlockError
            } else {
                C2Field::Flags
            }
        }
        Mode::Raw => {
            warnings
                .push("the drive does not report C2 pointer support; reading without C2".into());
            C2Field::None
        }
    };
    let blocks = r.blocks();
    let range = match (&a.range, blocks) {
        (Some(rg), _) => rg.clone(),
        (None, Some(b)) => 0..b as i64,
        (None, None) => {
            return Err("cannot tell the disc size (READ CAPACITY failed); give --range".into())
        }
    };
    if let Some(b) = blocks {
        if range.end > b as i64 {
            warnings.push(format!("the range ends past the last LBA {}", b - 1));
        }
    }
    if mode != Mode::Raw && range.start < 0 {
        return Err("cooked and OmniDrive reads cannot address negative LBAs".into());
    }
    let retry = a.strategy.retry;
    if retry.fua {
        if mode == Mode::Raw {
            return Err(
                "--fua-retries: READ CD has no FUA bit (MMC-6 6.19); use --mode cooked, or \
                 --omnidrive on an OmniDrive drive"
                    .into(),
            );
        }
        let profile = r.configuration.as_ref().map(|c| c.current_profile);
        let rom = matches!(profile, Some(0x08 | 0x10 | 0x40));
        let finalized = r.disc.as_ref().is_some_and(|d| d.disc_status == 2);
        if !rom && !finalized {
            return Err(
                "--fua-retries is sent only to ROM media and finalized discs (docs/SAFETY.md); \
                 this disc is neither"
                    .into(),
            );
        }
    }
    let raw_fallback = mode == Mode::Cooked
        && s.media == MediaFamily::Cd
        && s.raw_cd_read
        && !a.strategy.no_raw_fallback;
    let wire = match mode {
        Mode::Raw => SECTOR_SIZE + c2.len(),
        Mode::Cooked if raw_fallback => SECTOR_SIZE,
        Mode::Cooked => 2048,
        Mode::OmniRaw => omni.map_or(SECTOR_SIZE, |o| o.wire_len()),
    };
    let limit = max_transfer.unwrap_or(FALLBACK_TRANSFER).max(wire);
    let max_chunk = u32::try_from(limit / wire).unwrap_or(u32::MAX).max(1);
    let want = a.chunk.unwrap_or(DEFAULT_CHUNK);
    let chunk = want.min(max_chunk);
    if chunk < want && a.chunk.is_some() {
        warnings.push(format!(
            "--chunk {want} exceeds the {limit}-byte transfer limit; using {chunk}"
        ));
    }
    let mut cfg = ReaderConfig::new(mode, range, r.drive_id());
    cfg.passes = a.passes;
    cfg.reverse_retries = a.reverse_retries;
    cfg.chunk = chunk;
    cfg.c2 = c2;
    cfg.c2_order = a.c2_order;
    cfg.c2_shift = a.c2_shift;
    cfg.read12 = a.read12;
    cfg.max_samples = a.max_samples;
    cfg.raw_fallback = raw_fallback;
    cfg.retry = retry;
    cfg.omni = omni;
    cfg.only = a.strategy.only.clone();
    cfg.agree = a
        .strategy
        .agree
        .unwrap_or(drivesalvage_merge::DEFAULT_AGREE_READS);
    cfg.skip = !a.strategy.no_skip;
    cfg.skip_max = a.strategy.skip_max;
    cfg.gap_time = a.strategy.gap_time.map(std::time::Duration::from_secs);
    Ok((cfg, warnings))
}

#[derive(Serialize)]
struct ReadOut<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    device: String,
    store: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    warnings: &'a [String],
    result: &'a ReadReport,
}

fn open_store(path: &Path, sector_size: usize) -> Result<(SampleStore, String), String> {
    if std::fs::symlink_metadata(path).is_ok() {
        regular_input("store", path)?;
    }
    let (s, rep) = SampleStore::open_or_create(path, sector_size)
        .map_err(|e| format!("cannot open store {}: {e}", path.display()))?;
    let mut note = format!("{} samples", s.len());
    if rep.truncated {
        let _ = write!(
            note,
            ", a torn last record ({} bytes) was dropped",
            rep.torn_tail_bytes
        );
    }
    if !rep.skipped.is_empty() {
        let _ = write!(note, ", {} damaged areas skipped", rep.skipped.len());
    }
    Ok((s, note))
}

/// Renders progress events on standard error, at most every two seconds for
/// plain progress.
pub fn stderr_events() -> impl FnMut(Event) {
    let mut last: Option<Instant> = None;
    move |e| match e {
        Event::PassStart {
            pass,
            forward,
            retries,
        } => eprintln!("pass {pass}: {forward} sectors forward, {retries} single-sector retries"),
        Event::Progress {
            pass,
            lba,
            done,
            total,
            failed,
        } => {
            if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) || done == total {
                last = Some(Instant::now());
                eprintln!("pass {pass}: {done}/{total} sectors, at LBA {lba}, {failed} failed");
            }
        }
        Event::Failed { pass, lba, sense } => match sense {
            Some((k, a, q)) => eprintln!(
                "pass {pass}: LBA {lba} failed: sense {k:x}h/{a:02x}h/{q:02x}h{}",
                drivesalvage_transport::mmc::asc_description(a, q)
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default()
            ),
            None => eprintln!("pass {pass}: LBA {lba} failed (transport error)"),
        },
        Event::PassEnd(p) => eprintln!(
            "pass {}: done, {} commands, {} data, {} failed{}, {} recovered in range",
            p.pass,
            p.commands,
            p.data_samples,
            p.failed_samples - p.wrong_mode_samples,
            if p.wrong_mode_samples > 0 {
                format!(" (+{} wrong read mode)", p.wrong_mode_samples)
            } else {
                String::new()
            },
            p.recovered_after
        ),
    }
}

/// Writes progress events as JSON lines (`--progress jsonl`, docs/PROGRESS.md).
pub fn jsonl_events<W: Write>(mut out: W) -> impl FnMut(Event) {
    move |e| {
        let _ = writeln!(out, "{}", event_json(e));
        let _ = out.flush();
    }
}

/// One progress event as a JSON line object (docs/PROGRESS.md).
pub fn event_json(e: Event) -> serde_json::Value {
    {
        match e {
            Event::PassStart {
                pass,
                forward,
                retries,
            } => serde_json::json!({"type": "pass_start", "pass": pass,
                "forward": forward, "retries": retries}),
            Event::Progress {
                pass,
                lba,
                done,
                total,
                failed,
            } => serde_json::json!({"type": "progress", "pass": pass, "lba": lba,
                "done": done, "total": total, "failed": failed}),
            Event::Failed { pass, lba, sense } => serde_json::json!({"type": "failed",
                "pass": pass, "lba": lba, "sense": sense.map(|(k, a, q)| [k, a, q])}),
            Event::PassEnd(p) => serde_json::json!({"type": "pass_end", "pass_report": p}),
        }
    }
}

/// `optical read` on any transport.
///
/// With drive-state options, the original drive settings are saved and the
/// requested ones applied ([`drivestate::Session`]); they are restored on every
/// path: after the read (finished, failed or stopped), on an early return, and
/// on a panic (which is then resumed).
pub fn read_with<T: Transport + ?Sized>(
    dev: &mut T,
    a: &ReadArgs,
    max_transfer: Option<usize>,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
) -> Done {
    read_with_map(dev, a, max_transfer, stop, events, &mut NoMap)
}

/// [`read_with`] with a live sector map ([`MapObserver`], e.g.
/// [`crate::mapfeed::MapFeed`]).
pub fn read_with_map<T: Transport + ?Sized>(
    dev: &mut T,
    a: &ReadArgs,
    max_transfer: Option<usize>,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
    map: &mut dyn MapObserver,
) -> Done {
    if let Err(e) = a.drive_state.check() {
        return Done::fail(e);
    }
    let r = match probe::probe(dev) {
        Ok(r) => r,
        Err(e) => return Done::fail(e),
    };
    let (cfg, warnings) = match plan_read(&r, a, max_transfer) {
        Ok(x) => x,
        Err(e) => return Done::fail(e),
    };
    let mut session = match drivestate::Session::begin(dev, &a.drive_state, &r, cfg.range.end) {
        Ok(s) => s,
        Err(e) => return Done::fail(e),
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        read_planned(
            dev,
            a,
            &r,
            cfg,
            &warnings,
            stop,
            events,
            session.as_mut(),
            map,
        )
    }));
    // Restore whatever the paths above did not (early returns, panics); a
    // no-op when the read already restored and reported it.
    let late = session.as_mut().is_some_and(|s| s.restore(dev));
    match result {
        Ok(mut d) => {
            if let (true, Some(s)) = (late, &session) {
                let ds = s.report();
                let summary = s.restore_summary();
                let summary = summary.trim_start_matches("; ");
                if !summary.is_empty() {
                    if !d.err.is_empty() {
                        d.err.push('\n');
                    }
                    d.err.push_str(summary);
                }
                if !ds.restored && d.code == 0 {
                    d.code = 1;
                }
            }
            d
        }
        Err(panic) => {
            if let (true, Some(s)) = (late, &session) {
                let summary = s.restore_summary();
                if !summary.is_empty() {
                    eprintln!("drivesalvage: after an internal error{summary}");
                }
            }
            std::panic::resume_unwind(panic)
        }
    }
}

/// The read after planning: into a bare store or a project.
#[allow(clippy::too_many_arguments)]
fn read_planned<T: Transport + ?Sized>(
    dev: &mut T,
    a: &ReadArgs,
    r: &DriveReport,
    cfg: ReaderConfig,
    warnings: &[String],
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
    session: Option<&mut drivestate::Session>,
    map: &mut dyn MapObserver,
) -> Done {
    if let Some(dir) = &a.project {
        return crate::dsr::optical_read_project(
            dev, a, dir, r, cfg, warnings, stop, events, session, map,
        );
    }
    let (mut store, store_note) = match open_store(&a.store, cfg.sector_size()) {
        Ok(x) => x,
        Err(e) => return Done::fail(e),
    };
    let report = match run_reader(dev, &mut store, &cfg, stop, events, session, map) {
        Ok(rep) => rep,
        Err(e) => return Done::fail(e),
    };
    read_done(a, &report, warnings, &store_note)
}

/// Runs the reader, with the drive-state session as its phase hook, then
/// restores the drive settings and puts the outcome into the report. A reader
/// error carries the restore outcome too.
pub(crate) fn run_reader<T: Transport + ?Sized>(
    dev: &mut T,
    store: &mut SampleStore,
    cfg: &ReaderConfig,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
    session: Option<&mut drivestate::Session>,
    map: &mut dyn MapObserver,
) -> Result<ReadReport, String> {
    let Some(s) = session else {
        return reader::read_observed(dev, store, cfg, stop, events, &mut reader::NoHook, map).map(
            |mut rep| {
                rep.stalls = crate::stall::entries(dev);
                rep
            },
        );
    };
    let result = reader::read_observed(dev, store, cfg, stop, events, s, map);
    s.restore(dev);
    match result {
        Ok(mut rep) => {
            rep.drive_state = Some(s.report().clone());
            rep.stalls = crate::stall::entries(dev);
            Ok(rep)
        }
        Err(e) => Err(format!("{e}{}", s.restore_summary())),
    }
}

/// The output of `optical read` for a finished (or stopped) run.
pub(crate) fn read_done(
    a: &ReadArgs,
    report: &ReadReport,
    warnings: &[String],
    store_note: &str,
) -> Done {
    let mut code = if report.stopped.is_some() {
        1
    } else if report.interrupted {
        130
    } else {
        0
    };
    let restore_failed = report.drive_state.as_ref().is_some_and(|d| !d.restored);
    if restore_failed && code == 0 {
        code = 1;
    }
    let hung = report.stalls.iter().any(|s| s.abandoned());
    if hung {
        code = crate::stall::EXIT_STALLED;
    }
    let ro = ReadOut {
        tool: TOOL,
        version: VERSION,
        command: "optical read",
        device: a.device.display().to_string(),
        store: a.store.display().to_string(),
        project: a.project.as_ref().map(|p| p.display().to_string()),
        warnings,
        result: report,
    };
    let out = if a.strategy.progress == crate::args::ProgressMode::Jsonl {
        let mut v = serde_json::to_value(&ro).unwrap_or_default();
        v["type"] = "result".into();
        v.to_string()
    } else if a.json {
        to_json(&ro)
    } else {
        render_read(a, report, warnings, store_note)
    };
    let what = if a.project.is_some() {
        "project"
    } else {
        "store"
    };
    let mut err = match (&report.stopped, report.interrupted) {
        (Some(e), _) => format!("stopped: {e}; the {what} is synced, re-run to resume"),
        (None, true) => format!("interrupted; the {what} is synced, re-run to resume"),
        _ => String::new(),
    };
    if hung {
        err.push_str(&format!("\nstopped: {}", crate::stall::advice()));
    }
    if let Some(d) = report.drive_state.as_ref().filter(|d| !d.restored) {
        if !err.is_empty() {
            err.push('\n');
        }
        err.push_str(&format!(
            "WARNING: the drive settings were NOT restored: {}. They return to the drive's \
             defaults at power-off (the speed also when the disc is removed).",
            d.restore_errors.join("; ")
        ));
    }
    Done { out, err, code }
}

fn render_read(a: &ReadArgs, r: &ReadReport, warnings: &[String], store_note: &str) -> String {
    let mut o = String::new();
    line(&mut o, "Device", a.device.display());
    line(&mut o, "Drive", &r.drive);
    line(
        &mut o,
        "Method",
        format!("{} ({}-byte sectors)", r.method, r.sector_size),
    );
    line(
        &mut o,
        if a.project.is_some() {
            "Project"
        } else {
            "Store"
        },
        format!("{} ({store_note} before this run)", a.store.display()),
    );
    line(
        &mut o,
        "Range",
        format!("LBA {}..{} ({} sectors)", r.range[0], r.range[1], r.sectors),
    );
    for w in warnings {
        line(&mut o, "Warning", w);
    }
    for s in &r.stalls {
        line(&mut o, "Drive stall", s.describe());
    }
    if let Some(d) = &r.drive_state {
        render_drive_state(&mut o, d);
    }
    for p in &r.passes {
        line(
            &mut o,
            &format!("Pass {}", p.pass),
            format!(
                "{} forward + {} retried sectors, {} commands, {} data, {} failed{}; {} recovered",
                p.forward_sectors,
                p.retry_sectors,
                p.commands,
                p.data_samples,
                p.failed_samples,
                if p.recovered_errors > 0 {
                    format!(", {} recovered-error reads", p.recovered_errors)
                } else {
                    String::new()
                },
                p.recovered_after
            ),
        );
    }
    if r.passes.is_empty() {
        line(
            &mut o,
            "Passes",
            "none needed (everything in range is recovered)",
        );
    }
    line(
        &mut o,
        "Recovered",
        format!(
            "{} of {} (before this run {})",
            r.recovered, r.sectors, r.recovered_before
        ),
    );
    line(&mut o, "Not recovered", r.unrecovered);
    if r.untried > 0 {
        line(&mut o, "Never read", r.untried);
    }
    if r.wrong_mode > 0 {
        line(
            &mut o,
            "Wrong read mode",
            format!(
                "{} sectors refused with ILLEGAL REQUEST (Form 2, audio or a gap between \
                 sessions): not damage, not retried{}",
                r.wrong_mode,
                if r.method.starts_with("read1") {
                    "; read them with --mode raw"
                } else {
                    ""
                }
            ),
        );
        for rg in r.wrong_mode_ranges.iter().take(10) {
            line(
                &mut o,
                "Wrong-mode range",
                format!("LBA {}..={} ({} sectors)", rg[0], rg[1] - 1, rg[1] - rg[0]),
            );
        }
    }
    let skipped: u64 = r.passes.iter().map(|p| p.skipped_sectors).sum();
    let deferred: u64 = r.passes.iter().map(|p| p.deferred_sectors).sum();
    if skipped > 0 || deferred > 0 {
        line(
            &mut o,
            "Skipped",
            format!(
                "{skipped} sectors jumped over after failed chunks, {deferred} left when a gap's \
                 time ran out; later passes fill them from both edges{}",
                if r.untried > 0 {
                    " (run again, or with more --passes)"
                } else {
                    ""
                }
            ),
        );
    }
    if r.slow_failures > 0 {
        line(
            &mut o,
            "Slow sectors",
            format!(
                "{} failed reads took over {} s each (slowest {:.0} s): the drive's own \
                 retries{}",
                r.slow_failures,
                reader::SLOW_FAILURE.as_secs(),
                r.slowest_failure_ms as f64 / 1000.0,
                if r.drive_state.is_none() {
                    ". --allow-drive-state --sweep-drive-retries 0 makes bad sectors fail \
                     fast in the sweep and fill, and keeps the drive's retries for the retry \
                     reads (docs/RECOVERY.md)"
                } else {
                    ""
                }
            ),
        );
    }
    let fallback: u64 = r.passes.iter().map(|p| p.raw_fallback_sectors).sum();
    if fallback > 0 {
        line(
            &mut o,
            "Raw fallback",
            format!("{fallback} sectors' user data taken from READ CD"),
        );
    }
    if r.retry != RetryStrategy::default() {
        line(
            &mut o,
            "Retry strategy",
            format!(
                "FUA {}, varied {}, budget {}",
                yes(r.retry.fua),
                yes(r.retry.vary),
                r.retry
                    .budget
                    .map_or("none".to_string(), |b| format!("{b} reads per bad range"))
            ),
        );
    }
    for rg in r.budget_exhausted.iter().take(10) {
        line(
            &mut o,
            "Budget spent",
            format!(
                "LBA {}..={} (left for another drive or run)",
                rg[0],
                rg[1] - 1
            ),
        );
    }
    for rg in r.unrecovered_ranges.iter().take(20) {
        line(
            &mut o,
            "Bad range",
            format!("LBA {}..={} ({} sectors)", rg[0], rg[1] - 1, rg[1] - rg[0]),
        );
    }
    if r.unrecovered_ranges.len() > 20 {
        line(
            &mut o,
            "Bad ranges",
            format!("{} more not shown", r.unrecovered_ranges.len() - 20),
        );
    }
    o
}

fn speed_line(u: &SpeedUsed, before: Option<u32>) -> String {
    format!(
        "requested {}, the drive reports {}{}",
        drivestate::speed_label(u.requested_kbps),
        u.accepted_kbps
            .map_or("nothing".to_string(), |k| format!("{k} kB/s")),
        before.map_or(String::new(), |b| format!(" (before: {b} kB/s)"))
    )
}

fn render_drive_state(o: &mut String, d: &DriveStateReport) {
    line(
        o,
        "Drive state",
        "changed for this run (--allow-drive-state)",
    );
    if let Some(u) = &d.read_speed {
        line(o, "Read speed", speed_line(u, d.speed_before_kbps));
    }
    if let Some(u) = &d.retry_speed {
        line(o, "Retry speed", speed_line(u, d.speed_before_kbps));
    }
    if let Some(n) = d.sweep_retry_count {
        line(
            o,
            "Sweep/fill drive retries",
            format!(
                "{n}; the retry reads use {} ({} change(s) between them)",
                d.retry_count_requested.map_or_else(
                    || format!("the drive's own {}", d.retry_count_before.unwrap_or(0)),
                    |r| r.to_string()
                ),
                d.retry_count_switches
            ),
        );
    }
    if let Some(n) = d.retry_count_requested {
        line(
            o,
            "Drive retries",
            format!(
                "requested {n}, the drive reports {}{}",
                d.retry_count_accepted
                    .map_or("nothing".to_string(), |v| v.to_string()),
                d.retry_count_before
                    .map_or(String::new(), |b| format!(" (before: {b})"))
            ),
        );
    }
    for n in &d.notes {
        line(o, "Drive state note", n);
    }
    let what = match (d.speed_changed, d.retry_count_changed) {
        (false, false) => None,
        (true, false) => Some("read speed back to the drive's default".to_string()),
        (false, true) => Some(format!(
            "read retry count back to {}",
            d.retry_count_after_restore
                .map_or("?".to_string(), |v| v.to_string())
        )),
        (true, true) => Some(format!(
            "read speed back to the drive's default, read retry count back to {}",
            d.retry_count_after_restore
                .map_or("?".to_string(), |v| v.to_string())
        )),
    };
    if let Some(w) = what {
        if d.restored {
            line(o, "Restored", w);
        } else {
            line(
                o,
                "RESTORE FAILED",
                format!("{w}: {}", d.restore_errors.join("; ")),
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn read_device(a: &ReadArgs) -> Done {
    use drivesalvage_transport::helper::HelperTransport;
    use drivesalvage_transport::linux::{catch_sigint, sigint_received};
    let d = match open_device(&a.device, a.timeout_s) {
        Ok(d) => d,
        Err(e) => return Done::fail(e),
    };
    let max = d.max_transfer_bytes();
    // Commands run on an I/O thread with a stall watchdog (crate::stall).
    let sink = if a.strategy.progress == crate::args::ProgressMode::Jsonl {
        crate::stall::Sink::Jsonl
    } else {
        crate::stall::Sink::Stderr
    };
    let d = match crate::stall::watch(
        d,
        Duration::from_secs(u64::from(a.timeout_s)),
        a.strategy.stall_grace,
        sigint_received,
        sink,
    ) {
        Ok(w) => w,
        Err(e) => return Done::fail(e),
    };
    // Without CAP_SYS_RAWIO the drive-state commands go through
    // drivesalvage-helper (polkit); reads stay on this process's descriptor,
    // behind the watchdog.
    let wants = a.drive_state.allow && a.drive_state.wants_changes();
    let mut d = match HelperTransport::auto(d, &a.device, wants) {
        Ok(d) => d,
        Err(e) => return Done::fail(e),
    };
    if let Err(e) = catch_sigint() {
        return Done::fail(format!("cannot install the Ctrl-C handler: {e}"));
    }
    if a.drive_state.wants_changes() {
        if let Some(h) = d.helper_device() {
            eprintln!(
                "drive settings are changed through drivesalvage-helper ({} {} at {}) for this \
                 run and restored at its end; Ctrl-C stops the read and restores them; if \
                 drivesalvage quits early, the helper restores them",
                h.vendor, h.product, h.node
            );
        } else {
            eprintln!(
                "drive settings are changed for this run and restored at its end; Ctrl-C stops \
                 the read and restores them, a second Ctrl-C quits without restoring (the \
                 drive then keeps them until power-off)"
            );
        }
    }
    let done = match a.strategy.progress {
        crate::args::ProgressMode::Jsonl => {
            // Events and map lines on stdout, the result line last.
            let mut events = jsonl_events(io::stdout());
            let mut map = crate::mapfeed::MapFeed::new(io::stdout(), "lba", 0, 0, 0);
            let done = read_with_map(&mut d, a, max, &sigint_received, &mut events, &mut map);
            map.flush();
            done
        }
        crate::args::ProgressMode::None => read_with(&mut d, a, max, &sigint_received, &mut |_| {}),
        crate::args::ProgressMode::Text => {
            let mut events = stderr_events();
            read_with(&mut d, a, max, &sigint_received, &mut events)
        }
    };
    crate::stall::finish(done, &d)
}

#[cfg(not(target_os = "linux"))]
fn read_device(a: &ReadArgs) -> Done {
    Done::fail(format!(
        "{}: device access is only implemented on Linux",
        a.device.display()
    ))
}

// --------------------------------------------------------------------- merge

/// Writes the 2048-byte user data of each merged raw sector; sectors without
/// 2048 bytes of user data (Form 2, formless, audio, no data) become zeros and
/// are remembered as not representable.
struct UserDataSink<W: Write> {
    w: W,
    representable: Vec<bool>,
}

impl<W: Write> MergeSink for UserDataSink<W> {
    fn sector(&mut self, r: &SectorResult, _: Option<u32>, _: &[ReadSample]) -> io::Result<()> {
        let mut out = [0u8; 2048];
        let mut ok = false;
        if let Some(raw) = r
            .data
            .as_deref()
            .and_then(|d| <&[u8; SECTOR_SIZE]>::try_from(d).ok())
        {
            let u = user_data(raw);
            if u.len() == 2048 {
                out.copy_from_slice(u);
                ok = true;
            }
        }
        self.representable.push(ok);
        self.w.write_all(&out)
    }

    fn finish(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

/// A GNU ddrescue mapfile with one block per run of equal statuses.
fn mapfile_of(statuses: &[BlockStatus], sector_size: u64, first_lba: i64, what: &str) -> Mapfile {
    let mut blocks: Vec<Block> = Vec::new();
    for (i, &status) in statuses.iter().enumerate() {
        match blocks.last_mut() {
            Some(b) if b.status == status => b.size += sector_size,
            _ => blocks.push(Block {
                pos: i as u64 * sector_size,
                size: sector_size,
                status,
            }),
        }
    }
    let all_done = blocks.iter().all(|b| b.status == BlockStatus::Finished);
    let current = CurrentStatus {
        pos: 0,
        phase: if all_done {
            Phase::Finished
        } else {
            Phase::Retrying
        },
        pass: None,
    };
    let mut map = Mapfile::from_blocks(current, blocks).expect("contiguous by construction");
    map.comments = vec![
        format!("# Mapfile. Created by drivesalvage optical merge ({what})"),
        format!("# sector size {sector_size} bytes; position 0 = LBA {first_lba}"),
        "# + recovered (verified by EDC/ECC or the drive's ECC), - not recovered, ? never read"
            .into(),
    ];
    map
}

#[derive(Serialize)]
struct MergeOut<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    store: String,
    image: String,
    mapfile: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<String>,
    user_data: bool,
    /// Image byte 0 is this LBA.
    first_lba: i64,
    image_sector_size: usize,
    /// Recovered raw sectors without 2048 bytes of user data (user-data image
    /// only); marked bad in the mapfile.
    #[serde(skip_serializing_if = "Option::is_none")]
    not_user_data: Option<u64>,
    summary: &'a drivesalvage_merge::Summary,
    rescue_curve: Vec<(u32, u64)>,
}

fn create(what: &str, path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("cannot create {what} {}: {e}", path.display()))
}

/// Merges with checker `c`, writing the image (raw or user data) and the report.
fn merge_with<C: SectorCheck>(
    store: &mut SampleStore,
    c: C,
    a: &MergeArgs,
) -> Result<(MergeRun, Option<Vec<bool>>), String> {
    let ss = store.sector_size();
    let cfg = MergeConfig {
        agree_reads: a.agree.unwrap_or(drivesalvage_merge::DEFAULT_AGREE_READS),
        ..MergeConfig::default()
    };
    let merger = Merger::new(ss, c, cfg);
    let image = create("image", &a.out)?;
    let report = match &a.report {
        Some(p) => Some(create("report", p)?),
        None => None,
    };
    let mut report_sink =
        report.map(|f| ReportSink::new(BufWriter::new(f), merger.config().min_confidence));
    let opts = RunOptions {
        range: a.range.clone(),
        rescue_stats: true,
    };
    let err = |e: drivesalvage_merge::MergeError| format!("merge failed: {e}");
    let user = a.user_data && ss == SECTOR_SIZE;
    let (run, representable, image) = if user {
        let mut sink = UserDataSink {
            w: BufWriter::new(image),
            representable: Vec::new(),
        };
        let run = {
            let mut sinks: Vec<&mut dyn MergeSink> = vec![&mut sink];
            if let Some(r) = report_sink.as_mut() {
                sinks.push(r);
            }
            merge_range(store, &merger, &opts, &mut sinks).map_err(err)?
        };
        let f = sink.w.into_inner().map_err(|e| e.to_string())?;
        (run, Some(sink.representable), f)
    } else {
        let mut sink = ImageSink::new(BufWriter::new(image), ss);
        let run = {
            let mut sinks: Vec<&mut dyn MergeSink> = vec![&mut sink];
            if let Some(r) = report_sink.as_mut() {
                sinks.push(r);
            }
            merge_range(store, &merger, &opts, &mut sinks).map_err(err)?
        };
        let f = sink.into_inner().into_inner().map_err(|e| e.to_string())?;
        (run, None, f)
    };
    image
        .sync_all()
        .map_err(|e| format!("cannot sync image: {e}"))?;
    if let Some(r) = report_sink {
        let f = r.into_inner().into_inner().map_err(|e| e.to_string())?;
        f.sync_all()
            .map_err(|e| format!("cannot sync report: {e}"))?;
    }
    Ok((run, representable))
}

/// `optical merge`.
pub fn merge(a: &MergeArgs) -> Done {
    match merge_impl(a) {
        Ok(out) => Done::ok(out),
        Err(e) => Done::fail(e),
    }
}

fn merge_impl(a: &MergeArgs) -> Result<String, String> {
    regular_input("store", &a.store)?;
    let mut outs: Vec<(&str, &Path)> =
        vec![("image", a.out.as_path()), ("mapfile", a.map.as_path())];
    if let Some(r) = &a.report {
        outs.push(("report", r.as_path()));
    }
    for (k, (what, p)) in outs.iter().enumerate() {
        check_new_output(what, p, &[a.store.as_path()])?;
        if outs[..k].iter().any(|(_, q)| q == p) {
            return Err(format!("{what} {} is given twice", p.display()));
        }
    }
    let (mut store, _) = SampleStore::open_read_only(&a.store)
        .map_err(|e| format!("cannot open store {}: {e}", a.store.display()))?;
    if store.is_empty() {
        return Err(format!("store {} holds no samples", a.store.display()));
    }
    let ss = store.sector_size();
    if a.user_data && ss != SECTOR_SIZE && ss != 2048 {
        return Err(format!(
            "--user-data needs 2352- or 2048-byte sectors; the store has {ss}"
        ));
    }
    let (run, representable) = match ss {
        SECTOR_SIZE if a.no_address_check => {
            merge_with(&mut store, CdCheck::without_address_check(), a)?
        }
        SECTOR_SIZE => merge_with(&mut store, CdCheck::new(), a)?,
        2048 => merge_with(&mut store, CookedCheck, a)?,
        _ => merge_with(&mut store, NoCheck, a)?,
    };
    let (map, image_ss, not_user) = match &representable {
        Some(rep) => {
            let statuses: Vec<BlockStatus> = run
                .sectors
                .iter()
                .zip(rep)
                .map(
                    |(s, &ok)| match mapfile_status(&s.status, s.samples as usize) {
                        BlockStatus::Finished if !ok => BlockStatus::BadSector,
                        st => st,
                    },
                )
                .collect();
            let not = run
                .sectors
                .iter()
                .zip(rep)
                .filter(|(s, ok)| s.status.is_recovered() && !**ok)
                .count() as u64;
            (
                mapfile_of(
                    &statuses,
                    2048,
                    run.first_lba,
                    "user data of raw CD sectors",
                ),
                2048,
                Some(not),
            )
        }
        None => {
            let statuses: Vec<BlockStatus> = run
                .sectors
                .iter()
                .map(|s| mapfile_status(&s.status, s.samples as usize))
                .collect();
            (
                mapfile_of(&statuses, ss as u64, run.first_lba, "merged sectors"),
                ss,
                None,
            )
        }
    };
    write_new("mapfile", &a.map, map.to_canonical_string().as_bytes())?;
    let s = &run.summary;
    if a.json {
        return Ok(to_json(&MergeOut {
            tool: TOOL,
            version: VERSION,
            command: "optical merge",
            store: a.store.display().to_string(),
            image: a.out.display().to_string(),
            mapfile: a.map.display().to_string(),
            report: a.report.as_ref().map(|p| p.display().to_string()),
            user_data: representable.is_some(),
            first_lba: run.first_lba,
            image_sector_size: image_ss,
            not_user_data: not_user,
            summary: s,
            rescue_curve: run.rescue_curve(),
        }));
    }
    let mut o = String::new();
    line(
        &mut o,
        "Store",
        format!(
            "{} ({} samples, {}-byte sectors)",
            a.store.display(),
            s.samples,
            ss
        ),
    );
    line(
        &mut o,
        "Range",
        format!(
            "LBA {}..{} ({} sectors); image byte 0 = LBA {}",
            run.first_lba, run.end_lba, s.sectors, run.first_lba
        ),
    );
    line(
        &mut o,
        "Recovered",
        format!(
            "{} (verified {}, repaired {}, searched {}, audio confirmed by agreeing reads {})",
            s.recovered(),
            s.verified,
            s.repaired,
            s.searched,
            s.agreed
        ),
    );
    line(
        &mut o,
        "Not recovered",
        format!(
            "{} best guess, {} no data, {} never read",
            s.best_guess, s.no_data, s.untried
        ),
    );
    let curve: Vec<String> = run
        .rescue_curve()
        .iter()
        .map(|(p, n)| format!("pass {p}: {n}"))
        .collect();
    if !curve.is_empty() {
        line(&mut o, "Recovered by pass", curve.join(", "));
    }
    if let Some(n) = not_user {
        if n > 0 {
            line(
                &mut o,
                "Not user data",
                format!("{n} recovered sectors are not Mode 1 / Form 1 (zeroed, marked bad)"),
            );
        }
    }
    line(
        &mut o,
        "Image",
        format!("{} ({}-byte sectors)", a.out.display(), image_ss),
    );
    line(&mut o, "Mapfile", a.map.display());
    if let Some(r) = &a.report {
        line(&mut o, "Report", r.display());
    }
    Ok(o)
}
