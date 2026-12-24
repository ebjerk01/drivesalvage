// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage tape`: SCSI tape drives (LTO, DDS, DLT, ...). Identify the
//! drive and its cartridge, and read a tape file by file into one image per
//! tape file with a map and a JSON report. Nothing here writes, erases,
//! formats or partitions a tape, writes a filemark or changes the cartridge
//! memory: only the commands of `allow_scsi::TAPE_LIST` are sent, and the
//! ones that move the tape without reading it (REWIND, LOAD UNLOAD) need
//! `--allow-tape-motion`. Not to be confused with `dv` (camcorder tapes over
//! FireWire).
//!
//! Provenance: original code from the public T10 drafts SSC-3 (T10/1611-D
//! revision 05) and SSC-4: 7.1 READ (6) with the FIXED and SILI bits and the
//! INFORMATION field as the residue (ILI, filemark, EOM, BLANK CHECK at end
//! of data), 7.6 SPACE (6), 7.4 READ BLOCK LIMITS, 7.7 READ POSITION (short
//! form), 6.x REPORT DENSITY SUPPORT, 8.3 mode parameters (block descriptor:
//! density code and block length, 0 = variable), 4.2.x logical objects
//! (blocks and filemarks both count in the logical object identifier);
//! SPC-4 6.17 READ ATTRIBUTE (medium auxiliary memory) and Annex B TapeAlert
//! (log page 2Eh clears its flags when read; page 12h does not). Reading
//! strategy (retry, then space past a bad block and record it) is our own.
//! No vendor tool or third-party source was consulted.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_core::scsi::inquiry::StandardInquiry;
use drivesalvage_core::scsi::log::{self as lg, TapeAlertFlag};
use drivesalvage_core::scsi::ssc::{self, Attribute, BlockLimits, Density, Position, TapeMode};
use drivesalvage_core::scsi::{tapefmt, vpd};
use drivesalvage_core::Policy;
use drivesalvage_transport::mmc::SenseData;
use drivesalvage_transport::scsi::{self as cmd, ScsiResponse};
use drivesalvage_transport::{MmcCommand, ScsiTarget, Transport, TransportError};

use crate::collect::StepError;
use crate::render::line;
use crate::Done;

pub const HELP: &str = "\
Usage:
    drivesalvage tape identify DEV [--json] [--allow-drive-state]
    drivesalvage tape read DEV OUTDIR [--json] [--max-files N] [--buffer BYTES]
                           [--retries N] [--max-errors N] [--command-timeout MS]
                           [--variable] [--rewind --allow-tape-motion]
    drivesalvage tape rewind|load|unload DEV --allow-tape-motion

SCSI tape drives (LTO, DDS, DLT, AIT, ...). DEV is the drive's
non-rewinding node /dev/nstN or its /dev/sgN; the rewinding /dev/stN is
refused because closing it rewinds the tape. Not the camcorder tapes of
`drivesalvage dv`.

identify   INQUIRY and VPD, READ BLOCK LIMITS, MODE SENSE (density, block
           size, compression), REPORT DENSITY SUPPORT (drive and cartridge),
           READ POSITION, the cartridge memory (READ ATTRIBUTE: serial,
           manufacturer, load count, lifetime bytes) and TapeAlert from log
           page 12h. Page 2Eh clears the drive's flags when read, so it is
           read only with --allow-drive-state.
