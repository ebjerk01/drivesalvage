// SPDX-License-Identifier: GPL-3.0-or-later
//! Waiting for a source drive that went away, and taking it back only when it is
//! provably the same drive: the engine's [`Reconnect`] handler behind the CLI's
//! `image --wait-reconnect`.
//!
//! # Provenance
//!
//! drivesalvage's own design, from a real failure (2026-12-19): a failing SATA SSD
//! behind a USB 2.0 bridge hung on a read, the kernel's SCSI command timeout
//! (30 s) expired, the bridge was reset and the disk dropped off the bus; plugged
//! in again it came back under another node name. Linux facts: the sysfs block
//! ABI (`/sys/block/<disk>`, `size` in 512-byte units, `dev`), `udev`'s
//! `/dev/disk/by-id` links. The identity comes from ATA IDENTIFY DEVICE (ACS-4:
//! model, serial number, capacity) or NVMe Identify Controller and Namespace
//! (NVMe Base 2.0: serial, model, namespace size), read with the read-only,
//! allow-listed commands of `drivesalvage identify`. Nothing here comes from
//! ddrescue.
//!
//! # The identity rule
//!
//! At the start of the run the CLI captures the source's [`DriveIdentity`]. After
//! the source goes away, a block device is taken as the source again only when
//!
//! 1. its size (sysfs) equals the source's size, checked first, so that no
//!    command is ever sent to a disk of another size; then
//! 2. its identity, read the same way, is *exactly* the captured one: for ATA
//!    the model, serial number and the capacity IDENTIFY reports; for NVMe the
//!    controller's model and serial, the namespace ID and the namespace size; and
//!    the serial number is not empty. The node name (`sdb`, `sdc`) plays no part.
//!
//! Anything else is ignored, and logged once per disappearance. When IDENTIFY is not available at
//! the start (a bridge without SAT, no root), the CLI refuses to wait unless the
//! operator passes `--reconnect-by-link`: then the identity is the set of
//! `/dev/disk/by-id` link names of the source plus its size. That is weaker
//! (some USB bridges put their own serial number in the link name, not the
//! drive's), so it is an explicit override and recorded in the case log.
//!
//! # What happens while waiting
//!
//! - At most `max_reconnects` reconnects per run; the next disappearance stops
//!   the run at once (a flapping drive must not loop forever).
//! - Every `poll_interval` (default 1 s) the block devices are listed; at most
//!   `max_wait` per disappearance, then the run stops. The stop flag (Ctrl-C) is
//!   checked before and after every sleep.
//! - The identity of a disk that did not match is cached and not asked again
//!   while the list of disks stays the same; when it changes the cache is
//!   cleared (a node name may be reused by another disk).
//! - A matching disk must pass every pre-flight safety check again on its new
//!   node ([`DeviceFinder::recheck`]: not mounted, not in a ZFS pool unless
//!   allowed, outputs not on it, ...). A refusal stops the run, as it would at
//!   the start.
//! - The source is then reopened read-only ([`BlockSource::reopen`], which
//!   refuses another size), and [`DeviceFinder::adopted`] re-applies host
//!   settings that went away with the old node (the `--read-timeout`).

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::Serialize;

use crate::engine::{EventKind, Reconnect, ReconnectCtx, ReconnectOutcome};
use crate::source::BlockSource;

/// How a [`DriveIdentity`] was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum IdentityMethod {
    /// ATA IDENTIFY DEVICE (through SAT on SCSI disks and USB bridges).
    AtaIdentify,
    /// NVMe Identify Controller and Identify Namespace.
    NvmeIdentify,
    /// SCSI INQUIRY with the unit serial number (VPD 80h), the logical
    /// unit's designators (VPD 83h: NAA, EUI-64, SCSI name) and READ
    /// CAPACITY: native SCSI disks (SAS, parallel SCSI, USB-to-SCSI).
    ScsiVpd,
    /// `/dev/disk/by-id` link names (the `--reconnect-by-link` override).
    ByIdLink,
}

