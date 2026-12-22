// SPDX-License-Identifier: GPL-3.0-or-later
//! Sense data the virtual drive reports, and how a command completes.
//!
//! Provenance: SPC-4 (T10/1731-D) 4.5 sense data: fixed format (response code
//! 70h, 18 bytes, INFORMATION valid bit) and descriptor format (72h, information
//! descriptor 00h); sense keys from SPC-4; additional sense codes from MMC-6
//! (T10/1836-D revision 2g) Annex F (Tables F.1-F.8). Original code.

use drivesalvage_transport::mock::MmcReply;

/// Sense key NO SENSE.
pub const NO_SENSE: u8 = 0x0;
/// Sense key NOT READY.
pub const NOT_READY: u8 = 0x2;
/// Sense key MEDIUM ERROR.
pub const MEDIUM_ERROR: u8 = 0x3;
/// Sense key HARDWARE ERROR.
pub const HARDWARE_ERROR: u8 = 0x4;
/// Sense key ILLEGAL REQUEST.
pub const ILLEGAL_REQUEST: u8 = 0x5;
/// Sense key UNIT ATTENTION.
pub const UNIT_ATTENTION: u8 = 0x6;
/// Sense key DATA PROTECT.
pub const DATA_PROTECT: u8 = 0x7;

/// Sense key, additional sense code and qualifier, and the INFORMATION field
/// (the failing LBA of a medium error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sense {
    pub key: u8,
    pub asc: u8,
    pub ascq: u8,
    pub information: Option<u32>,
}

impl Sense {
    /// Sense without an INFORMATION field.
    pub const fn new(key: u8, asc: u8, ascq: u8) -> Sense {
        Sense {
            key,
            asc,
            ascq,
            information: None,
        }
    }

    /// The same sense with INFORMATION set to `lba` (two's complement for
    /// negative addresses, as in the CDB).
    pub const fn at(self, lba: i64) -> Sense {
        Sense {
            information: Some(lba as i32 as u32),
            ..self
        }
    }

    /// NO SENSE, 00h/00h.
    pub const NONE: Sense = Sense::new(NO_SENSE, 0x00, 0x00);
    /// ILLEGAL REQUEST, INVALID COMMAND OPERATION CODE (20h/00h).
    pub const INVALID_OPCODE: Sense = Sense::new(ILLEGAL_REQUEST, 0x20, 0x00);
    /// ILLEGAL REQUEST, LOGICAL BLOCK ADDRESS OUT OF RANGE (21h/00h).
    pub const LBA_OUT_OF_RANGE: Sense = Sense::new(ILLEGAL_REQUEST, 0x21, 0x00);
    /// ILLEGAL REQUEST, INVALID FIELD IN CDB (24h/00h).
    pub const INVALID_FIELD: Sense = Sense::new(ILLEGAL_REQUEST, 0x24, 0x00);
    /// DATA PROTECT, WRITE PROTECTED (27h/00h): every medium here is read-only.
    pub const WRITE_PROTECTED: Sense = Sense::new(DATA_PROTECT, 0x27, 0x00);
    /// ILLEGAL REQUEST, PARAMETER LIST LENGTH ERROR (1Ah/00h).
    pub const PARAMETER_LIST_LENGTH: Sense = Sense::new(ILLEGAL_REQUEST, 0x1a, 0x00);
    /// ILLEGAL REQUEST, INVALID FIELD IN PARAMETER LIST (26h/00h).
    pub const INVALID_FIELD_IN_PARAMETER_LIST: Sense = Sense::new(ILLEGAL_REQUEST, 0x26, 0x00);
    /// ILLEGAL REQUEST, SAVING PARAMETERS NOT SUPPORTED (39h/00h).
    pub const SAVING_NOT_SUPPORTED: Sense = Sense::new(ILLEGAL_REQUEST, 0x39, 0x00);
    /// ILLEGAL REQUEST, MEDIUM REMOVAL PREVENTED (53h/02h).
    pub const REMOVAL_PREVENTED: Sense = Sense::new(ILLEGAL_REQUEST, 0x53, 0x02);
    /// ILLEGAL REQUEST, ILLEGAL MODE FOR THIS TRACK (64h/00h).
    pub const ILLEGAL_MODE: Sense = Sense::new(ILLEGAL_REQUEST, 0x64, 0x00);
    /// NOT READY, MEDIUM NOT PRESENT - TRAY CLOSED (3Ah/01h).
    pub const NO_MEDIUM_TRAY_CLOSED: Sense = Sense::new(NOT_READY, 0x3a, 0x01);
    /// NOT READY, MEDIUM NOT PRESENT - TRAY OPEN (3Ah/02h).
    pub const NO_MEDIUM_TRAY_OPEN: Sense = Sense::new(NOT_READY, 0x3a, 0x02);
    /// UNIT ATTENTION, NOT READY TO READY CHANGE, MEDIUM MAY HAVE CHANGED (28h/00h).
    pub const MEDIUM_CHANGED: Sense = Sense::new(UNIT_ATTENTION, 0x28, 0x00);
    /// UNIT ATTENTION, POWER ON, RESET, OR BUS DEVICE RESET OCCURRED (29h/00h).
    pub const POWER_ON_RESET: Sense = Sense::new(UNIT_ATTENTION, 0x29, 0x00);
    /// MEDIUM ERROR, UNRECOVERED READ ERROR (11h/00h).
    pub const UNRECOVERED_READ: Sense = Sense::new(MEDIUM_ERROR, 0x11, 0x00);
    /// MEDIUM ERROR, L-EC UNCORRECTABLE ERROR (11h/05h).
    pub const LEC_UNCORRECTABLE: Sense = Sense::new(MEDIUM_ERROR, 0x11, 0x05);