read       Read from the current position, file by file, into
           OUTDIR/file-0000.bin, file-0001.bin, ... (OUTDIR must be new or
           empty), with OUTDIR/tape.map and OUTDIR/report.json. Variable
           blocks are read one per command (as large as --buffer, default
           the drive's maximum up to 16 MiB); a fixed block size from the
           mode is read in fixed mode unless --variable. A MEDIUM ERROR is
           retried (--retries, default 2) while the tape has not moved,
           then the block is spaced over and recorded in the map; after
           --max-errors (default 10) bad blocks in a row the rest of the
           file is spaced over. Stops at the end of data (BLANK CHECK), the
           end of the medium, two filemarks in a row, --max-files, a reset
           (the position would be lost) or a hardware error. The start of
           every file is classified: tar (v7/ustar/GNU/pax), cpio, dump,
           LTFS, ANSI labels, MTF, gzip/bzip2/xz/zstd, else unknown.
           --rewind (with --allow-tape-motion) rewinds first.
rewind, load, unload
           Move the tape (Effect::TapeMotion); need --allow-tape-motion.

Never sent: WRITE, WRITE FILEMARKS, ERASE, FORMAT MEDIUM, partitioning
(MODE SELECT), LOCATE, SPACE backwards, WRITE ATTRIBUTE, vendor commands.
";

const TAPE: ScsiTarget = ScsiTarget::Tape;
/// Identify queries: a tape drive may need a while to answer while loading.
const QUERY_MS: u32 = 60_000;
/// Default READ (6) timeout: a drive retrying a bad block can take minutes.
const READ_MS: u32 = 600_000;
/// Largest buffer for one READ (6).
const MAX_BUFFER: u32 = 16 << 20;

fn step(s: &str, e: impl std::fmt::Display) -> StepError {
    StepError {
        step: s.to_owned(),
        error: e.to_string(),
    }
}

/// One allow-listed tape command with a data-in buffer of `len` bytes (or
/// none); a non-GOOD status other than RECOVERED ERROR is an error.
fn tsend<T: Transport>(
    t: &mut T,
    policy: Policy,
    c: &MmcCommand,
    len: usize,
    name: &str,
) -> Result<Vec<u8>, StepError> {
    let mut buf = vec![0u8; len];
    let r = t
        .scsi(TAPE, policy, c, &mut buf, QUERY_MS)
        .map_err(|e| step(name, e))?;
    if !r.is_success() {
        let msg = r.sense().map_or_else(
            || {
                format!(
                    "SCSI status {:02x}h ({})",
                    r.status,
                    cmd::status_name(r.status)
                )
            },
            |s| cmd::explain(&s),
        );
        return Err(step(name, msg));
    }
    buf.truncate(r.transferred.min(len));
    Ok(buf)
}

fn q<T: Transport>(
    t: &mut T,
    c: &MmcCommand,
    len: usize,
    name: &str,
) -> Result<Vec<u8>, StepError> {
    tsend(t, Policy::ReadOnly, c, len, name)
}

/// `tape identify`.
#[derive(Debug, Clone, Serialize)]
pub struct TapeIdentify {
    pub inquiry: StandardInquiry,
    pub serial: Option<String>,
    pub wwn: Option<String>,
    pub vpd_pages: Vec<String>,
    /// TEST UNIT READY: "ready", or why not (no cartridge, becoming ready).
    pub ready: String,
    pub block_limits: Option<BlockLimits>,
    pub mode: Option<TapeMode>,
    /// Densities the drive supports.
    pub densities_drive: Vec<Density>,
    /// Densities of the loaded cartridge.
    pub densities_medium: Vec<Density>,
    pub position: Option<Position>,
    /// Cartridge memory (MAM) attributes.
    pub attributes: Vec<Attribute>,
    pub lifetime_written_bytes: Option<u64>,
    pub lifetime_read_bytes: Option<u64>,
    pub log_pages: Vec<String>,
    /// Set TapeAlert flags; `None` when not read.
    pub tapealert: Option<Vec<TapeAlertFlag>>,
    /// The log page TapeAlert came from ("12h" or "2Eh").
    pub tapealert_page: Option<String>,
    pub notes: Vec<String>,
    pub errors: Vec<StepError>,
}

fn inquiry<T: Transport>(t: &mut T) -> Result<StandardInquiry, StepError> {
    let b = q(t, &cmd::inquiry(96), 96, "INQUIRY")?;
    StandardInquiry::parse(&b).map_err(|e| step("INQUIRY", e))
}

fn ready<T: Transport>(t: &mut T) -> Result<(), String> {
    let r = t
        .scsi(
            TAPE,
            Policy::ReadOnly,
            &cmd::test_unit_ready(),
            &mut [],
            QUERY_MS,
        )
        .map_err(|e| e.to_string())?;
    if r.status == 0 {
        return Ok(());
    }
    Err(r.sense().map_or_else(
        || {
            format!(
                "SCSI status {:02x}h ({})",
                r.status,
                cmd::status_name(r.status)
            )
        },
        |s| cmd::explain(&s),
    ))
}

fn position<T: Transport>(t: &mut T) -> Result<Position, StepError> {
    let b = q(t, &cmd::read_position(), 20, "READ POSITION")?;
    Position::parse(&b).map_err(|e| step("READ POSITION", e))
}

fn mode<T: Transport>(t: &mut T, errors: &mut Vec<StepError>) -> Option<TapeMode> {
    for page in [0x3f, 0x0f] {
        let name = format!("MODE SENSE (6) page {page:02X}h");
        match q(t, &cmd::mode_sense6(page, 255), 255, &name)
            .and_then(|b| TapeMode::parse(&b).map_err(|e| step(&name, e)))
        {
            Ok(m) => return Some(m),
            Err(e) if page == 0x0f => errors.push(e),
            Err(_) => {}
        }
    }
    None
}

fn block_limits<T: Transport>(t: &mut T) -> Result<BlockLimits, StepError> {
    let b = q(t, &cmd::read_block_limits(), 6, "READ BLOCK LIMITS")?;
    BlockLimits::parse(&b).map_err(|e| step("READ BLOCK LIMITS", e))
}

/// `tape identify`. Only INQUIRY failing, or the device not being a tape
/// drive, is fatal.
pub fn identify<T: Transport>(
    t: &mut T,
    allow_drive_state: bool,
) -> Result<TapeIdentify, StepError> {
    let inq = inquiry(t)?;
    if !inq.is_tape() {
        return Err(step(
            "INQUIRY",
            format!(
                "not a tape drive: peripheral type {:02x}h ({})",
                inq.peripheral_type, inq.peripheral_type_name
            ),
        ));
    }
    let mut errors = Vec::new();
    let mut notes = Vec::new();
    let pages = match q(t, &cmd::inquiry_vpd(0, 252), 252, "INQUIRY VPD 00h")
        .and_then(|b| vpd::supported_pages(&b).map_err(|e| step("INQUIRY VPD 00h", e)))
    {
        Ok(p) => p,
        Err(e) => {
            errors.push(e);
            Vec::new()
        }
    };
    let serial = pages
        .contains(&vpd::UNIT_SERIAL)
        .then(|| q(t, &cmd::inquiry_vpd(0x80, 252), 252, "INQUIRY VPD 80h"))
        .and_then(|r| r.map_err(|e| errors.push(e)).ok())
        .and_then(|b| vpd::unit_serial(&b).ok().flatten());
    let wwn = pages
        .contains(&vpd::DEVICE_ID)
        .then(|| q(t, &cmd::inquiry_vpd(0x83, 1024), 1024, "INQUIRY VPD 83h"))
        .and_then(|r| r.map_err(|e| errors.push(e)).ok())
        .and_then(|b| vpd::DeviceIdentification::parse(&b).ok())
        .and_then(|d| d.lu_name().map(str::to_owned));
    let ready = match ready(t) {
        Ok(()) => "ready".to_owned(),
        Err(e) => e,
    };
    let loaded = ready == "ready";
    let block_limits = block_limits(t).map_err(|e| errors.push(e)).ok();
    let mode = mode(t, &mut errors);
    let dens = |t: &mut T, media: bool, errors: &mut Vec<StepError>| {
        let name = if media {
            "REPORT DENSITY SUPPORT (cartridge)"
        } else {
            "REPORT DENSITY SUPPORT (drive)"
        };
        q(t, &cmd::report_density_support(media, 4096), 4096, name)
            .and_then(|b| ssc::densities(&b).map_err(|e| step(name, e)))
            .map_err(|e| errors.push(e))
            .unwrap_or_default()
    };
    let densities_drive = dens(t, false, &mut errors);
    let densities_medium = if loaded {
        dens(t, true, &mut errors)
    } else {
        Vec::new()
    };
    let position = if loaded {
        position(t).map_err(|e| errors.push(e)).ok()
    } else {
        None
    };
    let attributes = if loaded {
        q(
            t,
            &cmd::read_attribute(0, 0, 0x10000),
            0x10000,
            "READ ATTRIBUTE (cartridge memory)",
        )
        .and_then(|b| ssc::attributes(&b).map_err(|e| step("READ ATTRIBUTE", e)))
        .map_err(|e| notes.push(format!("no cartridge memory read: {}", e.error)))
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    let (lifetime_written_bytes, lifetime_read_bytes) = ssc::lifetime_bytes(&attributes);
    let logs = q(t, &cmd::log_sense(0, 255), 255, "LOG SENSE 00h")
        .and_then(|b| lg::supported_pages(&b).map_err(|e| step("LOG SENSE 00h", e)))
        .map_err(|e| errors.push(e))
        .unwrap_or_default();
    let (tapealert, tapealert_page) = if logs.contains(&0x12) {
        let r = q(
            t,
            &cmd::log_sense(0x12, 1024),
            1024,
            "LOG SENSE 12h (TapeAlert response)",
        )
        .and_then(|b| lg::tapealert(&b).map_err(|e| step("LOG SENSE 12h", e)));
        match r {
            Ok(f) => (Some(f), Some("12h".to_owned())),
            Err(e) => {
                errors.push(e);
                (None, None)
            }
        }
    } else if logs.contains(&0x2e) && allow_drive_state {
        let r = tsend(
            t,
            Policy::ReadOnlyWithDriveState,
            &cmd::log_sense(0x2e, 1024),
            1024,
            "LOG SENSE 2Eh (TapeAlert)",
        )
        .and_then(|b| lg::tapealert(&b).map_err(|e| step("LOG SENSE 2Eh", e)));
        match r {
            Ok(f) => {
                notes.push("TapeAlert read from page 2Eh, which cleared the drive's flags".into());
                (Some(f), Some("2Eh".to_owned()))
            }
            Err(e) => {
                errors.push(e);
                (None, None)
            }
        }
    } else {
        if logs.contains(&0x2e) {
            notes.push(
                "TapeAlert page 2Eh not read: reading it clears the drive's flags \
                 (--allow-drive-state reads it)"
                    .into(),
            );
        }
        (None, None)
    };
    Ok(TapeIdentify {
        vpd_pages: pages.iter().map(|p| format!("{p:02x}h")).collect(),
        inquiry: inq,
        serial,
        wwn,
        ready,
        block_limits,
        mode,
        densities_drive,
        densities_medium,
        position,
        attributes,
        lifetime_written_bytes,
        lifetime_read_bytes,
        log_pages: logs.iter().map(|p| format!("{p:02x}h")).collect(),
        tapealert,
        tapealert_page,
        notes,
        errors,
    })
}

fn human(n: u64) -> String {
    crate::render::human_bytes(u128::from(n))
}

/// Human output of `tape identify`.
pub fn render_identify(r: &TapeIdentify) -> String {
    let mut o = String::new();
    let i = &r.inquiry;
    line(&mut o, "Vendor", &i.vendor);
    line(&mut o, "Product", &i.product);
    line(&mut o, "Revision", &i.revision);
    if let Some(s) = &r.serial {
        line(&mut o, "Serial", s);
    }
    if let Some(w) = &r.wwn {
        line(&mut o, "WWN", w);
    }
    line(
        &mut o,
        "Standard",
        format!("{} (version {:02x}h)", i.version_name, i.version),
    );
    line(&mut o, "Status", &r.ready);
    if let Some(b) = &r.block_limits {
        line(
            &mut o,
            "Block limits",
            format!("{} to {} bytes", b.min_block_len, b.max_block_len),
        );
    }
    if let Some(m) = &r.mode {
        if let Some(d) = m.density_code {
            line(
                &mut o,
                "Density",
                format!("{d:02x}h {}", m.density_name.unwrap_or("")),
            );
        }
        match m.block_len {
            Some(0) => line(&mut o, "Block size", "variable"),
            Some(n) => line(&mut o, "Block size", format!("{n} bytes (fixed)")),
            None => {}
        }
        if let Some(c) = &m.compression {
            line(
                &mut o,
                "Compression",
                format!(
                    "{}{}",
                    if c.enabled { "on" } else { "off" },
                    if c.capable { "" } else { " (not capable)" }
                ),
            );
        }
        if m.write_protected {
            line(&mut o, "Write protect", "on");
        }
    }
    for (label, list) in [
        ("Drive densities", &r.densities_drive),
        ("Cartridge", &r.densities_medium),
    ] {
        if !list.is_empty() {
            let names: Vec<String> = list
                .iter()
                .map(|d| {
                    format!(
                        "{} ({:02x}h{}{})",
                        d.name.trim(),
                        d.primary_code,
                        if d.writable { ", writable" } else { "" },
                        if d.capacity_mb > 0 {
                            format!(", {} MB", d.capacity_mb)
                        } else {
                            String::new()
                        }
                    )
                })
                .collect();
            line(&mut o, label, names.join("; "));
        }
    }
    if let Some(p) = &r.position {
        line(&mut o, "Position", position_text(p));
    }
    if !r.attributes.is_empty() {
        o.push_str("\nCartridge memory:\n");
        for a in &r.attributes {
            line(&mut o, &format!("  {}", a.name), &a.value);
        }
    }
    if let Some(b) = r.lifetime_written_bytes {
        line(&mut o, "Written (lifetime)", human(b));
    }
    if let Some(b) = r.lifetime_read_bytes {
        line(&mut o, "Read (lifetime)", human(b));
    }
    match (&r.tapealert, &r.tapealert_page) {
        (Some(f), Some(p)) if f.is_empty() => {
            line(&mut o, "TapeAlert", format!("no flags set (page {p})"));
        }
        (Some(f), Some(p)) => {
            o.push_str(&format!("\nTapeAlert (page {p}):\n"));
            for x in f {
                o.push_str(&format!("  {:02x}h {} [{}]\n", x.flag, x.name, x.severity));
            }
        }
        _ => {}
    }
    for n in &r.notes {
        o.push_str(&format!("Note: {n}\n"));
    }
    for e in &r.errors {
        o.push_str(&format!("Error: {}: {}\n", e.step, e.error));
    }
    o
}

fn position_text(p: &Position) -> String {
    let mut s = match p.block {
        Some(b) => format!("partition {}, logical object {b}", p.partition),
        None => "unknown".to_owned(),
    };
    if p.beginning_of_partition {
        s.push_str(" (beginning of partition)");
    }
    if p.end_of_partition {
        s.push_str(" (end of partition)");
    }
    s
}

// ---- read --------------------------------------------------------------------

/// Options of `tape read`.
#[derive(Debug, Clone)]
pub struct ReadOpts {
    pub out: PathBuf,
    pub max_files: Option<u32>,
    /// Bytes per READ (6); `None`: the drive's maximum block, up to 16 MiB.
    pub buffer: Option<u32>,
    pub retries: u32,
    pub max_errors: u32,
    pub timeout_ms: u32,
    /// Read variable blocks even when the mode has a fixed block size.
    pub variable: bool,
    /// REWIND first (needs `allow_tape_motion`).
    pub rewind: bool,
    pub allow_tape_motion: bool,
}

impl Default for ReadOpts {
    fn default() -> Self {
        ReadOpts {
            out: PathBuf::new(),
            max_files: None,
            buffer: None,
            retries: 2,
            max_errors: 10,
            timeout_ms: READ_MS,
            variable: false,
            rewind: false,
            allow_tape_motion: false,
        }
    }
}

/// A block that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BadBlock {
    /// Block number within the tape file (0-based).
    pub block_in_file: u64,
    /// Logical object identifier on the tape, when known.
    pub position: Option<u64>,
    /// The sense, explained.
    pub what: String,
    /// How the read went past it.
    pub action: String,
}

/// One tape file as read.
#[derive(Debug, Clone, Serialize)]
pub struct TapeFile {
    pub index: u32,
    pub image: String,
    /// Logical object identifier of its first block, when known.
    pub first_position: Option<u64>,
    pub blocks: u64,
    pub bytes: u64,
    /// Block length -> count.
    pub block_sizes: BTreeMap<u32, u64>,
    pub format: tapefmt::Detected,
    pub bad_blocks: Vec<BadBlock>,
    /// The blocks in order as `[length, count]` runs, length 0 for a block
    /// that could not be read (it is absent from the image): lets
    /// `drivesalvage unpack` place every block exactly.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub block_runs: Vec<[u64; 2]>,
    /// What ended it: "filemark", "end of data", ...
    pub ended_by: String,
}

/// Append `n` blocks of `len` bytes (0: unread) to run-length `runs`.
fn push_run(runs: &mut Vec<[u64; 2]>, len: u64, n: u64) {
    match runs.last_mut() {
        Some(r) if r[0] == len => r[1] += n,
        _ => runs.push([len, n]),
    }
}

/// `tape read` report (also OUTDIR/report.json).
#[derive(Debug, Clone, Serialize)]
pub struct TapeReadReport {
    pub drive: String,
    pub serial: Option<String>,
    pub start_position: Option<u64>,
    pub mode: String,
    pub buffer: u32,
    pub files: Vec<TapeFile>,
    pub blocks: u64,
    pub bytes: u64,
    pub bad_blocks: u64,
    /// Why the read stopped.
    pub end: String,
    /// The read stopped on an error rather than the end of the recorded data.
    pub stopped_on_error: bool,
    pub end_position: Option<u64>,
    pub map: String,
    pub notes: Vec<String>,
}

/// What one READ (6) gave.
enum Got {
    /// `bytes` of data and `blocks` blocks; then maybe a filemark, the end of
    /// the medium or an overlength block.
    Data {
        bytes: usize,
        blocks: u64,
        filemark: bool,
        eom: bool,
        overlength: bool,
    },
    /// BLANK CHECK: the end of the recorded data.
    EndOfData,
    /// An error the read can step past (MEDIUM ERROR, ABORTED COMMAND).
    Bad(String, SenseData),
    /// An error that ends the run.
    Stop(String),
}

fn classify(r: &ScsiResponse, len: usize, fixed: Option<u32>, count: u32) -> Got {
    if r.status == 0 {
        let blocks = match fixed {
            Some(n) => (r.transferred / n as usize) as u64,
            None => 1,
        };
        return Got::Data {
            bytes: r.transferred.min(len),
            blocks,
            filemark: false,
            eom: false,
            overlength: false,
        };
    }
    let Some(s) = r.sense() else {
        return Got::Stop(format!(
            "SCSI status {:02x}h ({})",
            r.status,
            cmd::status_name(r.status)
        ));
    };
    match s.key {
        // NO SENSE with a filemark, EOM or ILI; RECOVERED ERROR: data is good.
        0x0 | 0x1 | 0xd => {
            let residue = s.information.map(|i| i as u32 as i32);
            let (bytes, blocks, overlength) = match fixed {
                Some(n) => {
                    let done = match residue {
                        Some(r) if s.filemark || s.eom || s.ili => {
                            u64::from(count).saturating_sub(r.max(0) as u64)
                        }
                        _ => (r.transferred / n as usize) as u64,
                    };
                    ((done as usize * n as usize).min(len), done, false)
                }
                None if s.ili => match residue {
                    Some(r) if r >= 0 => (len.saturating_sub(r as usize), 1, false),
                    Some(_) => (len, 1, true),
                    None => (r.transferred.min(len), 1, false),
                },
                None if s.filemark => (0, 0, false),
                None => (r.transferred.min(len), u64::from(r.transferred > 0), false),
            };
            Got::Data {
                bytes,
                blocks,
                filemark: s.filemark,
                eom: s.eom || s.key == 0xd,
                overlength,
            }
        }
        0x8 => Got::EndOfData,
        0x3 | 0xb => Got::Bad(cmd::explain(&s), s),
        _ => Got::Stop(cmd::explain(&s)),
    }
}

struct Reader<'a, T: Transport> {
    t: &'a mut T,
    o: &'a ReadOpts,
    notes: Vec<String>,
}

