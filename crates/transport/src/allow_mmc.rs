// SPDX-License-Identifier: GPL-3.0-or-later
//! The MMC allow-list: every command this crate can send to an optical drive, with
//! its effect and the standard clause it comes from.
//!
//! Provenance: MMC-6 (T10/1836-D revision 2g) clause 6 command descriptions, MMC-3
//! revision 10g 6.3.11 for the legacy mode page 2Ah, SPC-4 for INQUIRY, MODE SENSE
//! (10) and REQUEST SENSE. Effects were classified from the standards'
//! descriptions.
//!
//! # What is listed and why
//!
//! Commands that return data and change nothing on the medium or in the drive's
//! settings ([`Effect::Read`]), plus three commands that change a volatile
//! drive setting ([`Effect::DriveState`], opt-in by design), which only
//! [`Policy::ReadOnlyWithDriveState`] permits. Every field of each CDB is
//! checked, not only the opcode:
//!
//! - READ (10) and READ (12) must have DPO = FUA = 0. MMC-6 6.14.2.3 says that with
//!   FUA = 1 a more recent cached block "shall first be written to the media", a
//!   write side effect. READ (12) may set Streaming (a read without error
//!   recovery); the CLI never does.
//! - GET EVENT STATUS NOTIFICATION only polled and only for the 4-byte event
//!   header: with a larger allocation length the drive marks the event reported
//!   (MMC-6 6.6.1.4), which would hide a media change from the kernel's own
//!   polling. Polled = 0 would queue the command indefinitely.
//! - MODE SENSE (10) only for pages 01h (read/write error recovery), 2Ah (legacy
//!   capabilities) and 3Fh (all pages).
//! - INQUIRY standard data and VPD pages 00h, 80h (unit serial number) and 83h.
//! - READ CD only with the main channel selections none, user data (with an
//!   expected sector type, so the size is known) or all 2352 bytes; the transfer
//!   size must match the buffer exactly.
//! - GET PERFORMANCE only Type 00h nominal read performance (Data Type 10000b:
//!   tolerance 10b, Write 0, Except 00b), Starting LBA 0, and a buffer of exactly
//!   8 + 16 x Maximum Number of Descriptors bytes (1 to 64 descriptors).
//! - READ SUB-CHANNEL (MMC-3 r10g 5.22; MMC-6 no longer describes it, drives
//!   still implement it for audio CDs) only with SubQ = 1 and formats 01h
//!   (current position), 02h (media catalog number) and 03h (track ISRC); it
//!   returns Q sub-channel data and changes nothing.
//! - READ DISC STRUCTURE (MMC-6 6.22) only with Media Type 0h (DVD), Format
//!   Code 01h (DVD copyright information: the Copyright Protection System
//!   Type and the Region Management Information), Address 0, AGID 0 and
//!   exactly 8 bytes. It tells whether a DVD uses CSS/CPPM or CPRM, for the
//!   batch archiver's copy-protection check; it carries no key and starts no
//!   authentication. Every other format (disc key, BCA, manufacturing data,
//!   ...) and every other media type stays unlisted.
//!
//! # Drive state (opt-in)
//!
//! Sent only through [`crate::Transport::mmc_drive_state`] and
//! [`crate::Transport::mmc_set_read_retry_count`], with an explicit policy;
//! the policy is checked before any I/O. For all three the CDB control byte
//! must be zero.
//!
//! - **SET CD SPEED** (MMC-6 6.39): any Drive Read Speed (0000h-FFFEh, or FFFFh
//!   for optimal); Drive Write Speed must be FFFFh (optimal, i.e. the drive's own
//!   choice) and Rotational Control 00b; reserved bytes zero; no data. The drive
//!   keeps the speed until the medium is removed (6.39.3).
//! - **SET STREAMING** (MMC-6 6.41) with Type 0 only and a Parameter List Length
//!   of exactly 28 (one Performance Descriptor, Table 625) equal to the data
//!   sent. In the descriptor: reserved bits and bytes zero; HIE, WRC, Exact and
//!   MRW zero. Either RDD = 1 (restore the drive's defaults) with every other
//!   byte zero, or RDD = 0 with Start LBA <= End LBA, nonzero Read Size and Read
//!   Time, and Write Size / Write Time equal to Read Size / Read Time (6.41.3.2
//!   recommends matching them). The drive resets it at medium change (6.41.3.1).
//! - **MODE SELECT (10)** (MMC-6 6.11, SPC-4) with PF = 1, SP = 0 (the page is
//!   never saved), reserved CDB bytes zero and a Parameter List Length equal to
//!   the data. The parameter list must be an 8-byte mode parameter header of
//!   zeros (Mode Data Length is reserved for MODE SELECT, Block Descriptor
//!   Length 0, MMC-6 7.2.1) followed by exactly one page: page 01h, the
//!   Read/Write Error Recovery page (MMC-6 7.3, Table 662), PS = 0, with the page
//!   length and every byte identical to the drive's current page 01h except
//!   byte 3, the Read Retry Count, whose changed bits must also lie within the
//!   drive's changeable mask (MODE SENSE (10), changeable values; both reads must
//!   return a complete page 01h of the same length). The reference page is read from the drive by
//!   the transport itself (MODE SENSE (10), current values) in the same call;
//!   callers cannot supply it, so a MODE SELECT cannot be sent through
//!   [`crate::Transport::mmc_drive_state`] at all. Any other page, SP = 1, a
//!   nonzero header or block descriptor, or a change to any other byte is
//!   refused before I/O.
//!
//! Not listed, therefore refused as [`Effect::Unknown`]: START STOP UNIT (eject,
//! load, spin), PREVENT ALLOW MEDIUM REMOVAL, every write, blank, format, close
//! and reserve command, READ BUFFER and WRITE BUFFER, vendor-specific opcodes,
//! MODE SELECT (6), and REPORT KEY / SEND KEY (by design there is no CSS/AACS
//! handling: nothing is ever decrypted; encrypted sectors are read as they
//! come or fail).

use drivesalvage_core::{Effect, Policy, Refused};

use crate::allow::{AllowEntry, Matcher};
use crate::mmc::{
    self, MmcCommand, PageControl, ReadCdRequest, MMC_BLOCK, MODE_HEADER10_LEN,
    PERFORMANCE_DESCRIPTOR_LEN, SPEED_OPTIMAL,
};
use crate::sealed::Checked;
use crate::{Transport, TransportError};

/// The field layout an [`Matcher::Mmc`] entry validates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmcShape {
    TestUnitReady,
    RequestSense,
    Inquiry,
    ReadCapacity,
    Read10,
    Read12,
    ReadToc,
    GetConfiguration,
    GetEventStatus,
    ReadDiscInformation,
    ReadTrackInformation,
    ModeSense10,
    ReadCd,
    GetPerformance,
    ReadSubChannel,
    /// READ DISC STRUCTURE, DVD copyright information only.
    ReadDvdCopyright,
    /// Drive state, no data.
    SetCdSpeed,
    /// Drive state, one Performance Descriptor out.
    SetStreaming,
    /// Drive state, a page 01h parameter list out.
    ModeSelect10,
    /// Opt-in extensions, listed only in [`crate::allow_ext`]'s tables and
    /// validated there; never sent through [`crate::Transport::mmc_in`].
    Read12Fua,
    OmniReadDiscRaw,
    Read16,
}

impl MmcShape {
    /// Whether the command transfers a parameter list to the drive or changes
    /// drive state (sent with [`check_mmc_out`]), as opposed to data-in.
    pub const fn is_drive_state(self) -> bool {
        matches!(
            self,
            MmcShape::SetCdSpeed | MmcShape::SetStreaming | MmcShape::ModeSelect10
        )
    }
}

/// Largest single MMC transfer the allow-list accepts (16 MiB). The kernel
/// enforces the device's own, smaller limit.
pub const MAX_MMC_TRANSFER: usize = 16 << 20;

const fn mmc(
    name: &'static str,
    source: &'static str,
    opcode: u8,
    cdb_len: u8,
    shape: MmcShape,
) -> AllowEntry {
    entry(name, Effect::Read, source, opcode, cdb_len, shape)
}

