// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage quality <DEVICE>`: a disc quality scan with public MMC
//! commands only.
//!
//! - **CD, drive with C2 error pointers:** every sector is read with READ CD
//!   (all 2352 bytes plus the 294 bytes of C2 error bits, MMC-6 6.19 and
//!   Table 355). Each set bit marks a byte the drive's C2 decoder could not
//!   correct; the scan counts the flagged bytes and the sectors that have any.
//!   C1 counts (and Plextor/LiteOn-style C1/C2/CU scans) need vendor commands
//!   and are not available.
//! - **Everything else (DVD, BD, CDs without C2 pointers):** a read-speed and
//!   retry scan. DVD PI/PO and BD LDC/BIS error counts are only reported
//!   through vendor commands, which this tool does not send; instead every
//!   chunk is timed, a failed chunk is re-read sector by sector (with
//!   `--retries N` more attempts each), and zones where reading slows down to
//!   less than half of the neighbouring zones are listed.
//!
//! Bad areas are not read sector by sector to the end: after
//! [`SKIP_AFTER`] unreadable sectors in a row, or `--area-time S` seconds in
//! one bad area (from its first failed chunk to the next clean one), the
//! rest of the chunk is left unread and every further failed chunk of the
//! area is skipped with a jump that doubles (one chunk up to 1/128 of the
//! scan, at least one chunk, at most 65536 sectors). Those sectors are
//! counted as `unscanned_sectors`, not as unreadable; `--no-skip` reads
//! every one.
//!
//! The disc is split into `--zones N` equal zones; each zone, and the total,
//! carries the counts and the read speed, and a plain verdict sums it up.
//! `--graph OUT.svg` draws the speed and the errors per zone. No command
//! outside the read-only MMC allow-list is sent and no drive setting changes:
//! the drive reads at its own default speed.
//!
//! Provenance: our own design on public MMC-6 commands (READ CD with C2 error
//! pointers, READ (10)/(12)); speed factors per ECMA-130 (75 sectors/s at 1x),
//! ECMA-267 (DVD 1x = 11.08 Mbit/s user data) and the BD 1x rate of 36 Mbit/s.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use drivesalvage_core::mmc::MediaFamily;
use drivesalvage_transport::mmc::{C2Field, MmcCommand, ReadCdRequest};
use drivesalvage_transport::{Transport, TransportError};
use serde::Serialize;

use crate::optical::probe::{self, DriveReport};
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

pub mod svg;
#[cfg(test)]
mod tests;

/// Default zone count.
pub const DEFAULT_ZONES: u32 = 50;
/// Default extra attempts per sector after a failed chunk.
pub const DEFAULT_RETRIES: u32 = 2;
/// Default time limit per bad area (seconds).
pub const DEFAULT_AREA_TIME: u32 = 60;
/// Unreadable sectors in a row after which the rest of a bad area is skipped.
pub const SKIP_AFTER: u32 = 4;
const CD_RAW: usize = 2352;
const C2_LEN: usize = 294;
const USER: usize = 2048;

/// How to scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Method {
    /// C2 pointers on a CD that reports them, else read speed and retries.
    #[default]
    Auto,
    /// READ CD with C2 error pointers.
    C2,
    /// Read speed and retries.
    Speed,
}

/// `quality` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityArgs {
    pub device: PathBuf,
    pub json: bool,
    pub graph: Option<PathBuf>,
    pub zones: u32,
    pub range: Option<std::ops::Range<i64>>,
    pub method: Method,
    pub retries: u32,
    pub timeout_s: u32,
    /// Skip the rest of bad areas (see the module docs); `--no-skip` clears it.
    pub skip: bool,
    /// Seconds per bad area before the rest of it is skipped; 0: no limit.
    pub area_time_s: u32,
}

pub const HELP: &str = "\
drivesalvage quality <DEVICE> [--json] [--graph OUT.svg] [--zones N]
                     [--range FIRST..END] [--method auto|c2|speed]
                     [--retries N] [--timeout S] [--area-time S] [--no-skip]

Scans an optical disc for read errors, zone by zone, with public MMC read
commands only, and gives a plain verdict.

  CD with C2 pointers  READ CD with C2 error bits: flagged bytes and sectors
                       per zone (C1 counts need vendor commands: not shown)
  DVD, BD, other CDs   read speed and retries per zone (PI/PO and LDC/BIS
                       counts need vendor commands: not shown)

  --graph OUT.svg      draw read speed and errors per zone (a new file)
  --zones N            zones across the disc (default 50, 1 to 1000)
  --range A..B         scan only these LBAs
  --method M           auto (default), c2 or speed
  --retries N          extra attempts per sector of a failed chunk (default 2)
  --timeout S          per-command timeout in seconds (default 30)
  --area-time S        seconds in one bad area before the rest of it is
                       skipped (default 60; 0 = no limit)
  --no-skip            read every sector of bad areas; by default the rest of
                       a bad area is skipped after 4 unreadable sectors in a
                       row (or --area-time), and reported as not scanned