impl<T: Transport> Reader<'_, T> {
    fn pos(&mut self) -> Option<u64> {
        position(self.t).ok().and_then(|p| p.block).map(u64::from)
    }

    fn read(&mut self, fixed: Option<u32>, count: u32, buf: &mut [u8]) -> Result<Got, String> {
        let c = match fixed {
            Some(_) => cmd::read6(true, count),
            None => cmd::read6(false, buf.len() as u32),
        };
        let r = self
            .t
            .scsi(TAPE, Policy::ReadOnly, &c, buf, self.o.timeout_ms)
            .map_err(|e| match e {
                TransportError::Refused { .. } | TransportError::BadRequest(_) => e.to_string(),
                e => format!("the drive stopped answering: {e}"),
            })?;
        Ok(classify(&r, buf.len(), fixed, count))
    }

    fn space_block(&mut self) -> Result<(), String> {
        tsend(
            self.t,
            Policy::ReadOnly,
            &cmd::space_forward(false, 1),
            0,
            "SPACE (6) 1 block",
        )
        .map(drop)
        .map_err(|e| e.error)
    }

    fn space_filemark(&mut self) -> Result<(), String> {
        tsend(
            self.t,
            Policy::ReadOnly,
            &cmd::space_forward(true, 1),
            0,
            "SPACE (6) 1 filemark",
        )
        .map(drop)
        .map_err(|e| e.error)
    }
}

