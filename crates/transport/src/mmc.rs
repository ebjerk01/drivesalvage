// SPDX-License-Identifier: GPL-3.0-or-later
//! MMC commands for optical drives (CD, DVD, BD), sent as plain SCSI CDBs through
//! SG_IO, and SPC sense data decoding.
//!
//! Provenance: written from public standards only:
//! - SCSI Multi-Media Commands - 6 (MMC-6), T10/1836-D revision 2g (public draft,
//!   11 December 2009), clause 6 command descriptions: GET CONFIGURATION 6.5,
//!   GET EVENT STATUS NOTIFICATION 6.6, INQUIRY 6.8, MODE SENSE (10) 6.12,
//!   READ (10) 6.14, READ (12) 6.15, READ CAPACITY 6.18, READ CD 6.19,
//!   READ DISC INFORMATION 6.21, READ TOC/PMA/ATIP 6.25, READ TRACK INFORMATION
//!   6.26, REQUEST SENSE 6.30, TEST UNIT READY 6.44; for the opt-in drive
//!   state: GET PERFORMANCE 6.7 (Tables 290-295), MODE SELECT (10) 6.11 with
//!   the mode parameter list of 7.2 and page 01h of 7.3, SET CD SPEED 6.39
//!   (Table 617) and SET STREAMING 6.41 (Table 625 Performance Descriptor);
//! - MMC-3 revision 10g (public draft) Table 151 for the READ CD sub-channel
//!   selection value 001b (raw P-W), which MMC-6 Table 356 no longer lists but
//!   still describes in 6.19.3.2.2;
//! - SPC-4 (T10/1731-D) sense data: fixed format (response codes 70h/71h) and
//!   descriptor format (72h/73h) with the information (00h), sense-key-specific
//!   (02h), stream commands (04h) and block commands (05h) descriptors; additional
//!   sense codes from SPC-4 Annex D and MMC-6 Annex F;
//! - the Linux UAPI header `scsi/sg.h` for SG_IO status fields.
//!
//! No code from other optical tools was consulted or copied.
//!
//! Every command built here can only be sent through
//! [`Transport::mmc_in`](crate::Transport::mmc_in) (reads) or, for the drive
//! state commands under [`Policy::ReadOnlyWithDriveState`](drivesalvage_core::Policy),
//! [`Transport::mmc_drive_state`](crate::Transport::mmc_drive_state) and
//! [`Transport::mmc_set_read_retry_count`](crate::Transport::mmc_set_read_retry_count),
//! which check it against [`crate::allow_mmc::MMC_ALLOW_LIST`] first.

use std::fmt;

use crate::ata::SgStatus;
use crate::TransportError;

/// TEST UNIT READY.
pub const OP_TEST_UNIT_READY: u8 = 0x00;
/// REQUEST SENSE.
pub const OP_REQUEST_SENSE: u8 = 0x03;
/// INQUIRY.
pub const OP_INQUIRY: u8 = 0x12;
/// READ CAPACITY.
pub const OP_READ_CAPACITY: u8 = 0x25;
/// READ (10).
pub const OP_READ10: u8 = 0x28;
/// READ SUB-CHANNEL (MMC-3 5.22).
pub const OP_READ_SUB_CHANNEL: u8 = 0x42;
/// READ TOC/PMA/ATIP.
pub const OP_READ_TOC: u8 = 0x43;
/// GET CONFIGURATION.
pub const OP_GET_CONFIGURATION: u8 = 0x46;
/// GET EVENT STATUS NOTIFICATION.
pub const OP_GET_EVENT_STATUS: u8 = 0x4a;
/// READ DISC INFORMATION.
pub const OP_READ_DISC_INFORMATION: u8 = 0x51;
/// READ TRACK INFORMATION.
pub const OP_READ_TRACK_INFORMATION: u8 = 0x52;
/// MODE SENSE (10).
pub const OP_MODE_SENSE10: u8 = 0x5a;
/// READ (12).
pub const OP_READ12: u8 = 0xa8;
/// READ CD.
pub const OP_READ_CD: u8 = 0xbe;
/// MODE SELECT (10). Drive state; see [`crate::Transport::mmc_set_read_retry_count`].
pub const OP_MODE_SELECT10: u8 = 0x55;
/// GET PERFORMANCE.
pub const OP_GET_PERFORMANCE: u8 = 0xac;
/// SET STREAMING. Drive state.
pub const OP_SET_STREAMING: u8 = 0xb6;
/// SET CD SPEED. Drive state.
pub const OP_SET_CD_SPEED: u8 = 0xbb;
/// READ DISC STRUCTURE (format 01h, DVD copyright information, only).
pub const OP_READ_DISC_STRUCTURE: u8 = 0xad;
/// Bytes of the DVD copyright information: a 4-byte header, CPST, Region
/// Management Information and two reserved bytes.
pub const DVD_COPYRIGHT_LEN: u16 = 8;

/// SET CD SPEED read or write speed value that asks for optimal performance
/// (MMC-6 6.39.2.3, 6.39.2.4).
pub const SPEED_OPTIMAL: u16 = 0xffff;
/// Length of a SET STREAMING Performance Descriptor (MMC-6 Table 625).
pub const PERFORMANCE_DESCRIPTOR_LEN: usize = 28;
/// Length of the MODE SELECT (10) / MODE SENSE (10) mode parameter header
/// (MMC-6 Table 658).
pub const MODE_HEADER10_LEN: usize = 8;