The drive reads at its default speed; no setting is changed and nothing is
written to the disc. See docs/QUALITY.md.
";

/// Parses `quality` arguments; `None` for `--help`.
pub fn parse(args: &[String]) -> Result<Option<QualityArgs>, String> {
    let mut a = QualityArgs {
        device: PathBuf::new(),
        json: false,
        graph: None,
        zones: DEFAULT_ZONES,
        range: None,
        method: Method::Auto,
        retries: DEFAULT_RETRIES,
        timeout_s: 30,
        skip: true,
        area_time_s: DEFAULT_AREA_TIME,
    };
    let mut device = None;
    let mut it = args.iter();
    while let Some(w) = it.next() {
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v.to_string())),
            _ => (w.as_str(), None),
        };
        let mut value = |n: &str| -> Result<String, String> {
            match &inline {
                Some(v) => Ok(v.clone()),
                None => it.next().cloned().ok_or(format!("{n} needs a value")),
            }
        };
        let num = |n: &str, v: String, lo: u32, hi: u32| -> Result<u32, String> {
            v.parse()
                .ok()
                .filter(|x| (lo..=hi).contains(x))
                .ok_or(format!("{n} must be {lo} to {hi}, not '{v}'"))
        };
        match flag {
            "-h" | "--help" => return Ok(None),
            "--json" => a.json = true,
            "--graph" => a.graph = Some(PathBuf::from(value("--graph")?)),
            "--zones" => a.zones = num("--zones", value("--zones")?, 1, 1000)?,
            "--retries" => a.retries = num("--retries", value("--retries")?, 0, 20)?,
            "--timeout" => a.timeout_s = num("--timeout", value("--timeout")?, 1, 3600)?,
            "--area-time" => a.area_time_s = num("--area-time", value("--area-time")?, 0, 86_400)?,
            "--no-skip" => a.skip = false,
            "--range" => a.range = Some(crate::optical::parse_range(&value("--range")?)?),
            "--method" => {
                a.method = match value("--method")?.as_str() {
                    "auto" => Method::Auto,
                    "c2" => Method::C2,
                    "speed" => Method::Speed,
                    o => return Err(format!("unknown --method '{o}' (auto, c2 or speed)")),
                }
            }
            f if f.starts_with('-') && f != "-" => {
                return Err(format!("quality: unknown option '{f}'"))
            }
            _ if device.is_none() => device = Some(PathBuf::from(w)),
            _ => return Err(format!("quality: unexpected argument '{w}'")),
        }
    }
    a.device = device.ok_or("quality: missing <DEVICE>")?;
    Ok(Some(a))
}

/// One zone of the scan.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Zone {
    /// First LBA (of the scanned sectors in the zone).
    pub first_lba: i64,
    /// One past the last LBA.
    pub end_lba: i64,
    /// Sectors scanned.
    pub sectors: u64,
    /// C2 method: bytes the C2 pointers flag.
    pub c2_bytes: u64,
    /// C2 method: sectors with any C2 flag.
    pub c2_sectors: u64,
    /// Read commands that failed (a chunk, or a single sector), including
    /// those a later attempt made good.
    pub failed_reads: u64,
    /// Sectors that read only after a failed single-sector attempt.
    pub retried_sectors: u64,
    /// Sectors that never read.
    pub unreadable_sectors: u64,
    /// Sectors the drive refused as the wrong kind (ILLEGAL REQUEST): not damage.
    pub skipped_sectors: u64,
    /// Sectors inside bad areas left unread (not in `sectors`).
    pub unscanned_sectors: u64,
    /// Sectors the scan plan gives the zone (0 when unknown). Those not in
    /// `sectors` were not scanned: skipped bad areas, or after a stop.
    pub planned_sectors: u64,
    /// Time spent reading the zone.
    pub seconds: f64,
    /// Read speed as a multiple of the medium's 1x rate (`None` without time).
    pub speed_x: Option<f64>,
}

impl Zone {
    /// Planned sectors that were not scanned (skipped bad areas, or the
    /// rest of the zone after a stop).
    pub fn not_scanned(&self) -> u64 {
        self.planned_sectors.saturating_sub(self.sectors)
    }
}

/// The totals.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Total {
    pub sectors: u64,
    pub c2_bytes: u64,
    pub c2_sectors: u64,
    pub failed_reads: u64,
    pub retried_sectors: u64,
    pub unreadable_sectors: u64,
    pub skipped_sectors: u64,
    /// Sectors inside bad areas left unread (not in `sectors`).
    pub unscanned_sectors: u64,
    pub seconds: f64,
    /// Average read speed (x).
    pub speed_x: Option<f64>,
    /// Most C2 bytes in one sector.
    pub max_c2_bytes_per_sector: u64,
}

