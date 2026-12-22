// SPDX-License-Identifier: GPL-3.0-or-later
//! The vhba control device: open, the identity ioctl, non-blocking read and
//! write, and waiting for a command.
//!
//! This is the only module of the crate with `unsafe` code: the vhba identity
//! ioctl (`0xBEEF001`, four `unsigned int`s: SCSI host, channel, id, LUN) has
//! no safe wrapper.
//!
//! Provenance: the ioctl numbers and argument layout are taken from the public
//! vhba kernel module source (`vhba.c`, vhba-module 20250329,
//! GPL-2.0-or-later), used as the interface definition of a dependency; poll(2),
//! ioctl(2) and open(2) from the Linux man pages.

#![allow(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The control device node.
pub const CONTROL: &str = "/dev/vhba_ctl";

/// `VHBA_IOCTL_GET_ID` in vhba.c: host, channel, id, lun.
const IOCTL_GET_ID: libc::c_ulong = 0xBEEF001;

/// Where the kernel put the target: `/sys/bus/scsi/devices/H:C:I:L`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScsiAddress {
    pub host: u32,
    pub channel: u32,
    pub id: u32,
    pub lun: u32,
}

impl std::fmt::Display for ScsiAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}:{}", self.host, self.channel, self.id, self.lun)
    }
}

/// One open of the control device: one SCSI target. Dropping it removes the
/// target (the kernel fails its queued commands with DID_NO_CONNECT).
#[derive(Debug)]
pub struct Control {
    file: File,
    address: ScsiAddress,
}

fn get_id(file: &File) -> io::Result<ScsiAddress> {
    use std::os::fd::AsRawFd;
    let mut ident = [0 as libc::c_uint; 4];
    // SAFETY: the fd is open for the whole call; the kernel writes exactly four
    // `unsigned int`s to the pointer, and `ident` is a writable array of four.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), IOCTL_GET_ID as _, ident.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ScsiAddress {
        host: ident[0],
        channel: ident[1],
        id: ident[2],
        lun: ident[3],
    })
}

impl Control {
    /// Opens the control device (read-write, non-blocking, close-on-exec):
    /// the kernel adds a target and starts scanning it.
    pub fn open(path: &Path) -> io::Result<Control> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let address = get_id(&file)?;
        Ok(Control { file, address })
    }

    pub fn address(&self) -> ScsiAddress {
        self.address
    }

    /// Waits up to `timeout` for a queued command; `Ok(false)` on timeout.
    pub fn wait(&self, timeout: Duration) -> io::Result<bool> {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};
        let mut fds = [PollFd::new(&self.file, PollFlags::IN)];
        let ts = Timespec {
            tv_sec: timeout.as_secs() as _,
            tv_nsec: timeout.subsec_nanos() as _,
        };
        match poll(&mut fds, Some(&ts)) {
            Ok(n) => Ok(n > 0),
            Err(rustix::io::Errno::INTR) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Reads the next queued command into `buf`; `Ok(None)` when none is
    /// queued.
    pub fn next(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        match self.file.read(buf) {
            Ok(n) => Ok(Some(n)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Writes one response (one `write`; the kernel takes it whole or not at
    /// all).
    pub fn respond(&mut self, b: &[u8]) -> io::Result<()> {
        let n = self.file.write(b)?;
        if n != b.len() {
            return Err(io::Error::other(format!(
                "vhba took {n} of {} response bytes",
                b.len()
            )));
        }
        Ok(())
    }

    /// The descriptor (for diagnostics).
    pub fn fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.file.as_fd()
    }
}