/// Block size of READ (10) and READ (12) on MM drives (MMC-6 6.14.3, 6.15.3).
pub const MMC_BLOCK: usize = 2048;
/// Raw CD sector main channel (MMC-6 6.19.3.1).
pub const CD_RAW: usize = 2352;

/// A SCSI command descriptor block for an MM drive (6, 10, 12 or 16 bytes).
///
/// Any CDB can be built with [`MmcCommand::from_cdb`], but only commands that
/// match [`crate::allow_mmc::MMC_ALLOW_LIST`] can be sent.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MmcCommand {
    bytes: [u8; 16],
    len: u8,
}

impl fmt::Debug for MmcCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MmcCommand[")?;
        for (i, b) in self.cdb().iter().enumerate() {
            if i > 0 {
                write!(f, " ")?;
            }
            write!(f, "{b:02x}")?;
        }
        write!(f, "]")
    }
}

/// MODE SENSE page control (SPC-4): which values to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageControl {
    Current = 0,
    Changeable = 1,
    Default = 2,
    Saved = 3,
}

/// READ TRACK INFORMATION address/number type (MMC-6 Table 493).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackAddress {
    /// The track containing this LBA.
    Lba = 0,
    /// Logical track number.
    Track = 1,
    /// The first track of this session.
    Session = 2,
}

/// READ CD expected sector type (MMC-6 Table 352).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectorType {
    /// No type check.
    Any = 0,
    CdDa = 1,
    Mode1 = 2,
    Mode2Formless = 3,
    Mode2Form1 = 4,
    Mode2Form2 = 5,
}

impl SectorType {
    fn from_bits(v: u8) -> Option<SectorType> {
        Some(match v {
            0 => SectorType::Any,
            1 => SectorType::CdDa,
            2 => SectorType::Mode1,
            3 => SectorType::Mode2Formless,
            4 => SectorType::Mode2Form1,
            5 => SectorType::Mode2Form2,
            _ => return None,
        })
    }

    /// User data bytes of this sector type (MMC-6 6.19.3.1.3); `None` for `Any`.
    pub fn user_len(self) -> Option<usize> {
        match self {
            SectorType::Any => None,
            SectorType::CdDa => Some(CD_RAW),
            SectorType::Mode1 | SectorType::Mode2Form1 => Some(2048),
            SectorType::Mode2Formless => Some(2336),
            SectorType::Mode2Form2 => Some(2324),
        }
    }
}

/// READ CD main channel selection (MMC-6 6.19.2.6). Only the two contiguous
/// selections a recovery tool needs, plus none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainChannel {
    /// No main channel data (C2 and/or sub-channel only).
    None,
    /// User data only (byte 9 = 10h).
    UserData,
    /// All 2352 bytes: sync, header, sub-header, user data, EDC/ECC (F8h).
    Raw,
}

impl MainChannel {
    fn bits(self) -> u8 {
        match self {
            MainChannel::None => 0x00,
            MainChannel::UserData => 0x10,
            MainChannel::Raw => 0xf8,
        }
    }
}

/// READ CD C2 error information (MMC-6 Table 355).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum C2Field {
    None,
    /// 294 bytes of C2 error bits.
    Flags,
    /// Block error byte, a pad byte, then the 294 bytes of C2 error bits.
    FlagsAndBlockError,
}

impl C2Field {
    /// Bytes per sector.
    pub fn len(self) -> usize {
        match self {
            C2Field::None => 0,
            C2Field::Flags => 294,
            C2Field::FlagsAndBlockError => 296,
        }
    }

    /// True for [`C2Field::None`].
    pub fn is_empty(self) -> bool {
        self == C2Field::None
    }

    fn bits(self) -> u8 {
        match self {
            C2Field::None => 0,
            C2Field::Flags => 0b01 << 1,
            C2Field::FlagsAndBlockError => 0b10 << 1,
        }
    }
}

/// READ CD sub-channel selection (MMC-6 Table 356; 001b from MMC-3 Table 151).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subchannel {
    None,
    /// 96 bytes of raw, interleaved P-W.
    RawPw,
    /// 16 bytes of formatted Q (MMC-6 Table 357).
    Q,
    /// 96 bytes of corrected, de-interleaved R-W.
    Rw,
}

impl Subchannel {
    /// Bytes per sector.
    pub fn len(self) -> usize {
        match self {
            Subchannel::None => 0,
            Subchannel::RawPw | Subchannel::Rw => 96,
            Subchannel::Q => 16,
        }
    }

    /// True for [`Subchannel::None`].
    pub fn is_empty(self) -> bool {
        self == Subchannel::None
    }

    fn bits(self) -> u8 {
        match self {
            Subchannel::None => 0b000,
            Subchannel::RawPw => 0b001,
            Subchannel::Q => 0b010,
            Subchannel::Rw => 0b100,
        }
    }

    fn from_bits(v: u8) -> Option<Subchannel> {
        Some(match v {
            0b000 => Subchannel::None,
            0b001 => Subchannel::RawPw,
            0b010 => Subchannel::Q,
            0b100 => Subchannel::Rw,
            _ => return None,
        })
    }
}

/// What a READ CD command asks for, per sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadCdRequest {
    pub sector_type: SectorType,
    pub main: MainChannel,
    pub c2: C2Field,
    pub sub: Subchannel,
}

