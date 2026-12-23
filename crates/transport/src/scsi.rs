// SPDX-License-Identifier: GPL-3.0-or-later
//! Plain SCSI commands for disks (SPC/SBC) and tape drives (SSC), the reply
//! of a SCSI command with its full sense data, and sense data explained in
//! words an operator can act on.
//!
//! Provenance: CDB layouts from SPC-4 (T10/BSR INCITS 513 r37a) 6.6 INQUIRY
//! (16-bit ALLOCATION LENGTH in bytes 3-4), 6.7 LOG SENSE (byte 1 SP (0) and
//! PPC (1), byte 2 PC (7-6) and PAGE CODE, byte 3 SUBPAGE CODE, bytes 5-6
//! PARAMETER POINTER, bytes 7-8 ALLOCATION LENGTH), 6.16 READ ATTRIBUTE, 6.39
//! REQUEST SENSE and 6.47 TEST UNIT READY; SBC-3 (T10/BSR INCITS 514 r35)
//! 5.13/5.14 READ DEFECT DATA (10)/(12) (REQ_PLIST, REQ_GLIST, DEFECT LIST
//! FORMAT), 5.16 READ CAPACITY (10), 5.17 READ CAPACITY (16) (SERVICE ACTION
//! IN (16), service action 10h), 5.13 READ (16); SSC-3 (T10/1611-D r05) 6.6
//! LOAD UNLOAD, 7.4 READ (6) (SILI (1), FIXED (0), 24-bit TRANSFER LENGTH),
//! 7.6 READ BLOCK LIMITS, 7.7 READ POSITION, 6.7 REPORT DENSITY SUPPORT, 7.9
//! REWIND and 7.10 SPACE (6) (CODE in byte 1 bits 3-0, 24-bit two's
//! complement COUNT), with the sense data rules of 4.2.x (FILEMARK, EOM, ILI
//! and the INFORMATION field as residue); SPC-4 4.5 sense data and Annex D
//! additional sense codes; MODE SENSE (6) from SPC-4 6.11. The explanations
//! are our own wording.
//!
//! Every command built here is sent only through
//! [`Transport::scsi`](crate::Transport::scsi), which checks it against
//! [`crate::allow_scsi`] first.

use drivesalvage_core::scsi::{asc_text, sense_key_name};

use crate::mmc::{parse_sense, MmcCommand, SenseData};
use crate::TransportError;

/// Which kind of SCSI device a command is for. Each has its own allow-list;
/// the Linux transport only sends a list's commands to a node of that kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScsiTarget {
    /// A disk (direct access block device): `/dev/sdX` or its sg node.
    Block,
    /// A tape drive (sequential access device): `/dev/nstN` or its sg node.
    Tape,
}

pub const OP_TEST_UNIT_READY: u8 = 0x00;
pub const OP_REWIND: u8 = 0x01;
pub const OP_REQUEST_SENSE: u8 = 0x03;
pub const OP_READ_BLOCK_LIMITS: u8 = 0x05;
pub const OP_READ6: u8 = 0x08;
pub const OP_SPACE6: u8 = 0x11;
pub const OP_INQUIRY: u8 = 0x12;
pub const OP_MODE_SENSE6: u8 = 0x1a;
pub const OP_LOAD_UNLOAD: u8 = 0x1b;
pub const OP_READ_CAPACITY10: u8 = 0x25;
pub const OP_READ_POSITION: u8 = 0x34;
pub const OP_READ_DEFECT10: u8 = 0x37;
pub const OP_REPORT_DENSITY: u8 = 0x44;
pub const OP_LOG_SENSE: u8 = 0x4d;
pub const OP_READ16: u8 = 0x88;
pub const OP_READ_ATTRIBUTE: u8 = 0x8c;
pub const OP_SERVICE_ACTION_IN16: u8 = 0x9e;
pub const OP_READ_DEFECT12: u8 = 0xb7;
/// SERVICE ACTION IN (16) service action READ CAPACITY (16).
pub const SA_READ_CAPACITY16: u8 = 0x10;