fn out_dir_ok(p: &Path) -> Result<(), String> {
    match fs::read_dir(p) {
        Ok(mut d) => {
            if d.next().is_some() {
                return Err(format!(
                    "{} is not empty: tape read writes only into a new or empty directory",
                    p.display()
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(p).map_err(|e| format!("cannot create {}: {e}", p.display()))
        }
        Err(e) => Err(format!("cannot use {}: {e}", p.display())),
    }
}

/// Live counts of a `tape read` (the desktop app's progress).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ReadProgress {
    /// The tape file being read (0-based).
    pub file: u32,
    /// Tape files finished.
    pub files_done: u32,
    /// Blocks so far, bad ones included.
    pub blocks: u64,
    /// Bytes in the images so far.
    pub bytes: u64,
    /// Blocks that could not be read so far.
    pub bad_blocks: u64,
    /// Blocks of the current tape file.
    pub file_blocks: u64,
}

/// `tape read`: everything from the current position (or BOT with
/// `--rewind`) into `o.out`. `stop` is polled between commands.
pub fn read<T: Transport>(
    t: &mut T,
    o: &ReadOpts,
    stop: &dyn Fn() -> bool,
    live: &mut dyn Write,
) -> Result<TapeReadReport, String> {
    read_with_progress(t, o, stop, live, &mut |_| {})
}

/// [`read`] that also reports [`ReadProgress`] after every block and at
/// the end of every tape file.
pub fn read_with_progress<T: Transport>(
    t: &mut T,
    o: &ReadOpts,
    stop: &dyn Fn() -> bool,
    live: &mut dyn Write,
    progress: &mut dyn FnMut(&ReadProgress),
) -> Result<TapeReadReport, String> {
    let inq = inquiry(t).map_err(|e| format!("{}: {}", e.step, e.error))?;
    if !inq.is_tape() {
        return Err(format!(
            "not a tape drive: peripheral type {:02x}h ({})",
            inq.peripheral_type, inq.peripheral_type_name
        ));
    }
    if o.rewind && !o.allow_tape_motion {
        return Err("--rewind moves the tape: add --allow-tape-motion".into());
    }
    out_dir_ok(&o.out)?;
    let serial = q(t, &cmd::inquiry_vpd(0x80, 252), 252, "INQUIRY VPD 80h")
        .ok()
        .and_then(|b| vpd::unit_serial(&b).ok().flatten());
    if let Err(e) = ready(t) {
        return Err(format!("the drive is not ready: {e}"));
    }
    if o.rewind {
        tsend(
            t,
            Policy::ReadOnlyWithTapeMotion,
            &cmd::rewind(),
            0,
            "REWIND",
        )
        .map_err(|e| format!("{}: {}", e.step, e.error))?;
    }
    let limits = block_limits(t).ok();
    let mode = mode(t, &mut Vec::new());
    let fixed_len = mode
        .as_ref()
        .and_then(|m| m.block_len)
        .filter(|&n| n > 0 && !o.variable);
    let max = limits
        .as_ref()
        .map(|l| l.max_block_len)
        .filter(|&m| m > 0)
        .unwrap_or(1 << 20);
    let mut buffer = o.buffer.unwrap_or(max).clamp(1, MAX_BUFFER);
    if let Some(n) = fixed_len {
        buffer = (buffer / n).max(1) * n;
    }
    let count = fixed_len.map_or(0, |n| buffer / n);
    let mut rd = Reader {
        t,
        o,
        notes: Vec::new(),
    };
    let start = rd.pos();
    match start {
        Some(0) => {}
        Some(p) => rd.notes.push(format!(
            "started at logical object {p}, not at the beginning of the tape \
             (--rewind --allow-tape-motion reads from the start)"
        )),
        None => rd
            .notes
            .push("READ POSITION gave no position; bad blocks are located by count only".into()),
    }
    let mut buf = vec![0u8; buffer as usize];
    let mut files: Vec<TapeFile> = Vec::new();
    let mut here = start;
    let mut end = String::new();
    let mut stopped_on_error = false;
    let mut empty_run = 0u32;
    // Blocks, bytes and bad blocks of the finished tape files.
    let mut before = (0u64, 0u64, 0u64);
    let tell = |progress: &mut dyn FnMut(&ReadProgress),
                index: u32,
                done: u32,
                before: (u64, u64, u64),
                f: &TapeFile| {
        progress(&ReadProgress {
            file: index,
            files_done: done,
            blocks: before.0 + f.blocks,
            bytes: before.1 + f.bytes,
            bad_blocks: before.2 + f.bad_blocks.len() as u64,
            file_blocks: f.blocks,
        })
    };
    'files: for index in 0.. {
        if o.max_files.is_some_and(|m| index >= m) {
            end = format!("--max-files {index} reached");
            break;
        }
        let name = format!("file-{index:04}.bin");
        let path = o.out.join(&name);
        let mut img = io::BufWriter::new(
            fs::File::create(&path)
                .map_err(|e| format!("cannot create {}: {e}", path.display()))?,
        );
        let mut f = TapeFile {
            index,
            image: name,
            first_position: here,
            blocks: 0,
            bytes: 0,
            block_sizes: BTreeMap::new(),
            format: tapefmt::detect(&[]),
            bad_blocks: Vec::new(),
            block_runs: Vec::new(),
            ended_by: String::new(),
        };
        let mut head: Vec<u8> = Vec::new();
        let mut bad_run = 0u32;
        let mut tries = 0u32;
        let finished = loop {
            if stop() {
                end = "interrupted".into();
                stopped_on_error = true;
                break true;
            }
            let got = match rd.read(fixed_len, count, &mut buf) {
                Ok(g) => g,
                Err(e) => {
                    f.ended_by = "error".into();
                    end = e;
                    stopped_on_error = true;
                    break true;
                }
            };
            match got {
                Got::Data {
                    bytes,
                    blocks,
                    filemark,
                    eom,
                    overlength,
                } => {
                    tries = 0;
                    if blocks > 0 {
                        bad_run = 0;
                        img.write_all(&buf[..bytes])
                            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                        if head.len() < 65536 {
                            let n = bytes.min(65536 - head.len());
                            head.extend_from_slice(&buf[..n]);
                        }
                        let per = fixed_len.unwrap_or(bytes as u32);
                        *f.block_sizes.entry(per).or_default() += blocks;
                        push_run(&mut f.block_runs, per as u64, blocks);
                        f.blocks += blocks;
                        f.bytes += bytes as u64;
                        here = here.map(|h| h + blocks);
                        tell(progress, index, files.len() as u32, before, &f);
                        if overlength {
                            f.bad_blocks.push(BadBlock {
                                block_in_file: f.blocks - 1,
                                position: here.map(|h| h - 1),
                                what: format!(
                                    "block longer than the {buffer}-byte buffer: only its \
                                     first {buffer} bytes were kept"
                                ),
                                action: "truncated (read again with a larger --buffer)".into(),
                            });
                        }
                    }
                    if filemark {
                        here = here.map(|h| h + 1);
                        f.ended_by = "filemark".into();
                        break false;
                    }
                    if eom {
                        f.ended_by = "end of medium".into();
                        end = "end of the medium (or partition) reached".into();
                        break true;
                    }
                }
                Got::EndOfData => {
                    f.ended_by = "end of data".into();
                    end = "end of the recorded data (BLANK CHECK)".into();
                    break true;
                }
                Got::Bad(what, sense) => {
                    // Has the tape moved past the bad block?
                    let now = rd.pos();
                    let moved = match (here, now) {
                        (Some(h), Some(n)) => n > h,
                        // Without a position, SSC drives normally stand after
                        // the block that failed.
                        _ => sense.key == 0x3,
                    };
                    if !moved && tries < o.retries {
                        tries += 1;
                        continue;
                    }
                    let action = if moved {
                        format!("passed by the failed READ (after {tries} retries)")
                    } else {
                        match rd.space_block() {
                            Ok(()) => format!("spaced over after {tries} retries"),
                            Err(e) => {
                                f.ended_by = "error".into();
                                end = format!("could not space over a bad block: {e}");
                                stopped_on_error = true;
                                break true;
                            }
                        }
                    };
                    tries = 0;
                    f.bad_blocks.push(BadBlock {
                        block_in_file: f.blocks,
                        position: here,
                        what,
                        action,
                    });
                    f.blocks += 1;
                    push_run(&mut f.block_runs, 0, 1);
                    tell(progress, index, files.len() as u32, before, &f);
                    here = rd.pos().or(here.map(|h| h + 1));
                    bad_run += 1;
                    let _ = writeln!(
                        live,
                        "tape: file {index}: bad block {} ({} in a row)",
                        f.blocks - 1,
                        bad_run
                    );
                    if bad_run >= o.max_errors {
                        match rd.space_filemark() {
                            Ok(()) => {
                                f.ended_by = format!(
                                    "{bad_run} bad blocks in a row: the rest of the file was \
                                     spaced over"
                                );
                                here = rd.pos();
                                break false;
                            }
                            Err(e) => {
                                f.ended_by = "error".into();
                                end = format!("could not space to the next file: {e}");
                                stopped_on_error = true;
                                break true;
                            }
                        }
                    }
                }
                Got::Stop(e) => {
                    f.ended_by = "error".into();
                    end = format!("stopped: {e}");
                    stopped_on_error = true;
                    break true;
                }
            }
        };
        img.flush()
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        drop(img);
        f.format = tapefmt::detect(&head);
        let empty = f.blocks == 0;
        if empty && finished && f.ended_by == "end of data" {
            // Nothing after the last filemark: no file here.
            let _ = fs::remove_file(&path);
        } else {
            let _ = writeln!(
                live,
                "tape: file {index}: {} blocks, {} bytes, {} ({})",
                f.blocks, f.bytes, f.format.detail, f.ended_by
            );
            before = (
                before.0 + f.blocks,
                before.1 + f.bytes,
                before.2 + f.bad_blocks.len() as u64,
            );
            files.push(f);
            progress(&ReadProgress {
                file: index,
                files_done: files.len() as u32,
                blocks: before.0,
                bytes: before.1,
                bad_blocks: before.2,
                file_blocks: 0,
            });
        }
        if finished {
            break 'files;
        }
        empty_run = if empty { empty_run + 1 } else { 0 };
        if empty_run >= 2 {
            end = "two filemarks in a row (the end of the recorded data by convention)".into();
            break;
        }
    }
    let end_position = rd.pos();
    let mut notes = rd.notes;
    // Archives in the tape files open with `drivesalvage unpack`.
    let unpackable = |f: &TapeFile| {
        matches!(
            f.format.format,
            "tar" | "cpio" | "gzip" | "bzip2" | "xz" | "zstd" | "ltfs" | "mtf"
        )
    };
    if files.iter().any(|f| f.format.format == "mtf") {
        notes.push(format!(
            "a Microsoft Tape Format tape (NTBackup, Backup Exec): drivesalvage unpack \
             list|extract {} reads every backup set on it (a set that continues on another \
             tape: add --next with that tape's read folder)",
            o.out.display()
        ));
    } else if files.iter().any(|f| f.format.format == "ltfs") {
        notes.push(format!(
            "an LTFS tape: drivesalvage unpack list {} lists its files (read the other \
             partition too and add --ltfs-other DIR)",
            o.out.display()
        ));
    } else if let Some(f) = files.iter().find(|f| unpackable(f)) {
        notes.push(format!(
            "drivesalvage unpack list|extract {} (and the other tape files with an archive) \
             recovers the files in it, with the bad blocks as damage",
            o.out.join(&f.image).display()
        ));
    }
    let report = TapeReadReport {
        drive: format!(
            "{} {} {}",
            inq.vendor.trim(),
            inq.product.trim(),
            inq.revision.trim()
        ),
        serial,
        start_position: start,
        mode: match fixed_len {
            Some(n) => format!("fixed {n}-byte blocks, {count} per READ"),
            None => "variable blocks, one per READ".into(),
        },
        buffer,
        blocks: files.iter().map(|f| f.blocks).sum(),
        bytes: files.iter().map(|f| f.bytes).sum(),
        bad_blocks: files.iter().map(|f| f.bad_blocks.len() as u64).sum(),
        files,
        end,
        stopped_on_error,
        end_position,
        map: "tape.map".into(),
        notes,
    };
    fs::write(o.out.join("tape.map"), render_map(&report))
        .map_err(|e| format!("cannot write the map: {e}"))?;
    fs::write(o.out.join("report.json"), crate::to_json(&report))
        .map_err(|e| format!("cannot write the report: {e}"))?;
    Ok(report)
}

/// OUTDIR/tape.map: one line per file and per bad block, tab-separated.
pub fn render_map(r: &TapeReadReport) -> String {
    let mut o = String::from(
        "# drivesalvage tape map\n# file\tfirst_object\tblocks\tbytes\tblock_sizes\tbad\tformat\tended_by\n",
    );
    for f in &r.files {
        let sizes: Vec<String> = f
            .block_sizes
            .iter()
            .map(|(s, n)| format!("{s}x{n}"))
            .collect();
        o.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            f.index,
            f.first_position.map_or("?".into(), |p| p.to_string()),
            f.blocks,
            f.bytes,
            if sizes.is_empty() {
                "-".into()
            } else {
                sizes.join(",")
            },
            f.bad_blocks.len(),
            f.format.detail,
            f.ended_by
        ));
    }
    o.push_str("# bad blocks: file\tblock_in_file\tobject\taction\twhat\n");
    for f in &r.files {
        for b in &f.bad_blocks {
            o.push_str(&format!(
                "bad\t{}\t{}\t{}\t{}\t{}\n",
                f.index,
                b.block_in_file,
                b.position.map_or("?".into(), |p| p.to_string()),
                b.action,
                b.what
            ));
        }
    }
    o.push_str(&format!("# end: {}\n", r.end));
    o
}