/// How bad it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    Good,
    Fair,
    Poor,
    Damaged,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Good => "good",
            Level::Fair => "fair",
            Level::Poor => "poor",
            Level::Damaged => "damaged",
        }
    }
}

/// The verdict: a level and a sentence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verdict {
    pub level: Level,
    pub text: String,
}

/// A finished (or stopped) scan.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QualityReport {
    pub media: MediaFamily,
    pub method: Method,
    /// Read command used.
    pub read_command: &'static str,
    /// Drive vendor, product, revision.
    pub drive: String,
    /// LBA ranges scanned.
    pub ranges: Vec<[i64; 2]>,
    pub zones: Vec<Zone>,
    pub total: Total,
    /// Indexes of zones read at less than half the speed of their neighbours.
    pub slow_zones: Vec<usize>,
    pub verdict: Verdict,
    /// What the scan can and cannot see.
    pub notes: Vec<String>,
    /// Stopped by Ctrl-C before the end.
    pub stopped: bool,
}

/// Something that tells the time (tests use a fake clock).
pub trait Clock {
    fn now(&mut self) -> Duration;
}

/// The real clock.
pub struct WallClock(Instant);

impl WallClock {
    pub fn new() -> WallClock {
        WallClock(Instant::now())
    }
}

impl Default for WallClock {
    fn default() -> Self {
        WallClock::new()
    }
}

impl Clock for WallClock {
    fn now(&mut self) -> Duration {
        self.0.elapsed()
    }
}

/// Sectors per second at 1x.
fn one_x(media: MediaFamily) -> f64 {
    match media {
        // ECMA-130: 75 sectors per second.
        MediaFamily::Cd => 75.0,
        // ECMA-267: 11.08 Mbit/s of user data = 1 385 000 bytes/s.
        MediaFamily::Dvd | MediaFamily::HdDvd => 1_385_000.0 / USER as f64,
        // BD: 36 Mbit/s = 4 500 000 bytes/s.
        MediaFamily::Bd => 4_500_000.0 / USER as f64,
        _ => 75.0,
    }
}

/// The LBA ranges to scan: a CD's tracks (sessions' gaps left out), else the
/// whole capacity; cut to `only`.
pub fn scan_ranges(r: &DriveReport, only: Option<&std::ops::Range<i64>>) -> Vec<[i64; 2]> {
    let mut out: Vec<[i64; 2]> = Vec::new();
    if r.summary.media == MediaFamily::Cd {
        if let Some(toc) = &r.toc {
            for i in 0..toc.tracks.len() {
                if let Some((s, e)) = toc.track_range_in(i, &r.raw_toc_sessions, &r.tracks) {
                    match out.last_mut() {
                        Some(l) if l[1] == s => l[1] = e,
                        _ => out.push([s, e]),
                    }
                }
            }
        }
    }
    if out.is_empty() {
        if let Some(b) = r.blocks() {
            out.push([0, b as i64]);
        }
    }
    if let Some(o) = only {
        out = out
            .into_iter()
            .filter_map(|[s, e]| {
                let (s, e) = (s.max(o.start), e.min(o.end));
                (s < e).then_some([s, e])
            })
            .collect();
    }
    out
}

/// Bits set in C2 error pointers.
fn c2_count(c2: &[u8]) -> u64 {
    c2.iter().map(|b| u64::from(b.count_ones())).sum()
}

/// How one scan reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    /// READ CD, 2352 bytes, with or without the C2 field.
    Cd { c2: bool },
    /// READ (10), 2048 bytes.
    Read10,
}

impl Read {
    fn bytes(self) -> usize {
        match self {
            Read::Cd { c2: true } => CD_RAW + C2_LEN,
            Read::Cd { c2: false } => CD_RAW,
            Read::Read10 => USER,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Read::Cd { c2: true } => "READ CD (raw, C2 error pointers)",
            Read::Cd { c2: false } => "READ CD (raw)",
            Read::Read10 => "READ (10)",
        }
    }

    fn command(self, lba: i64, n: u32) -> MmcCommand {
        match self {
            Read::Cd { c2 } => MmcCommand::read_cd(
                lba as i32,
                n,
                ReadCdRequest::raw(if c2 { C2Field::Flags } else { C2Field::None }),
            ),
            Read::Read10 => MmcCommand::read10(lba as u32, n as u16),
        }
    }
}

/// One read's outcome.
enum Got {
    Data,
    /// ILLEGAL REQUEST: the wrong kind of sector, or past the end.
    Refused,
    Failed,
}

fn classify(r: Result<(), TransportError>) -> Result<Got, String> {
    match r {
        Ok(()) => Ok(Got::Data),
        Err(TransportError::Sense { key: 0x05, .. }) => Ok(Got::Refused),
        Err(TransportError::Sense { .. })
        | Err(TransportError::Host { .. })
        | Err(TransportError::ShortTransfer { .. })
        | Err(TransportError::Io(_)) => Ok(Got::Failed),
        // Policy refusals and bad requests are bugs here: stop.
        Err(e) => Err(format!("read refused: {e}")),
    }
}