impl IdentityMethod {
    /// Why the disk at `path` cannot be the source, judged by its kernel name
    /// alone (nothing is sent): an ATA or SCSI identity comes from a SCSI disk
    /// (`sdX`: SATA, SAS and USB bridges), an NVMe identity from an NVMe
    /// namespace (`nvmeXnY`). Other names are not judged.
    pub fn cannot_be(self, path: &Path) -> Option<&'static str> {
        let name = path.file_name()?.to_str()?;
        let (sd, nvme) = (name.starts_with("sd"), name.starts_with("nvme"));
        match self {
            IdentityMethod::AtaIdentify | IdentityMethod::ScsiVpd if nvme => {
                Some("an NVMe namespace, and the source was a SATA or SCSI disk")
            }
            IdentityMethod::NvmeIdentify if sd => {
                Some("a SATA or SCSI disk, and the source was an NVMe namespace")
            }
            _ => None,
        }
    }
}

/// What makes a drive the same drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DriveIdentity {
    /// How it was read.
    pub method: IdentityMethod,
    /// Model string (empty for [`IdentityMethod::ByIdLink`]).
    pub model: String,
    /// Serial number (empty for [`IdentityMethod::ByIdLink`]).
    pub serial: String,
    /// The capacity the drive itself reports, in bytes: ATA IDENTIFY's, or the
    /// NVMe namespace size.
    pub reported_bytes: Option<u128>,
    /// NVMe namespace ID.
    pub namespace: Option<u32>,
    /// `/dev/disk/by-id` link names, sorted ([`IdentityMethod::ByIdLink`]),
    /// or the logical unit's VPD 83h designators as `kind:value`, sorted
    /// ([`IdentityMethod::ScsiVpd`]).
    pub links: Vec<String>,
}

impl DriveIdentity {
    /// Why this identity cannot tell drives apart, if it cannot.
    pub fn unusable(&self) -> Option<String> {
        match self.method {
            IdentityMethod::ByIdLink => self
                .links
                .is_empty()
                .then(|| "no /dev/disk/by-id link names the source".to_string()),
            IdentityMethod::ScsiVpd => {
                let s = self.serial.trim();
                if (s.is_empty() || s.chars().all(|c| c == '0')) && self.links.is_empty() {
                    Some(
                        "the SCSI device reports neither a unit serial number (VPD 80h) nor a \
                         logical unit designator (VPD 83h)"
                            .into(),
                    )
                } else {
                    None
                }
            }
            _ => {
                let s = self.serial.trim();
                if s.is_empty() || s.chars().all(|c| c == '0') {
                    Some(format!(
                        "the drive reports no usable serial number ({:?})",
                        self.serial
                    ))
                } else if self.model.trim().is_empty() {
                    Some("the drive reports no model string".into())
                } else {
                    None
                }
            }
        }
    }
}

impl fmt::Display for DriveIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.method {
            IdentityMethod::ByIdLink => write!(f, "by-id link(s) {}", self.links.join(", ")),
            IdentityMethod::ScsiVpd => {
                write!(
                    f,
                    "SCSI model {:?} serial {:?}",
                    self.model.trim(),
                    self.serial.trim()
                )?;
                if !self.links.is_empty() {
                    write!(f, " designators [{}]", self.links.join(", "))?;
                }
                if let Some(b) = self.reported_bytes {
                    write!(f, " capacity {b} bytes")?;
                }
                Ok(())
            }
            m => {
                let kind = if m == IdentityMethod::AtaIdentify {
                    "ATA"
                } else {
                    "NVMe"
                };
                write!(
                    f,
                    "{kind} model {:?} serial {:?}",
                    self.model.trim(),
                    self.serial.trim()
                )?;
                if let Some(ns) = self.namespace {
                    write!(f, " namespace {ns}")?;
                }
                if let Some(b) = self.reported_bytes {
                    write!(f, " capacity {b} bytes")?;
                }
                Ok(())
            }
        }
    }
}

/// Limits for [`Reconnector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ReconnectOptions {
    /// Longest wait for one disappearance (default 600 s).
    pub max_wait: Duration,
    /// Most reconnects in one run (default 20).
    pub max_reconnects: u32,
    /// Time between two looks at the block devices (default 1 s).
    pub poll_interval: Duration,
}

