// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only transport layer for drivesalvage.
//!
//! Provenance: written from SAT-4 (INCITS 491) ATA PASS-THROUGH (16) and its sense
//! data definitions, SPC-4/SPC-5 sense data formats, ACS-4 command definitions, the
//! NVM Express Base Specification 2.0 admin commands, MMC-6 (T10/1836-D r2g) for
//! optical drives (see [`mmc`] and [`allow_mmc`]), and the Linux UAPI headers
//! `scsi/sg.h` (struct sg_io_hdr) and `linux/nvme_ioctl.h` (struct nvme_passthru_cmd)
//! for ioctl layouts. No vendor code, firmware, vendor tools or third-party tool
//! source was consulted.
//!
//! # Safety model
//!
//! - Every command that can reach a drive goes through the [`Transport`] trait's
//!   provided methods, which look the command up in the static [`allow::ALLOW_LIST`]
//!   (ATA, NVMe) or [`allow_mmc::MMC_ALLOW_LIST`] (optical drives) and call
//!   [`Policy::check`](drivesalvage_core::Policy::check) **before** any I/O.
//!   Unlisted commands are checked as [`Effect::Unknown`](drivesalvage_core::Effect)
//!   and therefore refused.
//! - The trait is sealed: its raw send methods take a proof value that only the
//!   allow-list check can create, so neither this crate's callers nor other crates
//!   can skip the check.
//! - Only PIO data-in ATA commands, data-from-device NVMe admin commands and
//!   data-in or no-data MMC commands are expressible, plus the opt-in MMC
//!   drive-state commands ([`Effect::DriveState`](drivesalvage_core::Effect)):
//!   SET CD SPEED (no data), SET STREAMING (one validated Performance
//!   Descriptor out) and MODE SELECT (10) of page 01h, whose parameter list the
//!   transport builds itself from the drive's current page so that only the Read
//!   Retry Count can differ. They need
//!   [`Policy::ReadOnlyWithDriveState`](drivesalvage_core::Policy), passed
//!   explicitly by the caller; [`Transport::mmc_in`] never sends them.
//! - Optical medium writes (burning, blanking, formatting, closing) go
//!   through their own allow-list, [`allow_burn::BURN_ALLOW_LIST`], and only
//!   [`Transport::mmc_write`] / [`Transport::mmc_set_write_parameters`] send
//!   them, under [`Policy::WriteMedium`](drivesalvage_core::Policy) only.
//!   Block-device writes go through [`blockdev`] under
//!   [`Policy::WriteDevice`](drivesalvage_core::Policy) only. No other write
//!   has a path to a device.
//! - `unsafe` code lives only in the private `sys` module (Linux ioctls).

pub mod allow;
pub mod allow_burn;
pub mod allow_ext;
pub mod allow_mmc;
pub mod allow_scsi;
pub mod ata;
pub mod blockdev;
pub mod drivestate;
pub mod error;
pub mod helper;
pub mod mmc;
pub mod mock;
pub mod nvme;
pub mod scsi;
pub mod watchdog;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
mod sys;

pub use allow_burn::{WriteParams, WriteParamsReference};
pub use allow_mmc::{ErrorRecoveryReference, RetryCountChange};
pub use ata::{AtaCommand, AtaOutcome, AtaRegisters};
pub use error::TransportError;
pub use mmc::{MmcCommand, MmcOutcome};
pub use nvme::{NvmeAdminCommand, NvmeOutcome};
pub use scsi::{ScsiResponse, ScsiTarget};
pub use watchdog::{StallConfig, StallNotice, StallPhase, StallRecord, Watched};

mod sealed {
    /// Proof that a command passed the allow-list and policy check. It can only be
    /// created inside this crate, by [`crate::allow`].
    #[derive(Debug, Clone, Copy)]
    pub struct Checked {
        pub(crate) entry: &'static crate::allow::AllowEntry,
    }
}

use drivesalvage_core::Policy;
use sealed::Checked;

impl Checked {
    /// The allow-list entry the command matched.
    pub(crate) fn entry(self) -> &'static allow::AllowEntry {
        self.entry
    }
}

