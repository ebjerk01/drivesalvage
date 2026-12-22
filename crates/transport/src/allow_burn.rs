// SPDX-License-Identifier: GPL-3.0-or-later
//! The MMC write allow-list: every command `burn` can send to record, blank,
//! format or close an optical medium, with its effect and the standard clause
//! it comes from, plus the few read-only queries only a recorder needs.
//!
//! Provenance: MMC-3 (T10/1363-D revision 10g, public draft) clauses 5.3
//! BLANK (Tables 50-52), 5.4 CLOSE TRACK/SESSION (Tables 54-55), 5.5 FORMAT
//! UNIT (format list header and descriptor), 5.24 READ BUFFER CAPACITY, 5.26
//! READ FORMAT CAPACITIES, 5.29 SEND CUE SHEET (Tables 279-293), 5.30 RESERVE
//! TRACK, 5.33 SEND OPC INFORMATION, 5.36 SYNCHRONIZE CACHE, 5.37/5.38 WRITE
//! (10)/(12), 6.3.5 Write Parameters Page (Tables 347-351); MMC-6 (T10/1836-D
//! revision 2g) for the same commands where it extends them: the 3-bit Close
//! Function of CLOSE TRACK/SESSION (DVD+R, BD-R finalization), FORMAT UNIT
//! format types for DVD+RW (26h), BD-RE (30h, 31h) and BD-R (32h), GET
//! PERFORMANCE Type 03h write speed descriptors (6.7), SET CD SPEED Drive
//! Write Speed (6.39) and SET STREAMING write rates (6.41, Table 625); SPC-4
//! for MODE SENSE/SELECT (10). Effects were classified from the standards'
//! descriptions. Original code.
//!
//! # Rules
//!
//! - Every entry here is either [`Effect::Read`] (a data-in query that changes
//!   nothing) or [`Effect::WriteMedium`]. Only [`Policy::WriteMedium`] permits
//!   the latter, and only `burn` chooses that policy, after the operator
//!   confirmed the drive and the medium. Under any other policy every write
//!   entry is refused before any I/O.
//! - The table is separate from [`crate::allow_mmc::MMC_ALLOW_LIST`]: the
//!   read path ([`crate::Transport::mmc_in`]) never consults it, so nothing a
//!   reader sends can match a write entry.
//! - Every field of each CDB and parameter list is validated: reserved bits
//!   zero, control byte zero, lengths equal to the data, and only the values
//!   named below.
//! - MODE SELECT (10) of the Write Parameters Page (05h) is built and checked
//!   by the transport against the drive's own current page and changeable
//!   mask, read in the same call ([`WriteParamsReference`]); only the fields
//!   `burn` needs may differ.
//! - Not listed, therefore refused: WRITE AND VERIFY, WRITE BUFFER (firmware),
//!   REPAIR TRACK, SEND DISC STRUCTURE, SEND KEY / REPORT KEY (no CSS/AACS of
//!   any kind), START STOP UNIT, PREVENT ALLOW MEDIUM REMOVAL, MODE SELECT (6)
//!   and every page other than 05h.

use drivesalvage_core::{Effect, Policy, Refused};

use crate::allow::{AllowEntry, Matcher};
use crate::mmc::{MmcCommand, PageControl, MODE_HEADER10_LEN, PERFORMANCE_DESCRIPTOR_LEN};
use crate::sealed::Checked;
use crate::{Transport, TransportError};

/// The field layout a burn-table entry validates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BurnShape {
    /// READ BUFFER CAPACITY (5Ch), data in.
    ReadBufferCapacity,
    /// READ FORMAT CAPACITIES (23h), data in.
    ReadFormatCapacities,
    /// GET PERFORMANCE (ACh) Type 03h write speed descriptors, data in.
    GetWriteSpeeds,
    /// MODE SENSE (10) of page 05h only, data in.
    ModeSenseWriteParams,
    /// WRITE (10).
    Write10,
    /// WRITE (12).
    Write12,
    /// SEND CUE SHEET with a validated cue sheet.
    SendCueSheet,
    /// SEND OPC INFORMATION with DoOpc = 1 and no data.
    SendOpc,
    /// RESERVE TRACK.
    ReserveTrack,
    /// CLOSE TRACK/SESSION.
    CloseTrackSession,
    /// BLANK.
    Blank,
    /// FORMAT UNIT with one format descriptor.
    FormatUnit,
    /// SYNCHRONIZE CACHE.
    SynchronizeCache,
    /// MODE SELECT (10) of the Write Parameters Page.
    ModeSelectWriteParams,
    /// SET CD SPEED with a write speed.
    SetWriteSpeed,
    /// SET STREAMING with a write rate.
    SetWriteStreaming,
}

impl BurnShape {
    /// Whether the command is sent with data in (a query).
    pub const fn is_query(self) -> bool {
        matches!(
            self,
            BurnShape::ReadBufferCapacity
                | BurnShape::ReadFormatCapacities
                | BurnShape::GetWriteSpeeds
                | BurnShape::ModeSenseWriteParams
        )
    }
}