struct Scanner<'a, T: Transport + ?Sized, C: Clock> {
    dev: &'a mut T,
    clock: &'a mut C,
    read: Read,
    retries: u32,
    zones: Vec<Zone>,
    /// Scan position of each range start (for the zone of an LBA).
    starts: Vec<(i64, i64, u64)>,
    total_sectors: u64,
    max_c2: u64,
    /// Skip the rest of bad areas.
    skip: bool,
    /// Time limit per bad area.
    area_limit: Option<Duration>,
    /// Unreadable sectors in a row.
    bad_run: u32,
    /// When the current bad area began (its first failed chunk).
    area_since: Option<Duration>,
    /// Next jump over a bad area; 0 until the area's first skip.
    jump: i64,
    chunk_len: i64,
    jump_max: i64,
}

impl<T: Transport + ?Sized, C: Clock> Scanner<'_, T, C> {
    fn zone_of(&self, lba: i64) -> usize {
        let pos = self
            .starts
            .iter()
            .find(|(s, e, _)| *s <= lba && lba < *e)
            .map_or(0, |(s, _, p)| p + (lba - s) as u64);
        // Zone z covers scan positions floor(z*T/n) .. floor((z+1)*T/n) (see
        // `scan`); the zone of `pos` is the last z with floor(z*T/n) <= pos,
        // i.e. z*T < (pos+1)*n. Plain floor(pos*n/T) disagrees with those
        // edges when n does not divide T and counts a sector in the zone
        // before its own.
        let n = self.zones.len() as u64;
        (((pos + 1) * n - 1) / self.total_sectors.max(1)).min(n - 1) as usize
    }

    fn run(&mut self, lba: i64, n: u32, buf: &mut [u8]) -> Result<(Got, f64), String> {
        let t0 = self.clock.now();
        let r = self.dev.mmc_in(&self.read.command(lba, n), buf).map(|_| ());
        let dt = self.clock.now().saturating_sub(t0).as_secs_f64();
        Ok((classify(r)?, dt))
    }

    fn sector_data(&mut self, lba: i64, data: &[u8]) {
        let z = self.zone_of(lba);
        let zone = &mut self.zones[z];
        zone.sectors += 1;
        if self.read == (Read::Cd { c2: true }) {
            let c = c2_count(&data[CD_RAW..CD_RAW + C2_LEN]);
            if c > 0 {
                zone.c2_sectors += 1;
                zone.c2_bytes += c;
                self.max_c2 = self.max_c2.max(c);
            }
        }
    }

    fn time(&mut self, lba: i64, n: u32, dt: f64) {
        for i in 0..i64::from(n) {
            let z = self.zone_of(lba + i);
            self.zones[z].seconds += dt / f64::from(n);
        }
    }

    /// Whether the rest of the current bad area is to be skipped.
    fn in_bad_area(&mut self) -> bool {
        if !self.skip {
            return false;
        }
        if self.bad_run >= SKIP_AFTER {
            return true;
        }
        match (self.area_limit, self.area_since) {
            (Some(lim), Some(t0)) => self.clock.now().saturating_sub(t0) >= lim,
            _ => false,
        }
    }

    /// Leaves `from..` unread: to `chunk_end` the first time in an area, then
    /// one doubling jump further each time. Returns where to go on.
    fn skip_from(&mut self, from: i64, chunk_end: i64, range_end: i64) -> i64 {
        let next = if self.jump == 0 {
            self.jump = self.chunk_len;
            chunk_end
        } else {
            let n = (chunk_end + self.jump).min(range_end);
            self.jump = (self.jump * 2).min(self.jump_max);
            n
        }
        .clamp(from, range_end);
        for l in from..next {
            let z = self.zone_of(l);
            self.zones[z].unscanned_sectors += 1;
        }
        next
    }

    /// Reads `lba..lba+n` as one chunk, then sector by sector if it fails,
    /// unless the scan is inside a bad area. Returns where to go on.
    fn chunk(&mut self, lba: i64, n: u32, range_end: i64) -> Result<i64, String> {
        let bs = self.read.bytes();
        let end = lba + i64::from(n);
        let mut buf = vec![0u8; bs * n as usize];
        let (got, dt) = self.run(lba, n, &mut buf)?;
        self.time(lba, n, dt);
        match got {
            Got::Data => {
                for i in 0..n as usize {
                    let d = buf[i * bs..(i + 1) * bs].to_vec();
                    self.sector_data(lba + i as i64, &d);
                }
                // A clean chunk ends the bad area.
                self.bad_run = 0;
                self.area_since = None;
                self.jump = 0;
                return Ok(end);
            }
            Got::Refused if n == 1 => {
                let z = self.zone_of(lba);
                self.zones[z].sectors += 1;
                self.zones[z].skipped_sectors += 1;
                return Ok(end);
            }
            Got::Failed => {
                let z = self.zone_of(lba);
                self.zones[z].failed_reads += 1;
                if self.area_since.is_none() {
                    self.area_since = Some(self.clock.now());
                }
                if self.in_bad_area() {
                    return Ok(self.skip_from(lba, end, range_end));
                }
            }
            Got::Refused => {}
        }
        let firsts: Vec<(i64, u32)> = if n == 1 && matches!(got, Got::Failed) {
            // The chunk was this sector: its first attempt has been made.
            vec![(lba, 1)]
        } else {
            (lba..end).map(|l| (l, 0)).collect()
        };
        for (l, tried) in firsts {
            if self.single(l, tried)? {
                self.bad_run = 0;
            } else {
                self.bad_run += 1;
            }
            if l + 1 < end && self.in_bad_area() {
                return Ok(self.skip_from(l + 1, end, range_end));
            }
        }
        Ok(end)
    }

    /// Reads one sector after its chunk failed; `tried` attempts were made.
    /// `false` when it stayed unreadable.
    fn single(&mut self, l: i64, tried: u32) -> Result<bool, String> {
        let bs = self.read.bytes();
        let mut one = vec![0u8; bs];
        {
            let mut done = false;
            for attempt in tried..=self.retries {
                let (got, dt) = self.run(l, 1, &mut one)?;
                self.time(l, 1, dt);
                match got {
                    Got::Data => {
                        let d = one.clone();
                        self.sector_data(l, &d);
                        if attempt > 0 {
                            let z = self.zone_of(l);
                            self.zones[z].retried_sectors += 1;
                        }
                        done = true;
                        break;
                    }
                    Got::Refused => {
                        let z = self.zone_of(l);
                        self.zones[z].sectors += 1;
                        self.zones[z].skipped_sectors += 1;
                        done = true;
                        break;
                    }
                    Got::Failed => {
                        let z = self.zone_of(l);
                        self.zones[z].failed_reads += 1;
                    }
                }
            }
            if !done {
                let z = self.zone_of(l);
                self.zones[z].sectors += 1;
                self.zones[z].unreadable_sectors += 1;
            }
            Ok(done)
        }
    }
}

