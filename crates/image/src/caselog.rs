// SPDX-License-Identifier: GPL-3.0-or-later
//! The case log: an append-only record of what was planned, checked and done for
//! one recovery case.
//!
//! # Format
//!
//! JSON Lines (one JSON object per line, UTF-8, `\n`-terminated). Each line is
//!
//! ```text
//! {"v":1,"ts":"2026-12-14T11:22:33.456Z","event":"plan","data":{...}}
//! ```
//!
//! - `v`: format version, currently 1;
//! - `ts`: UTC wall-clock time, RFC 3339 with milliseconds;
//! - `event`: one of the [`CaseEvent`] names;
//! - `data`: the event's payload, e.g. a [`crate::plan::PlanRecord`], a
//!   [`crate::safety::PreflightReport`], or for `smart-before` and `smart-after` a
//!   [`SmartSnapshot`] (written with [`CaseLog::record_smart`]).
//!
//! The file is opened with `O_APPEND` and never truncated or rewritten. Each entry
//! is written with one `write` call and then `fdatasync`ed, so an entry is either
//! complete or absent after a crash or power loss.
//!
//! # Provenance
//!
//! drivesalvage's own format. JSON from RFC 8259 via `serde_json`; timestamps from
//! RFC 3339; the days-to-civil-date conversion is the standard proleptic Gregorian
//! calendar arithmetic. Nothing here comes from ddrescue.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Case log format version.
pub const FORMAT_VERSION: u32 = 1;

/// What a case-log entry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum CaseEvent {
    /// The imaging plan and its generated commands.
    Plan,
    /// The safety pre-check report.
    Preflight,
    /// A SMART snapshot taken before imaging; the payload is a [`SmartSnapshot`].
    SmartBefore,
    /// A SMART snapshot taken after imaging; the payload is a [`SmartSnapshot`].
    SmartAfter,
    /// A ddrescue pass, or a pass of the native engine, was started.
    PassStarted,
    /// A ddrescue pass, or a pass of the native engine, ended.
    PassFinished,
    /// An imaging run started (engine, options, source, dest, mapfile).
    RunStarted,
    /// An imaging run stopped: finished, interrupted or failed, with the final
    /// statistics.
    RunStopped,
    /// Mapfile statistics.
    MapStats,
    /// A free-form note from the operator.
    Note,
    /// The source went away, was waited for, or came back (the payload is the
    /// engine event).
    Reconnect,
    /// A read timed out (the payload is the engine event).
    ReadTimeout,
    /// A host setting was changed or restored for the run (the payload is a
    /// [`crate::scsi_timeout::TimeoutChange`]).
    HostSetting,
    /// The identity of the source captured for `--wait-reconnect` (the payload
    /// is a [`crate::reconnect::DriveIdentity`] and the source size).
    SourceIdentity,
}

/// When a [`SmartSnapshot`] was taken, relative to imaging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SmartPhase {
    /// Before the first pass.
    Before,
    /// After the last pass.
    After,
}

impl SmartPhase {
    /// The case-log event that records a snapshot of this phase.
    pub fn event(self) -> CaseEvent {
        match self {
            SmartPhase::Before => CaseEvent::SmartBefore,
            SmartPhase::After => CaseEvent::SmartAfter,
        }
    }
}

/// The payload of [`CaseEvent::SmartBefore`] and [`CaseEvent::SmartAfter`]: the
/// drive's SMART data and logs as `drivesalvage logs --json` printed them.
///
/// The output is kept as an opaque JSON value, so this crate does not depend on the
/// CLI's report types and old case logs stay readable when they change. Comparing a
/// before and an after snapshot is left to the reader.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SmartSnapshot {
    /// The device the logs were read from, as given to `drivesalvage logs`.
    pub device: String,
    /// When the snapshot was taken: RFC 3339 UTC with milliseconds.
    pub taken_at: String,
    /// Version of the drivesalvage that read the logs.
    pub tool_version: String,
    /// The complete JSON output of `drivesalvage logs --json`.
    pub logs: serde_json::Value,
}

impl SmartSnapshot {
    /// A snapshot stamped with the current time.
    pub fn new(
        device: impl Into<String>,
        tool_version: impl Into<String>,
        logs: serde_json::Value,
    ) -> Self {
        SmartSnapshot::at(SystemTime::now(), device, tool_version, logs)
    }