/// Human output of `tape read`.
pub fn render_read(r: &TapeReadReport) -> String {
    let mut o = String::new();
    line(&mut o, "Drive", &r.drive);
    line(&mut o, "Read mode", &r.mode);
    for f in &r.files {
        o.push_str(&format!(
            "File {:4}: {:>8} blocks {:>14} bytes  {}{}  [{}]\n",
            f.index,
            f.blocks,
            f.bytes,
            f.format.detail,
            if f.bad_blocks.is_empty() {
                String::new()
            } else {
                format!(", {} bad blocks", f.bad_blocks.len())
            },
            f.ended_by
        ));
    }
    line(
        &mut o,
        "Total",
        format!(
            "{} files, {} blocks, {} ({} bytes), {} bad blocks",
            r.files.len(),
            r.blocks,
            human(r.bytes),
            r.bytes,
            r.bad_blocks
        ),
    );
    line(&mut o, "End", &r.end);
    for n in &r.notes {
        o.push_str(&format!("Note: {n}\n"));
    }
    o
}

// ---- command line --------------------------------------------------------------

/// A tape movement (Effect::TapeMotion).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Rewind,
    Load,
    Unload,
}

/// Move the tape: only with `allowed` (`--allow-tape-motion`, or the
/// desktop app's tape-motion switch), and only on a tape drive. Returns
/// "REWIND: done" and the like.
pub fn move_tape<T: Transport>(t: &mut T, what: Motion, allowed: bool) -> Result<String, String> {
    if !allowed {
        return Err("this moves the tape (Effect::TapeMotion): add --allow-tape-motion".into());
    }
    inquiry(t)
        .and_then(|q| {
            if q.is_tape() {
                Ok(())
            } else {
                Err(step("INQUIRY", "not a tape drive"))
            }
        })
        .map_err(|e| format!("{}: {}", e.step, e.error))?;
    let (c, name) = match what {
        Motion::Rewind => (cmd::rewind(), "REWIND"),
        Motion::Load => (cmd::load_unload(true), "LOAD"),
        Motion::Unload => (cmd::load_unload(false), "UNLOAD"),
    };
    tsend(t, Policy::ReadOnlyWithTapeMotion, &c, 0, name)
        .map(|_| format!("{name}: done"))
        .map_err(|e| format!("{}: {}", e.step, e.error))
}