/// Largest data-in transfer the SCSI allow-lists accept (16 MiB, the READ
/// (6) transfer length limit).
pub const MAX_SCSI_TRANSFER: usize = (1 << 24) - 1;

fn cdb(b: &[u8]) -> MmcCommand {
    MmcCommand::from_cdb(b).expect("SCSI builders use 6/10/12/16-byte CDBs")
}

fn u16b(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}

pub fn test_unit_ready() -> MmcCommand {
    cdb(&[OP_TEST_UNIT_READY, 0, 0, 0, 0, 0])
}

/// REQUEST SENSE, fixed format, `alloc` bytes.
pub fn request_sense(alloc: u8) -> MmcCommand {
    cdb(&[OP_REQUEST_SENSE, 0, 0, 0, alloc, 0])
}

/// Standard INQUIRY data, `alloc` bytes.
pub fn inquiry(alloc: u16) -> MmcCommand {
    let a = u16b(alloc);
    cdb(&[OP_INQUIRY, 0, 0, a[0], a[1], 0])
}

/// INQUIRY of VPD page `page`, `alloc` bytes.
pub fn inquiry_vpd(page: u8, alloc: u16) -> MmcCommand {
    let a = u16b(alloc);
    cdb(&[OP_INQUIRY, 1, page, a[0], a[1], 0])
}

pub fn read_capacity10() -> MmcCommand {
    cdb(&[OP_READ_CAPACITY10, 0, 0, 0, 0, 0, 0, 0, 0, 0])
}

/// READ CAPACITY (16), 32 bytes.
pub fn read_capacity16() -> MmcCommand {
    let mut c = [0u8; 16];
    c[0] = OP_SERVICE_ACTION_IN16;
    c[1] = SA_READ_CAPACITY16;
    c[13] = 32;
    cdb(&c)
}

/// LOG SENSE of `page`, cumulative values (PC = 01b), SP = PPC = 0,
/// parameter pointer 0, `alloc` bytes.
pub fn log_sense(page: u8, alloc: u16) -> MmcCommand {
    let a = u16b(alloc);
    cdb(&[
        OP_LOG_SENSE,
        0,
        0x40 | (page & 0x3f),
        0,
        0,
        0,
        0,
        a[0],
        a[1],
        0,
    ])
}

/// READ DEFECT DATA (10), grown list only, header only (4 bytes), in
/// defect list `format` (0, 3, 4 or 5).
pub fn read_defect10(format: u8) -> MmcCommand {
    cdb(&[
        OP_READ_DEFECT10,
        0,
        0x08 | (format & 7),
        0,
        0,
        0,
        0,
        0,
        4,
        0,
    ])
}

/// READ DEFECT DATA (12), grown list only, header only (8 bytes).
pub fn read_defect12(format: u8) -> MmcCommand {
    cdb(&[
        OP_READ_DEFECT12,
        0x08 | (format & 7),
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        8,
        0,
        0,
    ])
}

/// SBC READ (16) of `blocks` blocks at `lba`.
pub fn read16(lba: u64, blocks: u32) -> MmcCommand {
    crate::allow_ext::read16(lba, blocks)
}

/// READ BLOCK LIMITS (6 bytes).
pub fn read_block_limits() -> MmcCommand {
    cdb(&[OP_READ_BLOCK_LIMITS, 0, 0, 0, 0, 0])
}

/// MODE SENSE (6), current values of `page`, block descriptors included.
pub fn mode_sense6(page: u8, alloc: u8) -> MmcCommand {
    cdb(&[OP_MODE_SENSE6, 0, page & 0x3f, 0, alloc, 0])
}

/// REPORT DENSITY SUPPORT; `media`: only the densities of the loaded medium.
pub fn report_density_support(media: bool, alloc: u16) -> MmcCommand {
    let a = u16b(alloc);
    cdb(&[
        OP_REPORT_DENSITY,
        u8::from(media),
        0,
        0,
        0,
        0,
        0,
        a[0],
        a[1],
        0,
    ])
}

