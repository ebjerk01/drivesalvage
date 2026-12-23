// SPDX-License-Identifier: GPL-3.0-or-later
//! The SCSI allow-lists for disks ([`BLOCK_LIST`]) and tape drives
//! ([`TAPE_LIST`]): every plain SCSI command this crate can send to them,
//! with its effect and the standard clause it comes from. Sent only through
//! [`Transport::scsi`](crate::Transport::scsi).
//!
//! Provenance: SPC-4 (T10/BSR INCITS 513 r37a), SBC-3 (T10/BSR INCITS 514
//! r35) and SSC-3 (T10/1611-D r05) command descriptions as cited per entry;
//! effects were classified from those descriptions (see docs/SAFETY.md,
//! "SCSI disks and tapes").
//!
//! # What is listed and why
//!
//! Every field of every CDB is checked, not only the opcode; the allocation
//! length must equal the buffer.
//!
//! - Both lists: TEST UNIT READY, REQUEST SENSE (DESC only), INQUIRY standard
//!   data and VPD pages 00h, 80h, 83h, 89h (ATA Information), B0h and B1h.
//! - Disks: READ CAPACITY (10) and (16); LOG SENSE with SP = 0 (SP = 1 would
//!   save the parameters), PPC = 0, PC = 01b (cumulative values), parameter
//!   pointer 0, subpage 0, only pages 00h, 02h, 03h, 05h, 06h, 0Dh, 0Eh, 10h,
//!   11h, 15h, 2Fh; READ DEFECT DATA (10) and (12) of the grown list header
//!   only (REQ_PLIST = 0, REQ_GLIST = 1, 4 or 8 bytes); READ (16) as in
//!   [`crate::allow_ext`].
//! - Tapes, reads ([`Effect::Read`]): READ BLOCK LIMITS (MLOC = 0); MODE
//!   SENSE (6) of current values, pages 0Fh, 10h and 3Fh; REPORT DENSITY
//!   SUPPORT; READ ATTRIBUTE, service action ATTRIBUTE VALUES only, CACHE = 0
//!   (the WRITE ATTRIBUTE opcode 8Dh is not listed); READ POSITION short form;
//!   LOG SENSE as for disks with pages 00h, 02h, 03h, 0Ch, 0Dh, 11h, 12h, 14h,
//!   17h, 2Fh; READ (6) with SILI = 0 (variable or fixed); SPACE (6)
//!   **forward only** over blocks or filemarks (count 1 to 7FFFFFh). SPACE
//!   forward moves the tape the way READ does, past data it does not change;
//!   backward spacing, SPACE to end-of-data and LOCATE are not listed.
//! - Tapes, drive state ([`Effect::DriveState`], opt-in): LOG SENSE of the
//!   TapeAlert page 2Eh, because reading it clears the TapeAlert flags
//!   (SSC-3 8.2.3 and the TapeAlert specification). Page 12h (TapeAlert
//!   Response) reports the same flags without clearing them and is a read.
//! - Tapes, tape motion ([`Effect::TapeMotion`], opt-in): REWIND and LOAD
//!   UNLOAD (load or unload only: IMMED, RETEN, EOT and HOLD zero). They move
//!   the tape and change no data.
//!
//! Not listed, therefore refused as [`Effect::Unknown`]: every WRITE, WRITE
//! FILEMARKS, ERASE, FORMAT MEDIUM, SET CAPACITY, partition and MODE SELECT
//! command, WRITE ATTRIBUTE, LOCATE, backward SPACE, SEND DIAGNOSTIC (starts
//! self-tests and background scans), LOG SELECT (resets logs), REASSIGN
//! BLOCKS, FORMAT UNIT, SYNCHRONIZE CACHE, START STOP UNIT, PREVENT ALLOW
//! MEDIUM REMOVAL, RESERVE/RELEASE and PERSISTENT RESERVE, and every
//! vendor-specific opcode.

use drivesalvage_core::{Effect, Policy};

use crate::allow::{AllowEntry, Matcher};
use crate::mmc::MmcCommand;
use crate::scsi::{self as s, ScsiTarget, MAX_SCSI_TRANSFER};
use crate::sealed::Checked;
use crate::TransportError;

/// The field layout a [`Matcher::Scsi`] entry validates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScsiShape {
    TestUnitReady,
    RequestSense,
    Inquiry,
    ReadCapacity10,
    ReadCapacity16,
    LogSenseBlock,
    ReadDefect10,
    ReadDefect12,
    Read16,
    ReadBlockLimits,
    ModeSense6,
    ReportDensity,
    ReadAttribute,
    ReadPosition,
    LogSenseTape,
    Read6,
    SpaceForward,
    /// Drive state: clears the TapeAlert flags.
    LogSenseTapeAlert,
    /// Tape motion.
    Rewind,
    LoadUnload,
}