/// A device that can carry allow-listed, read-only commands.
///
/// Sealed: implemented only in this crate (the Linux device and the mock).
pub trait Transport {
    /// Send an allow-listed ATA command with PIO data-in, filling `buf`.
    ///
    /// The policy check runs before any I/O; a refused command never reaches the
    /// device.
    fn ata_pio_in(
        &mut self,
        cmd: &AtaCommand,
        buf: &mut [u8],
    ) -> Result<AtaOutcome, TransportError> {
        let proof = allow::check_ata(allow::ALLOW_LIST, cmd, buf.len())?;
        self.raw_ata_pio_in(proof, cmd, buf)
    }

    /// Send an allow-listed NVMe admin command that transfers data from the
    /// controller into `buf`.
    ///
    /// The policy check runs before any I/O; a refused command never reaches the
    /// device.
    fn nvme_admin(
        &mut self,
        cmd: &NvmeAdminCommand,
        buf: &mut [u8],
    ) -> Result<NvmeOutcome, TransportError> {
        let proof = allow::check_nvme(allow::ALLOW_LIST, cmd, buf.len())?;
        self.raw_nvme_admin(proof, cmd, buf)
    }

    /// Send an allow-listed MMC command to an optical drive, filling `buf` (empty
    /// for commands without data). Every CDB field is validated against `buf`
    /// before any I/O; reads must transfer the whole buffer.
    fn mmc_in(&mut self, cmd: &MmcCommand, buf: &mut [u8]) -> Result<MmcOutcome, TransportError> {
        let checked = allow_mmc::check_mmc(allow_mmc::MMC_ALLOW_LIST, cmd, buf.len())?;
        self.raw_mmc_in(checked.proof, cmd, buf, checked.exact)
    }

    /// Send an allow-listed MMC command that changes a volatile drive setting
    /// ([`Effect::DriveState`](drivesalvage_core::Effect)): SET CD SPEED (no
    /// `data`) or SET STREAMING (`data` = one Performance Descriptor). `policy`
    /// must permit drive state, i.e. [`Policy::ReadOnlyWithDriveState`], which
    /// only an explicit operator choice selects. The CDB and the parameter list
    /// are validated before any I/O. MODE SELECT is refused here: use
    /// [`Transport::mmc_set_read_retry_count`].
    fn mmc_drive_state(
        &mut self,
        policy: Policy,
        cmd: &MmcCommand,
        data: &[u8],
    ) -> Result<MmcOutcome, TransportError> {
        let proof = allow_mmc::check_mmc_out(allow_mmc::MMC_ALLOW_LIST, policy, cmd, data, None)?;
        self.raw_mmc_out(proof, cmd, data)
    }

    /// Send READ (12) with FUA = 1 ([`allow_ext::FUA_LIST`]): a re-read from
    /// the medium instead of the drive's cache. Only the caller knows whether
    /// the medium may hold unrecorded writes; send it only to ROM or finalized
    /// media. Every field is validated before any I/O.
    fn mmc_read_fua(
        &mut self,
        cmd: &MmcCommand,
        buf: &mut [u8],
    ) -> Result<MmcOutcome, TransportError> {
        let proof = allow_ext::check(allow_ext::FUA_LIST, cmd, buf.len())?;
        self.raw_mmc_in(proof, cmd, buf, true)
    }

    /// Send a data-in vendor command of the command set `set`, which the caller
    /// has identified on the drive ([`allow_ext::OMNIDRIVE_LIST`]: READ DISC
    /// RAW). Every field is validated before any I/O.
    fn mmc_vendor_in(
        &mut self,
        set: allow_ext::VendorCommandSet,
        cmd: &MmcCommand,
        buf: &mut [u8],
    ) -> Result<MmcOutcome, TransportError> {
        let table = match set {
            allow_ext::VendorCommandSet::OmniDrive => allow_ext::OMNIDRIVE_LIST,
        };
        let proof = allow_ext::check(table, cmd, buf.len())?;
        self.raw_mmc_in(proof, cmd, buf, true)
    }

