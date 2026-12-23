// SPDX-License-Identifier: GPL-3.0-or-later
//! A stall watchdog around any [`Transport`]: [`Watched`].
//!
//! An SG_IO ioctl cannot be cancelled from user space. When a drive or a USB
//! bridge stops answering and the kernel's own timeout and error handling do
//! not return the command (seen over a USB-SATA bridge: the ioctl sat in
//! uninterruptible sleep for minutes, far past its 30 s timeout, with no reset
//! logged), the thread that issued it is stuck and a read loop on that thread
//! shows nothing: a hang looks like slow progress.
//!
//! [`Watched`] moves the transport to a worker thread of its own and sends
//! every command there. The calling thread waits for the reply, and while it
//! waits it:
//!
//! - reports a stall ([`StallPhase::Stalled`]) once the command has been out
//!   for longer than its own timeout plus a grace ([`StallConfig::grace`],
//!   default 60 s), and again every [`StallConfig::repeat`] while it lasts;
//! - reports [`StallPhase::Answered`] when a stalled command returns late, and
//!   records it;
//! - stops waiting when the caller's cancel check says so (Ctrl-C, the app's
//!   Stop button) and the command is past its own timeout: it reports
//!   [`StallPhase::Abandoned`], records it and returns
//!   [`TransportError::Stalled`], so the read loop can save its map or project
//!   and return. The worker stays blocked in the kernel; later commands on the
//!   same [`Watched`] wait [`StallConfig::busy_wait`] for it and are then
//!   refused without I/O (`sent: false`). A command that is merely slow (still
//!   within its own timeout) is never abandoned.
//!
//! The safety model is unchanged: the allow-list and policy check run on the
//! calling thread, in the [`Transport`] trait's provided methods, before a
//! command is handed to the worker; the worker only calls the inner
//! transport's raw methods with the proof that check produced.
//!
//! Provenance: original code. The SG_IO behaviour (synchronous, not
//! interruptible, its `timeout` field handled by the kernel's SCSI error
//! handling) is from the Linux UAPI header `scsi/sg.h` and the SCSI generic
//! driver's public documentation; the stall itself is our own observation.

use std::any::Any;
use std::fmt;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::ata::{AtaCommand, AtaOutcome};
use crate::mmc::{MmcCommand, MmcOutcome};
use crate::nvme::{NvmeAdminCommand, NvmeOutcome};
use crate::sealed::Checked;
use crate::{ScsiResponse, ScsiTarget, Transport, TransportError};

/// Default grace after a command's own timeout before it counts as stalled.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(60);

/// Environment variable with the grace in seconds (1 to 86400), for commands
/// that have no option for it.
pub const GRACE_ENV: &str = "DRIVESALVAGE_STALL_GRACE";

/// The largest grace accepted from [`GRACE_ENV`] or an option: a day.
pub const MAX_GRACE_S: u64 = 86_400;

/// When a command counts as stalled and how the wait behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StallConfig {
    /// Time after the command's own timeout before it counts as stalled.
    pub grace: Duration,
    /// How often the waiting thread looks at the clock and the cancel check.
    pub poll: Duration,
    /// How often a stall is reported again while it lasts.
    pub repeat: Duration,
    /// How long a new command waits for an abandoned one to return before it
    /// is refused without I/O.
    pub busy_wait: Duration,
}

impl Default for StallConfig {
    fn default() -> Self {
        StallConfig {
            grace: DEFAULT_GRACE,
            poll: Duration::from_millis(100),
            repeat: Duration::from_secs(10),
            busy_wait: Duration::from_secs(2),
        }
    }
}

impl StallConfig {
    /// The default, with the grace from [`GRACE_ENV`] when it is set to a
    /// valid number of seconds.
    pub fn from_env() -> StallConfig {
        let mut c = StallConfig::default();
        if let Some(s) = std::env::var(GRACE_ENV)
            .ok()
            .and_then(|v| parse_grace(&v).ok())
        {
            c.grace = Duration::from_secs(s);
        }
        c
    }
}