impl ScsiShape {
    /// The only effect an entry of this shape may have.
    pub const fn effect(self) -> Effect {
        match self {
            ScsiShape::LogSenseTapeAlert => Effect::DriveState,
            ScsiShape::Rewind | ScsiShape::LoadUnload => Effect::TapeMotion,
            _ => Effect::Read,
        }
    }
}

const fn e(
    name: &'static str,
    source: &'static str,
    opcode: u8,
    cdb_len: u8,
    shape: ScsiShape,
) -> AllowEntry {
    AllowEntry {
        name,
        effect: shape.effect(),
        source,
        matcher: Matcher::Scsi {
            opcode,
            cdb_len,
            shape,
        },
    }
}

const TUR: AllowEntry = e(
    "TEST UNIT READY",
    "SPC-4 6.47 TEST UNIT READY (00h); no data",
    s::OP_TEST_UNIT_READY,
    6,
    ScsiShape::TestUnitReady,
);
const SENSE: AllowEntry = e(
    "REQUEST SENSE",
    "SPC-4 6.39 REQUEST SENSE (03h); DESC only",
    s::OP_REQUEST_SENSE,
    6,
    ScsiShape::RequestSense,
);
const INQUIRY: AllowEntry = e(
    "INQUIRY",
    "SPC-4 6.6 INQUIRY (12h): standard data; VPD 00h, 80h, 83h (7.8), 89h (SAT-3 12.4.2), \
     B0h, B1h (SBC-3 6.6)",
    s::OP_INQUIRY,
    6,
    ScsiShape::Inquiry,
);

const BLOCK_ENTRIES: [AllowEntry; 9] = [
    TUR,
    SENSE,
    INQUIRY,
    e(
        "READ CAPACITY (10)",
        "SBC-3 5.16 READ CAPACITY (10) (25h), LBA 0, PMI 0",
        s::OP_READ_CAPACITY10,
        10,
        ScsiShape::ReadCapacity10,
    ),
    e(
        "READ CAPACITY (16)",
        "SBC-3 5.17 READ CAPACITY (16) (9Eh/10h), LBA 0, PMI 0",
        s::OP_SERVICE_ACTION_IN16,
        16,
        ScsiShape::ReadCapacity16,
    ),
    e(
        "LOG SENSE",
        "SPC-4 6.7 LOG SENSE (4Dh), SP=0, PPC=0, PC=01b; pages 00h, 02h, 03h, 05h, 06h, 0Dh, \
         0Eh, 10h, 2Fh (SPC-4 7.3), 11h, 15h (SBC-3 6.4)",
        s::OP_LOG_SENSE,
        10,
        ScsiShape::LogSenseBlock,
    ),
    e(
        "READ DEFECT DATA (10)",
        "SBC-3 5.13 READ DEFECT DATA (10) (37h), grown list header only",
        s::OP_READ_DEFECT10,
        10,
        ScsiShape::ReadDefect10,
    ),
    e(
        "READ DEFECT DATA (12)",
        "SBC-3 5.14 READ DEFECT DATA (12) (B7h), grown list header only",
        s::OP_READ_DEFECT12,
        12,
        ScsiShape::ReadDefect12,
    ),
    e(
        "READ (16)",
        "SBC-3 5.13 READ (16) (88h), RDPROTECT=DPO=FUA=0, group number 0",
        s::OP_READ16,
        16,
        ScsiShape::Read16,
    ),
];

