// SPDX-License-Identifier: GPL-3.0-or-later
//! Transport errors.
//!
//! Provenance: SPC-4 sense keys, SAT-4 ATA status return, NVM Express Base 2.0
//! completion status field layout (SC bits 7:0, SCT bits 10:8, DNR bit 14 once the
//! phase tag is removed, as Linux reports it).

use std::fmt;
use std::io;

use drivesalvage_core::Refused;

use crate::ata::AtaRegisters;

#[derive(Debug)]
pub enum TransportError {
    /// The safety policy refused the command. No I/O took place.
    Refused { refused: Refused, detail: String },
    /// The command matched an allow-list entry but its other fields, its
    /// parameter list or the buffer size do not (or, for MODE SELECT, the
    /// drive's page 01h could not serve as a reference). The command itself was
    /// not sent.
    BadRequest(String),
    /// The transport does not carry this kind of command (for example an ATA command
    /// on an NVMe device). No I/O took place.
    NotSupported(&'static str),
    /// The ioctl itself failed.
    Io(io::Error),
    /// The host adapter or driver reported a failure.
    Host {
        scsi_status: u8,
        host_status: u16,
        driver_status: u16,
    },
    /// SCSI sense data without usable ATA registers (for example a USB bridge that
    /// does not implement ATA PASS-THROUGH: ILLEGAL REQUEST, invalid opcode).
    Sense { key: u8, asc: u8, ascq: u8 },
    /// The device completed the ATA command with ERR, DF or BSY set.
    Ata(AtaRegisters),
    /// Fewer bytes than requested were transferred.
    ShortTransfer { expected: usize, got: usize },
    /// The NVMe controller completed the command with a non-zero status.
    Nvme { status: u16 },
    /// The device stopped answering ([`crate::watchdog`]). `sent`: the
    /// command went out and the caller stopped waiting for it after
    /// `waited_ms` (the kernel still holds it); otherwise an earlier command
    /// is still out and this one was not sent.
    Stalled {
        command: &'static str,
        lba: Option<u64>,
        waited_ms: u64,
        sent: bool,
    },
}

impl TransportError {
    /// True if the command never reached the device.
    pub fn is_pre_io(&self) -> bool {
        matches!(
            self,
            TransportError::Refused { .. }
                | TransportError::BadRequest(_)
                | TransportError::NotSupported(_)
        )
    }
}

fn sense_key_name(k: u8) -> &'static str {
    match k {
        0x0 => "NO SENSE",
        0x1 => "RECOVERED ERROR",
        0x2 => "NOT READY",
        0x3 => "MEDIUM ERROR",
        0x4 => "HARDWARE ERROR",
        0x5 => "ILLEGAL REQUEST",
        0x6 => "UNIT ATTENTION",
        0x7 => "DATA PROTECT",
        0xb => "ABORTED COMMAND",
        _ => "other",
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::Refused { refused, detail } => write!(f, "{refused} ({detail})"),
            TransportError::BadRequest(s) => write!(f, "request rejected before I/O: {s}"),
            TransportError::NotSupported(s) => write!(f, "not supported: {s}"),
            TransportError::Io(e) => write!(f, "ioctl failed: {e}"),
            TransportError::Host {
                scsi_status,
                host_status,
                driver_status,
            } => write!(
                f,
                "host/driver error (SCSI status {scsi_status:02x}h, host {host_status:04x}h, \
                 driver {driver_status:04x}h)"
            ),
            TransportError::Sense { key, asc, ascq } => write!(
                f,
                "SCSI sense {} ({key:x}h), ASC/ASCQ {asc:02x}h/{ascq:02x}h",
                sense_key_name(*key)
            ),
            TransportError::Ata(r) => write!(
                f,
                "ATA command failed: status {:02x}h, error {:02x}h{}",
                r.status,
                r.error,
                if r.error & 0x04 != 0 {
                    " (ABRT: command aborted or not supported)"
                } else {
                    ""
                }
            ),
            TransportError::ShortTransfer { expected, got } => {
                write!(f, "short transfer: {got} of {expected} bytes")
            }
            TransportError::Stalled {
                command,
                lba,
                waited_ms,
                sent,
            } => {
                let at = lba.map(|l| format!(" at LBA {l}")).unwrap_or_default();
                if *sent {
                    write!(
                        f,
                        "drive not answering: {command}{at} has not returned after {} s; \
                         stopped waiting (the kernel still holds the command: unplug and \
                         replug the drive or its USB bridge)",
                        waited_ms / 1000
                    )
                } else {
                    write!(
                        f,
                        "drive not answering: an earlier command is still out, {command}{at} \
                         was not sent"
                    )
                }
            }
            TransportError::Nvme { status } => write!(
                f,
                "NVMe status: SCT {}h, SC {:02x}h{}",
                (status >> 8) & 0x7,
                status & 0xff,
                if status & 0x4000 != 0 {
                    ", do not retry"
                } else {
                    ""
                }
            ),
        }
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TransportError::Io(e) => Some(e),
            TransportError::Refused { refused, .. } => Some(refused),
            _ => None,
        }
    }
}

impl From<io::Error> for TransportError {
    fn from(e: io::Error) -> Self {
        TransportError::Io(e)
    }
}
