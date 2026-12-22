// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in read extensions, each in its own allow-list that [`crate::Transport::mmc_in`]
//! never consults:
//!
//! - **READ (12) with FUA = 1** ([`FUA_LIST`], sent only by
//!   [`crate::Transport::mmc_read_fua`]): MMC-6 6.15 READ (12), Force Unit
//!   Access. MMC-6 6.14.2.3: with FUA = 1 "the Drive shall read the logical
//!   blocks from the media" (not from its cache); if the cache holds a more
//!   recent version of a block than the medium (data written but not yet
//!   recorded), it is first written to the medium. On a medium nobody is
//!   writing to there is no such block, so the command only reads: the CLI
//!   sends it only to ROM media and to finalized discs (docs/SAFETY.md, "FUA
//!   re-reads"). DPO, Streaming and every reserved bit stay zero.
//! - **OmniDrive READ DISC RAW (C0h)** ([`OMNIDRIVE_LIST`], sent only by
//!   [`crate::Transport::mmc_vendor_in`] with [`VendorCommandSet::OmniDrive`],
//!   which the caller passes only for a drive identified as running OmniDrive
//!   firmware). Field layout from OmniDrive's public wiki page "Custom ATAPI
//!   Commands" (github.com/RibShark/OmniDrive/wiki/Custom-ATAPI-Commands,
//!   read 2026-12-22) and the project README's feature list:
//!
//!   | byte | 7-5 | 4 | 3 | 2 | 1-0 |
//!   |---|---|---|---|---|---|
//!   | 0 | Operation Code (C0h) |||||
//!   | 1 | Restricted | Descramble | FUA | Raw Addressing | Disc Type |
//!   | 2-5 | Logical Block Address / MSF / PSN |||||
//!   | 6-9 | Transfer Length |||||
//!   | 10 | Reserved (7-3) | | C2 (bit 2) | | Sub-Channels (1-0) |
//!   | 11 | Control |||||
//!
//!   Disc Type 0 CD, 1 DVD, 2 BD. Descramble is DVD/BD only ("CDs cannot be
//!   descrambled ... the command will fail"), C2 and Sub-Channels are CD only
//!   (1 raw P-W, 2 Sub-Q only). Returned per sector: CD 2352 bytes "plus C2
//!   errors and subchannels", DVD 2064, BD 2070 (the README says 2072; the
//!   command page, which we follow, says 2070).
//!
//!   **Not stated by the public documentation, our assumptions** (marked in
//!   docs/OMNIDRIVE.md and checked by nothing but our emulation until a real
//!   OmniDrive drive has run them): the address and transfer length are
//!   big-endian like every MMC CDB; Transfer Length counts sectors (as READ
//!   (12) bytes 6-9); the C2 field is 294 bytes (one bit per byte, as MMC-6
//!   Table 355 C2 Error Flags) and P-W sub-channel 96 bytes, Sub-Q 16 bytes
//!   (as MMC-6 READ CD), appended in that order after the 2352 bytes. Only
//!   LBA addressing is listed (Raw Addressing = 0); the Restricted bits must
//!   be zero.
//! - **SBC READ (16)** ([`SBC_LIST`], sent only by
//!   [`crate::Transport::scsi_read16`] on a disk node, with a per-command
//!   timeout): SBC-3 5.13 READ (16) (88h), RDPROTECT = DPO = FUA = 0, group
//!   number 0, a whole number of 512/1024/2048/4096-byte blocks.
//!
//! All three are [`Effect::Read`]: they return data and change nothing on the
//! medium or in the drive's settings.
//!
//! Provenance: MMC-6 (T10/1836-D revision 2g) 6.14.2.3 and 6.15, SBC-3
//! (T10/1799-D revision 25) 5.13, OmniDrive's public wiki and README as cited
//! above. No OmniDrive source, firmware or binary was read.

use drivesalvage_core::{Effect, Policy, Refused};

use crate::allow::{AllowEntry, Matcher};
use crate::allow_mmc::{MmcShape, MAX_MMC_TRANSFER};
use crate::mmc::{MmcCommand, CD_RAW, MMC_BLOCK};
use crate::sealed::Checked;
use crate::TransportError;