/// Parses a grace in seconds: 1 to [`MAX_GRACE_S`].
pub fn parse_grace(v: &str) -> Result<u64, String> {
    v.trim()
        .parse::<u64>()
        .ok()
        .filter(|s| (1..=MAX_GRACE_S).contains(s))
        .ok_or_else(|| format!("the stall grace must be 1 to {MAX_GRACE_S} seconds, not '{v}'"))
}

/// What a stall report is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallPhase {
    /// The command is past its timeout plus the grace and still out.
    Stalled,
    /// A stalled command came back.
    Answered,
    /// The caller stopped waiting; the command is still out in the kernel.
    Abandoned,
}

impl StallPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            StallPhase::Stalled => "stalled",
            StallPhase::Answered => "answered",
            StallPhase::Abandoned => "abandoned",
        }
    }
}

/// One stall report, given to the observer on the waiting thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallNotice {
    pub phase: StallPhase,
    /// Allow-list name of the command.
    pub command: &'static str,
    pub opcode: u8,
    /// The first logical block of a read command.
    pub lba: Option<u64>,
    /// How long the command has been out.
    pub waited: Duration,
    /// The command's own timeout.
    pub timeout: Duration,
}

impl StallNotice {
    /// The human message, e.g. "drive not answering for 95 s (READ CD at LBA
    /// 1234); the kernel has not returned the command".
    pub fn message(&self) -> String {
        let at = self.lba.map(|l| format!(" at LBA {l}")).unwrap_or_default();
        let s = self.waited.as_secs();
        match self.phase {
            StallPhase::Stalled => format!(
                "drive not answering for {s} s ({}{at}, timeout {} s); the kernel has not \
                 returned the command. Ctrl-C (Stop) saves and ends the run; unplugging and \
                 replugging the drive or its USB bridge usually frees it",
                self.command,
                self.timeout.as_secs()
            ),
            StallPhase::Answered => format!(
                "the drive answered again after {s} s ({}{at})",
                self.command
            ),
            StallPhase::Abandoned => format!(
                "stopped waiting for the drive after {s} s ({}{at}); the kernel still holds \
                 the command",
                self.command
            ),
        }
    }
}

/// How a recorded stall ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallOutcome {
    /// The command returned (late).
    Answered,
    /// The caller stopped waiting while the command was still out.
    Abandoned,
}

impl StallOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            StallOutcome::Answered => "answered",
            StallOutcome::Abandoned => "abandoned",
        }
    }
}

/// A stalled command, kept for the run's report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallRecord {
    pub command: &'static str,
    pub opcode: u8,
    pub lba: Option<u64>,
    pub timeout_ms: u64,
    /// How long it was out until it answered or was abandoned.
    pub waited_ms: u64,
    pub outcome: StallOutcome,
}

/// The first logical block of the read commands whose LBA field we know:
/// READ (10), READ (12), READ CD (MMC-6 6.15, 6.16, 6.19) and READ (16)
/// (SBC-3 5.13).
pub fn cdb_lba(cdb: &[u8]) -> Option<u64> {
    let be = |r: std::ops::Range<usize>| {
        cdb.get(r)
            .map(|b| b.iter().fold(0u64, |a, &x| (a << 8) | u64::from(x)))
    };
    match *cdb.first()? {
        0x28 | 0xa8 | 0xbe => be(2..6),
        0x88 => be(2..10),
        _ => None,
    }
}

type Job<T> = Box<dyn FnOnce(&mut T) + Send>;
type Observer = Box<dyn FnMut(&StallNotice) + Send>;
type Panic = Box<dyn Any + Send>;