/// READ BUFFER CAPACITY.
pub const OP_READ_BUFFER_CAPACITY: u8 = 0x5c;
/// READ FORMAT CAPACITIES.
pub const OP_READ_FORMAT_CAPACITIES: u8 = 0x23;
/// GET PERFORMANCE.
pub const OP_GET_PERFORMANCE: u8 = 0xac;
/// MODE SENSE (10).
pub const OP_MODE_SENSE10: u8 = 0x5a;
/// WRITE (10).
pub const OP_WRITE10: u8 = 0x2a;
/// WRITE (12).
pub const OP_WRITE12: u8 = 0xaa;
/// SEND CUE SHEET.
pub const OP_SEND_CUE_SHEET: u8 = 0x5d;
/// SEND OPC INFORMATION.
pub const OP_SEND_OPC: u8 = 0x54;
/// RESERVE TRACK.
pub const OP_RESERVE_TRACK: u8 = 0x53;
/// CLOSE TRACK/SESSION.
pub const OP_CLOSE_TRACK_SESSION: u8 = 0x5b;
/// BLANK.
pub const OP_BLANK: u8 = 0xa1;
/// FORMAT UNIT.
pub const OP_FORMAT_UNIT: u8 = 0x04;
/// SYNCHRONIZE CACHE (10).
pub const OP_SYNCHRONIZE_CACHE: u8 = 0x35;
/// MODE SELECT (10).
pub const OP_MODE_SELECT10: u8 = 0x55;
/// SET STREAMING.
pub const OP_SET_STREAMING: u8 = 0xb6;
/// SET CD SPEED.
pub const OP_SET_CD_SPEED: u8 = 0xbb;

/// Block sizes a WRITE may carry (MMC-3 Table 350 data block types and the
/// cue sheet data forms of Tables 288-292): 2048 (Mode 1, Mode 2 Form 1),
/// 2056, 2324, 2332, 2336, 2352 (raw, CD-DA), 2368, 2448 (with sub-channel)
/// and 96 (lead-in sub-channel only, cue sheet data form 41h).
pub const WRITE_BLOCK_SIZES: [usize; 9] = [96, 2048, 2056, 2324, 2332, 2336, 2352, 2368, 2448];

/// Largest single WRITE the allow-list accepts (16 MiB).
pub const MAX_WRITE: usize = 16 << 20;

/// Largest cue sheet the allow-list accepts (99 tracks with ISRC lines and
/// several indexes fit easily).
pub const MAX_CUE_SHEET: usize = 8 * 1024;

/// FORMAT UNIT format types `burn` may request (MMC-3 5.5.3, MMC-6 6.5):
/// 00h full format, 10h CD-RW/DVD-RW full format, 11h grow session, 13h
/// quick grow last session, 15h quick (DVD-RW), 26h DVD+RW basic format,
/// 30h BD-RE with spare areas, 31h BD-RE without spare areas, 32h BD-R
/// SRM+POW.
pub const FORMAT_TYPES: [u8; 9] = [0x00, 0x10, 0x11, 0x13, 0x15, 0x26, 0x30, 0x31, 0x32];

/// Write Parameters Page bytes `burn` may change (Table 347): 2 (BUFE, LS_V,
/// Test Write, Write Type), 3 (Multi-session, FP, Copy, Track Mode), 4 (Data
/// Block Type), 8 (Session Format), 10-13 (Packet Size), 14-15 (Audio Pause
/// Length), 16-31 (Media Catalog Number), 32-47 (ISRC) and 48-51 (Sub-header).
/// Byte 5 (Link Size), 7 (Initiator Application Code) and vendor bytes stay
/// as the drive reports them.
pub const WRITE_PARAMS_CHANGEABLE: [std::ops::Range<usize>; 4] = [2..5, 8..9, 10..16, 16..52];

const fn q(
    name: &'static str,
    source: &'static str,
    opcode: u8,
    cdb_len: u8,
    shape: BurnShape,
) -> AllowEntry {
    entry(name, Effect::Read, source, opcode, cdb_len, shape)
}

const fn w(
    name: &'static str,
    source: &'static str,
    opcode: u8,
    cdb_len: u8,
    shape: BurnShape,
) -> AllowEntry {
    entry(name, Effect::WriteMedium, source, opcode, cdb_len, shape)
}

const fn entry(
    name: &'static str,
    effect: Effect,
    source: &'static str,
    opcode: u8,
    cdb_len: u8,
    shape: BurnShape,
) -> AllowEntry {
    AllowEntry {
        name,
        effect,
        source,
        matcher: Matcher::Burn {
            opcode,
            cdb_len,
            shape,
        },
    }
}