/// Operation code of OmniDrive's READ DISC RAW.
pub const OP_OMNI_READ_DISC_RAW: u8 = 0xc0;
/// Operation code of SBC READ (16).
pub const OP_READ16: u8 = 0x88;
/// Bytes per DVD sector from READ DISC RAW (ID, IED, CPR_MAI, data, EDC).
pub const OMNI_DVD_RAW: usize = 2064;
/// Bytes per BD sector from READ DISC RAW (the command page's figure).
pub const OMNI_BD_RAW: usize = 2070;
/// C2 bytes per CD sector (assumed: MMC-6 Table 355 C2 Error Flags).
pub const OMNI_C2_LEN: usize = 294;

/// A vendor command set the caller has identified on the drive. Passing one
/// is the caller's statement that the drive runs that firmware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorCommandSet {
    /// OmniDrive firmware (MediaTek MT1959 drives): READ DISC RAW (C0h).
    OmniDrive,
}

/// OmniDrive READ DISC RAW Disc Type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmniDisc {
    Cd = 0,
    Dvd = 1,
    Bd = 2,
}

/// OmniDrive READ DISC RAW Sub-Channels selection (CD only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmniSub {
    None = 0,
    RawPw = 1,
    SubQ = 2,
}

impl OmniSub {
    /// Bytes per sector (assumed MMC-6 sizes).
    pub fn len(self) -> usize {
        match self {
            OmniSub::None => 0,
            OmniSub::RawPw => 96,
            OmniSub::SubQ => 16,
        }
    }

    pub fn is_empty(self) -> bool {
        self == OmniSub::None
    }
}

/// One READ DISC RAW request (LBA addressing only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OmniRead {
    pub disc: OmniDisc,
    /// DVD/BD: descramble the sector.
    pub descramble: bool,
    /// Bypass the drive's buffer.
    pub fua: bool,
    /// CD: C2 error flags.
    pub c2: bool,
    /// CD: sub-channel.
    pub sub: OmniSub,
}

impl OmniRead {
    /// Main-channel bytes per sector.
    pub fn main_len(&self) -> usize {
        match self.disc {
            OmniDisc::Cd => CD_RAW,
            OmniDisc::Dvd => OMNI_DVD_RAW,
            OmniDisc::Bd => OMNI_BD_RAW,
        }
    }

    /// Bytes per sector on the wire.
    pub fn wire_len(&self) -> usize {
        self.main_len() + if self.c2 { OMNI_C2_LEN } else { 0 } + self.sub.len()
    }

    /// The CDB for `blocks` sectors at `lba`.
    pub fn command(&self, lba: u32, blocks: u32) -> MmcCommand {
        let b1 = (u8::from(self.descramble) << 4) | (u8::from(self.fua) << 3) | self.disc as u8;
        let b10 = (u8::from(self.c2) << 2) | self.sub as u8;
        let [l0, l1, l2, l3] = lba.to_be_bytes();
        let [n0, n1, n2, n3] = blocks.to_be_bytes();
        MmcCommand::from_cdb(&[
            OP_OMNI_READ_DISC_RAW,
            b1,
            l0,
            l1,
            l2,
            l3,
            n0,
            n1,
            n2,
            n3,
            b10,
            0,
        ])
        .expect("12-byte CDB")
    }

    /// Parses a CDB (any field values); `None` unless it is a 12-byte C0h CDB.
    pub fn from_cdb(c: &[u8]) -> Option<(OmniRead, u32, u32, bool)> {
        if c.len() != 12 || c[0] != OP_OMNI_READ_DISC_RAW {
            return None;
        }
        let disc = match c[1] & 0x03 {
            0 => OmniDisc::Cd,
            1 => OmniDisc::Dvd,
            2 => OmniDisc::Bd,
            _ => return None,
        };
        let sub = match c[10] & 0x03 {
            0 => OmniSub::None,
            1 => OmniSub::RawPw,
            2 => OmniSub::SubQ,
            _ => return None,
        };
        let raw_addressing = c[1] & 0x04 != 0;
        Some((
            OmniRead {
                disc,
                descramble: c[1] & 0x10 != 0,
                fua: c[1] & 0x08 != 0,
                c2: c[10] & 0x04 != 0,
                sub,
            },
            u32::from_be_bytes([c[2], c[3], c[4], c[5]]),
            u32::from_be_bytes([c[6], c[7], c[8], c[9]]),
            raw_addressing,
        ))
    }
}