/// READ ATTRIBUTE, ATTRIBUTE VALUES of partition `partition` from attribute
/// `first`, `alloc` bytes.
pub fn read_attribute(partition: u8, first: u16, alloc: u32) -> MmcCommand {
    let f = u16b(first);
    let a = alloc.to_be_bytes();
    cdb(&[
        OP_READ_ATTRIBUTE,
        0,
        0,
        0,
        0,
        0,
        0,
        partition,
        f[0],
        f[1],
        a[0],
        a[1],
        a[2],
        a[3],
        0,
        0,
    ])
}

/// READ POSITION, short form (20 bytes returned).
pub fn read_position() -> MmcCommand {
    cdb(&[OP_READ_POSITION, 0, 0, 0, 0, 0, 0, 0, 0, 0])
}

/// READ (6) for a tape: `fixed` blocks of the mode's block length, or one
/// variable-length block of at most `len` bytes. SILI = 0, so a block of
/// another length is reported with ILI and the residue.
pub fn read6(fixed: bool, len: u32) -> MmcCommand {
    let l = len.to_be_bytes();
    cdb(&[OP_READ6, u8::from(fixed), l[1], l[2], l[3], 0])
}

/// SPACE (6) forward over `count` logical blocks (`filemarks` = false) or
/// filemarks.
pub fn space_forward(filemarks: bool, count: u32) -> MmcCommand {
    let c = count.to_be_bytes();
    cdb(&[OP_SPACE6, u8::from(filemarks), c[1], c[2], c[3], 0])
}

/// REWIND (IMMED = 0). Moves the tape: [`Effect::TapeMotion`](drivesalvage_core::Effect).
pub fn rewind() -> MmcCommand {
    cdb(&[OP_REWIND, 0, 0, 0, 0, 0])
}

/// LOAD UNLOAD (IMMED = 0, no retension, no EOT): `load` or unload. Moves
/// the tape: [`Effect::TapeMotion`](drivesalvage_core::Effect).
pub fn load_unload(load: bool) -> MmcCommand {
    cdb(&[OP_LOAD_UNLOAD, 0, 0, 0, u8::from(load), 0])
}

/// What came back from a SCSI command that reached the device.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScsiResponse {
    /// SCSI status (00h GOOD, 02h CHECK CONDITION, 08h BUSY, ...).
    pub status: u8,
    /// Bytes transferred (buffer length minus the residual).
    pub transferred: usize,
    /// Raw sense data, empty when there was none.
    pub sense_bytes: Vec<u8>,
}

const GOOD: u8 = 0x00;
const CHECK_CONDITION: u8 = 0x02;

impl ScsiResponse {
    /// The decoded sense data, if any.
    pub fn sense(&self) -> Option<SenseData> {
        parse_sense(&self.sense_bytes)
    }

    /// GOOD, or CHECK CONDITION that is only informational (NO SENSE without
    /// filemark/EOM/ILI, or RECOVERED ERROR): the command did what it was asked.
    pub fn is_success(&self) -> bool {
        match self.status {
            GOOD => self
                .sense()
                .is_none_or(|s| matches!(s.key, 0 | 1) && !s.deferred),
            CHECK_CONDITION => self.sense().is_some_and(|s| {
                !s.deferred && (s.key == 1 || (s.key == 0 && !s.filemark && !s.eom && !s.ili))
            }),
            _ => false,
        }
    }

    /// RECOVERED ERROR: the data is good but the device had to work for it.
    pub fn recovered(&self) -> Option<SenseData> {
        self.sense().filter(|s| s.key == 1)
    }

    /// `Ok` when [`ScsiResponse::is_success`], else the error: sense data as
    /// [`TransportError::Sense`], other status as [`TransportError::Host`].
    pub fn into_result(self) -> Result<ScsiResponse, TransportError> {
        if self.is_success() {
            return Ok(self);
        }
        match self.sense() {
            Some(s) => Err(TransportError::Sense {
                key: s.key,
                asc: s.asc,
                ascq: s.ascq,
            }),
            None => Err(TransportError::Host {
                scsi_status: self.status,
                host_status: 0,
                driver_status: 0,
            }),
        }
    }
}

