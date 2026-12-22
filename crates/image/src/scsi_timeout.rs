// SPDX-License-Identifier: GPL-3.0-or-later
//! `image --read-timeout`: shorten the kernel's SCSI command timeout of the source
//! disk for one run, and put the old value back on every way out.
//!
//! # Provenance
//!
//! Linux sysfs: a SCSI device's `timeout` attribute
//! (`/sys/block/<disk>/device/timeout`, read-write for root) is the time in
//! seconds the SCSI midlayer gives one command before it times the command out
//! and starts error handling (abort, then device, bus and host resets); the
//! default is 30 s. It is a host setting: changing it sends nothing to the drive.
//! The `sd` driver retries a failed read a few times, so one hung read can block
//! for a multiple of it. Nothing here comes from ddrescue or any other tool.
//!
//! # Why this mechanism (and what it does not do)
//!
//! Three ways to bound one read were considered:
//!
//! 1. **This one: the sysfs `timeout` of the source disk.** It applies to the
//!    ordinary `pread(2)` path the engine already uses, needs no new command in
//!    the allow-list, and works the same for SATA (libata), usb-storage and UAS.
//!    It needs root, changes a host-wide setting of that one disk for the run, and
//!    so must be restored (this module) and logged (the CLI).
//! 2. **SG_IO READ (10)/(16) with a short timeout per command.** Finer grained
//!    (a short timeout for sector reads only), but a second read path through the
//!    transport crate, with its own allow-list entries, sense decoding and
//!    alignment rules. When an SG_IO timeout expires the kernel runs the same
//!    error handling (abort, resets), so it would not avoid a bridge reset either.
//!    Left for later.
//! 3. **A watchdog thread around `pread`.** It cannot cancel the command in the
//!    kernel; the thread stays blocked for the full kernel timeout. Not enough on
//!    its own.
//!
//! No host-side mechanism *cancels* a command a drive's firmware is stuck on
//! without error handling: on usb-storage (Bulk-Only) the only abort is a reset of
//! the bridge, after which a sick drive may drop off the bus. What a short timeout
//! buys is that the hang lasts seconds instead of 30 s or more per attempt, the
//! engine learns of it sooner and skips past it (see
//! [`crate::engine`], read timeouts), and the drive spends less time stuck in its
//! own recovery. Pair it with `--wait-reconnect` for the resets that still drop
//! the drive.
//!
//! # Restore guarantees
//!
//! [`TimeoutGuard`] reads the original value before writing the new one. It
//! writes the original back in [`TimeoutGuard::restore`] (the normal path, whose
//! result the CLI logs), and otherwise in `Drop`: on an early return and on a
//! panic that unwinds. When the source goes away, its sysfs directory goes with
//! it, and so does the setting; after a reconnect, [`TimeoutGuard::move_to`] reads
//! the new node's value, sets the short timeout there and from then on restores
//! that node. Restoring a device that is gone is reported as such, not as a
//! failure. Not covered: a second Ctrl-C (the process ends at once), `kill -9`
//! and power loss; the setting then stays until the disk is unplugged or the
//! host reboots, or until it is written back by hand.

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::Serialize;

/// Where the `timeout` attribute of a disk lives. [`SysfsTimeout`] is the real
/// one; tests use a fake.
pub trait TimeoutAttr {
    /// The current timeout of `disk` (a kernel name such as `sdb`), in seconds.
    fn read(&self, disk: &str) -> io::Result<u32>;
    /// Set the timeout of `disk`.
    fn write(&self, disk: &str, secs: u32) -> io::Result<()>;
    /// The attribute's path, for messages and the case log.
    fn describe(&self, disk: &str) -> String;
}

/// `<sysfs>/block/<disk>/device/timeout`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysfsTimeout {
    /// The sysfs mount point, normally `/sys`.
    pub sysfs: PathBuf,
}

impl Default for SysfsTimeout {
    fn default() -> Self {
        SysfsTimeout {
            sysfs: PathBuf::from("/sys"),
        }
    }
}

impl SysfsTimeout {
    fn path(&self, disk: &str) -> io::Result<PathBuf> {
        if disk.is_empty() || disk.contains('/') || disk.starts_with('.') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bad disk name {disk:?}"),
            ));
        }
        Ok(self.sysfs.join("block").join(disk).join("device/timeout"))
    }
}

impl TimeoutAttr for SysfsTimeout {
    fn read(&self, disk: &str) -> io::Result<u32> {
        let p = self.path(disk)?;
        let s = fs::read_to_string(&p)?;
        s.trim().parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: not a number: {:?}", p.display(), s.trim()),
            )
        })
    }

    fn write(&self, disk: &str, secs: u32) -> io::Result<()> {
        let p = self.path(disk)?;
        // The attribute must already exist: never create a file in sysfs's place.
        let m = fs::metadata(&p)?;
        if !m.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not an attribute file", p.display()),
            ));
        }
        // As `echo N > attribute` does (O_TRUNC is ignored by sysfs).
        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&p)
            .and_then(|mut f| io::Write::write_all(&mut f, format!("{secs}\n").as_bytes()))
    }

    fn describe(&self, disk: &str) -> String {
        self.path(disk)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| format!("(bad disk name {disk:?})"))
    }
}