/// READ (12) of `blocks` 2048-byte blocks at `lba` with FUA = 1 (DPO and
/// Streaming zero).
pub fn read12_fua(lba: u32, blocks: u32) -> MmcCommand {
    let [l0, l1, l2, l3] = lba.to_be_bytes();
    let [n0, n1, n2, n3] = blocks.to_be_bytes();
    MmcCommand::from_cdb(&[0xa8, 0x08, l0, l1, l2, l3, n0, n1, n2, n3, 0, 0]).expect("12 bytes")
}

/// SBC READ (16) of `blocks` blocks at `lba` (RDPROTECT, DPO, FUA, group 0).
pub fn read16(lba: u64, blocks: u32) -> MmcCommand {
    let l = lba.to_be_bytes();
    let n = blocks.to_be_bytes();
    MmcCommand::from_cdb(&[
        OP_READ16, 0, l[0], l[1], l[2], l[3], l[4], l[5], l[6], l[7], n[0], n[1], n[2], n[3], 0, 0,
    ])
    .expect("16 bytes")
}

const fn read_entry(
    name: &'static str,
    source: &'static str,
    opcode: u8,
    cdb_len: u8,
    shape: MmcShape,
) -> AllowEntry {
    AllowEntry {
        name,
        effect: Effect::Read,
        source,
        matcher: Matcher::Mmc {
            opcode,
            cdb_len,
            shape,
        },
    }
}

const FUA_ENTRIES: [AllowEntry; 1] = [read_entry(
    "READ (12) FUA",
    "MMC-6 6.15 READ (12) (A8h) with FUA=1, DPO=0, Streaming=0 (6.14.2.3: read from the \
     medium); sent only to ROM or finalized media",
    0xa8,
    12,
    MmcShape::Read12Fua,
)];

const OMNI_ENTRIES: [AllowEntry; 1] = [read_entry(
    "OMNIDRIVE READ DISC RAW",
    "OmniDrive wiki 'Custom ATAPI Commands': READ DISC RAW (C0h), LBA addressing; sent only \
     to a drive identified as OmniDrive",
    OP_OMNI_READ_DISC_RAW,
    12,
    MmcShape::OmniReadDiscRaw,
)];

const SBC_ENTRIES: [AllowEntry; 1] = [read_entry(
    "READ (16)",
    "SBC-3 5.13 READ (16) (88h), RDPROTECT=DPO=FUA=0, group number 0",
    OP_READ16,
    16,
    MmcShape::Read16,
)];

/// READ (12) with FUA = 1.
pub static FUA_LIST: &[AllowEntry] = &FUA_ENTRIES;
/// OmniDrive READ DISC RAW.
pub static OMNIDRIVE_LIST: &[AllowEntry] = &OMNI_ENTRIES;
/// SBC READ (16) for disks.
pub static SBC_LIST: &[AllowEntry] = &SBC_ENTRIES;

const fn all_read(entries: &[AllowEntry]) -> bool {
    let mut i = 0;
    while i < entries.len() {
        if !matches!(entries[i].effect, Effect::Read) || entries[i].source.is_empty() {
            return false;
        }
        i += 1;
    }
    true
}
const _: () = assert!(all_read(&FUA_ENTRIES) && all_read(&OMNI_ENTRIES) && all_read(&SBC_ENTRIES));

fn be32(c: &[u8], i: usize) -> usize {
    u32::from_be_bytes([c[i], c[i + 1], c[i + 2], c[i + 3]]) as usize
}

fn blocks_eq(blocks: usize, per: usize, buf_len: usize) -> Result<(), String> {
    if blocks == 0 {
        return Err("transfer length 0".into());
    }
    match blocks.checked_mul(per) {
        Some(n) if n == buf_len && n <= MAX_MMC_TRANSFER => Ok(()),
        _ => Err(format!(
            "{blocks} blocks of {per} bytes do not match the {buf_len}-byte buffer (at most \
             {MAX_MMC_TRANSFER} bytes)"
        )),
    }
}