/// SCSI status name (SAM-5 Table 31).
pub fn status_name(s: u8) -> &'static str {
    match s {
        0x00 => "GOOD",
        0x02 => "CHECK CONDITION",
        0x04 => "CONDITION MET",
        0x08 => "BUSY",
        0x18 => "RESERVATION CONFLICT",
        0x28 => "TASK SET FULL",
        0x30 => "ACA ACTIVE",
        0x40 => "TASK ABORTED",
        _ => "reserved status",
    }
}

/// The sense data in one line an operator can act on: what happened, where
/// (the INFORMATION field), and what it means for a recovery.
pub fn explain(s: &SenseData) -> String {
    explain_at(s, None)
}

/// [`explain`] for a command over LBA `first..=last`: an INFORMATION field
/// outside that range is not trusted (some devices and bridges report a fixed
/// or stale value), so the location given is the command's range.
pub fn explain_within(s: &SenseData, first: u64, last: u64) -> String {
    match s.information {
        Some(i) if i >= first && i <= last => explain(s),
        Some(i) => explain_at(
            s,
            Some(format!(
                " in LBA {first}-{last} (the device named LBA {i}, outside the command, \
                 which is ignored)"
            )),
        ),
        None => explain_at(
            s,
            Some(format!(
                " in LBA {first}-{last} (the device did not say which block)"
            )),
        ),
    }
}

fn explain_at(s: &SenseData, at: Option<String>) -> String {
    let what = asc_text(s.asc, s.ascq).map_or_else(
        || format!("ASC/ASCQ {:02x}h/{:02x}h", s.asc, s.ascq),
        str::to_owned,
    );
    let codes = format!(
        "[{} {:x}h, ASC/ASCQ {:02x}h/{:02x}h{}]",
        sense_key_name(s.key),
        s.key,
        s.asc,
        s.ascq,
        if s.deferred { ", deferred" } else { "" }
    );
    let at = at.unwrap_or_else(|| {
        s.information
            .map(|i| format!(" at LBA {i}"))
            .unwrap_or_default()
    });
    let text = match (s.key, s.asc) {
        (0x0, _) if s.filemark => "filemark: the end of a tape file".to_string(),
        (0x0, _) if s.eom => "end of medium or partition reached".to_string(),
        (0x0, _) if s.ili => {
            "the block on tape has another length than asked for (ILI)".to_string()
        }
        (0x0, _) => format!("no error ({what})"),
        (0x1, _) => format!(
            "recovered error{at}: {what}. The data is good, but the device had to retry or \
             correct it; that area is weakening, so image this device soon"
        ),
        (0x2, 0x3a) => "not ready: no medium is loaded".to_string(),
        (0x2, 0x04) => format!("not ready: {what}; wait and try again"),
        (0x2, _) => format!("not ready: {what}"),
        (0x3, _) => {
            let loc = if at.is_empty() {
                " (the device did not say where)".to_string()
            } else {
                at.clone()
            };
            format!(
                "medium error{loc}: {what}. That area of the medium could not be read; a \
                 rescue skips it and comes back to it in later passes"
            )
        }
        (0x4, _) => format!(
            "hardware error: {what}. The drive or its controller failed, not just the medium; \
             check cabling, termination and power, and stop if it repeats, because continuing \
             can make a failing drive worse"
        ),
        (0x5, _) => {
            format!("illegal request: {what}. The device does not take this command or field")
        }
        (0x6, 0x29) => format!(
            "unit attention: {what}. The bus or the device was reset (after a timeout, a cable \
             problem or a USB bridge reset); the command did not run and is sent again"
        ),
        (0x6, 0x28) => "unit attention: the medium may have changed".to_string(),
        (0x6, _) => format!("unit attention: {what}"),
        (0x7, _) => format!("data protect: {what}"),
        (0x8, _) => format!("blank check: {what}. On a tape this is the end of the recorded data"),
        (0xb, _) => format!(
            "aborted command: {what}. The command was cut off, usually by the bus, a cable, a \
             terminator or a USB bridge rather than the medium; it is retried, but many of \
             these point at the connection"
        ),
        (0xd, _) => format!("volume overflow: {what}"),
        _ => what,
    };
    format!("{text} {codes}")
}