/// Zones read at less than half the median speed of up to three zones on
/// either side. The first zone (spin-up) and zones without time are left out.
pub fn slow_zones(zones: &[Zone]) -> Vec<usize> {
    let speed: Vec<Option<f64>> = zones.iter().map(|z| z.speed_x).collect();
    let mut out = Vec::new();
    for i in 1..zones.len() {
        let Some(s) = speed[i] else { continue };
        let mut near: Vec<f64> = (i.saturating_sub(3)..(i + 4).min(zones.len()))
            .filter(|&j| j != i && j != 0)
            .filter_map(|j| speed[j])
            .collect();
        if near.len() < 2 {
            continue;
        }
        near.sort_by(f64::total_cmp);
        let median = near[near.len() / 2];
        if s < 0.5 * median {
            out.push(i);
        }
    }
    out
}

fn sectors(n: u64) -> String {
    format!("{n} sector{}", if n == 1 { "" } else { "s" })
}

/// The plain verdict.
pub fn verdict(method: Method, t: &Total, slow: usize) -> Verdict {
    let pct = |n: u64| 100.0 * n as f64 / t.sectors.max(1) as f64;
    if t.unreadable_sectors > 0 {
        let unscanned = if t.unscanned_sectors > 0 {
            format!(
                " ({} more inside the bad areas were skipped without reading)",
                sectors(t.unscanned_sectors)
            )
        } else {
            String::new()
        };
        return Verdict {
            level: Level::Damaged,
            text: format!(
                "damaged: {} could not be read{unscanned}. Copy the disc now (optical recover \
                 with several drives); do not keep it as the only copy.",
                sectors(t.unreadable_sectors)
            ),
        };
    }
    let redo = if t.failed_reads > 0 {
        format!(
            " {} read commands failed and succeeded when repeated.",
            t.failed_reads
        )
    } else {
        String::new()
    };
    if method == Method::C2 {
        if t.c2_sectors == 0 && t.retried_sectors == 0 && t.failed_reads == 0 {
            return Verdict {
                level: Level::Good,
                text: "good: every sector read without C2 errors.".into(),
            };
        }
        let level = if pct(t.c2_sectors) >= 1.0 || t.retried_sectors > 0 {
            Level::Poor
        } else {
            Level::Fair
        };
        return Verdict {
            level,
            text: format!(
                "{}: {} ({:.2}%) with C2 errors ({} bytes), {} read only on a retry; every \
                 sector was read.{redo} {}",
                level.name(),
                sectors(t.c2_sectors),
                pct(t.c2_sectors),
                t.c2_bytes,
                sectors(t.retried_sectors),
                if level == Level::Poor {
                    "Copy the disc soon."
                } else {
                    "Readable now; scan again later to see whether it gets worse."
                }
            ),
        };
    }
    if t.retried_sectors > 0 {
        return Verdict {
            level: Level::Poor,
            text: format!(
                "poor: {} read only on a retry; every sector was read. Copy the disc soon.",
                sectors(t.retried_sectors)
            ),
        };
    }
    if t.failed_reads > 0 {
        return Verdict {
            level: Level::Fair,
            text: format!(
                "fair: every sector was read, but{redo} Copy the disc, and scan again later."
            ),
        };
    }
    if slow > 0 {
        return Verdict {
            level: Level::Fair,
            text: format!(
                "fair: every sector read without retries, but the drive slowed down in {slow} \
                 zone(s), often a sign of marginal areas. Copy it, and scan again later."
            ),
        };
    }
    Verdict {
        level: Level::Good,
        text: "good: every sector read at a steady speed without retries.".into(),
    }
}