/// Validates every field of an extension command against `buf_len`.
fn check_shape(shape: MmcShape, c: &[u8], buf_len: usize) -> Result<(), String> {
    if c[c.len() - 1] != 0 {
        return Err("control byte must be zero".into());
    }
    match shape {
        MmcShape::Read12Fua => {
            if c[1] != 0x08 || c[10] != 0 {
                return Err("only FUA may be set (DPO, Streaming and reserved bits zero)".into());
            }
            blocks_eq(be32(c, 6), MMC_BLOCK, buf_len)
        }
        MmcShape::OmniReadDiscRaw => {
            let (req, _, blocks, raw_addressing) =
                OmniRead::from_cdb(c).ok_or("Disc Type 3 or Sub-Channels 3 is not defined")?;
            if c[1] & 0xe0 != 0 || c[10] & 0xf8 != 0 {
                return Err("restricted and reserved bits must be zero".into());
            }
            if raw_addressing {
                return Err("only LBA addressing is listed (Raw Addressing = 0)".into());
            }
            match req.disc {
                OmniDisc::Cd if req.descramble => {
                    return Err("CD sectors cannot be descrambled".into())
                }
                OmniDisc::Dvd | OmniDisc::Bd if req.c2 || !req.sub.is_empty() => {
                    return Err("C2 and sub-channels are CD only".into())
                }
                _ => {}
            }
            blocks_eq(blocks as usize, req.wire_len(), buf_len)
        }
        MmcShape::Read16 => {
            if c[1] != 0 || c[14] != 0 {
                return Err("RDPROTECT, DPO, FUA and group number must be zero".into());
            }
            let blocks = be32(c, 10);
            if blocks == 0 || !buf_len.is_multiple_of(blocks) {
                return Err(format!(
                    "{blocks} blocks do not divide the {buf_len}-byte buffer"
                ));
            }
            let per = buf_len / blocks;
            if ![512, 1024, 2048, 4096].contains(&per) {
                return Err(format!("{per}-byte blocks are not listed"));
            }
            blocks_eq(blocks, per, buf_len)
        }
        _ => Err("not an extension command".into()),
    }
}