const TAPE_ENTRIES: [AllowEntry; 14] = [
    TUR,
    SENSE,
    INQUIRY,
    e(
        "READ BLOCK LIMITS",
        "SSC-3 7.6 READ BLOCK LIMITS (05h), MLOC=0",
        s::OP_READ_BLOCK_LIMITS,
        6,
        ScsiShape::ReadBlockLimits,
    ),
    e(
        "MODE SENSE (6)",
        "SPC-4 6.11 MODE SENSE (6) (1Ah), current values; SSC-3 8.3 pages 0Fh, 10h, 3Fh",
        s::OP_MODE_SENSE6,
        6,
        ScsiShape::ModeSense6,
    ),
    e(
        "REPORT DENSITY SUPPORT",
        "SSC-3 6.7 REPORT DENSITY SUPPORT (44h)",
        s::OP_REPORT_DENSITY,
        10,
        ScsiShape::ReportDensity,
    ),
    e(
        "READ ATTRIBUTE",
        "SPC-4 6.16 READ ATTRIBUTE (8Ch), service action 00h ATTRIBUTE VALUES, CACHE=0",
        s::OP_READ_ATTRIBUTE,
        16,
        ScsiShape::ReadAttribute,
    ),
    e(
        "READ POSITION",
        "SSC-3 7.7 READ POSITION (34h), short form",
        s::OP_READ_POSITION,
        10,
        ScsiShape::ReadPosition,
    ),
    e(
        "LOG SENSE",
        "SPC-4 6.7 LOG SENSE (4Dh), SP=0, PPC=0, PC=01b; pages 00h, 02h, 03h, 0Dh, 2Fh \
         (SPC-4 7.3), 0Ch, 11h, 12h, 14h, 17h (SSC-3 8.2); not 2Eh",
        s::OP_LOG_SENSE,
        10,
        ScsiShape::LogSenseTape,
    ),
    e(
        "READ (6)",
        "SSC-3 7.4 READ (6) (08h), SILI=0",
        s::OP_READ6,
        6,
        ScsiShape::Read6,
    ),
    e(
        "SPACE (6) forward",
        "SSC-3 7.10 SPACE (6) (11h), code 0h blocks or 1h filemarks, positive count only",
        s::OP_SPACE6,
        6,
        ScsiShape::SpaceForward,
    ),
    e(
        "LOG SENSE (TapeAlert)",
        "SPC-4 6.7 LOG SENSE (4Dh) of page 2Eh; SSC-3 8.2.3: reading it clears the TapeAlert \
         flags",
        s::OP_LOG_SENSE,
        10,
        ScsiShape::LogSenseTapeAlert,
    ),
    e(
        "REWIND",
        "SSC-3 7.9 REWIND (01h), IMMED=0",
        s::OP_REWIND,
        6,
        ScsiShape::Rewind,
    ),
    e(
        "LOAD UNLOAD",
        "SSC-3 6.6 LOAD UNLOAD (1Bh), LOAD only, IMMED=RETEN=EOT=HOLD=0",
        s::OP_LOAD_UNLOAD,
        6,
        ScsiShape::LoadUnload,
    ),
];

/// Compile-time proof that every entry cites a source and has its shape's
/// effect, and that no entry may write.
const fn effects_ok(entries: &[AllowEntry]) -> bool {
    let mut i = 0;
    while i < entries.len() {
        let en = &entries[i];
        let Matcher::Scsi { shape, .. } = en.matcher else {
            return false;
        };
        let ok = matches!(
            (en.effect, shape.effect()),
            (Effect::Read, Effect::Read)
                | (Effect::DriveState, Effect::DriveState)
                | (Effect::TapeMotion, Effect::TapeMotion)
        );
        if !ok || en.source.is_empty() {
            return false;
        }
        i += 1;
    }
    true
}
const _: () = assert!(effects_ok(&BLOCK_ENTRIES) && effects_ok(&TAPE_ENTRIES));

/// Commands for disks.
pub static BLOCK_LIST: &[AllowEntry] = &BLOCK_ENTRIES;
/// Commands for tape drives.
pub static TAPE_LIST: &[AllowEntry] = &TAPE_ENTRIES;

/// The list for `target`.
pub fn list(target: ScsiTarget) -> &'static [AllowEntry] {
    match target {
        ScsiTarget::Block => BLOCK_LIST,
        ScsiTarget::Tape => TAPE_LIST,
    }
}

const BLOCK_LOG_PAGES: [u8; 11] = [
    0x00, 0x02, 0x03, 0x05, 0x06, 0x0d, 0x0e, 0x10, 0x11, 0x15, 0x2f,
];
const TAPE_LOG_PAGES: [u8; 10] = [0x00, 0x02, 0x03, 0x0c, 0x0d, 0x11, 0x12, 0x14, 0x17, 0x2f];
const VPD_PAGES: [u8; 6] = [0x00, 0x80, 0x83, 0x89, 0xb0, 0xb1];

fn be16(c: &[u8], i: usize) -> usize {
    usize::from(u16::from_be_bytes([c[i], c[i + 1]]))
}

fn be24(c: &[u8], i: usize) -> usize {
    (usize::from(c[i]) << 16) | (usize::from(c[i + 1]) << 8) | usize::from(c[i + 2])
}