/// Runs the scan on an open transport. `max_transfer` is the kernel's limit
/// in bytes, if known; `stop` ends it early.
pub fn scan<T: Transport + ?Sized, C: Clock>(
    dev: &mut T,
    a: &QualityArgs,
    max_transfer: Option<usize>,
    stop: &dyn Fn() -> bool,
    clock: &mut C,
) -> Result<QualityReport, String> {
    let r = probe::probe(dev)?;
    if !r.ready {
        return Err("no disc, or the drive is not ready".into());
    }
    let media = r.summary.media;
    let c2_ok =
        media == MediaFamily::Cd && r.summary.raw_cd_read && r.summary.c2_pointers == Some(true);
    let method = match a.method {
        Method::Auto if c2_ok => Method::C2,
        Method::Auto => Method::Speed,
        Method::C2 if !c2_ok => {
            return Err(if media == MediaFamily::Cd {
                "--method c2: the drive reports no C2 error pointers (or no raw READ CD); use \
                 --method speed"
                    .into()
            } else {
                "--method c2 is for CDs only; DVD and BD are scanned by read speed and retries"
                    .into()
            })
        }
        m => m,
    };
    let ranges = scan_ranges(&r, a.range.as_ref());
    let total_sectors: u64 = ranges.iter().map(|[s, e]| (e - s) as u64).sum();
    if total_sectors == 0 {
        return Err("nothing to scan: the disc has no readable range (blank?)".into());
    }
    let last = ranges.last().map_or(0, |r| r[1]);
    let read = match (method, media) {
        (Method::C2, _) => Read::Cd { c2: true },
        (_, MediaFamily::Cd) if r.summary.raw_cd_read => Read::Cd { c2: false },
        _ if last > i64::from(u32::MAX) => return Err("the disc is too large to address".into()),
        _ => Read::Read10,
    };
    // 64 KiB chunks for 2048-byte reads; 26 raw CD sectors (as rippers use)
    // otherwise, within the kernel's limit.
    let want = if read.bytes() == USER { 32 } else { 26 };
    let chunk = max_transfer
        .map_or(want, |m| (m / read.bytes()).clamp(1, want))
        .max(1) as u32;

    let n = (a.zones as u64).min(total_sectors) as usize;
    let mut starts = Vec::new();
    let mut pos = 0u64;
    for [s, e] in &ranges {
        starts.push((*s, *e, pos));
        pos += (e - s) as u64;
    }
    let mut zones = vec![Zone::default(); n];
    for (zi, z) in zones.iter_mut().enumerate() {
        // The LBA at scan positions zi*total/n and (zi+1)*total/n.
        let at = |p: u64| -> i64 {
            starts
                .iter()
                .rev()
                .find(|(_, _, q)| *q <= p)
                .map_or(0, |(s, e, q)| (*s + (p - q) as i64).min(*e))
        };
        z.planned_sectors =
            (zi as u64 + 1) * total_sectors / n as u64 - zi as u64 * total_sectors / n as u64;
        z.first_lba = at(zi as u64 * total_sectors / n as u64);
        z.end_lba = if zi + 1 == n {
            last
        } else {
            at((zi as u64 + 1) * total_sectors / n as u64)
        };
    }
    let mut sc = Scanner {
        dev,
        clock,
        read,
        retries: a.retries,
        zones,
        starts,
        total_sectors,
        max_c2: 0,
        skip: a.skip,
        area_limit: (a.area_time_s > 0).then(|| Duration::from_secs(u64::from(a.area_time_s))),
        bad_run: 0,
        area_since: None,
        jump: 0,
        chunk_len: i64::from(chunk),
        jump_max: ((total_sectors / 128) as i64)
            .clamp(i64::from(chunk), 65_536.max(i64::from(chunk))),
    };
    let mut stopped = false;
    'outer: for [s, e] in &ranges {
        let mut lba = *s;
        while lba < *e {
            if stop() {
                stopped = true;
                break 'outer;
            }
            let k = (chunk as i64).min(e - lba) as u32;
            lba = sc.chunk(lba, k, *e)?;
        }
    }
    let one = one_x(media);
    let mut zones = sc.zones;
    let mut t = Total {
        max_c2_bytes_per_sector: sc.max_c2,
        ..Total::default()
    };
    for z in &mut zones {
        let read = z.sectors - z.unreadable_sectors - z.skipped_sectors;
        z.speed_x = (z.seconds > 0.0 && read > 0).then_some(read as f64 / z.seconds / one);
        t.sectors += z.sectors;
        t.c2_bytes += z.c2_bytes;
        t.c2_sectors += z.c2_sectors;
        t.failed_reads += z.failed_reads;
        t.retried_sectors += z.retried_sectors;
        t.unreadable_sectors += z.unreadable_sectors;
        t.skipped_sectors += z.skipped_sectors;
        t.unscanned_sectors += z.unscanned_sectors;
        t.seconds += z.seconds;
    }
    let readable = t.sectors - t.unreadable_sectors - t.skipped_sectors;
    t.speed_x = (t.seconds > 0.0 && readable > 0).then_some(readable as f64 / t.seconds / one);
    let slow = if method == Method::Speed {
        slow_zones(&zones)
    } else {
        Vec::new()
    };
    let mut notes = Vec::new();
    match (method, media) {
        (Method::C2, _) => notes.push(
            "C2 counts come from the drive's C2 error pointers (READ CD). C1 counts need vendor \
             commands and are not shown. Drives count C2 differently: compare scans made with \
             the same drive."
                .to_string(),
        ),
        (_, MediaFamily::Dvd | MediaFamily::HdDvd) => notes.push(
            "DVD PI/PO error counts need vendor commands, which this tool does not send; this \
             is a read-speed and retry scan instead."
                .into(),
        ),
        (_, MediaFamily::Bd) => notes.push(
            "BD LDC/BIS error counts need vendor commands, which this tool does not send; this \
             is a read-speed and retry scan instead."
                .into(),
        ),
        (_, MediaFamily::Cd) => notes.push(
            "The drive reports no C2 error pointers for this disc (or --method speed): a \
             read-speed and retry scan."
                .into(),
        ),
        _ => notes.push("A read-speed and retry scan.".into()),
    }
    notes.push(
        "The drive reads at its default speed and corrects what it can by itself; a good scan \
         with one drive does not promise that every drive reads the disc."
            .into(),
    );
    if t.skipped_sectors > 0 {
        notes.push(format!(
            "{} sectors were refused as the wrong kind (ILLEGAL REQUEST); they are not counted \
             as damage",
            t.skipped_sectors
        ));
    }
    if t.unscanned_sectors > 0 {
        notes.push(format!(
            "{} inside bad areas were skipped without reading (after {SKIP_AFTER} unreadable \
             sectors in a row{}); they are not counted as unreadable. --no-skip reads every \
             sector, which can take hours on a damaged disc",
            sectors(t.unscanned_sectors),
            if a.area_time_s > 0 {
                format!(", or {} s in one bad area", a.area_time_s)
            } else {
                String::new()
            }
        ));
    }
    if stopped {
        notes.push("stopped before the end: the counts cover the sectors scanned".into());
    }
    let v = verdict(method, &t, slow.len());
    let i = &r.inquiry;
    Ok(QualityReport {
        media,
        method,
        read_command: read.name(),
        drive: format!(
            "{} {} {}",
            i.vendor.trim(),
            i.product.trim(),
            i.revision.trim()
        ),
        ranges,
        zones,
        total: t,
        slow_zones: slow,
        verdict: v,
        notes,
        stopped,
    })
}