/// Jobs handed to the worker and not finished yet, with a condition variable
/// to wait on. A count, not a flag: the worker finishes one job (after its
/// reply is sent) while the caller may already have queued the next.
#[derive(Default)]
struct Busy {
    jobs: Mutex<usize>,
    done: Condvar,
}

impl Busy {
    fn start(&self) {
        *self.jobs.lock().unwrap_or_else(|p| p.into_inner()) += 1;
    }

    fn finish(&self) {
        let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        *g = g.saturating_sub(1);
        self.done.notify_all();
    }

    /// Waits up to `d` for the worker to be idle; true when it is.
    fn wait_idle(&self, d: Duration) -> bool {
        let g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        let (g, _) = self
            .done
            .wait_timeout_while(g, d, |jobs| *jobs > 0)
            .unwrap_or_else(|p| p.into_inner());
        *g == 0
    }
}

/// The command being waited for.
#[derive(Debug, Clone, Copy)]
struct Pending {
    command: &'static str,
    opcode: u8,
    lba: Option<u64>,
    timeout: Duration,
}

/// A transport on a worker thread with a stall watchdog (module notes).
pub struct Watched<T: Transport + 'static> {
    jobs: Option<mpsc::Sender<Job<T>>>,
    busy: Arc<Busy>,
    cfg: StallConfig,
    timeout: Duration,
    cancel: Box<dyn Fn() -> bool + Send>,
    observer: Option<Observer>,
    records: Vec<StallRecord>,
    /// A command was abandoned and may still be out.
    abandoned: bool,
}

impl<T: Transport + 'static> fmt::Debug for Watched<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Watched")
            .field("cfg", &self.cfg)
            .field("timeout", &self.timeout)
            .field("records", &self.records)
            .field("abandoned", &self.abandoned)
            .finish()
    }
}

impl<T: Transport + Send + 'static> Watched<T> {
    /// Moves `inner` to a new worker thread.
    pub fn new(inner: T) -> std::io::Result<Watched<T>> {
        Watched::spawn(move || inner)
    }
}