const BURN_ENTRIES: [AllowEntry; 16] = [
    q(
        "READ BUFFER CAPACITY",
        "MMC-3 5.24 READ BUFFER CAPACITY (5Ch): buffer length and free space; no state change",
        OP_READ_BUFFER_CAPACITY,
        10,
        BurnShape::ReadBufferCapacity,
    ),
    q(
        "READ FORMAT CAPACITIES",
        "MMC-3 5.26 READ FORMAT CAPACITIES (23h): current and formattable capacities",
        OP_READ_FORMAT_CAPACITIES,
        10,
        BurnShape::ReadFormatCapacities,
    ),
    q(
        "GET PERFORMANCE (write speeds)",
        "MMC-6 6.7 GET PERFORMANCE (ACh) Type 03h: write speed descriptors",
        OP_GET_PERFORMANCE,
        12,
        BurnShape::GetWriteSpeeds,
    ),
    q(
        "MODE SENSE (10) page 05h",
        "MMC-3 6.3.5 Write Parameters Page (05h) via MODE SENSE (10) (5Ah), SPC-4",
        OP_MODE_SENSE10,
        10,
        BurnShape::ModeSenseWriteParams,
    ),
    w(
        "WRITE (10)",
        "MMC-3 5.37 WRITE (10) (2Ah): records user data at the LBA (block size from the Write \
         Parameters Page or the cue sheet); DPO=FUA=0",
        OP_WRITE10,
        10,
        BurnShape::Write10,
    ),
    w(
        "WRITE (12)",
        "MMC-3 5.38 WRITE (12) (AAh): as WRITE (10); Streaming allowed (MMC-6)",
        OP_WRITE12,
        12,
        BurnShape::Write12,
    ),
    w(
        "SEND CUE SHEET",
        "MMC-3 5.29 SEND CUE SHEET (5Dh): the session-at-once layout (Tables 280-293)",
        OP_SEND_CUE_SHEET,
        10,
        BurnShape::SendCueSheet,
    ),
    w(
        "SEND OPC INFORMATION",
        "MMC-3 5.33 SEND OPC INFORMATION (54h), DoOpc=1: optimum power calibration in the \
         medium's test area",
        OP_SEND_OPC,
        10,
        BurnShape::SendOpc,
    ),
    w(
        "RESERVE TRACK",
        "MMC-3 5.30 RESERVE TRACK (53h): reserves a track of the given size (PMA/RMA entry)",
        OP_RESERVE_TRACK,
        10,
        BurnShape::ReserveTrack,
    ),
    w(
        "CLOSE TRACK/SESSION",
        "MMC-3 5.4 CLOSE TRACK/SESSION (5Bh) (Table 55); MMC-6 Close Function 001b-110b \
         (track, session, DVD+R/BD-R finalization)",
        OP_CLOSE_TRACK_SESSION,
        10,
        BurnShape::CloseTrackSession,
    ),
    w(
        "BLANK",
        "MMC-3 5.3 BLANK (A1h), Blanking Types 000b-110b (Tables 51-52): erases CD-RW/DVD-RW",
        OP_BLANK,
        12,
        BurnShape::Blank,
    ),
    w(
        "FORMAT UNIT",
        "MMC-3 5.5 FORMAT UNIT (04h), FmtData=1, Format Code 001b, one format descriptor; \
         format types per MMC-6 (DVD±RW, DVD-RAM, BD-RE, BD-R SRM+POW)",
        OP_FORMAT_UNIT,
        6,
        BurnShape::FormatUnit,
    ),
    w(
        "SYNCHRONIZE CACHE",
        "MMC-3 5.36 SYNCHRONIZE CACHE (35h): writes the drive's buffer to the medium",
        OP_SYNCHRONIZE_CACHE,
        10,
        BurnShape::SynchronizeCache,
    ),
    w(
        "MODE SELECT (10) page 05h",
        "MMC-3 6.3.5 Write Parameters Page (05h) via MODE SELECT (10) (55h), PF=1, SP=0: the \
         drive's current page with the write fields changed",
        OP_MODE_SELECT10,
        10,
        BurnShape::ModeSelectWriteParams,
    ),
    w(
        "SET CD SPEED (write)",
        "MMC-6 6.39 SET CD SPEED (BBh): Drive Write Speed for the burn (6.39.2.4)",
        OP_SET_CD_SPEED,
        12,
        BurnShape::SetWriteSpeed,
    ),
    w(
        "SET STREAMING (write)",
        "MMC-6 6.41 SET STREAMING (B6h), Type 0, one Performance Descriptor (Table 625) with \
         a write rate",
        OP_SET_STREAMING,
        12,
        BurnShape::SetWriteStreaming,
    ),
];

/// Compile-time proof that every burn entry cites its source, that queries
/// are reads and that everything else is a medium write.
const fn effects_match_shapes(entries: &[AllowEntry]) -> bool {
    let mut i = 0;
    while i < entries.len() {
        let e = &entries[i];
        let Matcher::Burn { shape, .. } = e.matcher else {
            return false;
        };
        let ok = match e.effect {
            Effect::Read => shape.is_query(),
            Effect::WriteMedium => !shape.is_query(),
            _ => false,
        };
        if !ok || e.source.is_empty() {
            return false;
        }
        i += 1;
    }
    true
}
const _: () = assert!(effects_match_shapes(&BURN_ENTRIES));

/// The static burn allow-list.
pub static BURN_ALLOW_LIST: &[AllowEntry] = &BURN_ENTRIES;

const UNLISTED: &str = "unlisted MMC write command";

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

impl AllowEntry {
    fn matches_burn(&self, c: &MmcCommand) -> bool {
        match self.matcher {
            Matcher::Burn {
                opcode, cdb_len, ..
            } => c.opcode() == opcode && c.cdb().len() == usize::from(cdb_len),
            _ => false,
        }
    }
}

fn lookup(cmd: &MmcCommand, query: bool) -> Option<&'static AllowEntry> {
    BURN_ALLOW_LIST
        .iter()
        .find(|e| e.matches_burn(cmd) && (e.effect == Effect::Read) == query)
}

/// Validates a query CDB against `buf_len`.
fn check_query(shape: BurnShape, c: &[u8], buf_len: usize) -> Result<(), String> {
    let alloc_eq = |alloc: usize| -> Result<(), String> {
        if alloc == 0 || alloc != buf_len {
            Err(format!(
                "allocation length {alloc} must be nonzero and equal the {buf_len}-byte buffer"
            ))
        } else {
            Ok(())
        }
    };
    if c[c.len() - 1] != 0 {
        return Err("control byte must be zero".into());
    }
    match shape {
        BurnShape::ReadBufferCapacity => {
            if c[1] & !0x01 != 0 || !zero(c, &[2, 3, 4, 5, 6]) {
                return Err("only Block may be set; reserved bytes zero".into());
            }
            alloc_eq(be16(c, 7))
        }
        BurnShape::ReadFormatCapacities => {
            if !zero(c, &[1, 2, 3, 4, 5, 6]) {
                return Err("reserved bytes must be zero".into());
            }
            alloc_eq(be16(c, 7))
        }
        BurnShape::GetWriteSpeeds => {
            if !zero(c, &[1, 2, 3, 4, 5, 6, 7]) || c[10] != 0x03 {
                return Err("only Type 03h (write speeds) from LBA 0".into());
            }
            let max = be16(c, 8);
            if !(1..=64).contains(&max) || buf_len != 8 + 16 * max {
                return Err(format!(
                    "{max} descriptors (1 to 64) do not match the {buf_len}-byte buffer"
                ));
            }
            Ok(())
        }
        BurnShape::ModeSenseWriteParams => {
            if c[1] & !0x08 != 0 || c[2] & 0x3f != 0x05 || c[2] >> 6 == 3 || !zero(c, &[3, 4, 5, 6])
            {
                return Err("only page 05h, current/changeable/default values".into());
            }
            alloc_eq(be16(c, 7))
        }
        _ => Err("not a query".into()),
    }
}