/// [`explain`] for raw sense bytes; `None` when they do not parse.
pub fn explain_bytes(sense: &[u8]) -> Option<String> {
    parse_sense(sense).map(|s| explain(&s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmc::fixed_sense;

    #[test]
    fn cdbs() {
        assert_eq!(inquiry_vpd(0x89, 572).cdb(), [0x12, 1, 0x89, 2, 0x3c, 0]);
        assert_eq!(
            log_sense(0x2f, 64).cdb(),
            [0x4d, 0, 0x6f, 0, 0, 0, 0, 0, 64, 0]
        );
        assert_eq!(read_capacity16().cdb()[..2], [0x9e, 0x10]);
        assert_eq!(read_capacity16().cdb()[13], 32);
        assert_eq!(read_defect10(4).cdb()[2], 0x0c);
        assert_eq!(read6(false, 0x40000).cdb(), [0x08, 0, 4, 0, 0, 0]);
        assert_eq!(space_forward(true, 1).cdb(), [0x11, 1, 0, 0, 1, 0]);
        assert_eq!(load_unload(true).cdb(), [0x1b, 0, 0, 0, 1, 0]);
        assert_eq!(
            read_attribute(0, 0x400, 4096).cdb()[8..14],
            [4, 0, 0, 0, 0x10, 0]
        );
    }

    #[test]
    fn response_outcomes() {
        let good = ScsiResponse::default();
        assert!(good.is_success());
        let check = |key, asc, ascq| ScsiResponse {
            status: 2,
            transferred: 0,
            sense_bytes: fixed_sense(key, asc, ascq, Some(1234)),
        };
        assert!(check(1, 0x18, 0).is_success());
        assert!(check(1, 0x18, 0).recovered().is_some());
        assert!(!check(3, 0x11, 0).is_success());
        assert!(matches!(
            check(3, 0x11, 0).into_result(),
            Err(TransportError::Sense {
                key: 3,
                asc: 0x11,
                ..
            })
        ));
        let mut fm = fixed_sense(0, 0, 1, None);
        fm[2] |= 0x80;
        let r = ScsiResponse {
            status: 2,
            transferred: 0,
            sense_bytes: fm,
        };
        assert!(!r.is_success(), "a filemark is not a plain success");
        assert!(r.sense().unwrap().filemark);
        let busy = ScsiResponse {
            status: 8,
            ..ScsiResponse::default()
        };
        assert!(matches!(
            busy.into_result(),
            Err(TransportError::Host { scsi_status: 8, .. })
        ));
    }

    #[test]
    fn explanations() {
        let e = explain_bytes(&fixed_sense(3, 0x11, 0, Some(4242))).unwrap();
        assert!(
            e.starts_with("medium error at LBA 4242: unrecovered read error"),
            "{e}"
        );
        assert!(e.contains("[MEDIUM ERROR 3h, ASC/ASCQ 11h/00h]"));
        let e = explain_bytes(&fixed_sense(6, 0x29, 0x02, None)).unwrap();
        assert!(
            e.contains("was reset") && e.contains("SCSI bus reset occurred"),
            "{e}"
        );
        assert!(explain_bytes(&fixed_sense(4, 0x44, 0, None))
            .unwrap()
            .contains("hardware error"));
        assert!(explain_bytes(&fixed_sense(0xb, 0x47, 0, None))
            .unwrap()
            .contains("connection"));
        assert!(explain_bytes(&fixed_sense(1, 0x18, 0, Some(9)))
            .unwrap()
            .contains("weakening"));
        assert!(explain_bytes(&fixed_sense(3, 0x11, 0, None))
            .unwrap()
            .contains("did not say where"));
        assert_eq!(explain_bytes(&[]), None);
    }
}