#[derive(Debug, Clone)]
enum TapeCmd {
    Identify {
        dev: PathBuf,
        json: bool,
        allow_drive_state: bool,
    },
    Read {
        dev: PathBuf,
        opts: ReadOpts,
        json: bool,
    },
    Move {
        dev: PathBuf,
        what: Motion,
        allowed: bool,
    },
}

fn num(flag: &str, v: Option<&String>) -> Result<u64, String> {
    let v = v.ok_or_else(|| format!("{flag} needs a value"))?;
    v.parse::<u64>()
        .map_err(|_| format!("{flag}: {v:?} is not a number"))
}

fn parse(args: &[String]) -> Result<Option<TapeCmd>, String> {
    let Some(sub) = args.first() else {
        return Ok(None);
    };
    if matches!(sub.as_str(), "-h" | "--help" | "help") {
        return Ok(None);
    }
    let mut pos: Vec<&String> = Vec::new();
    let mut json = false;
    let mut ads = false;
    let mut motion = false;
    let mut o = ReadOpts::default();
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => json = true,
            "--allow-drive-state" => ads = true,
            "--allow-tape-motion" => motion = true,
            "--rewind" => o.rewind = true,
            "--variable" => o.variable = true,
            "--max-files" => o.max_files = Some(num(a, it.next())?.min(u64::from(u32::MAX)) as u32),
            "--buffer" => {
                let b = num(a, it.next())?;
                if !(1..=u64::from(MAX_BUFFER)).contains(&b) {
                    return Err(format!("--buffer must be 1 to {MAX_BUFFER} bytes"));
                }
                o.buffer = Some(b as u32);
            }
            "--retries" => o.retries = num(a, it.next())?.min(100) as u32,
            "--max-errors" => o.max_errors = num(a, it.next())?.clamp(1, 1_000_000) as u32,
            "--command-timeout" => {
                let ms = num(a, it.next())?;
                if !(1000..=3_600_000).contains(&ms) {
                    return Err("--command-timeout must be 1000 to 3600000 milliseconds".into());
                }
                o.timeout_ms = ms as u32;
            }
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            _ => pos.push(a),
        }
    }
    o.allow_tape_motion = motion;
    let dev = |i: usize, what: &str| {
        pos.get(i)
            .map(|p| PathBuf::from(p.as_str()))
            .ok_or_else(|| format!("tape {sub}: {what} is missing"))
    };
    let cmd = match sub.as_str() {
        "identify" => TapeCmd::Identify {
            dev: dev(0, "DEV")?,
            json,
            allow_drive_state: ads,
        },
        "read" => {
            o.out = dev(1, "OUTDIR")?;
            TapeCmd::Read {
                dev: dev(0, "DEV")?,
                opts: o,
                json,
            }
        }
        "rewind" | "load" | "unload" => TapeCmd::Move {
            dev: dev(0, "DEV")?,
            what: match sub.as_str() {
                "rewind" => Motion::Rewind,
                "load" => Motion::Load,
                _ => Motion::Unload,
            },
            allowed: motion,
        },
        other => return Err(format!("unknown tape command {other:?}")),
    };
    Ok(Some(cmd))
}