/// Validates a cue sheet (MMC-3 5.29): 8-byte entries; the lead-in entry
/// first (ADR 1, TNO 00h, INDEX 00h, DATA FORM 01h, 14h or 41h); program
/// entries with ADR 1 (TNO 01h-63h, INDEX 00h-63h, a listed DATA FORM), 2
/// (catalog) or 3 (ISRC); the lead-out last (TNO AAh, INDEX 01h, DATA FORM
/// 01h); times as binary MSF (seconds < 60, frames < 75) that never go
/// backwards.
pub fn check_cue_sheet(cue: &[u8]) -> Result<(), String> {
    if cue.len() < 24 || !cue.len().is_multiple_of(8) || cue.len() > MAX_CUE_SHEET {
        return Err(format!(
            "a cue sheet is 3 or more 8-byte entries (at most {MAX_CUE_SHEET} bytes), not {} \
             bytes",
            cue.len()
        ));
    }
    let entries: Vec<&[u8]> = cue.chunks(8).collect();
    // A Media Catalog Number comes first, as two ADR 2 entries (MMC-3
    // 5.29.2.18, Table 293).
    let k = entries.iter().take_while(|e| e[0] == 0x02).count();
    if k != 0 && k != 2 {
        return Err(format!("{k} catalog (ADR 2) entries at the start: 0 or 2"));
    }
    if entries.len() < k + 3 {
        return Err("a cue sheet needs a lead-in, a track and a lead-out entry".into());
    }
    let lead_in = entries[k];
    if lead_in[0] & 0x0f != 1 || lead_in[1] != 0 || lead_in[2] != 0 {
        return Err("the first entry must be the lead-in (ADR 1, TNO 00h, INDEX 00h)".into());
    }
    if !matches!(lead_in[3], 0x01 | 0x14 | 0x41) {
        return Err(format!(
            "lead-in DATA FORM {:02x}h: only 01h, 14h or 41h (CD-TEXT)",
            lead_in[3]
        ));
    }
    let n = entries.len();
    let last = entries[n - 1];
    if last[0] & 0x0f != 1 || last[1] != 0xaa || last[2] != 1 || last[3] != 0x01 {
        return Err(
            "the last entry must be the lead-out (TNO AAh, INDEX 01h, DATA FORM 01h)".into(),
        );
    }
    let mut prev = 0i64;
    for (i, e) in entries.iter().enumerate().skip(k + 1) {
        let adr = e[0] & 0x0f;
        let ctl = e[0] >> 4;
        if ctl & 0b1100 == 0b1100 {
            return Err(format!("entry {i}: CTL {ctl:x}h is not a CD control field"));
        }
        match adr {
            1 => {}
            2 | 3 if i + 1 < n => continue,
            _ => return Err(format!("entry {i}: ADR {adr} (only 1, 2, 3)")),
        }
        if i + 1 < n && !((1..=99).contains(&e[1]) && e[2] <= 99) {
            return Err(format!(
                "entry {i}: TNO {:02x}h / INDEX {:02x}h",
                e[1], e[2]
            ));
        }
        let main = e[3] & 0x3f;
        if !matches!(
            main,
            0x00 | 0x01 | 0x10..=0x14 | 0x20..=0x24 | 0x30..=0x34
        ) || e[3] >> 6 == 0b10
        {
            return Err(format!("entry {i}: DATA FORM {:02x}h is not listed", e[3]));
        }
        if e[4] & 0x7f != 0 {
            return Err(format!("entry {i}: SCMS reserved bits set"));
        }
        if e[5] > 99 || e[6] > 59 || e[7] > 74 {
            return Err(format!(
                "entry {i}: time {:02}:{:02}:{:02} out of range",
                e[5], e[6], e[7]
            ));
        }
        let t = (i64::from(e[5]) * 60 + i64::from(e[6])) * 75 + i64::from(e[7]);
        if t < prev {
            return Err(format!("entry {i}: times must not go backwards"));
        }
        prev = t;
    }
    Ok(())
}