    /// A snapshot with an explicit time.
    pub fn at(
        when: SystemTime,
        device: impl Into<String>,
        tool_version: impl Into<String>,
        logs: serde_json::Value,
    ) -> Self {
        SmartSnapshot {
            device: device.into(),
            taken_at: rfc3339_utc(when),
            tool_version: tool_version.into(),
            logs,
        }
    }

    /// Wrap the output of `drivesalvage logs --json`, taking the device and tool
    /// version from its envelope (`command`, `device` and `version`). Fails when the
    /// value is not the output of the `logs` command.
    pub fn from_logs_output(when: SystemTime, output: serde_json::Value) -> Result<Self, String> {
        if output.get("command").and_then(|c| c.as_str()) != Some("logs") {
            return Err("not the JSON output of `drivesalvage logs`".into());
        }
        let field = |k: &str| {
            output
                .get(k)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .ok_or_else(|| format!("`drivesalvage logs` output has no {k:?} string"))
        };
        let device = field("device")?;
        let version = field("version")?;
        Ok(SmartSnapshot::at(when, device, version, output))
    }
}

#[derive(Serialize)]
struct Entry<'a, T: Serialize + ?Sized> {
    v: u32,
    ts: String,
    event: CaseEvent,
    data: &'a T,
}

/// An open, append-only case log.
#[derive(Debug)]
pub struct CaseLog {
    file: File,
    path: PathBuf,
}

impl CaseLog {
    /// Open `path` for appending, creating it if needed. Refuses anything that is
    /// not a regular file, including symlinks to devices.
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Ok(m) = fs::metadata(path) {
            if !m.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("case log {} is not a regular file", path.display()),
                ));
            }
        }
        let file = OpenOptions::new().append(true).create(true).open(path)?;
        Ok(CaseLog {
            file,
            path: path.to_path_buf(),
        })
    }

    /// The log's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append an entry stamped with the current time.
    pub fn record<T: Serialize + ?Sized>(&mut self, event: CaseEvent, data: &T) -> io::Result<()> {
        self.record_at(SystemTime::now(), event, data)
    }

    /// Append an entry with an explicit timestamp.
    pub fn record_at<T: Serialize + ?Sized>(
        &mut self,
        when: SystemTime,
        event: CaseEvent,
        data: &T,
    ) -> io::Result<()> {
        let entry = Entry {
            v: FORMAT_VERSION,
            ts: rfc3339_utc(when),
            event,
            data,
        };
        let mut line = serde_json::to_string(&entry).map_err(io::Error::other)?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.file.sync_data()
    }

    /// Append a SMART snapshot as a `smart-before` or `smart-after` entry.
    pub fn record_smart(&mut self, phase: SmartPhase, snapshot: &SmartSnapshot) -> io::Result<()> {
        self.record(phase.event(), snapshot)
    }
}

/// Read every entry of a case log as JSON values, in order.
pub fn read_entries(path: &Path) -> io::Result<Vec<serde_json::Value>> {
    let f = io::BufReader::new(File::open(path)?);
    let mut out = Vec::new();
    for (i, line) in f.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let v = serde_json::from_str(&line).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} line {}: {e}", path.display(), i + 1),
            )
        })?;
        out.push(v);
    }
    Ok(out)
}

/// Format a time as RFC 3339 UTC with milliseconds, e.g. `2023-11-14T22:13:20.000Z`.
/// Times before 1970 are clamped to the epoch.
pub fn rfc3339_utc(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (y, m, day) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

/// Days since 1970-01-01 to (year, month, day) in the proleptic Gregorian calendar,
/// counting in 400-year eras of 146 097 days that start on 1 March.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468; // days from 0000-03-01 to 1970-01-01
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // day of era, 0..=146096
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // year of era
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year from 1 March
    let mp = (5 * doy + 2) / 153; // month from March, 0..=11
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(secs: u64, ms: u64) -> String {
        rfc3339_utc(UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_millis(ms))
    }

    #[test]
    fn timestamps() {
        assert_eq!(at(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(951_782_400, 5), "2000-02-29T00:00:00.005Z");
        assert_eq!(at(951_868_799, 999), "2000-02-29T23:59:59.999Z");
        assert_eq!(at(1_700_000_000, 0), "2023-11-14T22:13:20.000Z");
        assert_eq!(at(4_107_542_400, 0), "2100-03-01T00:00:00.000Z");
    }
}