/// One change of the setting, for the case log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimeoutChange {
    /// `set`, `moved`, `restored`, `gone` (the device went away with its
    /// setting) or `restore-failed`.
    pub action: &'static str,
    /// The attribute.
    pub attribute: String,
    /// The value before, in seconds, when known.
    pub before: Option<u32>,
    /// The value written, in seconds, when one was.
    pub after: Option<u32>,
    /// What happened, for people.
    pub detail: String,
}

impl TimeoutChange {
    /// Whether this records a restore that did not happen although the device
    /// is still there.
    pub fn is_failure(&self) -> bool {
        self.action == "restore-failed"
    }
}

/// The short timeout, in force until restored (see the module docs).
pub struct TimeoutGuard {
    attr: Box<dyn TimeoutAttr>,
    disk: String,
    original: u32,
    secs: u32,
    done: bool,
}

impl std::fmt::Debug for TimeoutGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimeoutGuard")
            .field("disk", &self.disk)
            .field("original", &self.original)
            .field("secs", &self.secs)
            .field("done", &self.done)
            .finish()
    }
}

fn is_gone(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
        || matches!(e.raw_os_error(), Some(libc::ENODEV | libc::ENXIO))
}

impl TimeoutGuard {
    /// Read the timeout of `disk`, then set it to `secs`.
    pub fn apply(
        attr: Box<dyn TimeoutAttr>,
        disk: &str,
        secs: u32,
    ) -> io::Result<(TimeoutGuard, TimeoutChange)> {
        let what = attr.describe(disk);
        let original = attr
            .read(disk)
            .map_err(|e| io::Error::new(e.kind(), format!("cannot read {what}: {e}")))?;
        attr.write(disk, secs).map_err(|e| {
            let hint = if e.kind() == io::ErrorKind::PermissionDenied {
                " (needs root)"
            } else {
                ""
            };
            io::Error::new(e.kind(), format!("cannot write {what}: {e}{hint}"))
        })?;
        let change = TimeoutChange {
            action: "set",
            attribute: what,
            before: Some(original),
            after: Some(secs),
            detail: format!(
                "the kernel's SCSI command timeout of {disk} is {secs} s for this run (was \
                 {original} s); it is restored at the end"
            ),
        };
        Ok((
            TimeoutGuard {
                attr,
                disk: disk.to_string(),
                original,
                secs,
                done: false,
            },
            change,
        ))
    }

    /// The disk whose setting is held.
    pub fn disk(&self) -> &str {
        &self.disk
    }

    /// The value that will be restored.
    pub fn original(&self) -> u32 {
        self.original
    }

    /// The source came back as `disk`: restore the old disk if it is still there
    /// (normally it went away with its setting), then hold `disk` instead.
    pub fn move_to(&mut self, disk: &str) -> io::Result<Vec<TimeoutChange>> {
        let mut out = Vec::new();
        if disk != self.disk {
            out.push(self.put_back());
        }
        let what = self.attr.describe(disk);
        let before = self
            .attr
            .read(disk)
            .map_err(|e| io::Error::new(e.kind(), format!("cannot read {what}: {e}")))?;
        // Until the write succeeds the new node is not ours to restore.
        self.done = true;
        self.attr
            .write(disk, self.secs)
            .map_err(|e| io::Error::new(e.kind(), format!("cannot write {what}: {e}")))?;
        // A new node starts with the kernel's value for it, which is what to
        // restore. The same node still showing our value never went away: keep
        // its original.
        if !(disk == self.disk && before == self.secs) {
            self.original = before;
        }
        self.disk = disk.to_string();
        self.done = false;
        out.push(TimeoutChange {
            action: "moved",
            attribute: what,
            before: Some(before),
            after: Some(self.secs),
            detail: format!(
                "the source came back as {disk}: its SCSI command timeout is {} s for the rest \
                 of the run (was {before} s)",
                self.secs
            ),
        });
        Ok(out)
    }

    fn put_back(&mut self) -> TimeoutChange {
        let what = self.attr.describe(&self.disk);
        self.done = true;
        match self.attr.write(&self.disk, self.original) {
            Ok(()) => TimeoutChange {
                action: "restored",
                attribute: what,
                before: Some(self.secs),
                after: Some(self.original),
                detail: format!(
                    "the SCSI command timeout of {} is back to {} s",
                    self.disk, self.original
                ),
            },
            Err(e) if is_gone(&e) => TimeoutChange {
                action: "gone",
                attribute: what,
                before: Some(self.secs),
                after: None,
                detail: format!(
                    "{} is gone, and its setting with it; nothing to restore",
                    self.disk
                ),
            },
            Err(e) => TimeoutChange {
                action: "restore-failed",
                attribute: what.clone(),
                before: Some(self.secs),
                after: None,
                detail: format!(
                    "WARNING: could not restore {what} to {} s: {e}; write it back by hand \
                     (echo {} > {what})",
                    self.original, self.original
                ),
            },
        }
    }

    /// Write the original value back and say how that went.
    pub fn restore(mut self) -> TimeoutChange {
        self.put_back()
    }
}

impl Drop for TimeoutGuard {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.put_back();
        }
    }
}