/// Validates a medium-write CDB and its data.
fn check_write(shape: BurnShape, c: &[u8], data: &[u8]) -> Result<(), String> {
    if c[c.len() - 1] != 0 {
        return Err("control byte must be zero".into());
    }
    let no_data = || -> Result<(), String> {
        if data.is_empty() {
            Ok(())
        } else {
            Err("the command takes no data".into())
        }
    };
    let blocks_ok = |blocks: usize| -> Result<(), String> {
        if blocks == 0
            || data.is_empty()
            || data.len() > MAX_WRITE
            || !data.len().is_multiple_of(blocks)
        {
            return Err(format!(
                "{blocks} blocks and {} bytes of data (nonzero, at most {MAX_WRITE})",
                data.len()
            ));
        }
        let per = data.len() / blocks;
        if !WRITE_BLOCK_SIZES.contains(&per) {
            return Err(format!("{per}-byte blocks are not a listed block size"));
        }
        Ok(())
    };
    match shape {
        BurnShape::Write10 => {
            if c[1] != 0 || c[6] != 0 {
                return Err("DPO, FUA and the group number must be zero".into());
            }
            blocks_ok(be16(c, 7))
        }
        BurnShape::Write12 => {
            if c[1] != 0 || c[10] & 0x7f != 0 {
                return Err("DPO, FUA and reserved bits must be zero (Streaming allowed)".into());
            }
            blocks_ok(be32(c, 6))
        }
        BurnShape::SendCueSheet => {
            if !zero(c, &[1, 2, 3, 4, 5]) {
                return Err("reserved bytes 1-5 must be zero".into());
            }
            if be24(c, 6) != data.len() {
                return Err(format!(
                    "Cue Sheet Size {} and {} bytes of data differ",
                    be24(c, 6),
                    data.len()
                ));
            }
            check_cue_sheet(data)
        }
        BurnShape::SendOpc => {
            if c[1] != 0x01 || !zero(c, &[2, 3, 4, 5, 6, 7, 8]) {
                return Err("only DoOpc = 1 with no parameter list".into());
            }
            no_data()
        }
        BurnShape::ReserveTrack => {
            if c[1] & !0x01 != 0 || !zero(c, &[2, 3, 4]) {
                return Err("only ARSV may be set; reserved bytes zero".into());
            }
            if c[1] & 0x01 == 0 && be32(c, 5) == 0 {
                return Err("Reservation Size 0".into());
            }
            no_data()
        }
        BurnShape::CloseTrackSession => {
            if c[1] & !0x01 != 0 || c[2] & !0x07 != 0 || !zero(c, &[3, 6, 7, 8]) {
                return Err("only Immed and the Close Function may be set".into());
            }
            if !matches!(c[2], 0x01 | 0x02 | 0x03 | 0x05 | 0x06) {
                return Err(format!(
                    "Close Function {:03b}b is not listed (001b, 010b, 011b, 101b, 110b)",
                    c[2]
                ));
            }
            no_data()
        }
        BurnShape::Blank => {
            if c[1] & !0x17 != 0 || c[1] & 0x07 > 6 || !zero(c, &[6, 7, 8, 9, 10]) {
                return Err("only Immed and Blanking Type 000b-110b".into());
            }
            no_data()
        }
        BurnShape::FormatUnit => {
            if c[1] & !0x08 != 0x11 || !zero(c, &[2, 3, 4]) {
                return Err("FmtData = 1 and Format Code 001b (CmpList allowed) only".into());
            }
            if data.len() != 12 {
                return Err("one 4-byte header and one 8-byte format descriptor".into());
            }
            if data[0] != 0 || data[1] & !0x82 != 0 || be16(data, 2) != 8 {
                return Err("format list header: only FOV and Immed; descriptor length 8".into());
            }
            let ty = data[8] >> 2;
            if !FORMAT_TYPES.contains(&ty) {
                return Err(format!("format type {ty:02x}h is not listed"));
            }
            Ok(())
        }
        BurnShape::SynchronizeCache => {
            if c[1] & !0x02 != 0 || !zero(c, &[2, 3, 4, 5, 6, 7, 8]) {
                return Err("only Immed may be set (whole cache)".into());
            }
            no_data()
        }
        BurnShape::SetWriteSpeed => {
            if c[1] & !0x01 != 0 || !zero(c, &[6, 7, 8, 9, 10]) {
                return Err("Rotational Control 00b/01b; reserved bytes zero".into());
            }
            no_data()
        }
        BurnShape::SetWriteStreaming => {
            if !zero(c, &[1, 2, 3, 4, 5, 6, 7, 8])
                || be16(c, 9) != PERFORMANCE_DESCRIPTOR_LEN
                || data.len() != PERFORMANCE_DESCRIPTOR_LEN
            {
                return Err("Type 0 with one 28-byte Performance Descriptor".into());
            }
            if !zero(data, &[1, 2, 3]) {
                return Err("descriptor bytes 1-3 are reserved".into());
            }
            match data[0] {
                0x04 if data[4..].iter().all(|&b| b == 0) => Ok(()),
                0x00 | 0x02 => {
                    if be32(data, 4) > be32(data, 8) {
                        return Err("Start LBA after End LBA".into());
                    }
                    if be32(data, 20) == 0 || be32(data, 24) == 0 {
                        return Err("Write Size and Write Time must be nonzero".into());
                    }
                    Ok(())
                }
                b => Err(format!(
                    "descriptor byte 0 {b:02x}h: only RDD alone, or Exact"
                )),
            }
        }
        BurnShape::ModeSelectWriteParams => Err(
            "MODE SELECT (10) page 05h is only sent by mmc_set_write_parameters, against the \
             drive's current page"
                .into(),
        ),
        _ => Err("not a medium write".into()),
    }
}

/// Looks up a recorder query, applies the default (read-only) policy and
/// validates it.
pub(crate) fn check_query_cmd(cmd: &MmcCommand, buf_len: usize) -> Result<Checked, TransportError> {
    let Some(entry) = lookup(cmd, true) else {
        policy(
            Policy::default(),
            UNLISTED,
            Effect::Unknown,
            format!("{cmd:?}"),
        )?;
        return Err(TransportError::BadRequest(format!(
            "not allow-listed: {cmd:?}"
        )));
    };
    policy(
        Policy::default(),
        entry.name,
        entry.effect,
        entry.source.into(),
    )?;
    let Matcher::Burn { shape, .. } = entry.matcher else {
        return Err(TransportError::BadRequest("matcher kind mismatch".into()));
    };
    check_query(shape, cmd.cdb(), buf_len)
        .map_err(|e| TransportError::BadRequest(format!("{}: {e} ({cmd:?})", entry.name)))?;
    Ok(Checked { entry })
}