impl<T: Transport + 'static> Watched<T> {
    /// Builds the transport on a new worker thread with `make` (for
    /// transports that cannot move between threads), with the default
    /// [`StallConfig`], a 30 s command timeout and no cancel check.
    pub fn spawn(make: impl FnOnce() -> T + Send + 'static) -> std::io::Result<Watched<T>> {
        let (tx, rx) = mpsc::channel::<Job<T>>();
        let busy = Arc::new(Busy::default());
        let b = Arc::clone(&busy);
        thread::Builder::new()
            .name("drivesalvage-io".into())
            .spawn(move || {
                let mut t = make();
                for job in rx {
                    job(&mut t);
                    b.finish();
                }
            })?;
        Ok(Watched {
            jobs: Some(tx),
            busy,
            cfg: StallConfig::default(),
            timeout: Duration::from_secs(30),
            cancel: Box::new(|| false),
            observer: None,
            records: Vec::new(),
            abandoned: false,
        })
    }

    /// Sets the stall configuration.
    pub fn with_config(mut self, cfg: StallConfig) -> Self {
        self.cfg = cfg;
        self
    }

    /// The timeout of commands that do not carry their own (the inner
    /// transport's; for a [`crate::linux::LinuxDevice`] its
    /// `set_timeout_ms`).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The caller's stop request (Ctrl-C, a Stop button). Checked while a
    /// command is past its own timeout.
    pub fn with_cancel(mut self, cancel: impl Fn() -> bool + Send + 'static) -> Self {
        self.cancel = Box::new(cancel);
        self
    }

    /// Called on the waiting thread for every stall report.
    pub fn with_observer(mut self, observer: impl FnMut(&StallNotice) + Send + 'static) -> Self {
        self.observer = Some(Box::new(observer));
        self
    }

    /// The configuration in effect.
    pub fn config(&self) -> StallConfig {
        self.cfg
    }

    /// Whether a command was abandoned and has not come back yet.
    pub fn pending(&self) -> bool {
        self.abandoned && !self.busy.wait_idle(Duration::ZERO)
    }

    /// Runs `f` on the inner transport on the worker thread, under the same
    /// watchdog as a command (for queries such as a mock's log).
    pub fn with_inner<R: Send + 'static>(
        &mut self,
        f: impl FnOnce(&mut T) -> R + Send + 'static,
    ) -> Result<R, TransportError> {
        let p = Pending {
            command: "transport query",
            opcode: 0,
            lba: None,
            timeout: self.timeout,
        };
        self.call(p, f)
    }

    fn notify(&mut self, p: &Pending, phase: StallPhase, waited: Duration) {
        if let Some(o) = self.observer.as_mut() {
            o(&StallNotice {
                phase,
                command: p.command,
                opcode: p.opcode,
                lba: p.lba,
                waited,
                timeout: p.timeout,
            });
        }
    }

    fn record(&mut self, p: &Pending, waited: Duration, outcome: StallOutcome) {
        self.records.push(StallRecord {
            command: p.command,
            opcode: p.opcode,
            lba: p.lba,
            timeout_ms: p.timeout.as_millis() as u64,
            waited_ms: waited.as_millis() as u64,
            outcome,
        });
    }

    fn call<R: Send + 'static>(
        &mut self,
        p: Pending,
        f: impl FnOnce(&mut T) -> R + Send + 'static,
    ) -> Result<R, TransportError> {
        let refused = |p: &Pending| TransportError::Stalled {
            command: p.command,
            lba: p.lba,
            waited_ms: 0,
            sent: false,
        };
        if self.abandoned {
            if !self.busy.wait_idle(self.cfg.busy_wait) {
                return Err(refused(&p));
            }
            self.abandoned = false;
        }
        let Some(jobs) = self.jobs.as_ref() else {
            return Err(refused(&p));
        };
        let (tx, rx) = mpsc::channel::<Result<R, Panic>>();
        self.busy.start();
        let job: Job<T> = Box::new(move |t: &mut T| {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(t)));
            // The caller may have stopped waiting: then nobody wants the reply.
            let _ = tx.send(r);
        });
        if jobs.send(job).is_err() {
            self.busy.finish();
            self.jobs = None;
            return Err(TransportError::Io(std::io::Error::other(
                "the I/O worker thread has ended",
            )));
        }
        let start = Instant::now();
        let threshold = p.timeout.saturating_add(self.cfg.grace);
        let mut last_report: Option<Instant> = None;
        loop {
            match rx.recv_timeout(self.cfg.poll) {
                Ok(r) => {
                    if last_report.is_some() {
                        let waited = start.elapsed();
                        self.notify(&p, StallPhase::Answered, waited);
                        self.record(&p, waited, StallOutcome::Answered);
                    }
                    return match r {
                        Ok(v) => Ok(v),
                        // A panic in the inner transport continues here.
                        Err(panic) => std::panic::resume_unwind(panic),
                    };
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let waited = start.elapsed();
                    if waited >= threshold
                        && last_report.is_none_or(|t| t.elapsed() >= self.cfg.repeat)
                    {
                        last_report = Some(Instant::now());
                        self.notify(&p, StallPhase::Stalled, waited);
                    }
                    if waited >= p.timeout && (self.cancel)() {
                        self.notify(&p, StallPhase::Abandoned, waited);
                        self.record(&p, waited, StallOutcome::Abandoned);
                        self.abandoned = true;
                        return Err(TransportError::Stalled {
                            command: p.command,
                            lba: p.lba,
                            waited_ms: waited.as_millis() as u64,
                            sent: true,
                        });
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // The job was dropped without replying: the worker ended.
                    self.jobs = None;
                    return Err(TransportError::Io(std::io::Error::other(
                        "the I/O worker thread ended during a command",
                    )));
                }
            }
        }
    }

    fn pending_of(&self, proof: Checked, cdb: &[u8], timeout: Duration) -> Pending {
        Pending {
            command: proof.entry().name,
            opcode: cdb.first().copied().unwrap_or(0),
            lba: cdb_lba(cdb),
            timeout,
        }
    }
}