fn envelope<T: Serialize>(command: &str, dev: &Path, result: &T) -> String {
    crate::to_json(&serde_json::json!({
        "tool": crate::TOOL,
        "version": crate::VERSION,
        "command": command,
        "device": dev.display().to_string(),
        "result": result,
    }))
}

/// Run `tape ...` on an open transport (tests run it on a mock).
fn exec_on<T: Transport>(
    t: &mut T,
    c: &TapeCmd,
    stop: &dyn Fn() -> bool,
    live: &mut dyn Write,
) -> Done {
    match c {
        TapeCmd::Identify {
            dev,
            json,
            allow_drive_state,
        } => match identify(t, *allow_drive_state) {
            Ok(r) if *json => Done::ok(envelope("tape identify", dev, &r)),
            Ok(r) => Done::ok(format!(
                "Device:               {}\n{}",
                dev.display(),
                render_identify(&r)
            )),
            Err(e) => Done::fail(format!("tape identify: {}: {}", e.step, e.error)),
        },
        TapeCmd::Read { dev, opts, json } => match read(t, opts, stop, live) {
            Ok(mut r) => {
                for s in crate::stall::entries(t) {
                    r.notes.push(format!("drive stall: {}", s.describe()));
                }
                let out = if *json {
                    envelope("tape read", dev, &r)
                } else {
                    render_read(&r)
                };
                Done {
                    out,
                    err: String::new(),
                    code: u8::from(r.stopped_on_error),
                }
            }
            Err(e) => Done::fail(format!("tape read: {e}")),
        },
        TapeCmd::Move { what, allowed, .. } => match move_tape(t, *what, *allowed) {
            Ok(s) => Done::ok(s),
            Err(e) => Done::fail(e),
        },
    }
}