/// Looks up a medium write, applies `p` before anything else, then validates
/// the CDB and the data. A MODE SELECT (10) is validated against
/// `reference`, which only [`WriteParamsReference::read`] creates.
pub(crate) fn check_write_cmd(
    p: Policy,
    cmd: &MmcCommand,
    data: &[u8],
    reference: Option<&WriteParamsReference>,
) -> Result<Checked, TransportError> {
    let Some(entry) = lookup(cmd, false) else {
        policy(p, UNLISTED, Effect::Unknown, format!("{cmd:?}"))?;
        return Err(TransportError::BadRequest(format!(
            "not allow-listed: {cmd:?}"
        )));
    };
    policy(p, entry.name, entry.effect, entry.source.into())?;
    let Matcher::Burn { shape, .. } = entry.matcher else {
        return Err(TransportError::BadRequest("matcher kind mismatch".into()));
    };
    let r = match (shape, reference) {
        (BurnShape::ModeSelectWriteParams, Some(r)) => r.check(cmd.cdb(), data),
        _ => check_write(shape, cmd.cdb(), data),
    };
    r.map_err(|e| TransportError::BadRequest(format!("{}: {e} ({cmd:?})", entry.name)))?;
    Ok(Checked { entry })
}

/// Applies `p` to the write entry for `opcode` before any I/O.
pub(crate) fn check_write_policy(p: Policy, opcode: u8) -> Result<(), TransportError> {
    match BURN_ALLOW_LIST.iter().find(|e| {
        e.effect != Effect::Read
            && matches!(e.matcher, Matcher::Burn { opcode: o, .. } if o == opcode)
    }) {
        Some(e) => policy(p, e.name, e.effect, e.source.into()),
        None => policy(
            p,
            UNLISTED,
            Effect::Unknown,
            format!("opcode {opcode:02x}h"),
        ),
    }
}

// ------------------------------------------------------------ CDB builders

fn cdb(b: &[u8]) -> MmcCommand {
    MmcCommand::from_cdb(b).expect("builders use valid CDB lengths")
}

/// READ BUFFER CAPACITY, byte form, 12 bytes.
pub fn read_buffer_capacity() -> MmcCommand {
    cdb(&[OP_READ_BUFFER_CAPACITY, 0, 0, 0, 0, 0, 0, 0, 12, 0])
}

/// READ FORMAT CAPACITIES with `alloc` bytes.
pub fn read_format_capacities(alloc: u16) -> MmcCommand {
    let a = alloc.to_be_bytes();
    cdb(&[OP_READ_FORMAT_CAPACITIES, 0, 0, 0, 0, 0, 0, a[0], a[1], 0])
}

/// GET PERFORMANCE Type 03h, up to `max` write speed descriptors (the reply is
/// 8 + 16 x `max` bytes).
pub fn get_write_speeds(max: u16) -> MmcCommand {
    let m = max.to_be_bytes();
    cdb(&[OP_GET_PERFORMANCE, 0, 0, 0, 0, 0, 0, 0, m[0], m[1], 0x03, 0])
}

/// MODE SENSE (10) of the Write Parameters Page, DBD = 1.
pub fn mode_sense_write_params(pc: PageControl, alloc: u16) -> MmcCommand {
    let a = alloc.to_be_bytes();
    cdb(&[
        OP_MODE_SENSE10,
        0x08,
        ((pc as u8) << 6) | 0x05,
        0,
        0,
        0,
        0,
        a[0],
        a[1],
        0,
    ])
}

/// WRITE (10) of `blocks` blocks at `lba` (two's complement before LBA 0).
pub fn write10(lba: i32, blocks: u16) -> MmcCommand {
    let l = lba.to_be_bytes();
    let n = blocks.to_be_bytes();
    cdb(&[OP_WRITE10, 0, l[0], l[1], l[2], l[3], 0, n[0], n[1], 0])
}

/// WRITE (12) of `blocks` blocks at `lba`, optionally with the Streaming bit.
pub fn write12(lba: i32, blocks: u32, streaming: bool) -> MmcCommand {
    let l = lba.to_be_bytes();
    let n = blocks.to_be_bytes();
    cdb(&[
        OP_WRITE12,
        0,
        l[0],
        l[1],
        l[2],
        l[3],
        n[0],
        n[1],
        n[2],
        n[3],
        if streaming { 0x80 } else { 0 },
        0,
    ])
}

/// SEND CUE SHEET of `len` bytes.
pub fn send_cue_sheet(len: u32) -> MmcCommand {
    let l = len.to_be_bytes();
    cdb(&[OP_SEND_CUE_SHEET, 0, 0, 0, 0, 0, l[1], l[2], l[3], 0])
}

/// SEND OPC INFORMATION with DoOpc = 1.
pub fn send_opc() -> MmcCommand {
    cdb(&[OP_SEND_OPC, 1, 0, 0, 0, 0, 0, 0, 0, 0])
}

/// RESERVE TRACK of `blocks` blocks.
pub fn reserve_track(blocks: u32) -> MmcCommand {
    let b = blocks.to_be_bytes();
    cdb(&[OP_RESERVE_TRACK, 0, 0, 0, 0, b[0], b[1], b[2], b[3], 0])
}

