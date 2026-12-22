// SPDX-License-Identifier: GPL-3.0-or-later
//! The project's case log, `events.jsonl`: one JSON object per line,
//! `{"v":1,"ts":"...","event":"...","data":{...}}`, the line format of
//! `drivesalvage-image`'s case log. Append-only: each line is written with one
//! `write` on an `O_APPEND` file and then synced, so a crash leaves at most a torn
//! last line, which readers skip.
//!
//! Provenance: original code.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use drivesalvage_image::caselog::rfc3339_utc;
use serde_json::{json, Value};

/// Event line format version.
pub const EVENT_VERSION: u32 = 1;

/// An open event log.
#[derive(Debug)]
pub struct EventLog {
    file: File,
    path: PathBuf,
}

impl EventLog {
    /// Opens `path` for appending, creating it if needed.
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Ok(m) = std::fs::symlink_metadata(path) {
            if !m.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a regular file", path.display()),
                ));
            }
        }
        let file = OpenOptions::new().append(true).create(true).open(path)?;
        Ok(EventLog {
            file,
            path: path.to_path_buf(),
        })
    }

    /// The log's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one event stamped now.
    pub fn record(&mut self, event: &str, data: &Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(&json!({
            "v": EVENT_VERSION,
            "ts": rfc3339_utc(SystemTime::now()),
            "event": event,
            "data": data,
        }))
        .map_err(io::Error::other)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_data()
    }
}

/// What [`read_events`] found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Events {
    /// Parsed events, in order.
    pub events: Vec<Value>,
    /// Lines (1-based) that are not valid JSON objects, other than a torn last line.
    pub bad_lines: Vec<usize>,
    /// Whether the last line is incomplete (no newline and not valid JSON).
    pub torn_tail: bool,
}

/// Reads every event of `path`.
pub fn read_events(path: &Path) -> io::Result<Events> {
    let mut r = io::BufReader::new(File::open(path)?);
    let mut out = Events::default();
    let mut buf = Vec::new();
    let mut n = 0usize;
    loop {
        buf.clear();
        if r.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        n += 1;
        let complete = buf.last() == Some(&b'\n');
        let text = String::from_utf8_lossy(&buf);
        if text.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(text.trim()) {
            Ok(v) if v.is_object() => out.events.push(v),
            _ if !complete => out.torn_tail = true,
            _ => out.bad_lines.push(n),
        }
    }
    Ok(out)
}
