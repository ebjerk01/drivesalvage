// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux block/character devices as a [`Transport`].
//!
//! Provenance: Linux SG_IO and NVMe passthrough semantics as documented in the UAPI
//! headers `scsi/sg.h` and `linux/nvme_ioctl.h`; SAT-4 for the ATA PASS-THROUGH
//! result handling (see [`crate::ata`]).
//!
//! # Open flags
//!
//! Devices are opened `O_RDONLY | O_NONBLOCK` (std adds `O_CLOEXEC`), never
//! `O_RDWR`, `O_EXCL` or `O_DIRECT`, except by
//! [`LinuxDevice::open_for_burning`] (`O_RDWR | O_NONBLOCK`, only under
//! `Policy::WriteMedium`):
//! - `O_RDONLY` is enough for SG_IO with ATA PASS-THROUGH and for the NVMe admin
//!   ioctl when the process has CAP_SYS_RAWIO / CAP_SYS_ADMIN (normally: root).
//!   Linux only applies its SCSI command filter to unprivileged read-only openers.
//!   Without those capabilities the ioctl fails with EPERM; we report that and do
//!   not retry with write access.
//! - `O_NONBLOCK` lets the open succeed on removable or not-ready SCSI devices
//!   (for example a USB bridge with a drive that does not answer) and avoids
//!   blocking in open. SG_IO and the NVMe ioctl are still synchronous.
//! - Closing a descriptor that was opened read-only does not trigger the block
//!   layer's write-back or partition re-read that an `O_RDWR` close can.
//!
//! # Optical drives (`/dev/sr*`, `/dev/sg*`)
//!
//! - `O_NONBLOCK` matters even more here: a blocking open of a CD-ROM block device
//!   makes the kernel's cdrom driver check for media, and depending on its options
//!   close the tray and lock the door (it sends its own commands). A non-blocking
//!   open is an "ioctl only" open: none of that happens, and closing does not
//!   unlock or eject.
//! - MMC read commands (INQUIRY, GET CONFIGURATION, READ (10)/(12), READ CD, READ
//!   TOC, ...) are accepted on a read-only descriptor without CAP_SYS_RAWIO: the
//!   kernel's SG_IO command filter allows them for openers with read access.
//!   Observed on Linux 7.0 (Ubuntu) for `/dev/sr0` (root:cdrom 0660) and
//!   `/dev/sg1` by an unprivileged member of the `cdrom` group.
//! - The opt-in drive-state commands (SET CD SPEED, SET STREAMING, MODE SELECT
//!   (10); see [`crate::allow_mmc`]) go through the same read-only descriptor.
//!   The kernel's SG_IO filter does not count them as read commands, so an
//!   unprivileged read-only opener is expected to get EPERM and root
//!   (CAP_SYS_RAWIO) to be needed. This is not verified on hardware yet. The
//!   device is never reopened with write access for them.
//! - The largest transfer comes from the kernel: `BLKSECTGET` on the block node,
//!   `SG_GET_RESERVED_SIZE` on an sg node ([`LinuxDevice::max_transfer_bytes`]).
//!   Callers fall back to small transfers when neither answers.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::ata::{self, AtaCommand, AtaOutcome, SgStatus};
use crate::mmc::{self, MmcCommand, MmcOutcome};
use crate::nvme::{NvmeAdminCommand, NvmeOutcome};
use crate::sealed::Checked;
use crate::sys;
use crate::{Transport, TransportError};

/// Which passthrough a device node carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    /// SCSI disk or sg node with a SATL in front of an ATA device (libata, USB
    /// bridges that implement SAT).
    AtaSat,
    /// NVMe controller (`/dev/nvmeN`) or namespace (`/dev/nvmeNnM`).
    Nvme,
    /// Optical drive speaking MMC: `/dev/srN`, or its `/dev/sgN` node when chosen
    /// explicitly.
    Mmc,
    /// Tape drive (SSC): the non-rewinding `/dev/nstN`, or its `/dev/sgN` node
    /// when chosen explicitly. The rewinding `/dev/stN` nodes are refused by
    /// [`LinuxDevice::open`]: closing one rewinds the tape.
    Tape,
}

/// A rewinding st node (`st0`, `st0l`, `st0m`, `st0a`): the st driver
/// rewinds the tape when it is closed.
pub fn is_rewinding_tape_name(name: &str) -> bool {
    name.strip_prefix("st")
        .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
}

