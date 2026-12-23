// SPDX-License-Identifier: GPL-3.0-or-later
//! A drive that stops answering: the CLI side of the transport's stall
//! watchdog ([`drivesalvage_transport::watchdog`]).
//!
//! Read commands that drive a device (`optical read`, `optical recover`,
//! `image --command-timeout`, `tape read`) send their commands through a
//! [`Watched`] transport. While a command is out longer than its timeout
//! plus the stall grace (`--stall-grace S`, or the environment variable
//! `DRIVESALVAGE_STALL_GRACE`; default 60 s), they report it:
//!
//! - `--progress jsonl`: a line
//!   `{"type":"stall","phase":"stalled","command":"READ CD","opcode":190,
//!   "lba":1234,"seconds":95,"timeout_s":30}`, repeated every 10 s while it
//!   lasts, then one with `"phase":"answered"` or `"abandoned"`;
//! - otherwise a message on standard error: "drive not answering for 95 s
//!   (READ CD at LBA 1234, timeout 30 s); the kernel has not returned the
//!   command ...".
//!
//! Ctrl-C (or the app's Stop) during a stall ends the wait: the run saves
//! its store, project or map and ends with [`EXIT_STALLED`]. The stalls are
//! in the run's report (`stalls`) and in a project's case log (`drive-stall`
//! events). See docs/STALLS.md.
//!
//! Provenance: original code.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use drivesalvage_transport::watchdog::{parse_grace, StallConfig, StallOutcome, StallPhase};
use drivesalvage_transport::{StallNotice, StallRecord, Transport, TransportError, Watched};
use serde::Serialize;

/// Exit status of a run that stopped while the drive was not answering (a
/// command still out in the kernel).
pub const EXIT_STALLED: u8 = 3;

/// A stalled command in a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StallEntry {
    /// Allow-list name of the command.
    pub command: String,
    pub opcode: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lba: Option<u64>,
    /// The command's own timeout, milliseconds.
    pub timeout_ms: u64,
    /// How long it was out, milliseconds.
    pub waited_ms: u64,
    /// `answered` (it came back late) or `abandoned` (the run stopped
    /// waiting; the kernel still held it).
    pub outcome: &'static str,
}

impl From<&StallRecord> for StallEntry {
    fn from(r: &StallRecord) -> Self {
        StallEntry {
            command: r.command.to_string(),
            opcode: r.opcode,
            lba: r.lba,
            timeout_ms: r.timeout_ms,
            waited_ms: r.waited_ms,
            outcome: r.outcome.as_str(),
        }
    }
}

impl StallEntry {
    pub fn abandoned(&self) -> bool {
        self.outcome == StallOutcome::Abandoned.as_str()
    }

    /// One line for a human report.
    pub fn describe(&self) -> String {
        let at = self.lba.map(|l| format!(" at LBA {l}")).unwrap_or_default();
        let (waited, timeout) = (
            self.waited_ms.div_ceil(1000),
            self.timeout_ms.div_ceil(1000),
        );
        match self.outcome {
            "abandoned" => format!(
                "{}{at}: no answer after {waited} s (timeout {timeout} s); the run stopped \
                 waiting",
                self.command
            ),
            _ => format!(
                "{}{at}: answered after {waited} s (timeout {timeout} s)",
                self.command
            ),
        }
    }
}

/// The stalls a transport recorded.
pub fn entries<T: Transport + ?Sized>(dev: &T) -> Vec<StallEntry> {
    dev.stall_records().iter().map(StallEntry::from).collect()
}

/// The JSON line of a stall report (`--progress jsonl`, docs/PROGRESS.md).
pub fn notice_json(n: &StallNotice) -> serde_json::Value {
    serde_json::json!({
        "type": "stall",
        "phase": n.phase.as_str(),
        "command": n.command,
        "opcode": n.opcode,
        "lba": n.lba,
        "seconds": n.waited.as_secs(),
        "timeout_s": n.timeout.as_secs(),
        "message": n.message(),
    })
}

/// Where stall reports go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sink {
    /// JSON lines on standard output (with the progress stream).
    Jsonl,
    /// Human messages on standard error.
    Stderr,
    /// Only [`current`] (an app polls it).
    Quiet,
}

/// The observer for `sink`. It also keeps the process-wide [`current`]
/// stall up to date.
pub fn observer(sink: Sink) -> impl FnMut(&StallNotice) + Send + 'static {
    move |n| {
        set_current(n);
        match sink {
            Sink::Jsonl => {
                let mut o = std::io::stdout().lock();
                let _ = writeln!(o, "{}", notice_json(n));
                let _ = o.flush();
            }
            Sink::Stderr => eprintln!("drivesalvage: {}", n.message()),
            Sink::Quiet => {}
        }
    }
}

/// The drive that is not answering right now, process-wide (for an app's
/// status line, which polls it).
static CURRENT: Mutex<Option<(StallNotice, Instant)>> = Mutex::new(None);

/// A stop request for stalled commands from an app (its Stop button).
static STOP: AtomicBool = AtomicBool::new(false);

fn set_current(n: &StallNotice) {
    let mut g = CURRENT.lock().unwrap_or_else(|p| p.into_inner());
    *g = (n.phase == StallPhase::Stalled).then(|| (n.clone(), Instant::now()));
}

