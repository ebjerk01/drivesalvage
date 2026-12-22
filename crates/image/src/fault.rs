// SPDX-License-Identifier: GPL-3.0-or-later
//! A fault-injecting [`BlockSource`] for tests and demonstrations: an in-memory
//! "disk" with bad sectors, intermittent sectors that read on the Nth attempt,
//! slow areas, reads that hang until a timeout, a disk that goes away at a given
//! byte and can be reopened, and Linux-like partial reads. [`FakeFinder`] is the
//! matching fake system for [`crate::reconnect::Reconnector`]: scripted disks
//! that appear after some polls, a virtual clock, and scripted safety-check
//! refusals.
//!
//! # Provenance
//!
//! drivesalvage's own test double. The partial-read behaviour models `pread(2)`:
//! a read that meets an unreadable sector returns the bytes before it. Nothing
//! here comes from ddrescue.
//!
//! Every read is recorded ([`FaultSource::reads`]), so tests can prove that the
//! engine never reads outside the rescue domain. Like every [`BlockSource`] it
//! has no write method; [`FaultSource::data`] is the only access to its bytes.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::engine::VirtualClock;
use crate::reconnect::{Candidate, DeviceFinder, DriveIdentity, IdentityMethod};
use crate::source::{BlockSource, ReadError};

/// What is wrong with a range of sectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Never readable.
    Bad,
    /// Each sector fails until its `n`th attempt, then reads (and keeps reading).
    Intermittent(u32),
    /// Readable, but each byte costs this many nanoseconds of virtual time.
    Slow(u64),
    /// Each sector hangs until its `n`th attempt, then reads. A hung read costs
    /// the source's read timeout in virtual time and fails with
    /// [`ReadError::TimedOut`]; without a read timeout it costs
    /// [`DEFAULT_KERNEL_TIMEOUT`] and fails as a media error (the kernel's
    /// default behaviour).
    Hang(u32),
}

/// What a hung read costs when no read timeout is set: Linux's default SCSI
/// command timeout.
pub const DEFAULT_KERNEL_TIMEOUT: Duration = Duration::from_secs(30);

/// One read the engine made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadRecord {
    /// Position.
    pub pos: u64,
    /// Length asked for.
    pub len: usize,
    /// Bytes delivered before an error, or `len` on success.
    pub good: usize,
}

/// The fault-injecting source.
#[derive(Debug)]
pub struct FaultSource {
    data: Vec<u8>,
    sector: u32,
    faults: Vec<(u64, u64, Fault)>,
    attempts: HashMap<u64, u32>,
    partial: bool,
    clock: Option<(VirtualClock, u64)>,
    reads: Vec<ReadRecord>,
    stop: Option<(usize, Arc<AtomicBool>)>,
    timeout: Option<Duration>,
    vanish: Vec<u64>,
    gone: bool,
    reopen_failures: u32,
    reopened: Vec<PathBuf>,
}

/// Deterministic, position-dependent test data (never all zero per sector).
pub fn pattern(size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| {
            let x = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56;
            (x as u8) | 1
        })
        .collect()
}

impl FaultSource {
    /// A source of `size` bytes of [`pattern`] data.
    pub fn new(size: usize, sector: u32) -> Self {
        FaultSource::with_data(pattern(size), sector)
    }

    /// A source holding `data`.
    pub fn with_data(data: Vec<u8>, sector: u32) -> Self {
        assert!(
            sector.is_power_of_two(),
            "sector size must be a power of two"
        );
        FaultSource {
            data,
            sector,
            faults: Vec::new(),
            attempts: HashMap::new(),
            partial: true,
            clock: None,
            reads: Vec::new(),
            stop: None,
            timeout: None,
            vanish: Vec::new(),
            gone: false,
            reopen_failures: 0,
            reopened: Vec::new(),
        }
    }