fn be32(c: &[u8], i: usize) -> usize {
    u32::from_be_bytes([c[i], c[i + 1], c[i + 2], c[i + 3]]) as usize
}

fn zero(c: &[u8], idx: std::ops::Range<usize>) -> bool {
    c[idx].iter().all(|&b| b == 0)
}

/// Validates every field of a listed command against `buf_len`. Returns
/// whether the whole buffer must be transferred.
fn check_shape(shape: ScsiShape, c: &[u8], buf_len: usize) -> Result<bool, String> {
    let alloc_eq = |alloc: usize, max: usize| -> Result<bool, String> {
        if alloc == 0 || alloc != buf_len || alloc > max {
            Err(format!(
                "allocation length {alloc} must be nonzero, at most {max}, and equal the \
                 {buf_len}-byte buffer"
            ))
        } else {
            Ok(false)
        }
    };
    let no_data = |ok: bool, what: &str| -> Result<bool, String> {
        if ok && buf_len == 0 {
            Ok(false)
        } else {
            Err(format!(
                "{what}: reserved fields must be zero and no data is transferred"
            ))
        }
    };
    if c[c.len() - 1] != 0 {
        return Err("control byte must be zero".into());
    }
    let log_sense = |pages: &[u8]| -> Result<bool, String> {
        if c[1] != 0 {
            return Err("SP and PPC must be zero (SP=1 would save the log parameters)".into());
        }
        if c[2] >> 6 != 1 {
            return Err("only PC=01b (cumulative values) is listed".into());
        }
        if !pages.contains(&(c[2] & 0x3f)) {
            return Err(format!("log page {:02x}h is not listed here", c[2] & 0x3f));
        }
        if !zero(c, 3..7) {
            return Err("subpage and parameter pointer must be zero".into());
        }
        alloc_eq(be16(c, 7), 0xffff)
    };
    match shape {
        ScsiShape::TestUnitReady => no_data(zero(c, 1..5), "TEST UNIT READY"),
        ScsiShape::RequestSense => {
            if c[1] & !0x01 != 0 || !zero(c, 2..4) {
                return Err("only DESC may be set".into());
            }
            alloc_eq(usize::from(c[4]), 252)
        }
        ScsiShape::Inquiry => {
            if c[1] & !0x01 != 0 {
                return Err("only EVPD may be set (CMDDT is obsolete)".into());
            }
            if c[1] == 0 && c[2] != 0 {
                return Err("page code without EVPD".into());
            }
            if c[1] == 1 && !VPD_PAGES.contains(&c[2]) {
                return Err(format!("VPD page {:02x}h is not listed", c[2]));
            }
            alloc_eq(be16(c, 3), 1024)
        }
        ScsiShape::ReadCapacity10 => {
            if zero(c, 1..9) && buf_len == 8 {
                Ok(false)
            } else {
                Err("READ CAPACITY (10) takes no fields and returns 8 bytes".into())
            }
        }
        ScsiShape::ReadCapacity16 => {
            if c[1] != s::SA_READ_CAPACITY16 || !zero(c, 2..10) || c[14] != 0 {
                return Err("service action 10h, LBA 0 and PMI 0 only".into());
            }
            if !(12..=32).contains(&buf_len) {
                return Err("READ CAPACITY (16) returns 12 to 32 bytes".into());
            }
            alloc_eq(be32(c, 10), 32)
        }
        ScsiShape::LogSenseBlock => log_sense(&BLOCK_LOG_PAGES),
        ScsiShape::LogSenseTape => log_sense(&TAPE_LOG_PAGES),
        ScsiShape::LogSenseTapeAlert => log_sense(&[0x2e]),
        ScsiShape::ReadDefect10 => {
            if c[1] != 0 || c[2] & !0x07 != 0x08 || !matches!(c[2] & 7, 0 | 3 | 4 | 5) {
                return Err("grown list only (REQ_PLIST=0, REQ_GLIST=1), formats 0, 3-5".into());
            }
            if !zero(c, 3..7) || be16(c, 7) != 4 {
                return Err("header only: allocation length 4".into());
            }
            alloc_eq(4, 4)
        }
        ScsiShape::ReadDefect12 => {
            if c[1] & !0x07 != 0x08 || !matches!(c[1] & 7, 0 | 3 | 4 | 5) {
                return Err("grown list only (REQ_PLIST=0, REQ_GLIST=1), formats 0, 3-5".into());
            }
            if !zero(c, 2..6) || be32(c, 6) != 8 || c[10] != 0 {
                return Err("header only: index 0, allocation length 8".into());
            }
            alloc_eq(8, 8)
        }
        ScsiShape::Read16 => {
            if c[1] != 0 || c[14] != 0 {
                return Err("RDPROTECT, DPO, FUA and group number must be zero".into());
            }
            let blocks = be32(c, 10);
            if blocks == 0 || !buf_len.is_multiple_of(blocks) || buf_len > MAX_SCSI_TRANSFER {
                return Err(format!(
                    "{blocks} blocks do not divide the {buf_len}-byte buffer"
                ));
            }
            if ![512, 1024, 2048, 4096].contains(&(buf_len / blocks)) {
                return Err(format!("{}-byte blocks are not listed", buf_len / blocks));
            }
            Ok(true)
        }
        ScsiShape::ReadBlockLimits => {
            if !zero(c, 1..5) || buf_len != 6 {
                return Err(
                    "READ BLOCK LIMITS takes no fields (MLOC=0) and returns 6 bytes".into(),
                );
            }
            Ok(false)
        }
        ScsiShape::ModeSense6 => {
            if c[1] & !0x08 != 0 || c[3] != 0 {
                return Err("only DBD may be set; no subpage".into());
            }
            if c[2] >> 6 != 0 || !matches!(c[2] & 0x3f, 0x0f | 0x10 | 0x3f) {
                return Err("current values of pages 0Fh, 10h or 3Fh only".into());
            }
            alloc_eq(usize::from(c[4]), 255)
        }
        ScsiShape::ReportDensity => {
            if c[1] & !0x03 != 0 || !zero(c, 2..7) {
                return Err("only MEDIA and MEDIUM TYPE may be set".into());
            }
            alloc_eq(be16(c, 7), 0xffff)
        }
        ScsiShape::ReadAttribute => {
            if c[1] != 0 || !zero(c, 2..7) || c[7] > 3 || c[14] != 0 {
                return Err("ATTRIBUTE VALUES only, volume 0, partitions 0-3, CACHE=0".into());
            }
            alloc_eq(be32(c, 10), 0x10000)
        }
        ScsiShape::ReadPosition => {
            if !zero(c, 1..9) || buf_len != 20 {
                return Err("short form only (20 bytes)".into());
            }
            Ok(false)
        }
        ScsiShape::Read6 => {
            if c[1] & !0x01 != 0 {
                return Err("only FIXED may be set (SILI=0)".into());
            }
            let len = be24(c, 2);
            let fixed = c[1] & 0x01 != 0;
            let ok = if fixed {
                len > 0 && buf_len.is_multiple_of(len) && buf_len / len <= (1 << 21)
            } else {
                len > 0 && len == buf_len
            };
            if !ok || buf_len > MAX_SCSI_TRANSFER {
                return Err(format!(
                    "transfer length {len} does not match the {buf_len}-byte buffer"
                ));
            }
            Ok(false)
        }
        ScsiShape::SpaceForward => {
            let count = be24(c, 2);
            let ok = matches!(c[1], 0 | 1) && (1..=0x7f_ffff).contains(&count);
            no_data(
                ok,
                "SPACE (6) forward over 1 to 7FFFFFh blocks or filemarks",
            )
        }
        ScsiShape::Rewind => no_data(zero(c, 1..5), "REWIND (IMMED=0)"),
        ScsiShape::LoadUnload => no_data(
            zero(c, 1..4) && matches!(c[4], 0 | 1),
            "LOAD UNLOAD (load or unload only)",
        ),
    }
}