impl<T: Transport + 'static> Drop for Watched<T> {
    fn drop(&mut self) {
        // Closing the channel ends the worker after its current job; a worker
        // stuck in the kernel is left behind (never joined).
        self.jobs = None;
    }
}

fn ms(t: u32) -> Duration {
    Duration::from_millis(u64::from(t))
}

impl<T: Transport + 'static> Transport for Watched<T> {
    fn stall_records(&self) -> &[StallRecord] {
        &self.records
    }

    fn raw_ata_pio_in(
        &mut self,
        proof: Checked,
        cmd: &AtaCommand,
        buf: &mut [u8],
    ) -> Result<AtaOutcome, TransportError> {
        let c = *cmd;
        let mut v = buf.to_vec();
        let p = Pending {
            command: proof.entry().name,
            opcode: cmd.command,
            lba: None,
            timeout: self.timeout,
        };
        let (r, v) = self.call(p, move |t| {
            let r = t.raw_ata_pio_in(proof, &c, &mut v);
            (r, v)
        })?;
        buf.copy_from_slice(&v);
        r
    }

    fn raw_nvme_admin(
        &mut self,
        proof: Checked,
        cmd: &NvmeAdminCommand,
        buf: &mut [u8],
    ) -> Result<NvmeOutcome, TransportError> {
        let c = *cmd;
        let mut v = buf.to_vec();
        let p = Pending {
            command: proof.entry().name,
            opcode: cmd.opcode,
            lba: None,
            timeout: self.timeout,
        };
        let (r, v) = self.call(p, move |t| {
            let r = t.raw_nvme_admin(proof, &c, &mut v);
            (r, v)
        })?;
        buf.copy_from_slice(&v);
        r
    }

    fn raw_mmc_in(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        buf: &mut [u8],
        exact: bool,
    ) -> Result<MmcOutcome, TransportError> {
        let c = *cmd;
        let mut v = buf.to_vec();
        let p = self.pending_of(proof, cmd.cdb(), self.timeout);
        let (r, v) = self.call(p, move |t| {
            let r = t.raw_mmc_in(proof, &c, &mut v, exact);
            (r, v)
        })?;
        buf.copy_from_slice(&v);
        r
    }

    fn raw_scsi_in(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> Result<MmcOutcome, TransportError> {
        let c = *cmd;
        let mut v = buf.to_vec();
        let p = self.pending_of(proof, cmd.cdb(), ms(timeout_ms));
        let (r, v) = self.call(p, move |t| {
            let r = t.raw_scsi_in(proof, &c, &mut v, timeout_ms);
            (r, v)
        })?;
        buf.copy_from_slice(&v);
        r
    }

    fn raw_scsi_cmd(
        &mut self,
        proof: Checked,
        target: ScsiTarget,
        cmd: &MmcCommand,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> Result<ScsiResponse, TransportError> {
        let c = *cmd;
        let mut v = buf.to_vec();
        let p = self.pending_of(proof, cmd.cdb(), ms(timeout_ms));
        let (r, v) = self.call(p, move |t| {
            let r = t.raw_scsi_cmd(proof, target, &c, &mut v, timeout_ms);
            (r, v)
        })?;
        buf.copy_from_slice(&v);
        r
    }

    fn raw_mmc_out(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        data: &[u8],
    ) -> Result<MmcOutcome, TransportError> {
        let c = *cmd;
        let d = data.to_vec();
        let p = self.pending_of(proof, cmd.cdb(), self.timeout);
        self.call(p, move |t| t.raw_mmc_out(proof, &c, &d))?
    }
}

#[cfg(test)]
mod tests;