    /// The bound on one read (as `--read-timeout` sets in the kernel): a
    /// [`Fault::Hang`] read costs this long and fails with
    /// [`ReadError::TimedOut`].
    pub fn read_timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }

    /// Go away during the first read that covers byte `pos`: that read and every
    /// later one fail with [`ReadError::Gone`] until [`BlockSource::reopen`].
    /// May be given several times (a flapping disk).
    pub fn vanish_at(mut self, pos: u64) -> Self {
        self.vanish.push(pos);
        self
    }

    /// Make the next `n` reopens fail (a node that is not ready yet).
    pub fn reopen_failures(mut self, n: u32) -> Self {
        self.reopen_failures = n;
        self
    }

    /// Whether the source is gone now.
    pub fn is_gone(&self) -> bool {
        self.gone
    }

    /// The paths it was reopened at, in order.
    pub fn reopened(&self) -> &[PathBuf] {
        &self.reopened
    }

    /// Add a fault to the sectors overlapping `[start, start + len)`.
    pub fn fault(mut self, start: u64, len: u64, fault: Fault) -> Self {
        self.faults.push((start, start + len, fault));
        self
    }

    /// Shorthand for [`Fault::Bad`].
    pub fn bad(self, start: u64, len: u64) -> Self {
        self.fault(start, len, Fault::Bad)
    }

    /// Whether a failing read returns the good bytes before the failing sector
    /// (default true, as Linux does). When false, a failing read returns nothing.
    pub fn partial_reads(mut self, on: bool) -> Self {
        self.partial = on;
        self
    }

    /// Advance `clock` on every read: `ns_per_byte` for normal sectors, plus the
    /// extra cost of slow sectors.
    pub fn with_clock(mut self, clock: VirtualClock, ns_per_byte: u64) -> Self {
        self.clock = Some((clock, ns_per_byte));
        self
    }

    /// Set `flag` once `reads` reads have been made (simulates Ctrl-C).
    pub fn stop_after(&mut self, reads: usize, flag: Arc<AtomicBool>) {
        self.stop = Some((reads, flag));
    }

    /// Remove the stop trigger.
    pub fn clear_stop(&mut self) {
        self.stop = None;
    }

    /// The source's bytes.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Every read made so far.
    pub fn reads(&self) -> &[ReadRecord] {
        &self.reads
    }

    fn fault_at(&self, sector_pos: u64) -> Option<Fault> {
        let ss = u64::from(self.sector);
        self.faults
            .iter()
            .filter(|(s, e, _)| *s < sector_pos + ss && sector_pos < *e)
            .map(|f| f.2)
            .find(|f| !matches!(f, Fault::Slow(_)))
            .or_else(|| {
                self.faults
                    .iter()
                    .find(|(s, e, _)| *s < sector_pos + ss && sector_pos < *e)
                    .map(|f| f.2)
            })
    }
}

impl BlockSource for FaultSource {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let end = pos + buf.len() as u64;
        assert!(
            end <= self.size(),
            "engine read past the end: {pos}+{}",
            buf.len()
        );
        assert!(!self.gone, "engine read a source that is gone, at {pos}");
        if let Some(i) = self.vanish.iter().position(|&v| pos <= v && v < end) {
            self.vanish.remove(i);
            self.gone = true;
            self.reads.push(ReadRecord {
                pos,
                len: buf.len(),
                good: 0,
            });
            return Err(ReadError::Gone(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("injected: the disk went away at byte {pos}"),
            )));
        }
        let ss = u64::from(self.sector);
        let mut cost_ns = 0u64;
        let mut cur = pos;
        let mut failed_at = None;
        let mut hung = false;
        while cur < end {
            let s0 = cur / ss * ss;
            let s1 = (s0 + ss).min(end);
            let n = s1 - cur;
            let base = self.clock.as_ref().map_or(0, |c| c.1);
            cost_ns += base * n;
            match self.fault_at(s0) {
                Some(Fault::Bad) => {
                    failed_at = Some(cur);
                    break;
                }
                Some(Fault::Intermittent(k)) => {
                    let a = self.attempts.entry(s0).or_insert(0);
                    *a += 1;
                    if *a < k {
                        failed_at = Some(cur);
                        break;
                    }
                }
                Some(Fault::Slow(extra)) => cost_ns += extra * n,
                Some(Fault::Hang(k)) => {
                    let a = self.attempts.entry(s0).or_insert(0);
                    *a += 1;
                    if *a < k {
                        failed_at = Some(cur);
                        hung = true;
                        break;
                    }
                }
                None => {}
            }
            cur = s1;
        }
        if hung {
            let t = self.timeout.unwrap_or(DEFAULT_KERNEL_TIMEOUT);
            cost_ns = cost_ns.saturating_add(u64::try_from(t.as_nanos()).unwrap_or(u64::MAX));
        }
        if let Some((c, _)) = &self.clock {
            // A failed read costs as much as a full one (the drive retried).
            c.advance(Duration::from_nanos(cost_ns.max(1)));
        }
        let good = match failed_at {
            None => buf.len(),
            Some(at) if self.partial => (at - pos) as usize,
            Some(_) => 0,
        };
        buf[..good].copy_from_slice(&self.data[pos as usize..pos as usize + good]);
        self.reads.push(ReadRecord {
            pos,
            len: buf.len(),
            good,
        });
        if let Some((n, flag)) = &self.stop {
            if self.reads.len() >= *n {
                flag.store(true, Ordering::SeqCst);
            }
        }
        match failed_at {
            None => Ok(()),
            Some(_) if hung && self.timeout.is_some() => Err(ReadError::TimedOut {
                good,
                error: io::Error::from_raw_os_error(libc::ETIMEDOUT),
            }),
            Some(at) => Err(ReadError::Media {
                good,
                error: io::Error::other(format!("injected media error at byte {at}")),
            }),
        }
    }

    fn reopen(&mut self, path: &Path) -> io::Result<()> {
        if self.reopen_failures > 0 {
            self.reopen_failures -= 1;
            return Err(io::Error::from_raw_os_error(libc::ENXIO));
        }
        self.gone = false;
        self.reopened.push(path.to_path_buf());
        Ok(())
    }
}