const fn state(
    name: &'static str,
    source: &'static str,
    opcode: u8,
    cdb_len: u8,
    shape: MmcShape,
) -> AllowEntry {
    entry(name, Effect::DriveState, source, opcode, cdb_len, shape)
}

const fn entry(
    name: &'static str,
    effect: Effect,
    source: &'static str,
    opcode: u8,
    cdb_len: u8,
    shape: MmcShape,
) -> AllowEntry {
    AllowEntry {
        name,
        effect,
        source,
        matcher: Matcher::Mmc {
            opcode,
            cdb_len,
            shape,
        },
    }
}

const MMC_ENTRIES: [AllowEntry; 19] = [
    mmc(
        "TEST UNIT READY",
        "MMC-6 6.44 TEST UNIT READY (00h); no data",
        mmc::OP_TEST_UNIT_READY,
        6,
        MmcShape::TestUnitReady,
    ),
    mmc(
        "REQUEST SENSE",
        "MMC-6 6.30 REQUEST SENSE (03h); SPC-4 sense data",
        mmc::OP_REQUEST_SENSE,
        6,
        MmcShape::RequestSense,
    ),
    mmc(
        "INQUIRY",
        "MMC-6 6.8 INQUIRY (12h); SPC-4 standard data, VPD pages 00h/80h/83h",
        mmc::OP_INQUIRY,
        6,
        MmcShape::Inquiry,
    ),
    mmc(
        "READ CAPACITY",
        "MMC-6 6.18 READ CAPACITY (25h)",
        mmc::OP_READ_CAPACITY,
        10,
        MmcShape::ReadCapacity,
    ),
    mmc(
        "READ (10)",
        "MMC-6 6.14 READ (10) (28h), DPO=FUA=0 (6.14.2.3: FUA may flush cache to media)",
        mmc::OP_READ10,
        10,
        MmcShape::Read10,
    ),
    mmc(
        "READ (12)",
        "MMC-6 6.15 READ (12) (A8h), DPO=FUA=0",
        mmc::OP_READ12,
        12,
        MmcShape::Read12,
    ),
    mmc(
        "READ TOC/PMA/ATIP",
        "MMC-6 6.25 READ TOC/PMA/ATIP (43h), formats 0h-5h",
        mmc::OP_READ_TOC,
        10,
        MmcShape::ReadToc,
    ),
    mmc(
        "GET CONFIGURATION",
        "MMC-6 6.5 GET CONFIGURATION (46h), RT 00b-10b",
        mmc::OP_GET_CONFIGURATION,
        10,
        MmcShape::GetConfiguration,
    ),
    mmc(
        "GET EVENT STATUS NOTIFICATION",
        "MMC-6 6.6 GET EVENT STATUS NOTIFICATION (4Ah), Polled=1, allocation length <= 4 \
         (6.6.1.4: no event is cleared)",
        mmc::OP_GET_EVENT_STATUS,
        10,
        MmcShape::GetEventStatus,
    ),
    mmc(
        "READ DISC INFORMATION",
        "MMC-6 6.21 READ DISC INFORMATION (51h), data types 000b-010b",
        mmc::OP_READ_DISC_INFORMATION,
        10,
        MmcShape::ReadDiscInformation,
    ),
    mmc(
        "READ TRACK INFORMATION",
        "MMC-6 6.26 READ TRACK INFORMATION (52h)",
        mmc::OP_READ_TRACK_INFORMATION,
        10,
        MmcShape::ReadTrackInformation,
    ),
    mmc(
        "MODE SENSE (10)",
        "MMC-6 6.12 MODE SENSE (10) (5Ah), SPC-4; pages 01h (MMC-6 7.3), 2Ah (MMC-3 \
         6.3.11, legacy per MMC-6 E.9), 3Fh",
        mmc::OP_MODE_SENSE10,
        10,
        MmcShape::ModeSense10,
    ),
    mmc(
        "READ CD",
        "MMC-6 6.19 READ CD (BEh); main channel none/user data/all, C2 Table 355, \
         sub-channel Table 356 (001b raw P-W: MMC-3 Table 151)",
        mmc::OP_READ_CD,
        12,
        MmcShape::ReadCd,
    ),
    mmc(
        "GET PERFORMANCE",
        "MMC-6 6.7 GET PERFORMANCE (ACh), Type 00h nominal read performance only \
         (Table 294: tolerance 10b, Write 0, Except 00b)",
        mmc::OP_GET_PERFORMANCE,
        12,
        MmcShape::GetPerformance,
    ),
    mmc(
        "READ SUB-CHANNEL",
        "MMC-3 r10g 5.22 READ SUB-CHANNEL (42h), SubQ=1, formats 01h-03h (current position, \
         media catalog number, ISRC); reports sub-channel Q only (not in MMC-6 clause 6)",
        mmc::OP_READ_SUB_CHANNEL,
        10,
        MmcShape::ReadSubChannel,
    ),
    mmc(
        "READ DISC STRUCTURE",
        "MMC-6 6.22 READ DISC STRUCTURE (ADh), Media Type 0h, Format Code 01h only: DVD \
         copyright information (Copyright Protection System Type, Region Management \
         Information); AGID 0, no key",
        mmc::OP_READ_DISC_STRUCTURE,
        12,
        MmcShape::ReadDvdCopyright,
    ),
    state(
        "SET CD SPEED",
        "MMC-6 6.39 SET CD SPEED (BBh): Drive Read Speed only (6.39.2.3); Drive Write \
         Speed FFFFh and Rotational Control 00b; kept until the medium is removed (6.39.3)",
        mmc::OP_SET_CD_SPEED,
        12,
        MmcShape::SetCdSpeed,
    ),
    state(
        "SET STREAMING",
        "MMC-6 6.41 SET STREAMING (B6h), Type 0, one Performance Descriptor (Table 625): \
         RDD only, or read rate with write fields equal (6.41.3.2); reset at medium change \
         (6.41.3.1)",
        mmc::OP_SET_STREAMING,
        12,
        MmcShape::SetStreaming,
    ),
    state(
        "MODE SELECT (10)",
        "MMC-6 6.11 MODE SELECT (10) (55h), SPC-4: PF=1, SP=0 (not saved); page 01h \
         (MMC-6 7.3 Table 662) identical to the current page except the Read Retry Count",
        mmc::OP_MODE_SELECT10,
        10,
        MmcShape::ModeSelect10,
    ),
];

/// Compile-time proof that every MMC entry cites its source, that reads have
/// data-in shapes and that the only other effect is drive state, with a
/// drive-state shape.
const fn effects_match_shapes(entries: &[AllowEntry]) -> bool {
    let mut i = 0;
    while i < entries.len() {
        let e = &entries[i];
        let Matcher::Mmc { shape, .. } = e.matcher else {
            return false;
        };
        let ok = match e.effect {
            Effect::Read => !shape.is_drive_state(),
            Effect::DriveState => shape.is_drive_state(),
            Effect::WriteMedium
            | Effect::WriteDevice
            | Effect::TapeMotion
            | Effect::Write
            | Effect::Unknown => false,
        };
        if !ok || e.source.is_empty() {
            return false;
        }
        i += 1;
    }
    true
}
const _: () = assert!(effects_match_shapes(&MMC_ENTRIES));

/// The static MMC allow-list.
pub static MMC_ALLOW_LIST: &[AllowEntry] = &MMC_ENTRIES;

const UNLISTED_MMC: &str = "unlisted MMC command";

fn policy(
    p: Policy,
    name: &'static str,
    effect: Effect,
    detail: String,
) -> Result<(), TransportError> {
    p.check(name, effect)
        .map_err(|refused: Refused| TransportError::Refused { refused, detail })
}

fn be16(c: &[u8], i: usize) -> usize {
    usize::from(u16::from_be_bytes([c[i], c[i + 1]]))
}