/// Looks `cmd` up in one extension table, applies the default (read-only)
/// policy, then validates every field. Nothing is sent on an error.
pub(crate) fn check(
    table: &'static [AllowEntry],
    cmd: &MmcCommand,
    buf_len: usize,
) -> Result<Checked, TransportError> {
    let entry = table
        .iter()
        .find(|e| {
            matches!(e.matcher, Matcher::Mmc { opcode, cdb_len, .. }
                if opcode == cmd.opcode() && usize::from(cdb_len) == cmd.cdb().len())
        })
        .ok_or_else(|| {
            let refused: Result<(), Refused> =
                Policy::default().check("unlisted extension command", Effect::Unknown);
            match refused {
                Err(refused) => TransportError::Refused {
                    refused,
                    detail: format!("{cmd:?}"),
                },
                Ok(()) => TransportError::BadRequest(format!("not allow-listed: {cmd:?}")),
            }
        })?;
    Policy::default()
        .check(entry.name, entry.effect)
        .map_err(|refused| TransportError::Refused {
            refused,
            detail: entry.source.to_string(),
        })?;
    let Matcher::Mmc { shape, .. } = entry.matcher else {
        return Err(TransportError::BadRequest("matcher kind mismatch".into()));
    };
    check_shape(shape, cmd.cdb(), buf_len)
        .map_err(|e| TransportError::BadRequest(format!("{}: {e} ({cmd:?})", entry.name)))?;
    Ok(Checked { entry })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MmcDevice, MmcReply, MockTransport};
    use crate::Transport;

    struct Echo;
    impl MmcDevice for Echo {
        fn execute(&mut self, _cdb: &[u8], buf: &mut [u8]) -> MmcReply {
            buf.fill(0x5a);
            MmcReply::Good {
                transferred: buf.len(),
            }
        }
    }

    #[test]
    fn mmc_in_never_sends_extension_commands() {
        let mut t = MockTransport::new().with_mmc(Echo);
        let mut b = vec![0u8; 2048];
        assert!(t.mmc_in(&read12_fua(0, 1), &mut b).is_err());
        let o = OmniRead {
            disc: OmniDisc::Dvd,
            descramble: true,
            fua: false,
            c2: false,
            sub: OmniSub::None,
        };
        let mut b = vec![0u8; OMNI_DVD_RAW];
        assert!(t.mmc_in(&o.command(0, 1), &mut b).is_err());
        let mut b = vec![0u8; 512];
        assert!(t.mmc_in(&read16(0, 1), &mut b).is_err());
        assert_eq!(t.io_count(), 0);
    }

    #[test]
    fn fua_read_is_checked_and_sent() {
        let mut t = MockTransport::new().with_mmc(Echo);
        let mut b = vec![0u8; 4096];
        t.mmc_read_fua(&read12_fua(7, 2), &mut b).unwrap();
        assert_eq!(t.sent(), ["READ (12) FUA"]);
        // DPO, Streaming, a size mismatch, plain READ (12): refused before I/O.
        for cdb in [
            [0xa8, 0x18, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0],
            [0xa8, 0x08, 0, 0, 0, 7, 0, 0, 0, 2, 0x80, 0],
            [0xa8, 0x08, 0, 0, 0, 7, 0, 0, 0, 3, 0, 0],
            [0xa8, 0x00, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0],
        ] {
            let c = MmcCommand::from_cdb(&cdb).unwrap();
            assert!(t.mmc_read_fua(&c, &mut b).is_err(), "{c:?}");
        }
        assert_eq!(t.io_count(), 1);
    }

    #[test]
    fn omnidrive_fields_follow_the_wiki() {
        let o = OmniRead {
            disc: OmniDisc::Bd,
            descramble: true,
            fua: true,
            c2: false,
            sub: OmniSub::None,
        };
        let c = o.command(0x0102_0304, 2);
        assert_eq!(
            c.cdb(),
            [0xc0, 0x1a, 1, 2, 3, 4, 0, 0, 0, 2, 0, 0],
            "descramble bit 4, FUA bit 3, disc type 2"
        );
        assert_eq!(
            OmniRead::from_cdb(c.cdb()),
            Some((o, 0x0102_0304, 2, false))
        );
        let cd = OmniRead {
            disc: OmniDisc::Cd,
            descramble: false,
            fua: false,
            c2: true,
            sub: OmniSub::SubQ,
        };
        assert_eq!(cd.command(0, 1).cdb()[10], 0x06, "C2 bit 2, Sub-Q 2");
        assert_eq!(cd.wire_len(), 2352 + 294 + 16);

        let mut t = MockTransport::new().with_mmc(Echo);
        let mut b = vec![0u8; 2 * OMNI_BD_RAW];
        t.mmc_vendor_in(VendorCommandSet::OmniDrive, &c, &mut b)
            .unwrap();
        // CD descramble, DVD C2, raw addressing, restricted bits, wrong size.
        let bad = [
            [0xc0, 0x10, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0],
            [0xc0, 0x01, 0, 0, 0, 0, 0, 0, 0, 1, 0x04, 0],
            [0xc0, 0x05, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0],
            [0xc0, 0x21, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0],
            [0xc0, 0x03, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0],
        ];
        for cdb in bad {
            let c = MmcCommand::from_cdb(&cdb).unwrap();
            let mut b = vec![0u8; OMNI_DVD_RAW];
            assert!(
                t.mmc_vendor_in(VendorCommandSet::OmniDrive, &c, &mut b)
                    .is_err(),
                "{c:?}"
            );
        }
        assert_eq!(t.io_count(), 1);
    }

    #[test]
    fn read16_needs_whole_listed_blocks() {
        let mut t = MockTransport::new().with_mmc(Echo);
        let mut b = vec![0u8; 8 * 512];
        t.scsi_read16(&read16(1 << 33, 8), &mut b, 2000).unwrap();
        let mut odd = vec![0u8; 8 * 520];
        assert!(t.scsi_read16(&read16(0, 8), &mut odd, 2000).is_err());
        let fua =
            MmcCommand::from_cdb(&[0x88, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0]).unwrap();
        let mut one = vec![0u8; 512];
        assert!(t.scsi_read16(&fua, &mut one, 2000).is_err());
        assert_eq!(t.io_count(), 1);
    }
}