impl ReadCdRequest {
    /// Raw 2352-byte sectors of any type, with the given C2 field and no
    /// sub-channel: the recovery read.
    pub const fn raw(c2: C2Field) -> ReadCdRequest {
        ReadCdRequest {
            sector_type: SectorType::Any,
            main: MainChannel::Raw,
            c2,
            sub: Subchannel::None,
        }
    }

    /// Bytes the drive transfers per sector, or `None` when it depends on the
    /// sector found on the disc (user data with no expected sector type).
    pub fn bytes_per_sector(&self) -> Option<usize> {
        let main = match self.main {
            MainChannel::None => 0,
            MainChannel::Raw => CD_RAW,
            MainChannel::UserData => self.sector_type.user_len()?,
        };
        Some(main + self.c2.len() + self.sub.len())
    }

    /// Decodes bytes 1, 9 and 10 of a READ CD CDB. `None` for reserved values and
    /// for main channel selections other than none, user data and all (F8h).
    pub fn from_cdb(cdb: &[u8]) -> Option<ReadCdRequest> {
        if cdb.len() != 12 {
            return None;
        }
        let sector_type = SectorType::from_bits((cdb[1] >> 2) & 0x07)?;
        let main = match cdb[9] & 0xf8 {
            0x00 => MainChannel::None,
            0x10 => MainChannel::UserData,
            0xf8 => MainChannel::Raw,
            _ => return None,
        };
        let c2 = match (cdb[9] >> 1) & 0x03 {
            0b00 => C2Field::None,
            0b01 => C2Field::Flags,
            0b10 => C2Field::FlagsAndBlockError,
            _ => return None,
        };
        let sub = Subchannel::from_bits(cdb[10] & 0x07)?;
        Some(ReadCdRequest {
            sector_type,
            main,
            c2,
            sub,
        })
    }
}

fn be16(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}