fn be24(c: &[u8], i: usize) -> usize {
    (usize::from(c[i]) << 16) | (usize::from(c[i + 1]) << 8) | usize::from(c[i + 2])
}

fn be32(c: &[u8], i: usize) -> usize {
    u32::from_be_bytes([c[i], c[i + 1], c[i + 2], c[i + 3]]) as usize
}

fn zero(c: &[u8], idx: &[usize]) -> bool {
    idx.iter().all(|&i| c[i] == 0)
}

/// Validates the fields of a listed command against `buf_len`. Returns whether
/// the whole buffer must be transferred (reads) or a short transfer is normal.
fn check_shape(shape: MmcShape, c: &[u8], buf_len: usize) -> Result<bool, String> {
    let alloc_eq = |alloc: usize| -> Result<(), String> {
        if alloc == 0 || alloc != buf_len {
            Err(format!(
                "allocation length {alloc} must be nonzero and equal the {buf_len}-byte buffer"
            ))
        } else {
            Ok(())
        }
    };
    let blocks_eq = |blocks: usize, per: usize| -> Result<(), String> {
        if blocks == 0 {
            return Err("transfer length 0".into());
        }
        match blocks.checked_mul(per) {
            Some(n) if n == buf_len && n <= MAX_MMC_TRANSFER => Ok(()),
            _ => Err(format!(
                "{blocks} blocks of {per} bytes do not match the {buf_len}-byte buffer \
                 (at most {MAX_MMC_TRANSFER} bytes)"
            )),
        }
    };
    let last = c.len() - 1;
    if c[last] != 0 {
        return Err("control byte must be zero".into());
    }
    match shape {
        MmcShape::TestUnitReady => {
            if !zero(c, &[1, 2, 3, 4]) || buf_len != 0 {
                return Err("TEST UNIT READY takes no fields and no data".into());
            }
            Ok(false)
        }
        MmcShape::RequestSense => {
            if c[1] & !0x01 != 0 || !zero(c, &[2, 3]) || buf_len > 252 {
                return Err("only DESC may be set; at most 252 bytes".into());
            }
            alloc_eq(usize::from(c[4]))?;
            Ok(false)
        }
        MmcShape::Inquiry => {
            let evpd = c[1] & 0x01 != 0;
            if c[1] & !0x01 != 0 || c[3] != 0 {
                return Err("only EVPD may be set; allocation length at most 255".into());
            }
            if !evpd && c[2] != 0 {
                return Err("page code without EVPD".into());
            }
            if evpd && !matches!(c[2], 0x00 | 0x80 | 0x83) {
                return Err(format!("VPD page {:02x}h is not listed", c[2]));
            }
            alloc_eq(usize::from(c[4]))?;
            Ok(false)
        }
        MmcShape::ReadCapacity => {
            if !zero(c, &[1, 2, 3, 4, 5, 6, 7, 8]) || buf_len != 8 {
                return Err("READ CAPACITY takes no fields and returns 8 bytes".into());
            }
            Ok(false)
        }
        MmcShape::Read10 => {
            if c[1] != 0 || c[6] != 0 {
                return Err("DPO, FUA, RDPROTECT and group number must be zero".into());
            }
            blocks_eq(be16(c, 7), MMC_BLOCK)?;
            Ok(true)
        }
        MmcShape::Read12 => {
            if c[1] != 0 || c[10] & 0x7f != 0 {
                return Err("DPO, FUA and reserved bits must be zero".into());
            }
            blocks_eq(be32(c, 6), MMC_BLOCK)?;
            Ok(true)
        }
        MmcShape::ReadToc => {
            if c[1] & !0x02 != 0 || c[2] > 5 || !zero(c, &[3, 4, 5]) {
                return Err("only MSF may be set; formats 0h-5h".into());
            }
            alloc_eq(be16(c, 7))?;
            Ok(false)
        }
        MmcShape::GetConfiguration => {
            if c[1] & !0x03 != 0 || c[1] & 0x03 == 0x03 || !zero(c, &[4, 5, 6]) {
                return Err("RT must be 00b-10b; reserved bytes zero".into());
            }
            alloc_eq(be16(c, 7))?;
            Ok(false)
        }
        MmcShape::GetEventStatus => {
            if c[1] != 0x01 || !zero(c, &[2, 3, 5, 6]) {
                return Err("only polled mode is listed".into());
            }
            if be16(c, 7) > 4 {
                return Err("allocation length above 4 would clear events (MMC-6 6.6.1.4)".into());
            }
            alloc_eq(be16(c, 7))?;
            Ok(false)
        }
        MmcShape::ReadDiscInformation => {
            if c[1] & !0x07 != 0 || c[1] > 2 || !zero(c, &[2, 3, 4, 5, 6]) {
                return Err("data type must be 000b-010b; reserved bytes zero".into());
            }
            alloc_eq(be16(c, 7))?;
            Ok(false)
        }
        MmcShape::ReadTrackInformation => {
            if c[1] & !0x07 != 0 || c[1] & 0x03 == 0x03 || c[6] != 0 {
                return Err("only Open and address types 00b-10b may be set".into());
            }
            alloc_eq(be16(c, 7))?;
            Ok(false)
        }
        MmcShape::ModeSense10 => {
            if c[1] & !0x18 != 0 || c[3] != 0 || !zero(c, &[4, 5, 6]) {
                return Err("only LLBAA and DBD may be set; no sub-page".into());
            }
            if !matches!(c[2] & 0x3f, 0x01 | 0x2a | 0x3f) {
                return Err(format!("mode page {:02x}h is not listed", c[2] & 0x3f));
            }
            alloc_eq(be16(c, 7))?;
            Ok(false)
        }
        MmcShape::GetPerformance => {
            if c[1] != 0x10 || !zero(c, &[2, 3, 4, 5, 6, 7, 10]) {
                return Err(
                    "only Type 00h nominal read performance (Data Type 10h, Starting LBA 0)".into(),
                );
            }
            let max = be16(c, 8);
            if !(1..=64).contains(&max) || buf_len != 8 + 16 * max {
                return Err(format!(
                    "{max} descriptors (1 to 64) do not match the {buf_len}-byte buffer"
                ));
            }
            Ok(false)
        }
        MmcShape::ReadSubChannel => {
            // Byte 1: only MSF; byte 2: only SubQ; formats 01h-03h; the track
            // number only with format 03h (ISRC).
            if c[1] & !0x02 != 0 || c[2] & !0x40 != 0 || !zero(c, &[4, 5]) {
                return Err("only MSF and SubQ may be set; reserved bytes zero".into());
            }
            if !(1..=3).contains(&c[3]) {
                return Err(format!(
                    "sub-channel data format {:02x}h is not listed",
                    c[3]
                ));
            }
            if c[3] != 3 && c[6] != 0 {
                return Err("a track number is only given with format 03h (ISRC)".into());
            }
            alloc_eq(be16(c, 7))?;
            Ok(false)
        }
        MmcShape::ReadDvdCopyright => {
            // Byte 1: Media Type 0h (DVD), reserved bits zero; Address 0;
            // Format Code 01h; byte 10: AGID 0, reserved zero.
            if !zero(c, &[1, 2, 3, 4, 5, 10]) || c[7] != 0x01 || c[6] > 1 {
                return Err(
                    "only Media Type 0h, Format Code 01h (DVD copyright information), \
                     Address 0, layer 0 or 1 and AGID 0"
                        .into(),
                );
            }
            if be16(c, 8) != usize::from(mmc::DVD_COPYRIGHT_LEN) {
                return Err(format!(
                    "allocation length must be {} (the copyright information)",
                    mmc::DVD_COPYRIGHT_LEN
                ));
            }
            alloc_eq(be16(c, 8))?;
            Ok(false)
        }
        MmcShape::SetCdSpeed | MmcShape::SetStreaming | MmcShape::ModeSelect10 => {
            Err("changes drive state; not a data-in command".into())
        }
        MmcShape::Read12Fua | MmcShape::OmniReadDiscRaw | MmcShape::Read16 => {
            Err("an opt-in extension (crate::allow_ext), not sent through mmc_in".into())
        }
        MmcShape::ReadCd => {
            // Byte 1: bits 7:5 reserved, bit 0 obsolete; byte 9 bit 0 and byte 10
            // bits 7:3 reserved.
            if c[1] & 0xe1 != 0 || c[9] & 0x01 != 0 || c[10] & 0xf8 != 0 {
                return Err("reserved bits set".into());
            }
            let req = ReadCdRequest::from_cdb(c)
                .ok_or("unsupported main channel, C2 or sub-channel selection")?;
            let per = req
                .bytes_per_sector()
                .ok_or("user data without an expected sector type has no fixed size")?;
            if per == 0 {
                return Err("no field selected".into());
            }
            blocks_eq(be24(c, 6), per)?;
            Ok(true)
        }
    }
}