/// The stall in progress, if a watched command is stalled now, with the
/// time it has been out (counted on from its last report).
pub fn current() -> Option<StallNotice> {
    let g = CURRENT.lock().unwrap_or_else(|p| p.into_inner());
    g.as_ref().map(|(n, at)| {
        let mut n = n.clone();
        n.waited += at.elapsed();
        n
    })
}

/// The status-line text of [`current`], e.g. "drive not answering for 95 s
/// (READ CD at LBA 1234, timeout 30 s); ...".
pub fn current_message() -> Option<String> {
    current().map(|n| n.message())
}

/// Asks every watched transport of this process to stop waiting for a
/// stalled command (an app's Stop; Ctrl-C does the same on the command
/// line). Commands within their own timeout are not affected.
pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

/// Clears [`request_stop`] (an app does this when it starts a run).
pub fn clear_stop() {
    STOP.store(false, Ordering::SeqCst);
}

/// Whether [`request_stop`] was called.
pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// The stall configuration: `grace_s` if given (an option), else the
/// environment's, else the default.
pub fn config(grace_s: Option<u64>) -> StallConfig {
    let mut c = StallConfig::from_env();
    if let Some(s) = grace_s {
        c.grace = Duration::from_secs(s);
    }
    c
}

/// `--stall-grace S`.
pub fn parse_grace_option(v: &str) -> Result<u64, String> {
    parse_grace(v).map_err(|e| format!("--stall-grace: {e}"))
}

/// `dev` on a worker thread with the stall watchdog: commands without their
/// own timeout use `timeout`; `cancel` is the run's stop request (an app's
/// [`request_stop`] counts too).
pub fn watch<T: Transport + Send + 'static>(
    dev: T,
    timeout: Duration,
    grace_s: Option<u64>,
    cancel: impl Fn() -> bool + Send + 'static,
    sink: Sink,
) -> Result<Watched<T>, String> {
    Watched::new(dev)
        .map(|w| {
            w.with_config(config(grace_s))
                .with_timeout(timeout)
                .with_cancel(move || cancel() || stop_requested())
                .with_observer(observer(sink))
        })
        .map_err(|e| format!("cannot start the I/O thread: {e}"))
}

/// A run's outcome after the transport was given up on (also outside the
/// read loop, e.g. while probing the drive): [`EXIT_STALLED`] and the
/// advice, unless the run already says so.
pub fn finish<T: Transport + ?Sized>(mut d: crate::Done, dev: &T) -> crate::Done {
    if d.code != EXIT_STALLED
        && dev
            .stall_records()
            .iter()
            .any(|r| r.outcome == StallOutcome::Abandoned)
    {
        d.code = EXIT_STALLED;
        if !d.err.is_empty() {
            d.err.push('\n');
        }
        d.err.push_str(&format!("stopped: {}", advice()));
    }
    d
}

/// Whether `e` is the watchdog giving up on a command.
pub fn is_stall(e: &TransportError) -> bool {
    matches!(e, TransportError::Stalled { .. })
}

/// The text that ends a run stopped during a stall, for its error output.
pub fn advice() -> &'static str {
    "the drive stopped answering and a command is still held by the kernel. Unplug and \
     replug the drive (or its USB bridge), or power-cycle it, then re-run to resume; if the \
     drive hangs at the same place again, re-run with --range to read around it. This \
     process may not exit until the kernel gives the command up (see docs/STALLS.md)"
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_transport::watchdog::{StallOutcome, StallPhase};

    #[test]
    fn entries_and_lines() {
        let r = StallRecord {
            command: "READ CD",
            opcode: 0xbe,
            lba: Some(1234),
            timeout_ms: 30_000,
            waited_ms: 95_500,
            outcome: StallOutcome::Abandoned,
        };
        let e = StallEntry::from(&r);
        assert!(e.abandoned());
        assert_eq!(
            e.describe(),
            "READ CD at LBA 1234: no answer after 96 s (timeout 30 s); the run stopped waiting"
        );
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["outcome"], "abandoned");
        assert_eq!(v["lba"], 1234);
        let n = StallNotice {
            phase: StallPhase::Stalled,
            command: "READ CD",
            opcode: 0xbe,
            lba: Some(1234),
            waited: Duration::from_secs(95),
            timeout: Duration::from_secs(30),
        };
        let j = notice_json(&n);
        assert_eq!(j["type"], "stall");
        assert_eq!(j["phase"], "stalled");
        assert_eq!(j["seconds"], 95);
        assert_eq!(j["lba"], 1234);
        assert!(j["message"]
            .as_str()
            .unwrap()
            .starts_with("drive not answering for 95 s (READ CD at LBA 1234"));
        assert!(parse_grace_option("0")
            .unwrap_err()
            .contains("--stall-grace"));
        assert_eq!(config(Some(5)).grace, Duration::from_secs(5));

        // The process-wide status follows the observer.
        let mut o = observer(Sink::Quiet);
        o(&n);
        let c = current().unwrap();
        assert!(c.waited >= Duration::from_secs(95));
        assert!(current_message()
            .unwrap()
            .starts_with("drive not answering"));
        o(&StallNotice {
            phase: StallPhase::Answered,
            ..n
        });
        assert!(current().is_none());
    }
}