    /// Fixed-format sense data (SPC-4 4.5.3): 18 bytes, response code 70h, VALID
    /// and INFORMATION when known.
    pub fn fixed(&self) -> Vec<u8> {
        let mut s = vec![0u8; 18];
        s[0] = 0x70;
        if let Some(info) = self.information {
            s[0] |= 0x80;
            s[3..7].copy_from_slice(&info.to_be_bytes());
        }
        s[2] = self.key & 0x0f;
        s[7] = 10;
        s[12] = self.asc;
        s[13] = self.ascq;
        s
    }

    /// Descriptor-format sense data (SPC-4 4.5.2): response code 72h, with an
    /// information descriptor (00h) when INFORMATION is known.
    pub fn descriptor(&self) -> Vec<u8> {
        let mut s = vec![0x72, self.key & 0x0f, self.asc, self.ascq, 0, 0, 0, 0];
        if let Some(info) = self.information {
            s.extend_from_slice(&[0x00, 0x0a, 0x80, 0]);
            s.extend_from_slice(&u64::from(info).to_be_bytes());
        }
        s[7] = (s.len() - 8) as u8;
        s
    }
}

/// The status a command ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// GOOD.
    Good,
    /// CHECK CONDITION with this sense data (delivered as autosense).
    Check(Sense),
}

/// How a command completed: its status and the bytes placed in the data-in
/// buffer (the rest of the buffer is the residual).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion {
    pub status: Status,
    pub transferred: usize,
}

impl Completion {
    /// GOOD after `transferred` bytes.
    pub fn good(transferred: usize) -> Completion {
        Completion {
            status: Status::Good,
            transferred,
        }
    }

    /// CHECK CONDITION with `sense` after `transferred` bytes.
    pub fn check(sense: Sense, transferred: usize) -> Completion {
        Completion {
            status: Status::Check(sense),
            transferred,
        }
    }

    /// The sense data, if the command ended with CHECK CONDITION.
    pub fn sense(&self) -> Option<Sense> {
        match self.status {
            Status::Good => None,
            Status::Check(s) => Some(s),
        }
    }

    /// Whether the command completed with GOOD status.
    pub fn is_good(&self) -> bool {
        self.status == Status::Good
    }
}

impl From<Completion> for MmcReply {
    fn from(c: Completion) -> MmcReply {
        match c.status {
            Status::Good => MmcReply::Good {
                transferred: c.transferred,
            },
            Status::Check(s) => MmcReply::Check {
                sense: s.fixed(),
                transferred: c.transferred,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_transport::mmc::parse_sense;

    #[test]
    fn sense_formats_round_trip() {
        let s = Sense::UNRECOVERED_READ.at(1234);
        let d = parse_sense(&s.fixed()).unwrap();
        assert_eq!((d.key, d.asc, d.ascq), (3, 0x11, 0));
        assert_eq!(d.information, Some(1234));
        assert!(!d.descriptor);
        let d = parse_sense(&s.descriptor()).unwrap();
        assert!(d.descriptor);
        assert_eq!(
            (d.key, d.asc, d.ascq, d.information),
            (3, 0x11, 0, Some(1234))
        );
        let d = parse_sense(&Sense::INVALID_FIELD.fixed()).unwrap();
        assert_eq!((d.key, d.asc, d.information), (5, 0x24, None));
        // Negative LBAs are reported in two's complement.
        assert_eq!(Sense::UNRECOVERED_READ.at(-1).information, Some(u32::MAX));
    }
}