impl AllowEntry {
    fn matches_mmc(&self, c: &MmcCommand) -> bool {
        match self.matcher {
            Matcher::Mmc {
                opcode, cdb_len, ..
            } => c.opcode() == opcode && c.cdb().len() == usize::from(cdb_len),
            _ => false,
        }
    }
}

/// A command that passed the check, and whether a short transfer is an error.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CheckedMmc {
    pub proof: Checked,
    pub exact: bool,
}

/// Look up an MMC command, apply the policy, then validate every field against
/// the buffer length.
pub(crate) fn check_mmc(
    table: &'static [AllowEntry],
    cmd: &MmcCommand,
    buf_len: usize,
) -> Result<CheckedMmc, TransportError> {
    let Some(entry) = table.iter().find(|e| e.matches_mmc(cmd)) else {
        policy(
            Policy::default(),
            UNLISTED_MMC,
            Effect::Unknown,
            format!("{cmd:?}"),
        )?;
        return Err(TransportError::BadRequest(format!(
            "not allow-listed: {cmd:?}"
        )));
    };
    // Data-in commands always run under the default (read-only) policy.
    policy(
        Policy::default(),
        entry.name,
        entry.effect,
        entry.source.to_string(),
    )?;
    let Matcher::Mmc { shape, .. } = entry.matcher else {
        return Err(TransportError::BadRequest("matcher kind mismatch".into()));
    };
    let exact = check_shape(shape, cmd.cdb(), buf_len)
        .map_err(|e| TransportError::BadRequest(format!("{}: {e} ({cmd:?})", entry.name)))?;
    Ok(CheckedMmc {
        proof: Checked { entry },
        exact,
    })
}

// ---------------------------------------------------------- drive state

/// MODE SENSE (10) allocation length for page 01h: the header and the largest
/// page a page length byte can describe.
const PAGE_01_ALLOC: u16 = (MODE_HEADER10_LEN + 2 + 255) as u16;

/// The drive's current Read/Write Error Recovery page (01h) and the changeable
/// mask of its Read Retry Count, read by the transport itself (MODE SENSE (10),
/// current and changeable values) in the same call that sends the MODE SELECT.
/// Only this crate can create one, so no caller can make the allow-list compare
/// a MODE SELECT against a page of its own choosing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorRecoveryReference {
    /// The whole page including its 2-byte header, as the drive reported it.
    page: Vec<u8>,
    /// Changeable-values mask of byte 3 (Read Retry Count).
    changeable: u8,
}

fn read_page_01<T: Transport + ?Sized>(
    dev: &mut T,
    pc: PageControl,
) -> Result<Vec<u8>, TransportError> {
    let mut buf = vec![0u8; usize::from(PAGE_01_ALLOC)];
    let out = dev.mmc_in(&MmcCommand::mode_sense10(pc, 0x01, PAGE_01_ALLOC), &mut buf)?;
    buf.truncate(out.transferred);
    let unusable = |why: String| {
        TransportError::BadRequest(format!("MODE SELECT (10) not sent: page 01h {why}"))
    };
    let pages = drivesalvage_core::mmc::parse_mode_sense10(&buf)
        .map_err(|e| unusable(format!("could not be parsed: {e}")))?;
    let p = pages
        .into_iter()
        .find(|p| p.code == 0x01)
        .ok_or_else(|| unusable("was not returned".into()))?;
    if p.bytes.len() < 4 || p.bytes.len() != 2 + usize::from(p.bytes[1]) {
        return Err(unusable(format!(
            "is truncated or too short ({} bytes)",
            p.bytes.len()
        )));
    }
    Ok(p.bytes)
}

impl ErrorRecoveryReference {
    /// Reads the current page 01h and its changeable values from the drive
    /// (two allow-listed MODE SENSE (10) commands).
    pub(crate) fn read<T: Transport + ?Sized>(
        dev: &mut T,
    ) -> Result<ErrorRecoveryReference, TransportError> {
        let page = read_page_01(dev, PageControl::Current)?;
        let mask = read_page_01(dev, PageControl::Changeable)?;
        if mask.len() != page.len() {
            return Err(TransportError::BadRequest(format!(
                "MODE SELECT (10) not sent: the changeable page 01h has {} bytes, the current \
                 one {}",
                mask.len(),
                page.len()
            )));
        }
        Ok(ErrorRecoveryReference {
            page,
            changeable: mask[3],
        })
    }

    /// The current page, as the drive reported it.
    pub fn page(&self) -> &[u8] {
        &self.page
    }

    /// The current Read Retry Count (byte 3).
    pub fn read_retry_count(&self) -> u8 {
        self.page[3]
    }

    /// Bits of the Read Retry Count the drive reports as changeable.
    pub fn changeable_mask(&self) -> u8 {
        self.changeable
    }

    /// The only MODE SELECT (10) the allow-list permits against this page: PF =
    /// 1, SP = 0, a zero header without block descriptors, and the current page
    /// with PS cleared (reserved in MODE SELECT, MMC-6 7.2.3.1.2) and byte 3 set
    /// to `count`.
    pub fn mode_select(&self, count: u8) -> (MmcCommand, Vec<u8>) {
        let mut data = vec![0u8; MODE_HEADER10_LEN];
        let mut p = self.page.clone();
        p[0] &= 0x3f;
        p[3] = count;
        data.extend_from_slice(&p);
        let len = u16::try_from(data.len()).unwrap_or(u16::MAX);
        (MmcCommand::mode_select10(len), data)
    }
}

/// What [`crate::Transport::mmc_set_read_retry_count`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryCountChange {
    /// The drive's current page 01h before the call, as MODE SENSE returned it.
    pub before: Vec<u8>,
    /// The Read Retry Count before the call.
    pub previous: u8,
    /// Whether a MODE SELECT was sent (not when the count already had the value).
    pub sent: bool,
}

/// Applies `p` to the entry for `opcode` before any I/O: refuses a drive-state
/// command under the read-only policy without touching the drive.
pub(crate) fn check_policy(
    table: &'static [AllowEntry],
    p: Policy,
    opcode: u8,
) -> Result<(), TransportError> {
    match table
        .iter()
        .find(|e| matches!(e.matcher, Matcher::Mmc { opcode: o, .. } if o == opcode))
    {
        Some(e) => policy(p, e.name, e.effect, e.source.to_string()),
        None => policy(
            p,
            UNLISTED_MMC,
            Effect::Unknown,
            format!("opcode {opcode:02x}h"),
        ),
    }
}

/// Validates a SET STREAMING Performance Descriptor (MMC-6 Table 625).
fn check_performance_descriptor(d: &[u8]) -> Result<(), String> {
    if !zero(d, &[1, 2, 3]) {
        return Err("descriptor bytes 1-3 are reserved".into());
    }
    match d[0] {
        // RDD: back to the drive's defaults; the rest is ignored by the drive and
        // must be zero here.
        0x04 => {
            if d[4..].iter().any(|&b| b != 0) {
                return Err("with RDD = 1 every other field must be zero".into());
            }
            Ok(())
        }
        0x00 => {
            let (start, end) = (be32(d, 4), be32(d, 8));
            let (rsize, rtime) = (be32(d, 12), be32(d, 16));
            let (wsize, wtime) = (be32(d, 20), be32(d, 24));
            if start > end {
                return Err(format!("Start LBA {start} is after End LBA {end}"));
            }
            if rsize == 0 || rtime == 0 {
                return Err("Read Size and Read Time must be nonzero".into());
            }
            if wsize != rsize || wtime != rtime {
                return Err(
                    "Write Size and Write Time must equal Read Size and Read Time (MMC-6 \
                     6.41.3.2): no separate write setting"
                        .into(),
                );
            }
            Ok(())
        }
        b => Err(format!(
            "descriptor byte 0 is {b:02x}h: only RDD may be set (HIE, WRC, Exact, MRW and \
             reserved bits must be zero)"
        )),
    }
}

