// SPDX-License-Identifier: GPL-3.0-or-later
//! Test emulation of drive extensions: OmniDrive's READ DISC RAW (C0h) and a
//! drive cache that only a FUA read gets past.
//!
//! [`ExtDrive`] wraps a [`SharedDrive`] and executes these itself, passing every
//! other command to the drive:
//!
//! - **READ DISC RAW** (when `omnidrive` is set), with the fields of the
//!   OmniDrive wiki as `drivesalvage-transport::allow_ext` reads them: CD
//!   sectors as READ CD returns them (2352 bytes, then 294 bytes of C2 pointers
//!   when bit 2 of byte 10 is set, then 96 bytes of raw P-W or 16 bytes of
//!   formatted Q); DVD sectors (descrambled only) as 2064-byte ECMA-267 data
//!   frames built from the user data (`drivesalvage-merge::dvd::build`); BD
//!   sectors (descrambled only) as 2070 bytes: the 2048 bytes of user data and
//!   22 zero bytes. The BD layout is not documented publicly; this emulation
//!   only gives the reader the right lengths. Raw (PSN) addressing and
//!   scrambled DVD/BD reads are refused (INVALID FIELD IN CDB). The sector
//!   failures of [`crate::DriveStateModel::conditional`] apply at the drive's
//!   default speed and retry count.
//! - **FUA-only sectors** (`fua_only`): READ (10), READ (12) and READ DISC RAW
//!   of these LBAs fail with UNRECOVERED READ ERROR unless FUA is set, like a
//!   drive that keeps serving a failed read from its cache.
//!
//! Provenance: original code; the OmniDrive README
//! (https://github.com/RibShark/OmniDrive) and wiki page "Custom ATAPI
//! Commands" (https://github.com/RibShark/OmniDrive/wiki/Custom-ATAPI-Commands);
//! MMC-6 6.15 for FUA. No firmware or vendor tool was consulted.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use drivesalvage_formats::subq;
use drivesalvage_transport::allow_ext::{OmniDisc, OmniRead, OmniSub, OMNI_BD_RAW};
use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};

use crate::adapter::SharedDrive;
use crate::medium::{MediaKind, C2_LEN};
use crate::readcd::formatted_q;
use crate::sense::{Completion, Sense};
use crate::state::max_speed;

/// Commands an [`ExtDrive`] executed itself; shared with its clones.
#[derive(Debug, Default)]
pub struct ExtCounters {
    /// READ DISC RAW commands accepted.
    pub omni: Cell<u64>,
    /// Reads with FUA set.
    pub fua: Cell<u64>,
}

/// A drive with test extensions.
#[derive(Debug, Clone)]
pub struct ExtDrive {
    pub drive: SharedDrive,
    /// Answer READ DISC RAW (C0h).
    pub omnidrive: bool,
    /// LBAs that read only with FUA.
    pub fua_only: Vec<Range<i64>>,
    pub counters: Rc<ExtCounters>,
}

impl ExtDrive {
    pub fn new(drive: SharedDrive) -> ExtDrive {
        ExtDrive {
            drive,
            omnidrive: false,
            fua_only: Vec::new(),
            counters: Rc::default(),
        }
    }

    fn count_fua(&self, fua: bool) {
        if fua {
            self.counters.fua.set(self.counters.fua.get() + 1);
        }
    }

    fn fua_blocked(&self, lba: i64, count: i64, fua: bool) -> Option<i64> {
        if fua {
            return None;
        }
        (lba..lba + count).find(|l| self.fua_only.iter().any(|r| r.contains(l)))
    }