    /// Send SBC READ (16) ([`allow_ext::SBC_LIST`]) to a disk node with its own
    /// command timeout in milliseconds. Every field is validated before any
    /// I/O; the whole buffer must be transferred.
    fn scsi_read16(
        &mut self,
        cmd: &MmcCommand,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> Result<MmcOutcome, TransportError> {
        let proof = allow_ext::check(allow_ext::SBC_LIST, cmd, buf.len())?;
        self.raw_scsi_in(proof, cmd, buf, timeout_ms)
    }

    /// Sets the Read Retry Count of the Read/Write Error Recovery mode page
    /// (01h) to `count` for the current power cycle (MODE SELECT (10) with SP =
    /// 0: never saved). The policy is checked first, before any I/O. The
    /// transport then reads the drive's current page 01h and its changeable
    /// mask itself (MODE SENSE (10)), builds the only MODE SELECT the allow-list
    /// permits (the current page with byte 3 changed) and validates it against
    /// that page. Nothing is sent when the count already has the value.
    fn mmc_set_read_retry_count(
        &mut self,
        policy: Policy,
        count: u8,
    ) -> Result<RetryCountChange, TransportError> {
        allow_mmc::check_policy(allow_mmc::MMC_ALLOW_LIST, policy, mmc::OP_MODE_SELECT10)?;
        let reference = ErrorRecoveryReference::read(self)?;
        let previous = reference.read_retry_count();
        let before = reference.page().to_vec();
        if previous == count {
            return Ok(RetryCountChange {
                before,
                previous,
                sent: false,
            });
        }
        let (cmd, data) = reference.mode_select(count);
        let proof = allow_mmc::check_mmc_out(
            allow_mmc::MMC_ALLOW_LIST,
            policy,
            &cmd,
            &data,
            Some(&reference),
        )?;
        self.raw_mmc_out(proof, &cmd, &data)?;
        Ok(RetryCountChange {
            before,
            previous,
            sent: true,
        })
    }

    /// Send an allow-listed recorder query ([`allow_burn::BURN_ALLOW_LIST`]
    /// entries with [`Effect::Read`](drivesalvage_core::Effect)): READ BUFFER
    /// CAPACITY, READ FORMAT CAPACITIES, GET PERFORMANCE write speeds, MODE
    /// SENSE (10) of page 05h. Checked under the default read-only policy;
    /// short replies are normal.
    fn mmc_burn_query(
        &mut self,
        cmd: &MmcCommand,
        buf: &mut [u8],
    ) -> Result<MmcOutcome, TransportError> {
        let proof = allow_burn::check_query_cmd(cmd, buf.len())?;
        self.raw_mmc_in(proof, cmd, buf, false)
    }

    /// Send an allow-listed command that records, blanks, formats or closes
    /// the medium ([`Effect::WriteMedium`](drivesalvage_core::Effect)), with
    /// its data (`data` empty for commands without). `policy` must be
    /// [`Policy::WriteMedium`], which only `burn` selects after the operator
    /// confirmed the drive and the medium; every other policy refuses before
    /// any I/O. The CDB and the data are validated first. MODE SELECT of page
    /// 05h is refused here: use [`Transport::mmc_set_write_parameters`].
    fn mmc_write(
        &mut self,
        policy: Policy,
        cmd: &MmcCommand,
        data: &[u8],
    ) -> Result<MmcOutcome, TransportError> {
        let proof = allow_burn::check_write_cmd(policy, cmd, data, None)?;
        self.raw_mmc_out(proof, cmd, data)
    }

    /// Sets the Write Parameters Page (05h) to `params` (MODE SELECT (10)
    /// with SP = 0). The policy is checked first, before any I/O; then the
    /// transport reads the drive's current page and changeable mask itself,
    /// builds the page with only the write fields changed and validates it
    /// against them. Returns the page before and the page sent.
    fn mmc_set_write_parameters(
        &mut self,
        policy: Policy,
        params: &WriteParams,
    ) -> Result<(Vec<u8>, Vec<u8>), TransportError> {
        allow_burn::check_write_policy(policy, allow_burn::OP_MODE_SELECT10)?;
        let reference = WriteParamsReference::read(self)?;
        let (cmd, data) = reference.mode_select(params);
        let proof = allow_burn::check_write_cmd(policy, &cmd, &data, Some(&reference))?;
        self.raw_mmc_out(proof, &cmd, &data)?;
        Ok((
            reference.page().to_vec(),
            data[mmc::MODE_HEADER10_LEN..].to_vec(),
        ))
    }

    /// Send a plain SCSI command from the allow-list of `target`
    /// ([`allow_scsi::BLOCK_LIST`] for disks, [`allow_scsi::TAPE_LIST`] for
    /// tape drives) under `policy`, filling `buf` (empty for commands without
    /// data), with its own timeout. The policy and every CDB field are checked
    /// before any I/O; [`Policy::ReadOnly`] permits only reads.
    ///
    /// The reply keeps its status and complete sense data (CHECK CONDITION is
    /// not an `Err` here: a tape reports filemarks and block lengths that
    /// way); use [`ScsiResponse::into_result`] where only success counts.
    /// `Err` means the command was refused, or the host, driver or ioctl
    /// failed. Reads ([`ScsiShape::Read16`](allow_scsi::ScsiShape)) must
    /// transfer the whole buffer.
    fn scsi(
        &mut self,
        target: ScsiTarget,
        policy: Policy,
        cmd: &MmcCommand,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> Result<ScsiResponse, TransportError> {
        let checked = allow_scsi::check(target, policy, cmd, buf.len())?;
        let r = self.raw_scsi_cmd(checked.proof, target, cmd, buf, timeout_ms)?;
        if checked.exact && r.is_success() && r.transferred != buf.len() {
            return Err(TransportError::ShortTransfer {
                expected: buf.len(),
                got: r.transferred,
            });
        }
        Ok(r)
    }

    /// [`Transport::scsi`] under the read-only policy with the default
    /// timeout, where only success counts.
    fn scsi_read(
        &mut self,
        target: ScsiTarget,
        cmd: &MmcCommand,
        buf: &mut [u8],
    ) -> Result<ScsiResponse, TransportError> {
        self.scsi(target, Policy::ReadOnly, cmd, buf, 30_000)?
            .into_result()
    }

    /// Commands that stalled on this transport so far (past their timeout
    /// plus a grace; see [`watchdog`]). Only a [`Watched`] transport keeps
    /// them; others have none.
    fn stall_records(&self) -> &[StallRecord] {
        &[]
    }

    /// A SCSI command for a disk or tape drive; data-in or no data.
    #[doc(hidden)]
    fn raw_scsi_cmd(
        &mut self,
        proof: Checked,
        target: ScsiTarget,
        cmd: &MmcCommand,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> Result<ScsiResponse, TransportError> {
        let _ = (proof, target, cmd, buf, timeout_ms);
        Err(TransportError::NotSupported(
            "this transport does not carry SCSI disk or tape commands",
        ))
    }

    #[doc(hidden)]
    fn raw_ata_pio_in(
        &mut self,
        proof: Checked,
        cmd: &AtaCommand,
        buf: &mut [u8],
    ) -> Result<AtaOutcome, TransportError>;

    #[doc(hidden)]
    fn raw_nvme_admin(
        &mut self,
        proof: Checked,
        cmd: &NvmeAdminCommand,
        buf: &mut [u8],
    ) -> Result<NvmeOutcome, TransportError>;

    /// `exact`: a short transfer is an error (reads), not a normal short reply.
    #[doc(hidden)]
    fn raw_mmc_in(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        buf: &mut [u8],
        exact: bool,
    ) -> Result<MmcOutcome, TransportError> {
        let _ = (proof, cmd, buf, exact);
        Err(TransportError::NotSupported(
            "this transport does not carry MMC commands",
        ))
    }

    /// SCSI data-in command to a disk node with its own timeout; the whole
    /// buffer must be transferred.
    #[doc(hidden)]
    fn raw_scsi_in(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> Result<MmcOutcome, TransportError> {
        let _ = (proof, cmd, buf, timeout_ms);
        Err(TransportError::NotSupported(
            "this transport does not carry SCSI disk commands",
        ))
    }

    /// Drive-state command with an optional parameter list sent to the drive.
    #[doc(hidden)]
    fn raw_mmc_out(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        data: &[u8],
    ) -> Result<MmcOutcome, TransportError> {
        let _ = (proof, cmd, data);
        Err(TransportError::NotSupported(
            "this transport does not carry MMC drive-state commands",
        ))
    }
}