fn media_name(m: MediaFamily) -> &'static str {
    match m {
        MediaFamily::Cd => "CD",
        MediaFamily::Dvd => "DVD",
        MediaFamily::Bd => "BD",
        MediaFamily::HdDvd => "HD DVD",
        MediaFamily::Other => "other",
        MediaFamily::None => "none",
    }
}

/// The text report.
pub fn render(device: &std::path::Path, q: &QualityReport) -> String {
    let mut o = String::new();
    line(&mut o, "Device", device.display());
    line(&mut o, "Drive", &q.drive);
    line(&mut o, "Medium", media_name(q.media));
    line(
        &mut o,
        "Method",
        match q.method {
            Method::C2 => "C2 error pointers",
            _ => "read speed and retries",
        },
    );
    line(&mut o, "Read command", q.read_command);
    let t = &q.total;
    line(&mut o, "Sectors scanned", t.sectors);
    if q.method == Method::C2 {
        line(
            &mut o,
            "C2 errors",
            format!(
                "{}, {} bytes (at most {} in one sector)",
                sectors(t.c2_sectors),
                t.c2_bytes,
                t.max_c2_bytes_per_sector
            ),
        );
    }
    line(&mut o, "Failed reads", t.failed_reads);
    line(&mut o, "Read on a retry", t.retried_sectors);
    line(&mut o, "Unreadable", t.unreadable_sectors);
    if t.unscanned_sectors > 0 {
        line(&mut o, "Not scanned (bad areas)", t.unscanned_sectors);
    }
    if t.skipped_sectors > 0 {
        line(&mut o, "Wrong kind (skipped)", t.skipped_sectors);
    }
    if let Some(s) = t.speed_x {
        line(
            &mut o,
            "Average speed",
            format!("{s:.1}x ({:.0} s)", t.seconds),
        );
    }
    if !q.slow_zones.is_empty() {
        let z: Vec<String> = q
            .slow_zones
            .iter()
            .map(|&i| format!("{}..{}", q.zones[i].first_lba, q.zones[i].end_lba))
            .collect();
        line(&mut o, "Slow zones (LBA)", z.join(", "));
    }
    o.push_str("\nZone  LBA                  ");
    o.push_str(if q.method == Method::C2 {
        "C2 sectors  C2 bytes  retried  unreadable  speed\n"
    } else {
        "retried  unreadable  speed\n"
    });
    for (i, z) in q.zones.iter().enumerate() {
        let speed = z.speed_x.map_or("-".to_string(), |s| format!("{s:.1}x"));
        let range = format!("{}..{}", z.first_lba, z.end_lba);
        if q.method == Method::C2 {
            o.push_str(&format!(
                "{i:>4}  {range:<20} {:>10}  {:>8}  {:>7}  {:>10}  {speed:>5}\n",
                z.c2_sectors, z.c2_bytes, z.retried_sectors, z.unreadable_sectors
            ));
        } else {
            o.push_str(&format!(
                "{i:>4}  {range:<20} {:>7}  {:>10}  {speed:>5}\n",
                z.retried_sectors, z.unreadable_sectors
            ));
        }
    }
    o.push('\n');
    line(&mut o, "Verdict", &q.verdict.text);
    for n in &q.notes {
        line(&mut o, "Note", n);
    }
    o
}