fn be32(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

impl MmcCommand {
    /// A command from raw CDB bytes. `None` unless the length is 6, 10, 12 or 16.
    pub fn from_cdb(cdb: &[u8]) -> Option<MmcCommand> {
        if !matches!(cdb.len(), 6 | 10 | 12 | 16) {
            return None;
        }
        let mut bytes = [0u8; 16];
        bytes[..cdb.len()].copy_from_slice(cdb);
        Some(MmcCommand {
            bytes,
            len: cdb.len() as u8,
        })
    }

    fn build<const N: usize>(cdb: [u8; N]) -> MmcCommand {
        MmcCommand::from_cdb(&cdb).expect("CDB builders use valid lengths")
    }

    /// The CDB bytes.
    pub fn cdb(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    /// Operation code.
    pub fn opcode(&self) -> u8 {
        self.bytes[0]
    }

    /// TEST UNIT READY (MMC-6 6.44): no data.
    pub fn test_unit_ready() -> MmcCommand {
        MmcCommand::build([OP_TEST_UNIT_READY, 0, 0, 0, 0, 0])
    }

    /// REQUEST SENSE (MMC-6 6.30), `alloc` bytes, fixed or descriptor format.
    pub fn request_sense(alloc: u8, descriptor: bool) -> MmcCommand {
        MmcCommand::build([OP_REQUEST_SENSE, u8::from(descriptor), 0, 0, alloc, 0])
    }

    /// INQUIRY standard data (MMC-6 6.8, SPC-4), `alloc` bytes.
    pub fn inquiry(alloc: u8) -> MmcCommand {
        MmcCommand::build([OP_INQUIRY, 0, 0, 0, alloc, 0])
    }

    /// INQUIRY vital product data page `page`, `alloc` bytes.
    pub fn inquiry_vpd(page: u8, alloc: u8) -> MmcCommand {
        MmcCommand::build([OP_INQUIRY, 0x01, page, 0, alloc, 0])
    }

    /// READ CAPACITY (MMC-6 6.18): 8 bytes.
    pub fn read_capacity() -> MmcCommand {
        MmcCommand::build([OP_READ_CAPACITY, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    }

    /// GET CONFIGURATION (MMC-6 6.5) with request type `rt` (0 all, 1 current,
    /// 2 one feature) from `start_feature`.
    pub fn get_configuration(rt: u8, start_feature: u16, alloc: u16) -> MmcCommand {
        let [s0, s1] = be16(start_feature);
        let [a0, a1] = be16(alloc);
        MmcCommand::build([OP_GET_CONFIGURATION, rt & 0x03, s0, s1, 0, 0, 0, a0, a1, 0])
    }

    /// GET EVENT STATUS NOTIFICATION (MMC-6 6.6), polled, event header only (4
    /// bytes). With an allocation length of 4 or less the drive clears no event
    /// (6.6.1.4), so the kernel's own media-change polling is not disturbed.
    pub fn get_event_status_header(class_mask: u8) -> MmcCommand {
        MmcCommand::build([OP_GET_EVENT_STATUS, 0x01, 0, 0, class_mask, 0, 0, 0, 4, 0])
    }

    /// MODE SENSE (10) of `page` with block descriptors disabled (DBD = 1).
    pub fn mode_sense10(pc: PageControl, page: u8, alloc: u16) -> MmcCommand {
        let [a0, a1] = be16(alloc);
        MmcCommand::build([
            OP_MODE_SENSE10,
            0x08,
            ((pc as u8) << 6) | (page & 0x3f),
            0,
            0,
            0,
            0,
            a0,
            a1,
            0,
        ])
    }

    /// READ TOC/PMA/ATIP (MMC-6 6.25) in `format` (0 formatted TOC, 1 session
    /// info, 2 raw TOC, ...).
    pub fn read_toc(format: u8, msf: bool, track_session: u8, alloc: u16) -> MmcCommand {
        let [a0, a1] = be16(alloc);
        MmcCommand::build([
            OP_READ_TOC,
            if msf { 0x02 } else { 0 },
            format & 0x0f,
            0,
            0,
            0,
            track_session,
            a0,
            a1,
            0,
        ])
    }

    /// READ SUB-CHANNEL (MMC-3 r10g 5.22) with SubQ = 1 and LBA addresses:
    /// `format` 01h current position, 02h media catalog number, 03h ISRC of
    /// `track` (zero for the other formats).
    pub fn read_subchannel(format: u8, track: u8, alloc: u16) -> MmcCommand {
        let [a0, a1] = be16(alloc);
        MmcCommand::build([OP_READ_SUB_CHANNEL, 0, 0x40, format, 0, 0, track, a0, a1, 0])
    }

    /// READ DISC STRUCTURE (MMC-6 6.22) with Media Type 0h (DVD), Format
    /// Code 01h: the DVD copyright information of `layer` (Copyright
    /// Protection System Type and Region Management Information), AGID 0,
    /// [`DVD_COPYRIGHT_LEN`] bytes. Detection only: no key is asked for.
    pub fn read_dvd_copyright(layer: u8) -> MmcCommand {
        let [a0, a1] = be16(DVD_COPYRIGHT_LEN);
        MmcCommand::build([
            OP_READ_DISC_STRUCTURE,
            0,
            0,
            0,
            0,
            0,
            layer,
            0x01,
            a0,
            a1,
            0,
            0,
        ])
    }

    /// READ DISC INFORMATION (MMC-6 6.21), standard disc information.
    pub fn read_disc_information(alloc: u16) -> MmcCommand {
        let [a0, a1] = be16(alloc);
        MmcCommand::build([OP_READ_DISC_INFORMATION, 0, 0, 0, 0, 0, 0, a0, a1, 0])
    }

    /// READ TRACK INFORMATION (MMC-6 6.26).
    pub fn read_track_information(kind: TrackAddress, value: u32, alloc: u16) -> MmcCommand {
        let [v0, v1, v2, v3] = be32(value);
        let [a0, a1] = be16(alloc);
        MmcCommand::build([
            OP_READ_TRACK_INFORMATION,
            kind as u8,
            v0,
            v1,
            v2,
            v3,
            0,
            a0,
            a1,
            0,
        ])
    }

    /// READ (10) of `blocks` 2048-byte blocks at `lba`. DPO and FUA are zero.
    pub fn read10(lba: u32, blocks: u16) -> MmcCommand {
        let [l0, l1, l2, l3] = be32(lba);
        let [n0, n1] = be16(blocks);
        MmcCommand::build([OP_READ10, 0, l0, l1, l2, l3, 0, n0, n1, 0])
    }

    /// READ (12) of `blocks` 2048-byte blocks at `lba`. DPO, FUA and Streaming
    /// are zero.
    pub fn read12(lba: u32, blocks: u32) -> MmcCommand {
        let [l0, l1, l2, l3] = be32(lba);
        let [n0, n1, n2, n3] = be32(blocks);
        MmcCommand::build([OP_READ12, 0, l0, l1, l2, l3, n0, n1, n2, n3, 0, 0])
    }

    /// READ CD (MMC-6 6.19) of `blocks` sectors at `lba` (two's complement for
    /// negative addresses). `blocks` must fit in 24 bits.
    pub fn read_cd(lba: i32, blocks: u32, req: ReadCdRequest) -> MmcCommand {
        let [l0, l1, l2, l3] = lba.to_be_bytes();
        let [_, n0, n1, n2] = be32(blocks & 0x00ff_ffff);
        MmcCommand::build([
            OP_READ_CD,
            (req.sector_type as u8) << 2,
            l0,
            l1,
            l2,
            l3,
            n0,
            n1,
            n2,
            req.main.bits() | req.c2.bits(),
            req.sub.bits(),
            0,
        ])
    }

    /// GET PERFORMANCE (MMC-6 6.7), Type 00h: nominal read performance (Data
    /// Type: tolerance 10b, Write 0, Except 00b), up to `max` descriptors. The
    /// reply is 8 + 16 x `max` bytes at most.
    pub fn get_performance_read(max: u16) -> MmcCommand {
        let [m0, m1] = be16(max);
        MmcCommand::build([OP_GET_PERFORMANCE, 0x10, 0, 0, 0, 0, 0, 0, m0, m1, 0x00, 0])
    }

    /// SET CD SPEED (MMC-6 6.39): Drive Read Speed `read_kbps` in kB/s
    /// ([`SPEED_OPTIMAL`] for optimal); the write speed is always FFFFh and the
    /// rotational control 00b. Changes drive state: it can only be sent through
    /// [`crate::Transport::mmc_drive_state`] under the opt-in policy.
    pub fn set_cd_speed(read_kbps: u16) -> MmcCommand {
        let [r0, r1] = be16(read_kbps);
        MmcCommand::build([OP_SET_CD_SPEED, 0, r0, r1, 0xff, 0xff, 0, 0, 0, 0, 0, 0])
    }

    /// SET STREAMING (MMC-6 6.41), Type 0, with one 28-byte Performance
    /// Descriptor ([`StreamingRequest::to_bytes`]) as the parameter list.
    /// Changes drive state: it can only be sent through
    /// [`crate::Transport::mmc_drive_state`] under the opt-in policy.
    pub fn set_streaming_performance() -> MmcCommand {
        let [l0, l1] = be16(PERFORMANCE_DESCRIPTOR_LEN as u16);
        MmcCommand::build([OP_SET_STREAMING, 0, 0, 0, 0, 0, 0, 0, 0x00, l0, l1, 0])
    }

    /// MODE SELECT (10) with PF = 1, SP = 0 and a `len`-byte parameter list. Only
    /// [`crate::Transport::mmc_set_read_retry_count`] sends it, with a parameter
    /// list it builds itself from the drive's current page 01h.
    pub fn mode_select10(len: u16) -> MmcCommand {
        let [l0, l1] = be16(len);
        MmcCommand::build([OP_MODE_SELECT10, 0x10, 0, 0, 0, 0, 0, l0, l1, 0])
    }
}

/// What a SET STREAMING Performance Descriptor (MMC-6 6.41.3.2, Table 625) may
/// ask for. Nothing else can be expressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingRequest {
    /// RDD = 1: return to the drive's default performance settings; the other
    /// fields are zero (the drive ignores them).
    RestoreDefaults,
    /// Read at about `kbps` kB/s from `start_lba` to `end_lba`: Read Size
    /// `kbps` kilobytes per Read Time 1000 ms. The write fields equal the read
    /// fields, as MMC-6 6.41.3.2 recommends; HIE, WRC, Exact and MRW are zero
    /// (Exact = 0: the drive picks the nearest speed it supports, no error).
    Read {
        start_lba: u32,
        end_lba: u32,
        kbps: u32,
    },
}

impl StreamingRequest {
    /// The 28-byte Performance Descriptor.
    pub fn to_bytes(&self) -> [u8; PERFORMANCE_DESCRIPTOR_LEN] {
        let mut b = [0u8; PERFORMANCE_DESCRIPTOR_LEN];
        match *self {
            StreamingRequest::RestoreDefaults => b[0] = 0x04,
            StreamingRequest::Read {
                start_lba,
                end_lba,
                kbps,
            } => {
                b[4..8].copy_from_slice(&be32(start_lba));
                b[8..12].copy_from_slice(&be32(end_lba));
                for at in [12, 20] {
                    b[at..at + 4].copy_from_slice(&be32(kbps));
                    b[at + 4..at + 8].copy_from_slice(&be32(1000));
                }
            }
        }
        b
    }
}

/// Result of a successful MMC command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MmcOutcome {
    /// Bytes the drive transferred (the buffer length minus the residual).
    pub transferred: usize,
    /// The command completed with RECOVERED ERROR (or NO SENSE with sense data):
    /// sense key, ASC, ASCQ. The data is good; the drive had to work for it.
    pub recovered: Option<(u8, u8, u8)>,
}

/// Decoded SPC sense data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SenseData {
    /// Response code (70h-73h).
    pub response_code: u8,
    /// Descriptor format (72h/73h).
    pub descriptor: bool,
    /// The error belongs to an earlier command (71h/73h).
    pub deferred: bool,
    pub key: u8,
    pub asc: u8,
    pub ascq: u8,
    /// INFORMATION field when marked valid (for media errors: the failing LBA).
    pub information: Option<u64>,
    /// Incorrect length indicator.
    pub ili: bool,
    pub eom: bool,
    pub filemark: bool,
    /// Sense-key-specific bytes when SKSV is set.
    pub key_specific: Option<[u8; 3]>,
}

/// Sense key NO SENSE.
pub const KEY_NO_SENSE: u8 = 0x0;
/// Sense key RECOVERED ERROR.
pub const KEY_RECOVERED_ERROR: u8 = 0x1;
/// Sense key NOT READY.
pub const KEY_NOT_READY: u8 = 0x2;
/// Sense key MEDIUM ERROR.
pub const KEY_MEDIUM_ERROR: u8 = 0x3;
/// Sense key HARDWARE ERROR.
pub const KEY_HARDWARE_ERROR: u8 = 0x4;
/// Sense key ILLEGAL REQUEST.
pub const KEY_ILLEGAL_REQUEST: u8 = 0x5;
/// Sense key UNIT ATTENTION.
pub const KEY_UNIT_ATTENTION: u8 = 0x6;

fn be_u64(b: &[u8]) -> u64 {
    b.iter().fold(0u64, |acc, &x| (acc << 8) | u64::from(x))
}

/// Decodes SPC-4 fixed (70h/71h) or descriptor (72h/73h) sense data. `None` if
/// the buffer is empty, too short or has another response code.
pub fn parse_sense(s: &[u8]) -> Option<SenseData> {
    let rc = s.first()? & 0x7f;
    match rc {
        0x70 | 0x71 => {
            if s.len() < 3 {
                return None;
            }
            // ASC/ASCQ are at 12/13; a truncated buffer reports them as zero.
            let at = |i: usize| s.get(i).copied().unwrap_or(0);
            let information = (s[0] & 0x80 != 0 && s.len() >= 7).then(|| be_u64(&s[3..7]));
            let key_specific = (s.len() >= 18 && s[15] & 0x80 != 0).then(|| [s[15], s[16], s[17]]);
            Some(SenseData {
                response_code: rc,
                descriptor: false,
                deferred: rc == 0x71,
                key: s[2] & 0x0f,
                asc: at(12),
                ascq: at(13),
                information,
                ili: s[2] & 0x20 != 0,
                eom: s[2] & 0x40 != 0,
                filemark: s[2] & 0x80 != 0,
                key_specific,
            })
        }
        0x72 | 0x73 => {
            if s.len() < 4 {
                return None;
            }
            let mut d = SenseData {
                response_code: rc,
                descriptor: true,
                deferred: rc == 0x73,
                key: s[1] & 0x0f,
                asc: s[2],
                ascq: s[3],
                information: None,
                ili: false,
                eom: false,
                filemark: false,
                key_specific: None,
            };
            let end = (8 + usize::from(*s.get(7).unwrap_or(&0))).min(s.len());
            let mut i = 8;
            while i + 2 <= end {
                let code = s[i];
                let len = usize::from(s[i + 1]);
                let desc = &s[i..(i + 2 + len).min(end)];
                match code {
                    // Information: byte 2 bit 7 VALID, bytes 4-11 the value.
                    0x00 if desc.len() >= 12 && desc[2] & 0x80 != 0 => {
                        d.information = Some(be_u64(&desc[4..12]));
                    }
                    // Sense key specific: byte 4 bit 7 SKSV, bytes 4-6.
                    0x02 if desc.len() >= 7 && desc[4] & 0x80 != 0 => {
                        d.key_specific = Some([desc[4], desc[5], desc[6]]);
                    }
                    // Stream commands: FILEMARK, EOM, ILI in byte 3.
                    0x04 if desc.len() >= 4 => {
                        d.filemark |= desc[3] & 0x80 != 0;
                        d.eom |= desc[3] & 0x40 != 0;
                        d.ili |= desc[3] & 0x20 != 0;
                    }
                    // Block commands: ILI in byte 3.
                    0x05 if desc.len() >= 4 => d.ili |= desc[3] & 0x20 != 0,
                    _ => {}
                }
                i += 2 + len;
            }
            Some(d)
        }
        _ => None,
    }
}

/// Short description of an additional sense code that matters to optical
/// recovery (SPC-4 Annex D, MMC-6 Annex F). `None` for codes not in the table.
pub fn asc_description(asc: u8, ascq: u8) -> Option<&'static str> {
    Some(match (asc, ascq) {
        (0x00, 0x00) => "no additional sense information",
        (0x02, 0x00) => "no seek complete",
        (0x04, 0x01) => "logical unit is in process of becoming ready",
        (0x04, _) => "logical unit not ready",
        (0x06, 0x00) => "no reference position found",
        (0x11, 0x00) => "unrecovered read error",
        (0x11, 0x05) => "L-EC uncorrectable error",
        (0x11, 0x06) => "CIRC unrecovered error",
        (0x11, _) => "unrecovered read error",
        (0x15, _) => "positioning error",
        (0x17, _) => "recovered data with retries or without ECC",
        (0x18, _) => "recovered data with error correction",
        (0x20, 0x00) => "invalid command operation code",
        (0x21, 0x00) => "logical block address out of range",
        (0x24, 0x00) => "invalid field in CDB",
        (0x28, 0x00) => "not ready to ready change, medium may have changed",
        (0x29, _) => "power on, reset, or bus device reset occurred",
        (0x30, _) => "incompatible medium installed",
        (0x3a, 0x01) => "medium not present - tray closed",
        (0x3a, 0x02) => "medium not present - tray open",
        (0x3a, _) => "medium not present",
        (0x57, 0x00) => "unable to recover table-of-contents",
        (0x64, 0x00) => "illegal mode for this track",
        (0x6f, 0x03) => "read of scrambled sector without authentication",
        (0x6f, _) => "copy protection key exchange failure",
        _ => return None,
    })
}