/// Default for `--wait-reconnect` given without a value.
pub const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(600);

/// Default for `--max-reconnects`.
pub const DEFAULT_MAX_RECONNECTS: u32 = 20;

impl Default for ReconnectOptions {
    fn default() -> Self {
        ReconnectOptions {
            max_wait: DEFAULT_MAX_WAIT,
            max_reconnects: DEFAULT_MAX_RECONNECTS,
            poll_interval: Duration::from_secs(1),
        }
    }
}

/// A whole-disk block device present now.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Candidate {
    /// Its node, e.g. `/dev/sdc`.
    pub path: PathBuf,
    /// Its device number.
    pub dev: u64,
    /// Its size in bytes.
    pub size: u64,
}

/// The system side of [`Reconnector`]: the CLI implements it with sysfs and the
/// read-only identify commands, tests with [`crate::fault::FakeFinder`].
pub trait DeviceFinder {
    /// The whole-disk block devices present now.
    fn candidates(&mut self) -> io::Result<Vec<Candidate>>;
    /// Read the identity of `path` the way `method` says (read-only).
    fn identify(&mut self, path: &Path, method: IdentityMethod) -> Result<DriveIdentity, String>;
    /// Run every pre-flight safety check with `path` as the source. `Ok` carries
    /// a summary, `Err` the refusals.
    fn recheck(&mut self, path: &Path) -> Result<String, String>;
    /// `path` is now the source: re-apply host settings for it. `Ok` carries
    /// notes for the log.
    fn adopted(&mut self, path: &Path) -> Result<Vec<String>, String>;
    /// Wait (the real one sleeps; tests move a virtual clock).
    fn sleep(&mut self, d: Duration);
}

/// The [`Reconnect`] handler (see the module docs).
pub struct Reconnector<'f> {
    finder: &'f mut dyn DeviceFinder,
    want: DriveIdentity,
    size: u64,
    path: PathBuf,
    opts: ReconnectOptions,
    used: u32,
    logged: BTreeSet<String>,
    mismatched: BTreeSet<Candidate>,
    last_seen: Vec<Candidate>,
}

impl<'f> Reconnector<'f> {
    /// A handler waiting for the drive `want` of `size` bytes, now at `path`.
    /// Refuses an identity that cannot tell drives apart.
    pub fn new(
        finder: &'f mut dyn DeviceFinder,
        want: DriveIdentity,
        size: u64,
        path: PathBuf,
        opts: ReconnectOptions,
    ) -> Result<Self, String> {
        if let Some(why) = want.unusable() {
            return Err(why);
        }
        Ok(Reconnector {
            finder,
            want,
            size,
            path,
            opts,
            used: 0,
            logged: BTreeSet::new(),
            mismatched: BTreeSet::new(),
            last_seen: Vec::new(),
        })
    }

    /// Reconnects so far.
    pub fn reconnects(&self) -> u32 {
        self.used
    }

    /// Where the source is now.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Report `msg` unless it was reported before.
    fn once(&mut self, ctx: &mut ReconnectCtx<'_>, kind: EventKind, msg: String) {
        if self.logged.insert(msg.clone()) {
            (ctx.note)(kind, msg);
        }
    }