#[derive(Serialize)]
struct Out<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    device: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    graph: Option<String>,
    result: &'a QualityReport,
}

/// `quality` on an open transport: scan, write the graph, render.
pub fn quality_with<T: Transport + ?Sized, C: Clock>(
    dev: &mut T,
    a: &QualityArgs,
    max_transfer: Option<usize>,
    stop: &dyn Fn() -> bool,
    clock: &mut C,
) -> Done {
    if let Some(g) = &a.graph {
        if let Err(e) = crate::files::check_new_output("graph", g, &[]) {
            return Done::fail(e);
        }
    }
    let q = match scan(dev, a, max_transfer, stop, clock) {
        Ok(q) => q,
        Err(e) => return Done::fail(e),
    };
    if let Some(g) = &a.graph {
        let title = format!("{} quality scan: {}", media_name(q.media), q.drive);
        if let Err(e) = crate::files::write_new("graph", g, svg::render(&q, &title).as_bytes()) {
            return Done::fail(e);
        }
    }
    let out = if a.json {
        to_json(&Out {
            tool: TOOL,
            version: VERSION,
            command: "quality",
            device: a.device.display().to_string(),
            graph: a.graph.as_ref().map(|g| g.display().to_string()),
            result: &q,
        })
    } else {
        let mut o = render(&a.device, &q);
        if let Some(g) = &a.graph {
            line(&mut o, "Graph", g.display());
        }
        o
    };
    Done {
        out,
        err: String::new(),
        // 0 good or fair, 1 poor or damaged, 130 stopped.
        code: if q.stopped {
            130
        } else {
            u8::from(matches!(q.verdict.level, Level::Poor | Level::Damaged))
        },
    }
}

/// `drivesalvage quality ...`.
pub fn run(args: &[String]) -> Done {
    match parse(args) {
        Ok(None) => Done::ok(HELP.to_string()),
        Ok(Some(a)) => run_device(&a),
        Err(e) => Done {
            out: String::new(),
            err: format!("{e}\n\n{HELP}"),
            code: 2,
        },
    }
}

#[cfg(target_os = "linux")]
fn run_device(a: &QualityArgs) -> Done {
    use drivesalvage_transport::linux::{catch_sigint, sigint_received};
    let mut d = match crate::optical::open_device(&a.device, a.timeout_s) {
        Ok(d) => d,
        Err(e) => return Done::fail(e),
    };
    if let Err(e) = catch_sigint() {
        return Done::fail(format!("cannot install the Ctrl-C handler: {e}"));
    }
    let max = d.max_transfer_bytes();
    quality_with(&mut d, a, max, &sigint_received, &mut WallClock::new())
}

#[cfg(not(target_os = "linux"))]
fn run_device(a: &QualityArgs) -> Done {
    Done::fail(format!(
        "{}: device access is only implemented on Linux",
        a.device.display()
    ))
}