    fn read_disc_raw(&mut self, cdb: &[u8], buf: &mut [u8]) -> Completion {
        let Some((req, lba, blocks, raw_addressing)) = OmniRead::from_cdb(cdb) else {
            return Completion::check(Sense::INVALID_FIELD, 0);
        };
        if raw_addressing || (req.disc != OmniDisc::Cd && !req.descramble) {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        self.counters.omni.set(self.counters.omni.get() + 1);
        self.count_fua(req.fua);
        // Not ready, a pending unit attention: what TEST UNIT READY says.
        let mut none = [0u8; 0];
        let tur = self.drive.get_mut().command(&[0u8; 6], &mut none);
        if !tur.is_good() {
            return tur;
        }
        let (lba, count) = (i64::from(lba), i64::from(blocks));
        let blocked = self.fua_blocked(lba, count, req.fua);
        let mut d = self.drive.get_mut();
        let model = d.config().drive_state.clone();
        let Some(m) = d.medium_mut() else {
            return Completion::check(Sense::NO_MEDIUM_TRAY_CLOSED, 0);
        };
        let kind = m.kind();
        let matches = match req.disc {
            OmniDisc::Cd => kind.is_cd(),
            OmniDisc::Dvd => kind == MediaKind::DvdRom,
            OmniDisc::Bd => kind == MediaKind::BdRom,
        };
        if !matches {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        if lba + count > m.capacity() {
            return Completion::check(Sense::LBA_OUT_OF_RANGE, 0);
        }
        let (speed, retries) = (max_speed(kind), model.default_read_retry_count);
        let wire = req.wire_len();
        let mut off = 0;
        for l in lba..lba + count {
            if off + wire > buf.len() {
                break;
            }
            if model.read_fails(l, speed, retries) || blocked == Some(l) {
                return Completion::check(Sense::UNRECOVERED_READ.at(l), off);
            }
            let out = &mut buf[off..off + wire];
            match req.disc {
                OmniDisc::Cd => {
                    let s = match m.read_raw(l) {
                        Ok(s) => s,
                        Err(e) => return Completion::check(e, off),
                    };
                    out[..2352].copy_from_slice(&s.data[..]);
                    let mut at = 2352;
                    if req.c2 {
                        match &s.c2 {
                            Some(c) => out[at..at + C2_LEN].copy_from_slice(&c[..]),
                            None => out[at..at + C2_LEN].fill(0),
                        }
                        at += C2_LEN;
                    }
                    match req.sub {
                        OmniSub::None => {}
                        OmniSub::RawPw => {
                            out[at..at + 96].copy_from_slice(&subq::interleave(&s.sub))
                        }
                        OmniSub::SubQ => out[at..at + 16].copy_from_slice(&formatted_q(&s.sub)),
                    }
                }
                OmniDisc::Dvd => {
                    let user = match m.read_user(l) {
                        Ok(u) => u,
                        Err(e) => return Completion::check(e, off),
                    };
                    let Ok(user) = <[u8; 2048]>::try_from(&user[..]) else {
                        return Completion::check(Sense::UNRECOVERED_READ.at(l), off);
                    };
                    out.copy_from_slice(&drivesalvage_merge::dvd::build(l as u32, &user));
                }
                OmniDisc::Bd => {
                    let user = match m.read_user(l) {
                        Ok(u) => u,
                        Err(e) => return Completion::check(e, off),
                    };
                    let n = user.len().min(2048);
                    out[..n].copy_from_slice(&user[..n]);
                    out[n..OMNI_BD_RAW].fill(0);
                }
            }
            off += wire;
        }
        Completion::good(off)
    }
}

impl MmcDevice for ExtDrive {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        match cdb.first() {
            Some(0xC0) if self.omnidrive && cdb.len() == 12 => self.read_disc_raw(cdb, buf).into(),
            Some(&op @ (0x28 | 0xA8)) if cdb.len() >= 10 => {
                let fua = cdb[1] & 0x08 != 0;
                self.count_fua(fua);
                let lba = i64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
                let count = if op == 0x28 {
                    i64::from(u16::from_be_bytes([cdb[7], cdb[8]]))
                } else if cdb.len() >= 12 {
                    i64::from(u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]]))
                } else {
                    0
                };
                if let Some(l) = self.fua_blocked(lba, count, fua) {
                    return Completion::check(Sense::UNRECOVERED_READ.at(l), 0).into();
                }
                self.drive.execute(cdb, buf)
            }
            _ => self.drive.execute(cdb, buf),
        }
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        self.drive.execute_out(cdb, data)
    }
}

/// A transport over an extended drive. Keep clones of `drive` and `counters`
/// to change the medium and to count commands.
pub fn in_process_ext(drive: ExtDrive) -> MockTransport {
    MockTransport::new().with_mmc(drive)
}