/// Validates a drive-state CDB and its parameter list.
fn check_out_shape(
    shape: MmcShape,
    c: &[u8],
    data: &[u8],
    reference: Option<&ErrorRecoveryReference>,
) -> Result<(), String> {
    if c[c.len() - 1] != 0 {
        return Err("control byte must be zero".into());
    }
    match shape {
        MmcShape::SetCdSpeed => {
            if !data.is_empty() {
                return Err("SET CD SPEED takes no data".into());
            }
            if c[1] != 0 {
                return Err("Rotational Control must be 00b and reserved bits zero".into());
            }
            if be16(c, 4) != usize::from(SPEED_OPTIMAL) {
                return Err("Drive Write Speed must be FFFFh: no write setting".into());
            }
            if !zero(c, &[6, 7, 8, 9, 10]) {
                return Err("reserved bytes 6-10 must be zero".into());
            }
            Ok(())
        }
        MmcShape::SetStreaming => {
            if !zero(c, &[1, 2, 3, 4, 5, 6, 7]) {
                return Err("reserved bytes 1-7 must be zero".into());
            }
            if c[8] != 0 {
                return Err(format!(
                    "Type {:02x}h: only Type 0 (Performance Descriptor) is listed",
                    c[8]
                ));
            }
            if be16(c, 9) != PERFORMANCE_DESCRIPTOR_LEN || data.len() != PERFORMANCE_DESCRIPTOR_LEN
            {
                return Err(format!(
                    "Parameter List Length {} and {} bytes of data: both must be {}",
                    be16(c, 9),
                    data.len(),
                    PERFORMANCE_DESCRIPTOR_LEN
                ));
            }
            check_performance_descriptor(data)
        }
        MmcShape::ModeSelect10 => {
            let Some(r) = reference else {
                return Err(
                    "MODE SELECT (10) is only sent by mmc_set_read_retry_count, against the \
                     drive's current page 01h"
                        .into(),
                );
            };
            if c[1] != 0x10 {
                return Err(format!(
                    "byte 1 is {:02x}h: PF must be 1 and SP 0 (pages are never saved)",
                    c[1]
                ));
            }
            if !zero(c, &[2, 3, 4, 5, 6]) {
                return Err("reserved bytes 2-6 must be zero".into());
            }
            let len = be16(c, 7);
            let want = MODE_HEADER10_LEN + r.page.len();
            if len != data.len() || len != want {
                return Err(format!(
                    "Parameter List Length {len} and {} bytes of data: both must be {want} \
                     (header and the current page 01h)",
                    data.len()
                ));
            }
            if data[..MODE_HEADER10_LEN].iter().any(|&b| b != 0) {
                return Err("the mode parameter header must be zero (no block descriptor)".into());
            }
            let page = &data[MODE_HEADER10_LEN..];
            if page[0] != 0x01 {
                return Err(format!(
                    "page byte 0 is {:02x}h: only page 01h with PS = 0",
                    page[0]
                ));
            }
            for (i, (&a, &b)) in page.iter().zip(&r.page).enumerate().skip(1) {
                if i != 3 && a != b {
                    return Err(format!(
                        "byte {i} of page 01h differs from the drive's current page; only the \
                         Read Retry Count (byte 3) may change"
                    ));
                }
            }
            if (page[3] ^ r.page[3]) & !r.changeable != 0 {
                return Err(format!(
                    "the drive reports Read Retry Count bits {:02x}h as not changeable",
                    !r.changeable
                ));
            }
            Ok(())
        }
        _ => Err("not a drive-state command".into()),
    }
}