impl DeviceKind {
    /// Infer the kind from a device path after resolving symlinks (for example
    /// `/dev/disk/by-id/...`). Resolving a path does not open the device.
    pub fn from_path(path: &Path) -> Option<DeviceKind> {
        let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let name = real.file_name()?.to_str()?;
        if name.starts_with("nvme") {
            Some(DeviceKind::Nvme)
        } else if name.starts_with("sr") || name.starts_with("scd") {
            Some(DeviceKind::Mmc)
        } else if name.starts_with("nst") || is_rewinding_tape_name(name) {
            Some(DeviceKind::Tape)
        } else if name.starts_with("sd") || name.starts_with("sg") {
            Some(DeviceKind::AtaSat)
        } else {
            None
        }
    }
}

/// Open the tray of an optical drive (`/dev/srN`) through the kernel's cdrom
/// driver (the `CDROMEJECT` ioctl).
///
/// This is not an MMC passthrough command and not on the allow-list: it moves
/// the tray and reads or writes no medium data. It exists for an explicit user
/// action in the desktop UI (its Eject button and its "eject when finished"
/// option), as the fallback when udisks refuses; the CLI never ejects. The
/// kernel refuses while a filesystem on the disc is mounted, so unmount first.
pub fn eject_tray(path: &Path) -> io::Result<()> {
    if DeviceKind::from_path(path) != Some(DeviceKind::Mmc) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not an optical drive (srN)", path.display()),
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.file_type().is_block_device() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a block device", path.display()),
        ));
    }
    sys::cdrom_eject(file.as_fd())
}