/// A disk in a [`FakeFinder`].
#[derive(Debug, Clone)]
pub struct FakeDisk {
    /// Its node.
    pub path: PathBuf,
    /// Its device number.
    pub dev: u64,
    /// Its size.
    pub size: u64,
    /// What identifying it says.
    pub identity: Result<DriveIdentity, String>,
    /// Present from this poll on (polls counted from 1 over the whole run).
    pub from_poll: u32,
    /// Present until this poll (exclusive), if it goes away again.
    pub until_poll: Option<u32>,
}

/// A fake system for [`crate::reconnect::Reconnector`] tests: no device, no
/// sleeping (the virtual clock moves instead).
#[derive(Debug, Default)]
pub struct FakeFinder {
    /// The clock `sleep` advances.
    pub clock: VirtualClock,
    /// The scripted disks.
    pub disks: Vec<FakeDisk>,
    /// Polls (calls of `candidates`) so far.
    pub polls: u32,
    /// Paths identified, in order (to prove which disks were asked).
    pub identified: Vec<PathBuf>,
    /// Paths re-checked, in order.
    pub rechecked: Vec<PathBuf>,
    /// Paths adopted, in order.
    pub adopted: Vec<PathBuf>,
    /// When set, the safety re-check refuses with this reason.
    pub refuse: Option<String>,
    /// When set, `adopted` fails with this reason.
    pub adopt_error: Option<String>,
    /// Set this flag at that poll (Ctrl-C while waiting).
    pub stop_at_poll: Option<(u32, Arc<AtomicBool>)>,
    /// Total virtual time slept.
    pub slept: Duration,
}

impl FakeFinder {
    /// An ATA identity.
    pub fn ata(model: &str, serial: &str, bytes: u64) -> DriveIdentity {
        DriveIdentity {
            method: IdentityMethod::AtaIdentify,
            model: model.into(),
            serial: serial.into(),
            reported_bytes: Some(u128::from(bytes)),
            namespace: None,
            links: Vec::new(),
        }
    }
}

impl DeviceFinder for FakeFinder {
    fn candidates(&mut self) -> io::Result<Vec<Candidate>> {
        self.polls += 1;
        if let Some((n, flag)) = &self.stop_at_poll {
            if self.polls >= *n {
                flag.store(true, Ordering::SeqCst);
            }
        }
        let p = self.polls;
        Ok(self
            .disks
            .iter()
            .filter(|d| d.from_poll <= p && d.until_poll.is_none_or(|u| p < u))
            .map(|d| Candidate {
                path: d.path.clone(),
                dev: d.dev,
                size: d.size,
            })
            .collect())
    }

    fn identify(&mut self, path: &Path, method: IdentityMethod) -> Result<DriveIdentity, String> {
        self.identified.push(path.to_path_buf());
        let d = self
            .disks
            .iter()
            .find(|d| d.path == path)
            .ok_or_else(|| format!("{} does not exist", path.display()))?;
        let id = d.identity.clone()?;
        if id.method != method {
            return Err(format!("{} cannot be identified that way", path.display()));
        }
        Ok(id)
    }

    fn recheck(&mut self, path: &Path) -> Result<String, String> {
        self.rechecked.push(path.to_path_buf());
        match &self.refuse {
            Some(why) => Err(why.clone()),
            None => Ok("0 warning(s)".into()),
        }
    }

    fn adopted(&mut self, path: &Path) -> Result<Vec<String>, String> {
        self.adopted.push(path.to_path_buf());
        match &self.adopt_error {
            Some(e) => Err(e.clone()),
            None => Ok(Vec::new()),
        }
    }

    fn sleep(&mut self, d: Duration) {
        self.slept += d;
        self.clock.advance(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_and_intermittent() {
        let mut s =
            FaultSource::new(4096, 512)
                .bad(1024, 512)
                .fault(2048, 512, Fault::Intermittent(3));
        let mut b = vec![0u8; 2048];
        match s.read_at(0, &mut b) {
            Err(ReadError::Media { good, .. }) => assert_eq!(good, 1024),
            r => panic!("{r:?}"),
        }
        assert_eq!(&b[..1024], &s.data()[..1024]);
        let mut one = vec![0u8; 512];
        assert!(s.read_at(2048, &mut one).is_err());
        assert!(s.read_at(2048, &mut one).is_err());
        assert!(s.read_at(2048, &mut one).is_ok());
        assert!(s.read_at(2048, &mut one).is_ok());
        assert_eq!(s.reads().len(), 5);
        let mut s = FaultSource::new(4096, 512)
            .bad(1024, 1)
            .partial_reads(false);
        match s.read_at(0, &mut b) {
            Err(ReadError::Media { good, .. }) => assert_eq!(good, 0),
            r => panic!("{r:?}"),
        }
    }
}