const SCSI_GOOD: u8 = 0x00;
const SCSI_CHECK_CONDITION: u8 = 0x02;

fn host_error(st: &SgStatus) -> TransportError {
    TransportError::Host {
        scsi_status: st.scsi_status,
        host_status: st.host_status,
        driver_status: st.driver_status,
    }
}

/// Decides the outcome of an MMC command from the SG_IO status, the sense buffer
/// and the residual count. With `exact`, a short transfer is an error (reads);
/// otherwise it is normal (allocation-length commands return what they have).
pub fn evaluate(
    st: &SgStatus,
    sense: &[u8],
    expected_len: usize,
    exact: bool,
) -> Result<MmcOutcome, TransportError> {
    // DRIVER_SENSE (08h) only says sense data is present; low bits are errors.
    if st.host_status != 0 || st.driver_status & 0x07 != 0 {
        return Err(host_error(st));
    }
    let mut recovered = None;
    match parse_sense(sense) {
        Some(s) => {
            let ok_key = s.key == KEY_NO_SENSE || s.key == KEY_RECOVERED_ERROR;
            if s.deferred || !ok_key {
                return Err(TransportError::Sense {
                    key: s.key,
                    asc: s.asc,
                    ascq: s.ascq,
                });
            }
            recovered = Some((s.key, s.asc, s.ascq));
        }
        None if st.scsi_status == SCSI_CHECK_CONDITION => return Err(host_error(st)),
        None => {}
    }
    if st.scsi_status != SCSI_GOOD && st.scsi_status != SCSI_CHECK_CONDITION {
        return Err(host_error(st));
    }
    let resid = usize::try_from(st.resid.max(0)).unwrap_or(0);
    let transferred = expected_len.saturating_sub(resid);
    if exact && transferred != expected_len {
        return Err(TransportError::ShortTransfer {
            expected: expected_len,
            got: transferred,
        });
    }
    Ok(MmcOutcome {
        transferred,
        recovered,
    })
}