/// Close Function: close a track.
pub const CLOSE_TRACK: u8 = 0x01;
/// Close Function: close the session (CD, DVD-R: the Multi-session field of
/// page 05h decides whether the disc is finalized; DVD+R, BD-R: the session
/// stays appendable).
pub const CLOSE_SESSION: u8 = 0x02;
/// Close Function: finalize a DVD+R / DVD+R DL disc.
pub const FINALIZE_DVD_PLUS_R: u8 = 0x05;
/// Close Function: finalize a BD-R disc.
pub const FINALIZE_BD_R: u8 = 0x06;

/// CLOSE TRACK/SESSION with Close Function `function` for `track`.
pub fn close_track_session(immed: bool, function: u8, track: u16) -> MmcCommand {
    let t = track.to_be_bytes();
    cdb(&[
        OP_CLOSE_TRACK_SESSION,
        u8::from(immed),
        function,
        0,
        t[0],
        t[1],
        0,
        0,
        0,
        0,
    ])
}

/// Blanking Type: the whole disc.
pub const BLANK_FULL: u8 = 0;
/// Blanking Type: minimally (PMA, TOC, first track pregap).
pub const BLANK_MINIMAL: u8 = 1;

/// BLANK with Blanking Type `ty`.
pub fn blank(immed: bool, ty: u8, start: u32) -> MmcCommand {
    let s = start.to_be_bytes();
    cdb(&[
        OP_BLANK,
        (u8::from(immed) << 4) | (ty & 7),
        s[0],
        s[1],
        s[2],
        s[3],
        0,
        0,
        0,
        0,
        0,
        0,
    ])
}

/// FORMAT UNIT, FmtData = 1, Format Code 001b, with a 12-byte parameter list
/// ([`format_list`]).
pub fn format_unit() -> MmcCommand {
    cdb(&[OP_FORMAT_UNIT, 0x11, 0, 0, 0, 0])
}

/// The FORMAT UNIT parameter list: the header (Immed) and one descriptor.
pub fn format_list(immed: bool, blocks: u32, format_type: u8, param: u32) -> [u8; 12] {
    let mut d = [0u8; 12];
    d[1] = if immed { 0x02 } else { 0 };
    d[3] = 8;
    d[4..8].copy_from_slice(&blocks.to_be_bytes());
    d[8] = format_type << 2;
    d[9..12].copy_from_slice(&param.to_be_bytes()[1..]);
    d
}

/// SYNCHRONIZE CACHE of the whole cache.
pub fn synchronize_cache(immed: bool) -> MmcCommand {
    cdb(&[
        OP_SYNCHRONIZE_CACHE,
        if immed { 0x02 } else { 0 },
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ])
}

/// SET CD SPEED with a read and a write speed in kB/s (FFFFh: optimal).
pub fn set_write_speed(read_kbps: u16, write_kbps: u16) -> MmcCommand {
    let r = read_kbps.to_be_bytes();
    let w = write_kbps.to_be_bytes();
    cdb(&[OP_SET_CD_SPEED, 0, r[0], r[1], w[0], w[1], 0, 0, 0, 0, 0, 0])
}

/// SET STREAMING, Type 0, one Performance Descriptor.
pub fn set_write_streaming() -> MmcCommand {
    cdb(&[OP_SET_STREAMING, 0, 0, 0, 0, 0, 0, 0, 0, 0, 28, 0])
}

/// A write-rate Performance Descriptor: `kbps` kilobytes per second from
/// `start` to `end`, the read rate the same.
pub fn write_streaming_descriptor(start: u32, end: u32, kbps: u32) -> [u8; 28] {
    let mut d = [0u8; 28];
    d[4..8].copy_from_slice(&start.to_be_bytes());
    d[8..12].copy_from_slice(&end.to_be_bytes());
    for at in [12, 20] {
        d[at..at + 4].copy_from_slice(&kbps.to_be_bytes());
        d[at + 4..at + 8].copy_from_slice(&1000u32.to_be_bytes());
    }
    d
}

// ------------------------------------------------- write parameters page

/// The write fields `burn` sets in the Write Parameters Page (MMC-3 Table
/// 347). Everything else stays as the drive reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteParams {
    /// Buffer under-run free recording (BUFE).
    pub bufe: bool,
    /// Test Write: the laser stays at read power (simulation).
    pub test_write: bool,
    /// Write Type: 0 packet/incremental, 1 TAO, 2 SAO/DAO, 3 raw.
    pub write_type: u8,
    /// Multi-session: 00b finalize, 01b no next session (B0 FF:FF:FF), 11b
    /// next session allowed.
    pub multi_session: u8,
    /// FP (fixed packets).
    pub fixed_packet: bool,
    /// Track Mode (the Q control nibble): 4 data uninterrupted, 5 data
    /// incremental, 0 audio.
    pub track_mode: u8,
    /// Data Block Type (Table 350).
    pub data_block_type: u8,
    /// Session Format (00h CD-DA/CD-ROM, 10h CD-I, 20h CD-ROM XA).
    pub session_format: u8,
    /// Packet Size (with FP).
    pub packet_size: u32,
    /// Audio Pause Length in blocks.
    pub audio_pause: u16,
    /// Media Catalog Number (13 ASCII digits), if any.
    pub mcn: Option<[u8; 13]>,
}

impl Default for WriteParams {
    fn default() -> WriteParams {
        WriteParams {
            bufe: true,
            test_write: false,
            write_type: 1,
            multi_session: 0,
            fixed_packet: false,
            track_mode: 4,
            data_block_type: 8,
            session_format: 0,
            packet_size: 0,
            audio_pause: 150,
            mcn: None,
        }
    }
}

const PAGE_05_ALLOC: u16 = (MODE_HEADER10_LEN + 2 + 255) as u16;