fn refused(p: Policy, name: &'static str, effect: Effect, detail: String) -> TransportError {
    match p.check(name, effect) {
        Err(refused) => TransportError::Refused { refused, detail },
        Ok(()) => TransportError::BadRequest(detail),
    }
}

/// A command that passed the check, and whether a short transfer is an error.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CheckedScsi {
    pub proof: Checked,
    pub exact: bool,
}

/// Looks `cmd` up in `target`'s list, applies `policy`, then validates every
/// field against `buf_len`. Nothing is sent on an error.
pub(crate) fn check(
    target: ScsiTarget,
    policy: Policy,
    cmd: &MmcCommand,
    buf_len: usize,
) -> Result<CheckedScsi, TransportError> {
    let c = cmd.cdb();
    // LOG SENSE has two entries on tapes: page 2Eh is drive state.
    let entry = list(target).iter().find(|en| {
        let Matcher::Scsi {
            opcode,
            cdb_len,
            shape,
        } = en.matcher
        else {
            return false;
        };
        let tapealert = c.len() > 2 && c[0] == s::OP_LOG_SENSE && c[2] & 0x3f == 0x2e;
        opcode == c[0]
            && usize::from(cdb_len) == c.len()
            && (shape != ScsiShape::LogSenseTapeAlert || tapealert)
            && (shape != ScsiShape::LogSenseTape || !tapealert)
    });
    let Some(entry) = entry else {
        // Unlisted: checked as Effect::Unknown, which no policy permits.
        return Err(refused(
            policy,
            "unlisted SCSI command",
            Effect::Unknown,
            format!("{target:?}: {cmd:?}"),
        ));
    };
    policy
        .check(entry.name, entry.effect)
        .map_err(|refused| TransportError::Refused {
            refused,
            detail: entry.source.to_string(),
        })?;
    let Matcher::Scsi { shape, .. } = entry.matcher else {
        return Err(TransportError::BadRequest("matcher kind mismatch".into()));
    };
    let exact = check_shape(shape, c, buf_len)
        .map_err(|m| TransportError::BadRequest(format!("{}: {m} ({cmd:?})", entry.name)))?;
    Ok(CheckedScsi {
        proof: Checked { entry },
        exact,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MmcDevice, MmcReply, MockTransport};
    use crate::Transport;

    struct Echo;
    impl MmcDevice for Echo {
        fn execute(&mut self, _cdb: &[u8], buf: &mut [u8]) -> MmcReply {
            buf.fill(0x11);
            MmcReply::Good {
                transferred: buf.len(),
            }
        }
    }

    fn ok(t: ScsiTarget, p: Policy, c: MmcCommand, len: usize) -> bool {
        check(t, p, &c, len).is_ok()
    }

    #[test]
    fn every_entry_is_cited_with_its_shape_effect() {
        for en in BLOCK_LIST.iter().chain(TAPE_LIST) {
            let Matcher::Scsi { shape, .. } = en.matcher else {
                panic!("{}", en.name)
            };
            assert_eq!(en.effect, shape.effect(), "{}", en.name);
            assert!(
                ["SPC-4", "SBC-3", "SSC-3"]
                    .iter()
                    .any(|p| en.source.starts_with(p)),
                "{}",
                en.name
            );
        }
        assert!(BLOCK_LIST.iter().all(|e| e.effect == Effect::Read));
    }

    #[test]
    fn listed_reads_pass() {
        let (b, t, r) = (ScsiTarget::Block, ScsiTarget::Tape, Policy::ReadOnly);
        assert!(ok(b, r, s::inquiry(96), 96));
        for p in VPD_PAGES {
            assert!(ok(b, r, s::inquiry_vpd(p, 572), 572), "{p:x}");
        }
        assert!(ok(b, r, s::read_capacity10(), 8));
        assert!(ok(b, r, s::read_capacity16(), 32));
        for p in BLOCK_LOG_PAGES {
            assert!(ok(b, r, s::log_sense(p, 1024), 1024), "{p:x}");
        }
        assert!(ok(b, r, s::read_defect10(4), 4));
        assert!(ok(b, r, s::read_defect12(5), 8));
        assert!(ok(b, r, s::read16(7, 8), 4096));
        assert!(ok(b, r, s::test_unit_ready(), 0));
        assert!(ok(t, r, s::read_block_limits(), 6));
        assert!(ok(t, r, s::mode_sense6(0x0f, 255), 255));
        assert!(ok(t, r, s::report_density_support(true, 2048), 2048));
        assert!(ok(t, r, s::read_attribute(0, 0, 4096), 4096));
        assert!(ok(t, r, s::read_position(), 20));
        assert!(ok(t, r, s::read6(false, 65536), 65536));
        assert!(ok(t, r, s::read6(true, 8), 8 * 512));
        assert!(ok(t, r, s::space_forward(false, 1), 0));
        assert!(ok(t, r, s::space_forward(true, 3), 0));
        assert!(ok(t, r, s::log_sense(0x12, 512), 512));
    }

    #[test]
    fn opt_in_effects_need_their_policy() {
        let t = ScsiTarget::Tape;
        for (c, len) in [
            (s::rewind(), 0),
            (s::load_unload(true), 0),
            (s::load_unload(false), 0),
        ] {
            match check(t, Policy::ReadOnly, &c, len) {
                Err(TransportError::Refused { refused, .. }) => {
                    assert_eq!(refused.effect, Effect::TapeMotion)
                }
                other => panic!("{c:?}: {other:?}"),
            }
            assert!(ok(t, Policy::ReadOnlyWithTapeMotion, c, len));
            assert!(!ok(t, Policy::ReadOnlyWithDriveState, c, len));
        }
        let ta = s::log_sense(0x2e, 512);
        assert!(!ok(t, Policy::ReadOnly, ta, 512));
        assert!(!ok(t, Policy::ReadOnlyWithTapeMotion, ta, 512));
        assert!(ok(t, Policy::ReadOnlyWithDriveState, ta, 512));
        // Tape commands are not on the disk list and vice versa.
        assert!(!ok(
            ScsiTarget::Block,
            Policy::ReadOnlyWithTapeMotion,
            s::rewind(),
            0
        ));
        assert!(!ok(t, Policy::ReadOnly, s::read_capacity10(), 8));
        assert!(!ok(
            ScsiTarget::Block,
            Policy::ReadOnlyWithDriveState,
            ta,
            512
        ));
    }

    /// CDBs a recovery tool must never send: writes, erases, formats, log
    /// resets, self-tests, attribute writes, backward spacing.
    fn dangerous() -> Vec<(ScsiTarget, Vec<u8>, usize)> {
        use ScsiTarget::{Block as B, Tape as T};
        vec![
            (B, vec![0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0], 0), // WRITE (10)
            (
                B,
                vec![0x8a, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0],
                0,
            ), // WRITE (16)
            (B, vec![0x04, 0, 0, 0, 0, 0], 0),             // FORMAT UNIT
            (B, vec![0x07, 0, 0, 0, 0, 0], 0),             // REASSIGN BLOCKS
            (B, vec![0x1d, 0x04, 0, 0, 0, 0], 0),          // SEND DIAGNOSTIC self-test
            (B, vec![0x1d, 0x40, 0, 0, 0, 0], 0),          // SEND DIAGNOSTIC bg short
            (B, vec![0x4c, 0x02, 0x40, 0, 0, 0, 0, 0, 0, 0], 0), // LOG SELECT (PCR)
            (B, vec![0x15, 0x10, 0, 0, 0, 0], 0),          // MODE SELECT (6)
            (B, vec![0x55, 0x10, 0, 0, 0, 0, 0, 0, 0, 0], 0), // MODE SELECT (10)
            (B, vec![0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0), // SYNCHRONIZE CACHE
            (B, vec![0x1b, 0, 0, 0, 0, 0], 0),             // START STOP UNIT (stop)
            (B, vec![0x42, 0, 0, 0, 0, 0, 0, 0, 0x18, 0], 0), // UNMAP
            (B, vec![0x48, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0), // SANITIZE
            (B, vec![0x3b, 0x05, 0, 0, 0, 0, 0, 0, 0, 0], 0), // WRITE BUFFER (microcode)
            (B, vec![0x4d, 0x01, 0x42, 0, 0, 0, 0, 0, 64, 0], 64), // LOG SENSE with SP=1
            (B, vec![0x4d, 0x00, 0x02, 0, 0, 0, 0, 0, 64, 0], 64), // LOG SENSE PC=00b
            (B, vec![0x4d, 0x00, 0x58, 0, 0, 0, 0, 0, 64, 0], 64), // LOG SENSE page 18h
            (B, vec![0x37, 0, 0x18, 0, 0, 0, 0, 0, 4, 0], 4), // READ DEFECT P+G
            (B, vec![0x37, 0, 0x0c, 0, 0, 0, 0, 0x10, 0, 0], 4096), // READ DEFECT whole list
            (
                B,
                vec![0x9e, 0x12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 0, 0],
                32,
            ), // GET LBA STATUS
            (
                B,
                vec![0x88, 0x08, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0],
                512,
            ), // READ (16) FUA
            (B, vec![0x12, 1, 0xc0, 0, 64, 0], 64),        // INQUIRY vendor VPD
            (T, vec![0x0a, 0, 0, 0, 1, 0], 0),             // WRITE (6)
            (T, vec![0x10, 0, 0, 0, 1, 0], 0),             // WRITE FILEMARKS
            (T, vec![0x19, 0x01, 0, 0, 0, 0], 0),          // ERASE (long)
            (T, vec![0x04, 0, 0, 0, 0, 0], 0),             // FORMAT MEDIUM
            (
                T,
                vec![0x8d, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 16, 0, 0],
                0,
            ), // WRITE ATTRIBUTE
            (
                T,
                vec![0x8c, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10, 0, 0, 0],
                4096,
            ), // READ ATTR list
            (T, vec![0x11, 0x00, 0xff, 0xff, 0xff, 0], 0), // SPACE back 1 block
            (T, vec![0x11, 0x03, 0, 0, 0, 0], 0),          // SPACE to end-of-data
            (T, vec![0x11, 0x01, 0, 0, 0, 0], 0),          // SPACE 0 filemarks
            (T, vec![0x2b, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0), // LOCATE (10)
            (T, vec![0x1b, 0, 0, 0, 0x02, 0], 0),          // LOAD UNLOAD RETEN
            (T, vec![0x1b, 0x01, 0, 0, 0x01, 0], 0),       // LOAD IMMED
            (T, vec![0x01, 0x01, 0, 0, 0, 0], 0),          // REWIND IMMED
            (T, vec![0x08, 0x02, 0, 0x10, 0, 0], 4096),    // READ (6) SILI
            (T, vec![0x1a, 0, 0x8f, 0, 255, 0], 255),      // MODE SENSE changeable
            (T, vec![0x1a, 0, 0x01, 0, 255, 0], 255),      // MODE SENSE page 01h
            (T, vec![0x34, 0x08, 0, 0, 0, 0, 0, 0, 32, 0], 32), // READ POSITION extended
            (T, vec![0xa3, 0x0c, 0, 0, 0, 0, 0, 0, 0, 64, 0, 0], 64), // REPORT SUPPORTED OPS
        ]
    }

    #[test]
    fn dangerous_commands_are_refused_before_io() {
        let mut t = MockTransport::new().with_mmc(Echo);
        for (target, cdb, len) in dangerous() {
            let c = MmcCommand::from_cdb(&cdb).unwrap();
            let mut buf = vec![0u8; len];
            for p in [
                Policy::ReadOnly,
                Policy::ReadOnlyWithDriveState,
                Policy::ReadOnlyWithTapeMotion,
                Policy::WriteDevice,
                Policy::WriteMedium,
            ] {
                let r = t.scsi(target, p, &c, &mut buf, 1000);
                assert!(
                    matches!(&r, Err(e) if e.is_pre_io()),
                    "{target:?} {p:?} {c:?} was not refused: {r:?}"
                );
            }
        }
        assert_eq!(t.io_count(), 0, "no command may reach the device");
    }

    #[test]
    fn mismatched_sizes_are_refused() {
        let (b, r) = (ScsiTarget::Block, Policy::ReadOnly);
        assert!(!ok(b, r, s::inquiry(96), 64));
        assert!(!ok(b, r, s::inquiry(2000), 2000));
        assert!(!ok(b, r, s::read_capacity10(), 16));
        assert!(!ok(b, r, s::read16(0, 3), 4096));
        assert!(!ok(b, r, s::read16(0, 1), 8192 * 4));
        assert!(!ok(ScsiTarget::Tape, r, s::read6(false, 100), 200));
        assert!(!ok(b, r, s::test_unit_ready(), 4));
    }

    #[test]
    fn sends_through_the_mock() {
        let mut t = MockTransport::new().with_mmc(Echo);
        let mut buf = vec![0u8; 8];
        let r = t
            .scsi(
                ScsiTarget::Block,
                Policy::ReadOnly,
                &s::read_capacity10(),
                &mut buf,
                1000,
            )
            .unwrap();
        assert!(r.is_success());
        assert_eq!(r.transferred, 8);
        assert_eq!(buf, [0x11; 8]);
        assert_eq!(t.sent(), ["READ CAPACITY (10)"]);
    }

    #[test]
    fn bounded_fuzz_never_lets_a_write_through() {
        // Random CDBs: whatever passes must be a listed read of its policy.
        let mut x: u64 = 0x1234_5678_9abc_def1;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..20_000 {
            let len = [6, 10, 12, 16][(next() % 4) as usize];
            let mut cdb: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            if next() % 2 == 0 {
                cdb[len - 1] = 0;
            }
            let c = MmcCommand::from_cdb(&cdb).unwrap();
            let buf = (next() % 600) as usize;
            for target in [ScsiTarget::Block, ScsiTarget::Tape] {
                if let Ok(ch) = check(target, Policy::ReadOnly, &c, buf) {
                    assert_eq!(ch.proof.entry().effect, Effect::Read, "{c:?}");
                    assert!(
                        ![0x0a, 0x2a, 0x8a, 0x10, 0x19, 0x04, 0x8d, 0x4c, 0x1d].contains(&cdb[0]),
                        "{c:?}"
                    );
                }
            }
        }
    }
}