/// Fixed-format sense data (SPC-4 4.5.3) for `key/asc/ascq`, with the
/// information field set when `lba` is given. For simulated devices in tests.
pub fn fixed_sense(key: u8, asc: u8, ascq: u8, lba: Option<u32>) -> Vec<u8> {
    let mut s = vec![0u8; 18];
    s[0] = 0x70 | if lba.is_some() { 0x80 } else { 0 };
    s[2] = key & 0x0f;
    if let Some(l) = lba {
        s[3..7].copy_from_slice(&l.to_be_bytes());
    }
    s[7] = 10;
    s[12] = asc;
    s[13] = ascq;
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdb_layouts() {
        assert_eq!(MmcCommand::test_unit_ready().cdb(), &[0; 6]);
        assert_eq!(MmcCommand::inquiry(96).cdb(), &[0x12, 0, 0, 0, 96, 0]);
        assert_eq!(
            MmcCommand::inquiry_vpd(0x80, 64).cdb(),
            &[0x12, 1, 0x80, 0, 64, 0]
        );
        assert_eq!(
            MmcCommand::get_configuration(0, 0, 0x1000).cdb(),
            &[0x46, 0, 0, 0, 0, 0, 0, 0x10, 0, 0]
        );
        assert_eq!(
            MmcCommand::mode_sense10(PageControl::Current, 0x2a, 256).cdb(),
            &[0x5a, 0x08, 0x2a, 0, 0, 0, 0, 1, 0, 0]
        );
        assert_eq!(
            MmcCommand::read_toc(2, true, 1, 804).cdb(),
            &[0x43, 2, 2, 0, 0, 0, 1, 0x03, 0x24, 0]
        );
        assert_eq!(
            MmcCommand::read10(0x0102_0304, 16).cdb(),
            &[0x28, 0, 1, 2, 3, 4, 0, 0, 16, 0]
        );
        assert_eq!(
            MmcCommand::read12(7, 0x0001_0000).cdb(),
            &[0xa8, 0, 0, 0, 0, 7, 0, 1, 0, 0, 0, 0]
        );
        assert_eq!(
            MmcCommand::read_track_information(TrackAddress::Track, 1, 48).cdb(),
            &[0x52, 1, 0, 0, 0, 1, 0, 0, 48, 0]
        );
        assert_eq!(
            MmcCommand::get_performance_read(8).cdb(),
            &[0xac, 0x10, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0]
        );
        assert_eq!(
            MmcCommand::set_cd_speed(706).cdb(),
            &[0xbb, 0, 0x02, 0xc2, 0xff, 0xff, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            MmcCommand::set_streaming_performance().cdb(),
            &[0xb6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 28, 0]
        );
        assert_eq!(
            MmcCommand::mode_select10(20).cdb(),
            &[0x55, 0x10, 0, 0, 0, 0, 0, 0, 20, 0]
        );
    }

    #[test]
    fn performance_descriptor_layout() {
        assert_eq!(StreamingRequest::RestoreDefaults.to_bytes()[0], 0x04);
        assert!(StreamingRequest::RestoreDefaults.to_bytes()[1..]
            .iter()
            .all(|&b| b == 0));
        let d = StreamingRequest::Read {
            start_lba: 0,
            end_lba: 1_754_671,
            kbps: 5_540,
        }
        .to_bytes();
        assert_eq!(d[..4], [0, 0, 0, 0]);
        assert_eq!(d[8..12], 1_754_671u32.to_be_bytes());
        assert_eq!(d[12..16], 5_540u32.to_be_bytes());
        assert_eq!(d[16..20], 1000u32.to_be_bytes());
        assert_eq!(d[12..20], d[20..28]);
    }

    #[test]
    fn read_cd_cdb_and_sizes() {
        let req = ReadCdRequest::raw(C2Field::Flags);
        let c = MmcCommand::read_cd(-150, 3, req);
        assert_eq!(
            c.cdb(),
            &[0xbe, 0, 0xff, 0xff, 0xff, 0x6a, 0, 0, 3, 0xfa, 0, 0]
        );
        assert_eq!(ReadCdRequest::from_cdb(c.cdb()), Some(req));
        assert_eq!(req.bytes_per_sector(), Some(2352 + 294));
        let b = ReadCdRequest {
            c2: C2Field::FlagsAndBlockError,
            sub: Subchannel::RawPw,
            ..req
        };
        let c = MmcCommand::read_cd(0, 1, b);
        assert_eq!((c.cdb()[9], c.cdb()[10]), (0xfc, 0x01));
        assert_eq!(b.bytes_per_sector(), Some(2352 + 296 + 96));
        let user = ReadCdRequest {
            sector_type: SectorType::Mode2Form1,
            main: MainChannel::UserData,
            c2: C2Field::None,
            sub: Subchannel::Q,
        };
        let c = MmcCommand::read_cd(16, 1, user);
        assert_eq!((c.cdb()[1], c.cdb()[9], c.cdb()[10]), (0x10, 0x10, 0x02));
        assert_eq!(user.bytes_per_sector(), Some(2048 + 16));
        // User data with no expected type: size unknown.
        let any = ReadCdRequest {
            sector_type: SectorType::Any,
            ..user
        };
        assert_eq!(any.bytes_per_sector(), None);
        // Reserved C2 code, reserved sub-channel and a non-contiguous selection.
        let mut raw = MmcCommand::read_cd(0, 1, req).cdb().to_vec();
        raw[9] = 0xf8 | 0x06;
        assert_eq!(ReadCdRequest::from_cdb(&raw), None);
        raw[9] = 0xf8;
        raw[10] = 0x03;
        assert_eq!(ReadCdRequest::from_cdb(&raw), None);
        raw[10] = 0;
        raw[9] = 0x30;
        assert_eq!(ReadCdRequest::from_cdb(&raw), None);
    }

    #[test]
    fn fixed_sense_round_trip() {
        let s = fixed_sense(3, 0x11, 0x05, Some(337_652));
        let d = parse_sense(&s).unwrap();
        assert_eq!((d.key, d.asc, d.ascq), (3, 0x11, 0x05));
        assert_eq!(d.information, Some(337_652));
        assert!(!d.descriptor && !d.deferred);
        let d = parse_sense(&fixed_sense(5, 0x64, 0, None)).unwrap();
        assert_eq!(d.information, None);
        // Deferred, ILI, truncated.
        let mut s = fixed_sense(3, 0x11, 0, None);
        s[0] = 0x71;
        s[2] |= 0x20;
        let d = parse_sense(&s).unwrap();
        assert!(d.deferred && d.ili);
        let d = parse_sense(&s[..8]).unwrap();
        assert_eq!((d.key, d.asc, d.ascq), (3, 0, 0));
        assert_eq!(parse_sense(&[]), None);
        assert_eq!(parse_sense(&[0x12, 0, 0]), None);
    }

    #[test]
    fn descriptor_sense() {
        // Key 3, 11h/00h, information descriptor (valid, LBA 1000), block
        // commands descriptor with ILI, sense-key-specific with SKSV.
        let mut s = vec![0x72, 0x03, 0x11, 0x00, 0, 0, 0, 0];
        s.extend_from_slice(&[0x00, 0x0a, 0x80, 0, 0, 0, 0, 0, 0, 0, 0x03, 0xe8]);
        s.extend_from_slice(&[0x05, 0x02, 0, 0x20]);
        s.extend_from_slice(&[0x02, 0x06, 0, 0, 0x80, 0x00, 0x05, 0]);
        s[7] = (s.len() - 8) as u8;
        let d = parse_sense(&s).unwrap();
        assert!(d.descriptor);
        assert_eq!((d.key, d.asc, d.ascq), (3, 0x11, 0));
        assert_eq!(d.information, Some(1000));
        assert!(d.ili);
        assert_eq!(d.key_specific, Some([0x80, 0, 5]));
        // Information descriptor without VALID is ignored.
        s[10] = 0;
        assert_eq!(parse_sense(&s).unwrap().information, None);
    }

    fn st(scsi: u8, driver: u16, resid: i32) -> SgStatus {
        SgStatus {
            scsi_status: scsi,
            host_status: 0,
            driver_status: driver,
            resid,
        }
    }

    #[test]
    fn evaluate_outcomes() {
        let ok = evaluate(&st(0, 0, 0), &[], 2048, true).unwrap();
        assert_eq!(ok.transferred, 2048);
        assert_eq!(ok.recovered, None);
        // Allocation-length command returning less: fine unless exact.
        assert_eq!(
            evaluate(&st(0, 0, 100), &[], 300, false)
                .unwrap()
                .transferred,
            200
        );
        assert!(matches!(
            evaluate(&st(0, 0, 100), &[], 300, true),
            Err(TransportError::ShortTransfer {
                expected: 300,
                got: 200
            })
        ));
        // Medium error.
        let s = fixed_sense(3, 0x11, 0x05, Some(7));
        assert!(matches!(
            evaluate(&st(2, 0x08, 2048), &s, 2048, true),
            Err(TransportError::Sense {
                key: 3,
                asc: 0x11,
                ascq: 0x05
            })
        ));
        // Recovered error: data good, reported.
        let s = fixed_sense(1, 0x18, 0x00, None);
        let r = evaluate(&st(2, 0x08, 0), &s, 2048, true).unwrap();
        assert_eq!(r.recovered, Some((1, 0x18, 0)));
        // CHECK CONDITION without sense, BUSY, host error.
        assert!(matches!(
            evaluate(&st(2, 0, 0), &[], 8, false),
            Err(TransportError::Host { .. })
        ));
        assert!(matches!(
            evaluate(&st(0x08, 0, 0), &[], 8, false),
            Err(TransportError::Host { .. })
        ));
        let mut h = st(0, 0, 0);
        h.host_status = 0x03;
        assert!(matches!(
            evaluate(&h, &[], 8, false),
            Err(TransportError::Host { .. })
        ));
        // Deferred recovered error still fails the command.
        let mut s = fixed_sense(1, 0x18, 0, None);
        s[0] = 0x71;
        assert!(evaluate(&st(2, 0x08, 0), &s, 8, false).is_err());
    }

    #[test]
    fn asc_names() {
        assert_eq!(
            asc_description(0x11, 0x05),
            Some("L-EC uncorrectable error")
        );
        assert_eq!(
            asc_description(0x3a, 0x02),
            Some("medium not present - tray open")
        );
        assert_eq!(asc_description(0xee, 0), None);
    }
}