/// The drive's current Write Parameters Page and its changeable mask, read
/// by the transport itself in the call that sends the MODE SELECT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteParamsReference {
    page: Vec<u8>,
    mask: Vec<u8>,
}

fn read_page_05<T: Transport + ?Sized>(
    dev: &mut T,
    pc: PageControl,
) -> Result<Vec<u8>, TransportError> {
    let mut buf = vec![0u8; usize::from(PAGE_05_ALLOC)];
    let out = dev.mmc_burn_query(&mode_sense_write_params(pc, PAGE_05_ALLOC), &mut buf)?;
    buf.truncate(out.transferred);
    let unusable = |why: String| {
        TransportError::BadRequest(format!("MODE SELECT (10) not sent: page 05h {why}"))
    };
    let pages = drivesalvage_core::mmc::parse_mode_sense10(&buf)
        .map_err(|e| unusable(format!("could not be parsed: {e}")))?;
    let p = pages
        .into_iter()
        .find(|p| p.code == 0x05)
        .ok_or_else(|| unusable("was not returned".into()))?;
    if p.bytes.len() < 52 || p.bytes.len() != 2 + usize::from(p.bytes[1]) {
        return Err(unusable(format!(
            "is truncated or too short ({} bytes, at least 52)",
            p.bytes.len()
        )));
    }
    Ok(p.bytes)
}

impl WriteParamsReference {
    /// Reads the current page 05h and its changeable values (two allow-listed
    /// MODE SENSE (10) queries).
    pub fn read<T: Transport + ?Sized>(
        dev: &mut T,
    ) -> Result<WriteParamsReference, TransportError> {
        let page = read_page_05(dev, PageControl::Current)?;
        let mask = read_page_05(dev, PageControl::Changeable)?;
        if mask.len() != page.len() {
            return Err(TransportError::BadRequest(format!(
                "MODE SELECT (10) not sent: the changeable page 05h has {} bytes, the current {}",
                mask.len(),
                page.len()
            )));
        }
        Ok(WriteParamsReference { page, mask })
    }

    /// The current page as the drive reported it.
    pub fn page(&self) -> &[u8] {
        &self.page
    }

    /// Whether the drive lets the host change all of `bits` in byte `byte`
    /// of the page (its changeable mask).
    pub fn changeable(&self, byte: usize, bits: u8) -> bool {
        self.mask.get(byte).is_some_and(|m| m & bits == bits)
    }

    /// The page with `p` applied (PS cleared; LS_V, Copy, Link Size, the
    /// Initiator Application Code, ISRC and vendor bytes kept).
    pub fn with(&self, p: &WriteParams) -> Vec<u8> {
        let mut g = self.page.clone();
        g[0] &= 0x3f;
        g[2] = (g[2] & 0x20)
            | (u8::from(p.bufe) << 6)
            | (u8::from(p.test_write) << 4)
            | (p.write_type & 0x0f);
        g[3] = ((p.multi_session & 3) << 6)
            | (u8::from(p.fixed_packet) << 5)
            | (g[3] & 0x10)
            | (p.track_mode & 0x0f);
        g[4] = p.data_block_type & 0x0f;
        g[8] = p.session_format;
        g[10..14].copy_from_slice(&p.packet_size.to_be_bytes());
        g[14..16].copy_from_slice(&p.audio_pause.to_be_bytes());
        if let Some(mcn) = p.mcn {
            g[16] = 0x80; // MCVAL
            g[17..30].copy_from_slice(&mcn);
            g[30] = 0;
            g[31] = 0;
        }
        g
    }

    /// The MODE SELECT (10) and its parameter list for `p`.
    pub fn mode_select(&self, p: &WriteParams) -> (MmcCommand, Vec<u8>) {
        let mut data = vec![0u8; MODE_HEADER10_LEN];
        data.extend_from_slice(&self.with(p));
        let len = u16::try_from(data.len()).unwrap_or(u16::MAX).to_be_bytes();
        (
            cdb(&[OP_MODE_SELECT10, 0x10, 0, 0, 0, 0, 0, len[0], len[1], 0]),
            data,
        )
    }

    /// Validates a MODE SELECT (10) against this page: PF = 1, SP = 0, a
    /// zero header, page 05h with PS = 0 and the drive's page length, and
    /// changes only in the listed fields and within the changeable mask.
    fn check(&self, c: &[u8], data: &[u8]) -> Result<(), String> {
        if c[1] != 0x10 || !zero(c, &[2, 3, 4, 5, 6]) || c[9] != 0 {
            return Err("PF = 1, SP = 0, reserved bytes and control zero".into());
        }
        let want = MODE_HEADER10_LEN + self.page.len();
        if be16(c, 7) != data.len() || data.len() != want {
            return Err(format!(
                "Parameter List Length {} and {} bytes of data: both must be {want}",
                be16(c, 7),
                data.len()
            ));
        }
        if data[..MODE_HEADER10_LEN].iter().any(|&b| b != 0) {
            return Err("the mode parameter header must be zero".into());
        }
        let page = &data[MODE_HEADER10_LEN..];
        if page[0] != 0x05 || page[1] != self.page[1] {
            return Err("only page 05h with PS = 0 and the drive's page length".into());
        }
        for i in 2..page.len() {
            let changed = page[i] ^ self.page[i];
            if changed == 0 {
                continue;
            }
            if !WRITE_PARAMS_CHANGEABLE.iter().any(|r| r.contains(&i)) {
                return Err(format!("byte {i} of page 05h may not change"));
            }
            if changed & !self.mask[i] != 0 {
                return Err(format!(
                    "byte {i} of page 05h: bits {:02x}h are not changeable on this drive",
                    changed & !self.mask[i]
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
