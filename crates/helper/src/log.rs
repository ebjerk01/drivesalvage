// SPDX-License-Identifier: GPL-3.0-or-later
//! The helper's audit log: every privileged command, every refusal and every
//! restore, with the syslog identifier `drivesalvage-helper`.
//!
//! On Linux the entries go to the systemd journal's native socket
//! (`/run/systemd/journal/socket`, one datagram of `FIELD=value` lines), or
//! to `/dev/log` as RFC 3164 syslog when there is no journal, or to stderr
//! when neither can be reached. The sockets are connected at start, before
//! the file system is restricted.
//!
//! Provenance: systemd.journal-fields(7) and the journal native protocol
//! documentation (systemd.io/JOURNAL_NATIVE_PROTOCOL), RFC 3164. Original
//! code.

/// Severity (syslog levels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Err = 3,
    Warning = 4,
    Notice = 5,
    Info = 6,
}

/// Where log entries go.
pub trait Log {
    /// One entry: a message and extra fields (upper-case names, journal
    /// style; values are single lines).
    fn log(&mut self, prio: Priority, msg: &str, fields: &[(&str, String)]);
}

impl<L: Log + ?Sized> Log for Box<L> {
    fn log(&mut self, prio: Priority, msg: &str, fields: &[(&str, String)]) {
        (**self).log(prio, msg, fields);
    }
}

/// Routine entries (commands, refusals) at most this many per [`WINDOW`]...
pub const BURST: u32 = 60;
/// ...a window as long as journald's default rate-limit interval.
pub const WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// The server's log: a client repeating one request, or flooding requests,
/// cannot flood the journal (whose per-unit rate limit would then drop
/// later entries, the restore result among them).
///
/// - A routine entry equal to the one before (message and fields) is
///   counted, not written; the count follows as one entry.
/// - At most [`BURST`] routine entries per [`WINDOW`]; the number held back
///   is written when the window ends or before the next essential entry.
/// - Essential entries (restores, the end of the session) are always
///   written, after those counts.
pub struct Limited {
    inner: Box<dyn Log>,
    last: Option<String>,
    repeats: u32,
    window: std::time::Instant,
    in_window: u32,
    dropped: u32,
}

impl Limited {
    pub fn new(inner: Box<dyn Log>) -> Limited {
        Limited {
            inner,
            last: None,
            repeats: 0,
            window: std::time::Instant::now(),
            in_window: 0,
            dropped: 0,
        }
    }

    fn report_dropped(&mut self) {
        if self.dropped > 0 {
            let n = std::mem::take(&mut self.dropped);
            self.inner.log(
                Priority::Warning,
                &format!(
                    "{n} routine entries not logged (more than {BURST} in {} s)",
                    WINDOW.as_secs()
                ),
                &[("DS_SUPPRESSED", n.to_string())],
            );
        }
    }

    fn emit(&mut self, prio: Priority, msg: &str, fields: &[(&str, String)]) {
        if self.in_window < BURST {
            self.in_window += 1;
            self.inner.log(prio, msg, fields);
        } else {
            self.dropped += 1;
        }
    }

    fn report_repeats(&mut self) {
        if self.repeats > 0 {
            let n = std::mem::take(&mut self.repeats);
            self.emit(
                Priority::Notice,
                &format!("the previous entry was repeated {n} more times"),
                &[("DS_REPEATED", n.to_string())],
            );
        }
    }

    /// A command or refusal: may be coalesced or held back.
    pub fn routine(&mut self, prio: Priority, msg: &str, fields: &[(&str, String)]) {
        if self.window.elapsed() >= WINDOW {
            self.report_dropped();
            self.window = std::time::Instant::now();
            self.in_window = 0;
        }
        let mut key = format!("{}|{msg}", prio as u8);
        for (k, v) in fields {
            key.push_str(&format!("|{k}={v}"));
        }
        if self.last.as_deref() == Some(key.as_str()) {
            self.repeats = self.repeats.saturating_add(1);
            return;
        }
        self.report_repeats();
        self.last = Some(key);
        self.emit(prio, msg, fields);
    }