    /// One look at the block devices: `Some` when done.
    fn poll(
        &mut self,
        source: &mut dyn BlockSource,
        ctx: &mut ReconnectCtx<'_>,
    ) -> Option<ReconnectOutcome> {
        let mut found = match self.finder.candidates() {
            Ok(c) => c,
            Err(e) => {
                self.once(
                    ctx,
                    EventKind::SourceWaiting,
                    format!("cannot list the block devices: {e}"),
                );
                return None;
            }
        };
        found.sort();
        if found != self.last_seen {
            self.mismatched.clear();
            self.last_seen = found.clone();
        }
        for c in found {
            let shown = c.path.display().to_string();
            if c.size != self.size {
                let msg = format!(
                    "ignoring {shown}: {} bytes, the source has {} (not asked who it is)",
                    c.size, self.size
                );
                self.once(ctx, EventKind::SourceIgnored, msg);
                continue;
            }
            // A disk of the same size on the other transport (a 256 GB NVMe
            // system disk while a 256 GB USB SSD is away, seen on real
            // hardware): never send it the source's identify commands.
            if let Some(why) = self.want.method.cannot_be(&c.path) {
                let msg = format!("ignoring {shown}: {why} (not asked who it is)");
                self.once(ctx, EventKind::SourceIgnored, msg);
                continue;
            }
            if self.mismatched.contains(&c) {
                continue;
            }
            let id = match self.finder.identify(&c.path, self.want.method) {
                Ok(id) => id,
                Err(e) => {
                    // Perhaps not ready yet: try again at the next poll.
                    let msg = format!("cannot identify {shown} yet: {e}");
                    self.once(ctx, EventKind::SourceWaiting, msg);
                    continue;
                }
            };
            if id != self.want {
                let msg = format!(
                    "ignoring {shown}: it is {id}, not the source ({})",
                    self.want
                );
                self.once(ctx, EventKind::SourceIgnored, msg);
                self.mismatched.insert(c);
                continue;
            }
            let msg = format!(
                "the source reappeared as {shown} (identity matched: {}; {} bytes)",
                self.want, self.size
            );
            self.once(ctx, EventKind::SourceBack, msg);
            match self.finder.recheck(&c.path) {
                Ok(summary) => {
                    let msg = format!("pre-flight checks passed on {shown}: {summary}");
                    self.once(ctx, EventKind::SourceBack, msg);
                }
                Err(why) => {
                    return Some(ReconnectOutcome::Failed(format!(
                        "the source came back as {shown} but the pre-flight checks refused it: \
                         {why}"
                    )))
                }
            }
            if let Err(e) = source.reopen(&c.path) {
                let msg = format!("cannot open {shown} yet: {e}");
                self.once(ctx, EventKind::SourceWaiting, msg);
                continue;
            }
            match self.finder.adopted(&c.path) {
                Ok(notes) => {
                    for n in notes {
                        (ctx.note)(EventKind::SourceBack, n);
                    }
                }
                Err(e) => {
                    return Some(ReconnectOutcome::Failed(format!(
                        "reopened {shown} but could not prepare it: {e}"
                    )))
                }
            }
            self.used += 1;
            self.path = c.path;
            return Some(ReconnectOutcome::Resumed(shown));
        }
        None
    }
}

impl Reconnect for Reconnector<'_> {
    fn reconnect(
        &mut self,
        source: &mut dyn BlockSource,
        ctx: &mut ReconnectCtx<'_>,
    ) -> ReconnectOutcome {
        if self.used >= self.opts.max_reconnects {
            return ReconnectOutcome::Failed(format!(
                "the source went away again after {} reconnect(s), the most allowed \
                 (--max-reconnects); stopping",
                self.used
            ));
        }
        // "Logged once" means once per disappearance.
        self.logged.clear();
        (ctx.note)(
            EventKind::SourceWaiting,
            format!(
                "waiting up to {} s for the same drive ({}, {} bytes) to come back; it was {} \
                 (reconnect {} of at most {})",
                self.opts.max_wait.as_secs(),
                self.want,
                self.size,
                self.path.display(),
                self.used + 1,
                self.opts.max_reconnects
            ),
        );
        let start = ctx.clock.now();
        loop {
            if ctx.stop.load(Ordering::SeqCst) {
                return ReconnectOutcome::Interrupted;
            }
            if let Some(done) = self.poll(source, ctx) {
                return done;
            }
            let waited = ctx.clock.now().saturating_sub(start);
            if waited >= self.opts.max_wait {
                return ReconnectOutcome::Failed(format!(
                    "the source did not come back within {} s (--wait-reconnect)",
                    self.opts.max_wait.as_secs()
                ));
            }
            if ctx.stop.load(Ordering::SeqCst) {
                return ReconnectOutcome::Interrupted;
            }
            let nap = self
                .opts
                .poll_interval
                .min(self.opts.max_wait - waited)
                .max(Duration::from_millis(1));
            self.finder.sleep(nap);
        }
    }
}