/// Open and close the tray of an optical drive (`/dev/srN`) through the
/// kernel's cdrom driver (CDROMEJECT, then CDROMCLOSETRAY), so that the drive
/// reads the disc afresh. For an explicit user request only (`burn --reload`
/// after a simulation, whose state many drives keep until the disc is
/// reloaded). Like [`eject_tray`], not an MMC passthrough command; the kernel
/// refuses while the disc is mounted or the drive is open elsewhere.
pub fn reload_tray(path: &Path) -> io::Result<()> {
    eject_tray(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    sys::cdrom_close_tray(file.as_fd())
}

/// Default command timeout. Failing drives can take a long time to answer; a
/// longer timeout avoids resets in the middle of internal error recovery.
pub const DEFAULT_TIMEOUT_MS: u32 = 30_000;

/// An opened device node.
#[derive(Debug)]
pub struct LinuxDevice {
    file: File,
    path: PathBuf,
    kind: DeviceKind,
    timeout_ms: u32,
}

impl LinuxDevice {
    /// Open `path` read-only and non-blocking. Fails unless it is a block or
    /// character device.
    pub fn open(path: &Path, kind: DeviceKind) -> io::Result<LinuxDevice> {
        if kind == DeviceKind::Tape {
            let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            let name = real.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if is_rewinding_tape_name(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{} is a rewinding tape node: closing it rewinds the tape; use the \
                         non-rewinding /dev/n{name} or the drive's /dev/sgN",
                        path.display()
                    ),
                ));
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let ft = file.metadata()?.file_type();
        if !(ft.is_block_device() || ft.is_char_device()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a block or character device", path.display()),
            ));
        }
        Ok(LinuxDevice {
            file,
            path: path.to_path_buf(),
            kind,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        })
    }

    /// Open an optical drive (`/dev/srN` or its `/dev/sgN`) for burning:
    /// read-write and non-blocking (an "ioctl only" open: the kernel's cdrom
    /// driver sends nothing of its own). Linux lets a write-capable opener
    /// in the cdrom group send MMC write commands through SG_IO without
    /// CAP_SYS_RAWIO. Refused unless `policy` is
    /// [`Policy::WriteMedium`](drivesalvage_core::Policy::WriteMedium), and
    /// every command still passes the allow-list and that policy.
    pub fn open_for_burning(
        path: &Path,
        policy: drivesalvage_core::Policy,
    ) -> io::Result<LinuxDevice> {
        policy
            .check("open for burning", drivesalvage_core::Effect::WriteMedium)
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e.to_string()))?;
        if DeviceKind::from_path(path) != Some(DeviceKind::Mmc)
            && !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("sg"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not an optical drive (srN or sgN)", path.display()),
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let ft = file.metadata()?.file_type();
        if !(ft.is_block_device() || ft.is_char_device()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a block or character device", path.display()),
            ));
        }
        Ok(LinuxDevice {
            file,
            path: path.to_path_buf(),
            kind: DeviceKind::Mmc,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn kind(&self) -> DeviceKind {
        self.kind
    }

    pub fn set_timeout_ms(&mut self, ms: u32) {
        self.timeout_ms = ms;
    }

    /// The opened node's metadata (fstat of the descriptor, not of the path):
    /// what `drivesalvage-helper` binds a drive by.
    pub fn metadata(&self) -> io::Result<std::fs::Metadata> {
        self.file.metadata()
    }

    /// For an NVMe namespace block device, the namespace ID the kernel maps it to.
    /// `None` for controller character devices and non-NVMe devices.
    pub fn nvme_namespace_id(&self) -> Option<u32> {
        if self.kind != DeviceKind::Nvme {
            return None;
        }
        sys::nvme_namespace_id(self.file.as_fd())
            .ok()
            .filter(|&n| n != 0)
    }

    /// The largest single transfer the kernel accepts for this node, in bytes:
    /// `BLKSECTGET` × 512 for a block device, the sg reserved buffer for a
    /// character device. `None` when the kernel does not say.
    pub fn max_transfer_bytes(&self) -> Option<usize> {
        let ft = self.file.metadata().ok()?.file_type();
        if ft.is_block_device() {
            let s = sys::blk_max_sectors(self.file.as_fd()).ok()?;
            (s > 0).then(|| usize::from(s) * 512)
        } else if ft.is_char_device() {
            let n = sys::sg_reserved_size(self.file.as_fd()).ok()?;
            usize::try_from(n).ok().filter(|&n| n > 0)
        } else {
            None
        }
    }
}

/// Installs a SIGINT handler that only records the signal, so a long read can
/// stop between commands and leave its output consistent. A second Ctrl-C
/// terminates the process at once (default action restored).
pub fn catch_sigint() -> io::Result<()> {
    sys::catch_sigint()
}

/// Whether SIGINT arrived since [`catch_sigint`].
pub fn sigint_received() -> bool {
    sys::interrupted()
}

impl Transport for LinuxDevice {
    fn raw_ata_pio_in(
        &mut self,
        _proof: Checked,
        cmd: &AtaCommand,
        buf: &mut [u8],
    ) -> Result<AtaOutcome, TransportError> {
        if self.kind != DeviceKind::AtaSat {
            return Err(TransportError::NotSupported(
                "ATA commands need a SCSI/SAT device node",
            ));
        }
        let cdb = cmd.cdb();
        let mut sense = [0u8; 32];
        let out = sys::sg_io_from_dev(self.file.as_fd(), &cdb, buf, &mut sense, self.timeout_ms)?;
        let sense_len = usize::from(out.sb_len_wr).min(sense.len());
        let st = SgStatus {
            scsi_status: out.status,
            host_status: out.host_status,
            driver_status: out.driver_status,
            resid: out.resid,
        };
        ata::evaluate(&st, &sense[..sense_len], buf.len())
    }

    fn raw_nvme_admin(
        &mut self,
        _proof: Checked,
        cmd: &NvmeAdminCommand,
        buf: &mut [u8],
    ) -> Result<NvmeOutcome, TransportError> {
        if self.kind != DeviceKind::Nvme {
            return Err(TransportError::NotSupported(
                "NVMe commands need an NVMe device node",
            ));
        }
        let (rc, result) = sys::nvme_admin_from_dev(self.file.as_fd(), cmd, buf, self.timeout_ms)?;
        if rc != 0 {
            return Err(TransportError::Nvme {
                status: (rc & 0xffff) as u16,
            });
        }
        Ok(NvmeOutcome { result })
    }

    fn raw_mmc_in(
        &mut self,
        _proof: Checked,
        cmd: &MmcCommand,
        buf: &mut [u8],
        exact: bool,
    ) -> Result<MmcOutcome, TransportError> {
        if self.kind != DeviceKind::Mmc {
            return Err(TransportError::NotSupported(
                "MMC commands need an optical drive node (/dev/srN, or /dev/sgN opened as MMC)",
            ));
        }
        let mut sense = [0u8; 64];
        let out = sys::sg_io(
            self.file.as_fd(),
            cmd.cdb(),
            buf,
            &mut sense,
            self.timeout_ms,
        )?;
        let sense_len = usize::from(out.sb_len_wr).min(sense.len());
        let st = SgStatus {
            scsi_status: out.status,
            host_status: out.host_status,
            driver_status: out.driver_status,
            resid: out.resid,
        };
        mmc::evaluate(&st, &sense[..sense_len], buf.len(), exact)
    }

    fn raw_scsi_in(
        &mut self,
        _proof: Checked,
        cmd: &MmcCommand,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> Result<MmcOutcome, TransportError> {
        if self.kind != DeviceKind::AtaSat {
            return Err(TransportError::NotSupported(
                "SCSI disk commands need a disk node (/dev/sdX or its /dev/sgN)",
            ));
        }
        let mut sense = [0u8; 64];
        let out = sys::sg_io(self.file.as_fd(), cmd.cdb(), buf, &mut sense, timeout_ms)?;
        let sense_len = usize::from(out.sb_len_wr).min(sense.len());
        let st = SgStatus {
            scsi_status: out.status,
            host_status: out.host_status,
            driver_status: out.driver_status,
            resid: out.resid,
        };
        mmc::evaluate(&st, &sense[..sense_len], buf.len(), true)
    }

    fn raw_scsi_cmd(
        &mut self,
        _proof: Checked,
        target: crate::ScsiTarget,
        cmd: &MmcCommand,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> Result<crate::ScsiResponse, TransportError> {
        let ok = match target {
            crate::ScsiTarget::Block => self.kind == DeviceKind::AtaSat,
            crate::ScsiTarget::Tape => self.kind == DeviceKind::Tape,
        };
        if !ok {
            return Err(TransportError::NotSupported(
                "SCSI disk commands need a disk node (/dev/sdX, /dev/sgN), tape commands a tape \
                 node (/dev/nstN, /dev/sgN opened as a tape)",
            ));
        }
        let mut sense = [0u8; 96];
        let out = sys::sg_io(self.file.as_fd(), cmd.cdb(), buf, &mut sense, timeout_ms)?;
        // DRIVER_SENSE (08h) only says sense data is present; low bits are errors.
        if out.host_status != 0 || out.driver_status & 0x07 != 0 {
            return Err(TransportError::Host {
                scsi_status: out.status,
                host_status: out.host_status,
                driver_status: out.driver_status,
            });
        }
        let sense_len = usize::from(out.sb_len_wr).min(sense.len());
        let resid = usize::try_from(out.resid.max(0)).unwrap_or(0);
        Ok(crate::ScsiResponse {
            status: out.status,
            transferred: buf.len().saturating_sub(resid),
            sense_bytes: sense[..sense_len].to_vec(),
        })
    }

    fn raw_mmc_out(
        &mut self,
        _proof: Checked,
        cmd: &MmcCommand,
        data: &[u8],
    ) -> Result<MmcOutcome, TransportError> {
        if self.kind != DeviceKind::Mmc {
            return Err(TransportError::NotSupported(
                "MMC commands need an optical drive node (/dev/srN, or /dev/sgN opened as MMC)",
            ));
        }
        let mut sense = [0u8; 64];
        let out = sys::sg_io_to_dev(
            self.file.as_fd(),
            cmd.cdb(),
            data,
            &mut sense,
            self.timeout_ms,
        )?;
        let sense_len = usize::from(out.sb_len_wr).min(sense.len());
        let st = SgStatus {
            scsi_status: out.status,
            host_status: out.host_status,
            driver_status: out.driver_status,
            resid: out.resid,
        };
        // The whole parameter list must reach the drive.
        mmc::evaluate(&st, &sense[..sense_len], data.len(), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests only look at path names; they never open a device.
    #[test]
    fn kind_from_path_names() {
        assert_eq!(
            DeviceKind::from_path(Path::new("/nonexistent/nvme0n1")),
            Some(DeviceKind::Nvme)
        );
        assert_eq!(
            DeviceKind::from_path(Path::new("/nonexistent/sdb")),
            Some(DeviceKind::AtaSat)
        );
        assert_eq!(
            DeviceKind::from_path(Path::new("/nonexistent/sg3")),
            Some(DeviceKind::AtaSat)
        );
        assert_eq!(
            DeviceKind::from_path(Path::new("/nonexistent/mmcblk0")),
            None
        );
        assert_eq!(
            DeviceKind::from_path(Path::new("/nonexistent/sr0")),
            Some(DeviceKind::Mmc)
        );
        assert_eq!(
            DeviceKind::from_path(Path::new("/nonexistent/nst0")),
            Some(DeviceKind::Tape)
        );
        assert_eq!(
            DeviceKind::from_path(Path::new("/nonexistent/st0")),
            Some(DeviceKind::Tape)
        );
        assert!(is_rewinding_tape_name("st0l") && !is_rewinding_tape_name("nst0"));
        assert!(!is_rewinding_tape_name("stdin"));
    }

    #[test]
    fn rewinding_tape_nodes_are_refused() {
        let r = LinuxDevice::open(Path::new("/nonexistent/st0"), DeviceKind::Tape);
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn regular_files_are_rejected() {
        // A regular file, not a device: open must refuse it before any ioctl.
        let p = std::env::temp_dir().join(format!("drivesalvage-test-{}", std::process::id()));
        std::fs::write(&p, b"not a device").unwrap();
        let r = LinuxDevice::open(&p, DeviceKind::AtaSat);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}