/// Look up a drive-state command, apply `p`, then validate the CDB and the
/// parameter list `data`. A MODE SELECT (10) is validated against `reference`,
/// which only [`ErrorRecoveryReference::read`] creates; without one it is refused.
pub(crate) fn check_mmc_out(
    table: &'static [AllowEntry],
    p: Policy,
    cmd: &MmcCommand,
    data: &[u8],
    reference: Option<&ErrorRecoveryReference>,
) -> Result<Checked, TransportError> {
    let Some(entry) = table.iter().find(|e| e.matches_mmc(cmd)) else {
        policy(p, UNLISTED_MMC, Effect::Unknown, format!("{cmd:?}"))?;
        return Err(TransportError::BadRequest(format!(
            "not allow-listed: {cmd:?}"
        )));
    };
    policy(p, entry.name, entry.effect, entry.source.to_string())?;
    let Matcher::Mmc { shape, .. } = entry.matcher else {
        return Err(TransportError::BadRequest("matcher kind mismatch".into()));
    };
    check_out_shape(shape, cmd.cdb(), data, reference)
        .map_err(|e| TransportError::BadRequest(format!("{}: {e} ({cmd:?})", entry.name)))?;
    Ok(Checked { entry })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmc::{C2Field, MainChannel, PageControl, SectorType, Subchannel, TrackAddress};
    use crate::mock::MockTransport;
    use crate::Transport;

    #[test]
    fn every_entry_is_read_or_drive_state_and_cites_mmc() {
        assert_eq!(MMC_ALLOW_LIST.len(), 19);
        let mut state = Vec::new();
        for e in MMC_ALLOW_LIST {
            // READ SUB-CHANNEL is defined in MMC-3 (MMC-6 no longer describes it).
            let cited = e.source.starts_with("MMC-6 6.")
                || (e.name == "READ SUB-CHANNEL" && e.source.starts_with("MMC-3 r10g 5.22"));
            assert!(cited, "{}: {}", e.name, e.source);
            let Matcher::Mmc { shape, .. } = e.matcher else {
                panic!("{} is not an MMC entry", e.name);
            };
            match e.effect {
                Effect::Read => assert!(!shape.is_drive_state(), "{}", e.name),
                Effect::DriveState => {
                    assert!(shape.is_drive_state(), "{}", e.name);
                    state.push(e.name);
                }
                other => panic!("{}: {other:?}", e.name),
            }
        }
        assert_eq!(state, ["SET CD SPEED", "SET STREAMING", "MODE SELECT (10)"]);
    }

    fn listed() -> Vec<(MmcCommand, usize)> {
        let raw_c2 = ReadCdRequest::raw(C2Field::Flags);
        vec![
            (MmcCommand::test_unit_ready(), 0),
            (MmcCommand::request_sense(18, false), 18),
            (MmcCommand::request_sense(252, true), 252),
            (MmcCommand::inquiry(96), 96),
            (MmcCommand::inquiry_vpd(0x80, 252), 252),
            (MmcCommand::inquiry_vpd(0x00, 32), 32),
            (MmcCommand::read_capacity(), 8),
            (MmcCommand::read10(337_600, 16), 16 * 2048),
            (MmcCommand::read12(0, 1), 2048),
            (MmcCommand::read_toc(0, false, 0, 804), 804),
            (MmcCommand::read_toc(1, false, 0, 12), 12),
            (MmcCommand::read_toc(2, true, 1, 2048), 2048),
            (MmcCommand::get_configuration(0, 0, 65530), 65530),
            (MmcCommand::get_configuration(2, 0x1e, 16), 16),
            (MmcCommand::get_event_status_header(0x10), 4),
            (MmcCommand::read_disc_information(34), 34),
            (
                MmcCommand::read_track_information(TrackAddress::Track, 1, 48),
                48,
            ),
            (
                MmcCommand::mode_sense10(PageControl::Current, 0x2a, 256),
                256,
            ),
            (MmcCommand::mode_sense10(PageControl::Default, 0x01, 20), 20),
            (MmcCommand::get_performance_read(1), 24),
            (MmcCommand::get_performance_read(8), 8 + 128),
            (MmcCommand::read_subchannel(1, 0, 16), 16),
            (MmcCommand::read_subchannel(2, 0, 24), 24),
            (MmcCommand::read_subchannel(3, 7, 24), 24),
            (MmcCommand::read_dvd_copyright(0), 8),
            (MmcCommand::read_dvd_copyright(1), 8),
            (MmcCommand::read_cd(0, 12, raw_c2), 12 * 2646),
            (MmcCommand::read_cd(-150, 1, raw_c2), 2646),
            (
                MmcCommand::read_cd(0, 2, ReadCdRequest::raw(C2Field::None)),
                2 * 2352,
            ),
            (
                MmcCommand::read_cd(
                    0,
                    1,
                    ReadCdRequest {
                        sub: Subchannel::RawPw,
                        ..ReadCdRequest::raw(C2Field::FlagsAndBlockError)
                    },
                ),
                2352 + 296 + 96,
            ),
            (
                MmcCommand::read_cd(
                    0,
                    1,
                    ReadCdRequest {
                        sector_type: SectorType::Mode1,
                        main: MainChannel::UserData,
                        c2: C2Field::None,
                        sub: Subchannel::Q,
                    },
                ),
                2048 + 16,
            ),
        ]
    }

    #[test]
    fn listed_commands_pass() {
        for (c, len) in listed() {
            let r = check_mmc(MMC_ALLOW_LIST, &c, len);
            assert!(r.is_ok(), "{c:?}: {r:?}");
        }
        let exact = |c: MmcCommand, len| check_mmc(MMC_ALLOW_LIST, &c, len).unwrap().exact;
        assert!(exact(MmcCommand::read10(0, 1), 2048));
        assert!(!exact(MmcCommand::inquiry(96), 96));
    }

    fn cdb(b: &[u8]) -> MmcCommand {
        MmcCommand::from_cdb(b).unwrap()
    }

    /// Commands that change state, write, control the mechanism or touch copy
    /// protection: never listed.
    fn dangerous() -> Vec<(MmcCommand, usize)> {
        let z10 = |op: u8| cdb(&[op, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let z12 = |op: u8| cdb(&[op, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        vec![
            (cdb(&[0x1b, 0, 0, 0, 0x02, 0]), 0),  // START STOP UNIT, eject
            (cdb(&[0x1b, 0, 0, 0, 0x03, 0]), 0),  // START STOP UNIT, load
            (cdb(&[0x1e, 0, 0, 0, 0x01, 0]), 0),  // PREVENT ALLOW MEDIUM REMOVAL
            (cdb(&[0x04, 0x10, 0, 0, 0, 0]), 0),  // FORMAT UNIT
            (cdb(&[0x15, 0x10, 0, 0, 20, 0]), 0), // MODE SELECT (6)
            (z10(0x2a), 2048),                    // WRITE (10)
            (z12(0xaa), 2048),                    // WRITE (12)
            (z12(0xa1), 0),                       // BLANK
            (z10(0x5b), 0),                       // CLOSE TRACK SESSION
            (z10(0x53), 0),                       // RESERVE TRACK
            (z10(0x5d), 0),                       // SEND CUE SHEET
            (z10(0x35), 0),                       // SYNCHRONIZE CACHE
            (z10(0x3b), 0),                       // WRITE BUFFER (firmware)
            (z10(0x3c), 0),                       // READ BUFFER
            (z12(0xa3), 0),                       // SEND KEY
            (z12(0xa4), 8),                       // REPORT KEY
            (z12(0xa6), 0),                       // LOAD/UNLOAD MEDIUM
            (z12(0xbd), 8),                       // MECHANISM STATUS (unlisted read)
            (z10(0xf1), 0),                       // vendor specific
            (cdb(&[0xd8, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0]), 2352), // vendor raw read
            // A listed opcode with the wrong CDB length matches no entry.
            (cdb(&[0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]), 2048),
        ]
    }

    /// Listed opcodes with fields that are not allowed.
    fn bad_fields() -> Vec<(MmcCommand, usize)> {
        let mut fua = MmcCommand::read10(0, 1).cdb().to_vec();
        fua[1] = 0x08;
        let mut dpo = MmcCommand::read12(0, 1).cdb().to_vec();
        dpo[1] = 0x10;
        let mut gesn_async = MmcCommand::get_event_status_header(0x10).cdb().to_vec();
        gesn_async[1] = 0;
        let mut gesn_long = MmcCommand::get_event_status_header(0x10).cdb().to_vec();
        gesn_long[8] = 8;
        let mut ctl = MmcCommand::inquiry(36).cdb().to_vec();
        ctl[5] = 0x04;
        let mut cd_bits = MmcCommand::read_cd(0, 1, ReadCdRequest::raw(C2Field::None))
            .cdb()
            .to_vec();
        cd_bits[1] = 0x20;
        let mut cd_user_any = cd_bits.clone();
        cd_user_any[1] = 0;
        cd_user_any[9] = 0x10;
        let mut ms = MmcCommand::mode_sense10(PageControl::Current, 0x2a, 64)
            .cdb()
            .to_vec();
        ms[3] = 1;
        vec![
            (cdb(&fua), 2048),
            (cdb(&dpo), 2048),
            (cdb(&gesn_async), 4),
            (cdb(&gesn_long), 8),
            (cdb(&ctl), 36),
            (cdb(&cd_bits), 2352),
            (cdb(&cd_user_any), 2048),
            (cdb(&ms), 64),
            (MmcCommand::mode_sense10(PageControl::Current, 0x05, 64), 64),
            (MmcCommand::inquiry_vpd(0xc0, 64), 64),
            (MmcCommand::read_toc(6, false, 0, 12), 12),
            (
                MmcCommand::read_track_information(TrackAddress::Lba, 0, 48),
                47,
            ),
            (MmcCommand::read10(0, 2), 2048),
            (MmcCommand::read10(0, 0), 0),
            (
                MmcCommand::read_cd(0, 1, ReadCdRequest::raw(C2Field::Flags)),
                2352,
            ),
            (MmcCommand::read_capacity(), 16),
            (MmcCommand::test_unit_ready(), 8),
            (cdb(&[0x46, 0x03, 0, 0, 0, 0, 0, 0, 8, 0]), 8), // RT reserved
            (MmcCommand::request_sense(18, false), 17),
            // GET PERFORMANCE: exceptions, write performance, another type, a
            // buffer that does not match, zero descriptors.
            (cdb(&[0xac, 0x11, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0]), 24),
            (cdb(&[0xac, 0x14, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0]), 24),
            (cdb(&[0xac, 0x10, 0, 0, 0, 0, 0, 0, 0, 1, 0x03, 0]), 24),
            (MmcCommand::get_performance_read(2), 24),
            (MmcCommand::get_performance_read(0), 8),
            // READ SUB-CHANNEL: format 0, format 4, a track with format 2,
            // reserved bits, a buffer that does not match.
            (MmcCommand::read_subchannel(0, 0, 24), 24),
            (MmcCommand::read_subchannel(4, 0, 24), 24),
            (MmcCommand::read_subchannel(2, 1, 24), 24),
            (cdb(&[0x42, 0x01, 0x40, 1, 0, 0, 0, 0, 16, 0]), 16),
            (cdb(&[0x42, 0, 0x41, 1, 0, 0, 0, 0, 16, 0]), 16),
            (cdb(&[0x42, 0, 0x40, 1, 1, 0, 0, 0, 16, 0]), 16),
            (MmcCommand::read_subchannel(1, 0, 16), 24),
            // READ DISC STRUCTURE: every format but 01h (00h physical, 02h
            // disc key, 03h BCA, FFh list), BD media type, an address, an
            // AGID, another length, a buffer that does not match.
            (cdb(&[0xad, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0]), 4),
            (cdb(&[0xad, 0, 0, 0, 0, 0, 0, 0x02, 0, 8, 0, 0]), 8),
            (cdb(&[0xad, 0, 0, 0, 0, 0, 0, 0x03, 0, 8, 0, 0]), 8),
            (cdb(&[0xad, 0, 0, 0, 0, 0, 0, 0xff, 0, 8, 0, 0]), 8),
            (cdb(&[0xad, 0x01, 0, 0, 0, 0, 0, 0x01, 0, 8, 0, 0]), 8),
            (cdb(&[0xad, 0, 0, 0, 0, 0x10, 0, 0x01, 0, 8, 0, 0]), 8),
            (cdb(&[0xad, 0, 0, 0, 0, 0, 0, 0x01, 0, 8, 0x40, 0]), 8),
            (cdb(&[0xad, 0, 0, 0, 0, 0, 2, 0x01, 0, 8, 0, 0]), 8),
            (cdb(&[0xad, 0, 0, 0, 0, 0, 0, 0x01, 0, 12, 0, 0]), 12),
            (MmcCommand::read_dvd_copyright(0), 12),
        ]
    }

    /// Drive-state commands through the data-in path: refused by the default
    /// policy, whatever their fields.
    fn drive_state_in() -> Vec<(MmcCommand, usize)> {
        vec![
            (MmcCommand::set_cd_speed(706), 0),
            (MmcCommand::set_streaming_performance(), 0),
            (MmcCommand::mode_select10(20), 0),
            (MmcCommand::mode_select10(20), 20),
        ]
    }

    #[test]
    fn dangerous_commands_are_refused_before_io() {
        let mut t = MockTransport::new();
        for (c, len) in dangerous() {
            let mut buf = vec![0u8; len];
            match t.mmc_in(&c, &mut buf) {
                Err(TransportError::Refused { refused, .. }) => {
                    assert_eq!(refused.effect, Effect::Unknown, "{c:?}");
                    assert_eq!(refused.command, UNLISTED_MMC);
                }
                other => panic!("{c:?} was not refused: {other:?}"),
            }
        }
        for (c, len) in bad_fields() {
            let mut buf = vec![0u8; len];
            let r = t.mmc_in(&c, &mut buf);
            assert!(
                matches!(&r, Err(TransportError::BadRequest(_))),
                "{c:?} was not rejected: {r:?}"
            );
        }
        for (c, len) in drive_state_in() {
            let mut buf = vec![0u8; len];
            match t.mmc_in(&c, &mut buf) {
                Err(TransportError::Refused { refused, .. }) => {
                    assert_eq!(refused.effect, Effect::DriveState, "{c:?}");
                    assert_eq!(refused.policy, Policy::ReadOnly);
                }
                other => panic!("{c:?} was not refused: {other:?}"),
            }
        }
        assert_eq!(t.io_count(), 0, "no command may reach the device");
    }

    static WRITE_TABLE: [AllowEntry; 1] = [AllowEntry {
        name: "TEST WRITE (MMC)",
        effect: Effect::Write,
        source: "test only",
        matcher: Matcher::Mmc {
            opcode: 0x00,
            cdb_len: 6,
            shape: MmcShape::TestUnitReady,
        },
    }];

    #[test]
    fn listed_write_entry_is_refused() {
        match check_mmc(&WRITE_TABLE, &MmcCommand::test_unit_ready(), 0) {
            Err(TransportError::Refused { refused, .. }) => {
                assert_eq!(refused.effect, Effect::Write);
            }
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    #[test]
    fn ata_and_nvme_lists_do_not_match_mmc() {
        // The ATA/NVMe table has no MMC entries, so an MMC command checked
        // against it is unlisted.
        let r = check_mmc(crate::allow::ALLOW_LIST, &MmcCommand::inquiry(36), 36);
        assert!(matches!(r, Err(TransportError::Refused { .. })));
    }

    // ------------------------------------------------------ drive state

    use crate::mock::{MmcDevice, MmcReply};

    /// A drive that serves page 01h (current values: TB set, retry count 32,
    /// write retry count 5; changeable: the read retry count only) and accepts
    /// drive-state commands.
    struct Pages {
        current: Vec<u8>,
        changeable: u8,
        got: std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>>,
    }

    impl Pages {
        fn new() -> Pages {
            let mut p = vec![0u8; 12];
            p[0] = 0x81; // PS set: the drive could save it
            p[1] = 0x0a;
            p[2] = 0x20;
            p[3] = 32;
            p[8] = 5;
            Pages {
                current: p,
                changeable: 0xff,
                got: Default::default(),
            }
        }
    }

    impl MmcDevice for Pages {
        fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
            if cdb[0] != 0x5a || cdb[2] & 0x3f != 0x01 {
                return MmcReply::sense(5, 0x24, 0);
            }
            let mut page = self.current.clone();
            if cdb[2] >> 6 == 1 {
                page[2..].fill(0);
                page[3] = self.changeable;
            }
            let mut d = vec![0u8; 8];
            d.extend_from_slice(&page);
            let n = (d.len() - 2) as u16;
            d[0..2].copy_from_slice(&n.to_be_bytes());
            let k = d.len().min(buf.len());
            buf[..k].copy_from_slice(&d[..k]);
            MmcReply::Good { transferred: k }
        }

        fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
            let mut v = cdb.to_vec();
            v.extend_from_slice(data);
            self.got.borrow_mut().push(v);
            if cdb[0] == 0x55 {
                self.current[3] = data[8 + 3];
            }
            MmcReply::Good { transferred: 0 }
        }
    }

    const OPT_IN: Policy = Policy::ReadOnlyWithDriveState;

    #[test]
    fn default_policy_refuses_drive_state_before_io() {
        let mut t = MockTransport::new().with_mmc(Pages::new());
        for (c, d) in [
            (MmcCommand::set_cd_speed(706), Vec::new()),
            (
                MmcCommand::set_streaming_performance(),
                mmc::StreamingRequest::RestoreDefaults.to_bytes().to_vec(),
            ),
        ] {
            match t.mmc_drive_state(Policy::ReadOnly, &c, &d) {
                Err(TransportError::Refused { refused, .. }) => {
                    assert_eq!(refused.effect, Effect::DriveState);
                }
                other => panic!("{c:?}: {other:?}"),
            }
        }
        match t.mmc_set_read_retry_count(Policy::ReadOnly, 1) {
            Err(TransportError::Refused { refused, .. }) => {
                assert_eq!(refused.command, "MODE SELECT (10)");
                assert_eq!(refused.effect, Effect::DriveState);
            }
            other => panic!("{other:?}"),
        }
        // Not even the MODE SENSE for the reference page was sent.
        assert_eq!(t.io_count(), 0);
        // Writes stay unlisted under the opt-in policy too.
        let w = cdb(&[0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
        match t.mmc_drive_state(OPT_IN, &w, &[0; 2048]) {
            Err(TransportError::Refused { refused, .. }) => {
                assert_eq!(refused.effect, Effect::Unknown);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(t.io_count(), 0);
    }

    #[test]
    fn set_cd_speed_fields() {
        let mut t = MockTransport::new().with_mmc(Pages::new());
        t.mmc_drive_state(OPT_IN, &MmcCommand::set_cd_speed(706), &[])
            .unwrap();
        t.mmc_drive_state(OPT_IN, &MmcCommand::set_cd_speed(SPEED_OPTIMAL), &[])
            .unwrap();
        assert_eq!(t.sent(), ["SET CD SPEED", "SET CD SPEED"]);
        let base = MmcCommand::set_cd_speed(706).cdb().to_vec();
        let with = |i: usize, v: u8| {
            let mut c = base.clone();
            c[i] = v;
            cdb(&c)
        };
        for (c, data) in [
            (with(4, 0x02), Vec::new()),  // write speed changed
            (with(5, 0x00), Vec::new()),  // write speed changed
            (with(1, 0x01), Vec::new()),  // rotational control: pure CAV
            (with(1, 0x80), Vec::new()),  // reserved bit
            (with(7, 0x01), Vec::new()),  // reserved byte
            (with(11, 0x04), Vec::new()), // control
            (cdb(&base), vec![0u8; 4]),   // data with a no-data command
        ] {
            let r = t.mmc_drive_state(OPT_IN, &c, &data);
            assert!(
                matches!(r, Err(TransportError::BadRequest(_))),
                "{c:?}: {r:?}"
            );
        }
        assert_eq!(t.io_count(), 2);
    }

    #[test]
    fn set_streaming_descriptor_fields() {
        use crate::mmc::StreamingRequest;
        let mut t = MockTransport::new().with_mmc(Pages::new());
        let c = MmcCommand::set_streaming_performance();
        let good = StreamingRequest::Read {
            start_lba: 0,
            end_lba: 1000,
            kbps: 2770,
        }
        .to_bytes();
        t.mmc_drive_state(OPT_IN, &c, &good).unwrap();
        t.mmc_drive_state(OPT_IN, &c, &StreamingRequest::RestoreDefaults.to_bytes())
            .unwrap();
        let desc = |i: usize, v: u8| {
            let mut d = good;
            d[i] = v;
            d.to_vec()
        };
        let mut cdb_type = c.cdb().to_vec();
        cdb_type[8] = 5; // DBI cache zone descriptor
        let mut cdb_len = c.cdb().to_vec();
        cdb_len[10] = 27;
        let mut cdb_res = c.cdb().to_vec();
        cdb_res[3] = 1;
        let mut rdd_extra = StreamingRequest::RestoreDefaults.to_bytes();
        rdd_extra[15] = 1;
        let mut write_differs = good;
        write_differs[23] ^= 1;
        let mut start_after_end = good;
        start_after_end[4] = 0x7f;
        for (cmd, data) in [
            (cdb(&cdb_type), good.to_vec()),
            (cdb(&cdb_len), good[..27].to_vec()),
            (cdb(&cdb_res), good.to_vec()),
            (c, good[..27].to_vec()),
            (c, vec![]),
            (c, desc(0, 0x02)), // Exact
            (c, desc(0, 0x01)), // MRW
            (c, desc(0, 0x08)), // WRC
            (c, desc(0, 0x20)), // HIE
            (c, desc(0, 0x40)), // reserved
            (c, desc(2, 0x01)), // reserved byte
            (c, rdd_extra.to_vec()),
            (c, write_differs.to_vec()),
            (c, start_after_end.to_vec()),
        ] {
            let r = t.mmc_drive_state(OPT_IN, &cmd, &data);
            assert!(
                matches!(r, Err(TransportError::BadRequest(_))),
                "{cmd:?} {data:02x?}: {r:?}"
            );
        }
        // Zero read time (and write time, so they still match), zero size.
        let mut zero_time = good;
        zero_time[16..20].fill(0);
        zero_time[24..28].fill(0);
        let mut zero_size = good;
        zero_size[12..16].fill(0);
        zero_size[20..24].fill(0);
        for d in [zero_time, zero_size] {
            let r = t.mmc_drive_state(OPT_IN, &c, &d);
            assert!(matches!(r, Err(TransportError::BadRequest(_))), "{r:?}");
        }
        assert_eq!(t.io_count(), 2);
    }

    #[test]
    fn mode_select_changes_only_the_read_retry_count() {
        let dev = Pages::new();
        let got = dev.got.clone();
        let mut t = MockTransport::new().with_mmc(dev);
        let ch = t.mmc_set_read_retry_count(OPT_IN, 3).unwrap();
        assert_eq!((ch.previous, ch.sent), (32, true));
        assert_eq!(ch.before[3], 32);
        assert_eq!(
            t.sent(),
            ["MODE SENSE (10)", "MODE SENSE (10)", "MODE SELECT (10)"]
        );
        let sent = got.borrow()[0].clone();
        // CDB: PF = 1, SP = 0, 20 bytes; header zero; page 01h with PS cleared,
        // TB kept, retry count 3, write retry count kept.
        assert_eq!(sent[..10], [0x55, 0x10, 0, 0, 0, 0, 0, 0, 20, 0]);
        assert_eq!(sent[10..18], [0; 8]);
        assert_eq!(sent[18..], [0x01, 0x0a, 0x20, 3, 0, 0, 0, 0, 5, 0, 0, 0]);
        // Same value again: nothing is sent.
        let ch = t.mmc_set_read_retry_count(OPT_IN, 3).unwrap();
        assert!(!ch.sent);
        assert_eq!(got.borrow().len(), 1);

        // A MODE SELECT cannot be sent through mmc_drive_state at all.
        let (c, d) = ([0x55u8, 0x10, 0, 0, 0, 0, 0, 0, 20, 0], sent[10..].to_vec());
        let r = t.mmc_drive_state(OPT_IN, &cdb(&c), &d);
        assert!(matches!(r, Err(TransportError::BadRequest(_))), "{r:?}");
    }

    #[test]
    fn mode_select_validation_against_the_reference() {
        let mut t = MockTransport::new().with_mmc(Pages::new());
        let r = ErrorRecoveryReference::read(&mut t).unwrap();
        assert_eq!(r.read_retry_count(), 32);
        assert_eq!(r.changeable_mask(), 0xff);
        let (c, d) = r.mode_select(7);
        assert!(check_mmc_out(MMC_ALLOW_LIST, OPT_IN, &c, &d, Some(&r)).is_ok());
        // The same command under the default policy.
        assert!(matches!(
            check_mmc_out(MMC_ALLOW_LIST, Policy::ReadOnly, &c, &d, Some(&r)),
            Err(TransportError::Refused { .. })
        ));
        let refused = |what: &str, cdb_fix: fn(&mut [u8]), data_fix: fn(&mut Vec<u8>)| {
            let mut cc = c.cdb().to_vec();
            let mut dd = d.clone();
            cdb_fix(&mut cc);
            data_fix(&mut dd);
            let cmd = MmcCommand::from_cdb(&cc).unwrap();
            let res = check_mmc_out(MMC_ALLOW_LIST, OPT_IN, &cmd, &dd, Some(&r));
            assert!(
                matches!(res, Err(TransportError::BadRequest(_))),
                "{what}: {res:?}"
            );
        };
        fn keep(_: &mut [u8]) {}
        fn same(_: &mut Vec<u8>) {}
        refused("SP=1", |c| c[1] = 0x11, same);
        refused("PF=0", |c| c[1] = 0x00, same);
        refused("reserved CDB byte", |c| c[4] = 1, same);
        refused("control", |c| c[9] = 4, same);
        refused(
            "length",
            |c| c[8] = 19,
            |d| {
                d.pop();
            },
        );
        refused("longer list", |c| c[8] = 21, |d| d.push(0));
        refused("other page", keep, |d| d[8] = 0x08);
        refused("PS set", keep, |d| d[8] = 0x81);
        refused("page length", keep, |d| d[9] = 0x0b);
        refused("TB cleared", keep, |d| d[10] = 0x00);
        refused("RC set", keep, |d| d[10] = 0x30);
        refused("write retry count", keep, |d| d[16] = 9);
        refused("last byte", keep, |d| d[19] = 1);
        refused("mode data length", keep, |d| d[1] = 18);
        refused("block descriptor length", keep, |d| d[7] = 8);
        refused("medium type", keep, |d| d[2] = 1);
        // Without a reference (a caller-built MODE SELECT): refused.
        assert!(matches!(
            check_mmc_out(MMC_ALLOW_LIST, OPT_IN, &c, &d, None),
            Err(TransportError::BadRequest(_))
        ));
        // Not changeable: refused before the MODE SELECT.
        let mut fixed = Pages::new();
        fixed.changeable = 0x00;
        let mut t = MockTransport::new().with_mmc(fixed);
        let res = t.mmc_set_read_retry_count(OPT_IN, 1);
        assert!(matches!(res, Err(TransportError::BadRequest(_))), "{res:?}");
        assert_eq!(t.sent(), ["MODE SENSE (10)", "MODE SENSE (10)"]);
    }
}