#[cfg(target_os = "linux")]
fn exec(c: &TapeCmd, stop: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    use drivesalvage_transport::linux::{DeviceKind, LinuxDevice};
    let dev = match c {
        TapeCmd::Identify { dev, .. } | TapeCmd::Read { dev, .. } | TapeCmd::Move { dev, .. } => {
            dev
        }
    };
    let d = match LinuxDevice::open(dev, DeviceKind::Tape) {
        Ok(d) => d,
        Err(e) => return Done::fail(format!("cannot open {}: {e}", dev.display())),
    };
    // Commands run on an I/O thread with a stall watchdog (crate::stall);
    // tape commands carry their own timeouts.
    let mut w = match crate::stall::watch(
        d,
        std::time::Duration::from_millis(u64::from(
            drivesalvage_transport::linux::DEFAULT_TIMEOUT_MS,
        )),
        None,
        sigint,
        crate::stall::Sink::Stderr,
    ) {
        Ok(w) => w,
        Err(e) => return Done::fail(e),
    };
    let done = exec_on(&mut w, c, stop, live);
    crate::stall::finish(done, &w)
}

#[cfg(not(target_os = "linux"))]
fn exec(_c: &TapeCmd, _stop: &dyn Fn() -> bool, _live: &mut dyn Write) -> Done {
    Done::fail("tape drives are only supported on Linux")
}

/// `drivesalvage tape ...` with a stop flag and a live log.
pub fn run_with(args: &[String], stop: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match parse(args) {
        Ok(None) => Done::ok(HELP.into()),
        Ok(Some(c)) => exec(&c, stop, live),
        Err(e) => Done {
            out: String::new(),
            err: format!("{e}\n\n{HELP}"),
            code: 2,
        },
    }
}

/// `drivesalvage tape ...` from the command line: Ctrl-C ends a read
/// cleanly (the map and report are written).
pub fn run(args: &[String]) -> Done {
    #[cfg(target_os = "linux")]
    if args.first().map(String::as_str) == Some("read") {
        let _ = drivesalvage_transport::linux::catch_sigint();
    }
    run_with(args, &sigint, &mut io::stderr())
}

fn sigint() -> bool {
    #[cfg(target_os = "linux")]
    {
        drivesalvage_transport::linux::sigint_received()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(test)]
mod tests;