    /// Always written, after the pending counts.
    pub fn essential(&mut self, prio: Priority, msg: &str, fields: &[(&str, String)]) {
        self.report_repeats();
        self.report_dropped();
        self.last = None;
        self.inner.log(prio, msg, fields);
    }
}

/// The syslog identifier.
pub const IDENTIFIER: &str = "drivesalvage-helper";
/// Facility: authpriv (10), for a privileged action.
pub const FACILITY: u8 = 10;

/// A value on one line, without control characters.
pub fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// A field name the journal accepts: A-Z, 0-9 and _, not starting with _.
pub fn field_name(s: &str) -> Option<&str> {
    let ok = !s.is_empty()
        && !s.starts_with('_')
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    ok.then_some(s)
}

/// A journal native-protocol datagram.
pub fn journal_datagram(prio: Priority, msg: &str, fields: &[(&str, String)]) -> Vec<u8> {
    let mut s = format!(
        "PRIORITY={}\nSYSLOG_FACILITY={FACILITY}\nSYSLOG_IDENTIFIER={IDENTIFIER}\nMESSAGE={}\n",
        prio as u8,
        one_line(msg)
    );
    for (k, v) in fields {
        if let Some(k) = field_name(k) {
            s.push_str(&format!("{k}={}\n", one_line(v)));
        }
    }
    s.into_bytes()
}

/// An RFC 3164 line for `/dev/log`.
pub fn syslog_line(prio: Priority, pid: u32, msg: &str, fields: &[(&str, String)]) -> Vec<u8> {
    let mut s = format!(
        "<{}>{IDENTIFIER}[{pid}]: {}",
        u16::from(FACILITY) * 8 + prio as u16,
        one_line(msg)
    );
    for (k, v) in fields {
        if field_name(k).is_some() {
            s.push_str(&format!(" {k}={}", one_line(v)));
        }
    }
    s.into_bytes()
}

/// Entries kept in memory (tests).
#[derive(Debug, Default, Clone)]
pub struct MemoryLog(pub std::sync::Arc<std::sync::Mutex<Vec<(Priority, String)>>>);

impl Log for MemoryLog {
    fn log(&mut self, prio: Priority, msg: &str, fields: &[(&str, String)]) {
        let mut line = msg.to_string();
        for (k, v) in fields {
            line.push_str(&format!(" {k}={v}"));
        }
        if let Ok(mut v) = self.0.lock() {
            v.push((prio, line));
        }
    }
}

/// The system log on Linux.
#[cfg(unix)]
#[derive(Debug)]
pub struct SystemLog {
    journal: Option<std::os::unix::net::UnixDatagram>,
    syslog: Option<std::os::unix::net::UnixDatagram>,
}

#[cfg(unix)]
impl SystemLog {
    /// Connects to the journal, else to `/dev/log`.
    pub fn open() -> SystemLog {
        use std::os::unix::net::UnixDatagram;
        // Non-blocking: a flooded journal must not hold the session; an
        // entry it cannot take now goes to stderr.
        let connect = |p: &str| {
            UnixDatagram::unbound()
                .and_then(|s| s.connect(p).map(|()| s))
                .and_then(|s| s.set_nonblocking(true).map(|()| s))
                .ok()
        };
        let journal = connect("/run/systemd/journal/socket");
        let syslog = if journal.is_none() {
            connect("/dev/log")
        } else {
            None
        };
        SystemLog { journal, syslog }
    }

    /// Where entries go, for the start-up entry.
    pub fn target(&self) -> &'static str {
        if self.journal.is_some() {
            "journal"
        } else if self.syslog.is_some() {
            "syslog"
        } else {
            "stderr"
        }
    }
}

#[cfg(unix)]
impl Log for SystemLog {
    fn log(&mut self, prio: Priority, msg: &str, fields: &[(&str, String)]) {
        if let Some(s) = &self.journal {
            if s.send(&journal_datagram(prio, msg, fields)).is_ok() {
                return;
            }
        }
        if let Some(s) = &self.syslog {
            if s.send(&syslog_line(prio, std::process::id(), msg, fields))
                .is_ok()
            {
                return;
            }
        }
        let line = String::from_utf8_lossy(&syslog_line(prio, std::process::id(), msg, fields))
            .into_owned();
        eprintln!("{line}");
    }
}
