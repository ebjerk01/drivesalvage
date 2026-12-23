// SPDX-License-Identifier: GPL-3.0-or-later
//! The helper's lifetime: one session per client.
//!
//! A reader thread turns the client's stdin into [`Event::Frame`]s and ends
//! with [`Event::Closed`]; the signal thread (Linux) adds [`Event::Signal`].
//! [`run`] answers each frame on stdout until the client closes the channel
//! (or dies: its end of the pipe closes with it), a protocol violation, a
//! failed write, SIGTERM, or the idle timeout. The idle timeout only runs
//! while nothing is changed: a long read with a lowered speed keeps its
//! helper for as long as the client lives. [`serve`] then restores every
//! drive ([`crate::server::Server::restore_all`]), also after a panic.
//!
//! A client cannot starve the restore: the queue between the reader and the
//! session holds [`QUEUE`] frames (the reader waits when it is full, and so
//! does the client), SIGTERM is a flag checked before every frame, and a
//! reply the client does not read within its deadline ends the session
//! (`crate::output::TimedWriter`).
//!
//! Provenance: original code.

use std::io::{Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use drivesalvage_transport::helper::proto::{read_frame, write_frame, MAX_REQUEST};
use drivesalvage_transport::Transport;

use crate::log::Priority;
use crate::server::{Flow, Server};

/// SIGTERM.
pub const SIGTERM: i32 = 15;

/// Frames read ahead of the session at most.
pub const QUEUE: usize = 2;

/// How often a waiting session looks at the SIGTERM flag.
const TICK: Duration = Duration::from_millis(100);

/// What the session reads: the bounded queue and the SIGTERM flag.
pub struct Inbox {
    pub events: Receiver<Event>,
    pub stop: Arc<AtomicBool>,
}

/// A new bounded queue and its inbox.
pub fn inbox() -> (SyncSender<Event>, Inbox) {
    let (tx, events) = sync_channel(QUEUE);
    (
        tx,
        Inbox {
            events,
            stop: Arc::new(AtomicBool::new(false)),
        },
    )
}

/// Hands a signal to the session: SIGTERM sets `stop` (seen even when the
/// queue is full); every signal is queued for the log only when there is
/// room.
pub fn deliver_signal(tx: &SyncSender<Event>, stop: &AtomicBool, sig: i32) {
    if sig == SIGTERM {
        stop.store(true, Ordering::SeqCst);
    }
    match tx.try_send(Event::Signal(sig)) {
        Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
    }
}

/// Something for the session to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// One request payload.
    Frame(Vec<u8>),
    /// The channel ended (cleanly or not), and why.
    Closed(String),
    /// A signal arrived.
    Signal(i32),
}

/// Why the session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// The client closed the channel or went away.
    Closed(String),
    /// Nothing changed and no request for the idle timeout.
    Idle,
    /// SIGTERM.
    Terminated,
    /// A malformed request or a version mismatch.
    Protocol,
    /// A reply could not be written (or the client did not read it in time).
    WriteFailed(String),
    /// The helper itself failed (a panic); the drives are still restored.
    Panicked(String),
}

impl End {
    pub fn describe(&self) -> String {
        match self {
            End::Closed(why) => why.clone(),
            End::Idle => "idle timeout".into(),
            End::Terminated => "SIGTERM".into(),
            End::Protocol => "protocol violation".into(),
            End::WriteFailed(e) => format!("cannot write to the client: {e}"),
            End::Panicked(e) => format!("internal error: {e}"),
        }
    }
}

/// Reads request frames from `r` until the end of the stream or an error.
/// Blocks while the queue is full.
pub fn spawn_reader<R: Read + Send + 'static>(mut r: R, tx: SyncSender<Event>) -> JoinHandle<()> {
    std::thread::spawn(move || loop {
        match read_frame(&mut r, MAX_REQUEST) {
            Ok(Some(f)) => {
                if tx.send(Event::Frame(f)).is_err() {
                    break;
                }
            }
            Ok(None) => {
                let _ = tx.send(Event::Closed("the client closed the channel".into()));
                break;
            }
            Err(e) => {
                let _ = tx.send(Event::Closed(format!("bad frame from the client: {e}")));
                break;
            }
        }
    })
}

/// Serves `server` until the session ends. Does not restore: [`serve`]
/// does. Each reply is written whole and then flushed (the end of a frame
/// for `crate::output::TimedWriter`).
pub fn run<T: Transport, W: Write>(
    server: &mut Server<T>,
    inbox: &Inbox,
    out: &mut W,
    idle: Duration,
) -> End {
    let stopped = || inbox.stop.load(Ordering::SeqCst);
    let mut last = Instant::now();
    loop {
        if stopped() {
            return End::Terminated;
        }
        let wait = if server.dirty() {
            TICK
        } else {
            let left = idle.saturating_sub(last.elapsed());
            if left.is_zero() {
                return End::Idle;
            }
            left.min(TICK)
        };
        match inbox.events.recv_timeout(wait) {
            Ok(Event::Frame(f)) => {
                if stopped() {
                    return End::Terminated;
                }
                last = Instant::now();
                let (resp, flow) = server.handle_frame(&f);
                let mut frame = Vec::with_capacity(crate::server::MAX_REPLY + 2);
                let sent = write_frame(&mut frame, &resp.encode())
                    .and_then(|()| out.write_all(&frame))
                    .and_then(|()| out.flush());
                if let Err(e) = sent {
                    if stopped() {
                        return End::Terminated;
                    }
                    return End::WriteFailed(e.to_string());
                }
                if flow == Flow::Close {
                    return End::Protocol;
                }
            }
            Ok(Event::Closed(why)) => return End::Closed(why),
            Ok(Event::Signal(SIGTERM)) => return End::Terminated,
            Ok(Event::Signal(n)) => {
                server.log(Priority::Info, &format!("signal {n} ignored"), &[]);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return End::Closed("the reader stopped".into()),
        }
    }
}

/// How a session went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub end: End,
    /// Every drive is back as it was (or was never changed).
    pub restored: bool,
}

impl Outcome {
    /// The process exit status: 0 when the session ended normally and every
    /// drive is back, else 1.
    pub fn exit_code(&self) -> u8 {
        match (&self.end, self.restored) {
            (End::Protocol | End::Panicked(_), _) | (_, false) => 1,
            _ => 0,
        }
    }
}

fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".into())
}

/// A whole session: [`run`], then the restore of every drive and the final
/// log entry. A panic while serving still leads to the restore.
pub fn serve<T: Transport, W: Write>(
    server: &mut Server<T>,
    inbox: &Inbox,
    out: &mut W,
    idle: Duration,
) -> Outcome {
    let end = catch_unwind(AssertUnwindSafe(|| run(server, inbox, out, idle)))
        .unwrap_or_else(|p| End::Panicked(panic_text(p.as_ref())));
    let why = end.describe();
    let restored = catch_unwind(AssertUnwindSafe(|| server.restore_all(&why))).unwrap_or(false);
    server.log_essential(
        if restored {
            Priority::Notice
        } else {
            Priority::Err
        },
        &format!(
            "session ended ({why}); drives {}",
            if restored {
                "as they were"
            } else {
                "NOT all restored"
            }
        ),
        &[],
    );
    Outcome { end, restored }
}
