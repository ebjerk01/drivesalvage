// SPDX-License-Identifier: GPL-3.0-or-later
//! ATA commands carried by SAT ATA PASS-THROUGH (16), and decoding of the ATA
//! registers the SCSI/ATA Translation Layer returns in sense data.
//!
//! Provenance:
//! - SAT-4 (INCITS 491), ATA PASS-THROUGH (16) command (opcode 85h): byte 1 bits 4:1
//!   PROTOCOL (4 = PIO Data-In), bit 0 EXTEND; byte 2 bit 5 CK_COND, bit 3 T_DIR
//!   (1 = from device), bit 2 BYTE_BLOCK, bits 1:0 T_LENGTH (2 = length in the COUNT
//!   field); bytes 3-4 FEATURES, 5-6 COUNT, 7-12 LBA (bytes 7, 9, 11 hold bits 31:24,
//!   39:32, 47:40; bytes 8, 10, 12 hold bits 7:0, 15:8, 23:16), 13 DEVICE,
//!   14 COMMAND, 15 CONTROL.
//! - SAT-4 ATA Status Return sense data descriptor (descriptor code 09h, additional
//!   length 0Ch): byte 2 bit 0 EXTEND, 3 ERROR, 4-5 COUNT(15:8, 7:0), 6-11 LBA
//!   (bytes 6, 8, 10 high-order; 7, 9, 11 low-order), 12 DEVICE, 13 STATUS; and
//!   the fixed-format alternative (INFORMATION bytes 3-6 = ERROR, STATUS, DEVICE,
//!   COUNT(7:0); COMMAND-SPECIFIC INFORMATION byte 8 bit 7 EXTEND, bytes 9-11
//!   LBA(7:0), LBA(15:8), LBA(23:16)), with ASC/ASCQ 00h/1Dh "ATA pass through
//!   information available".
//! - SPC-4 sense data formats: response codes 70h/71h (fixed) and 72h/73h
//!   (descriptor).
//! - ACS-4 status bits: bit 0 ERR, bit 5 DF (device fault), bit 7 BSY.
//! - Linux `scsi/sg.h`: host_status / driver_status meanings (DRIVER_SENSE = 08h).

use crate::TransportError;

/// An ATA command for PIO data-in transfer. Fields follow ACS-4 register names.
///
/// Any value can be built, but only commands matching [`crate::allow::ALLOW_LIST`]
/// can be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtaCommand {
    pub command: u8,
    pub features: u16,
    /// For PIO data-in through SAT, the transfer length in 512-byte blocks.
    pub count: u16,
    /// 48-bit LBA field.
    pub lba: u64,
    pub device: u8,
    /// A 48-bit (EXT) command.
    pub extend: bool,
}

/// DEVICE value for 28-bit commands: obsolete bits 7 and 5 set, as legacy
/// devices expect.
const DEVICE_28: u8 = 0xa0;
/// DEVICE value for 48-bit commands: bit 6 set.
const DEVICE_48: u8 = 0x40;
/// LBA(23:8) signature that SMART commands carry.
const SMART_LBA: u64 = 0x00c2_4f00;

impl AtaCommand {
    /// IDENTIFY DEVICE (ECh). COUNT = 1 tells the SATL to transfer one block.
    pub const fn identify_device() -> AtaCommand {
        AtaCommand {
            command: 0xec,
            features: 0,
            count: 1,
            lba: 0,
            device: DEVICE_28,
            extend: false,
        }
    }

    /// SMART READ DATA (B0h, FEATURES D0h).
    pub const fn smart_read_data() -> AtaCommand {
        AtaCommand {
            command: 0xb0,
            features: 0xd0,
            count: 1,
            lba: SMART_LBA,
            device: DEVICE_28,
            extend: false,
        }
    }

    /// SMART READ LOG (B0h, FEATURES D5h) of one page of `log`.
    pub const fn smart_read_log(log: u8) -> AtaCommand {
        AtaCommand {
            command: 0xb0,
            features: 0xd5,
            count: 1,
            lba: SMART_LBA | log as u64,
            device: DEVICE_28,
            extend: false,
        }
    }

    /// READ LOG EXT (2Fh): `count` pages of `log` starting at `page`.
    pub const fn read_log_ext(log: u8, page: u16, count: u16) -> AtaCommand {
        let lba = (log as u64) | (((page & 0xff) as u64) << 8) | (((page >> 8) as u64) << 32);
        AtaCommand {
            command: 0x2f,
            features: 0,
            count,
            lba,
            device: DEVICE_48,
            extend: true,
        }
    }

    /// Build the ATA PASS-THROUGH (16) CDB for PIO data-in with CK_COND set.
    pub fn cdb(&self) -> [u8; 16] {
        const PIO_DATA_IN: u8 = 4;
        const CK_COND: u8 = 0x20;
        const T_DIR_IN: u8 = 0x08;
        const BYTE_BLOCK: u8 = 0x04;
        const T_LENGTH_COUNT: u8 = 0x02;
        let ext = self.extend;
        let hi = |v: u64| if ext { v as u8 } else { 0 };
        let l = self.lba;
        [
            0x85,
            (PIO_DATA_IN << 1) | u8::from(ext),
            CK_COND | T_DIR_IN | BYTE_BLOCK | T_LENGTH_COUNT,
            hi(u64::from(self.features >> 8)),
            self.features as u8,
            hi(u64::from(self.count >> 8)),
            self.count as u8,
            hi(l >> 24),
            l as u8,
            hi(l >> 32),
            (l >> 8) as u8,
            hi(l >> 40),
            (l >> 16) as u8,
            self.device,
            self.command,
            0,
        ]
    }
}

/// ATA registers returned by the SATL after a command completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtaRegisters {
    pub error: u8,
    pub status: u8,
    pub device: u8,
    pub count: u16,
    pub lba: u64,
    pub extend: bool,
}

impl AtaRegisters {
    pub const STATUS_ERR: u8 = 0x01;
    pub const STATUS_DF: u8 = 0x20;
    pub const STATUS_BSY: u8 = 0x80;

    /// True if the status reports an error, a device fault, or is still busy.
    pub fn failed(&self) -> bool {
        self.status & (Self::STATUS_ERR | Self::STATUS_DF | Self::STATUS_BSY) != 0
    }
}

/// Result of a successful ATA command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AtaOutcome {
    /// Returned registers, if the SATL honoured CK_COND. Some USB bridges do not.
    pub registers: Option<AtaRegisters>,
}

/// What a sense buffer says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sense {
    /// No sense data.
    Empty,
    /// Sense data with ATA registers.
    Ata {
        key: u8,
        asc: u8,
        ascq: u8,
        regs: AtaRegisters,
    },
    /// Sense data without ATA registers.
    Scsi { key: u8, asc: u8, ascq: u8 },
}

/// Decode SPC fixed or descriptor sense data, extracting SAT ATA registers when
/// present.
pub fn decode_sense(s: &[u8]) -> Sense {
    let Some(&rc) = s.first() else {
        return Sense::Empty;
    };
    match rc & 0x7f {
        0x72 | 0x73 => {
            if s.len() < 8 {
                return Sense::Empty;
            }
            let (key, asc, ascq) = (s[1] & 0x0f, s[2], s[3]);
            let end = (8 + usize::from(s[7])).min(s.len());
            let mut i = 8;
            while i + 2 <= end {
                let code = s[i];
                let len = usize::from(s[i + 1]);
                let d = &s[i..(i + 2 + len).min(end)];
                if code == 0x09 && d.len() >= 14 {
                    let ext = d[2] & 0x01 != 0;
                    // Low-order bytes: LBA(7:0), (15:8), (23:16); high-order bytes
                    // (31:24), (39:32), (47:40) only count with EXTEND.
                    let mut lba =
                        u64::from(d[7]) | (u64::from(d[9]) << 8) | (u64::from(d[11]) << 16);
                    let mut count = u16::from(d[5]);
                    if ext {
                        lba |= (u64::from(d[6]) << 24)
                            | (u64::from(d[8]) << 32)
                            | (u64::from(d[10]) << 40);
                        count |= u16::from(d[4]) << 8;
                    }
                    let regs = AtaRegisters {
                        error: d[3],
                        status: d[13],
                        device: d[12],
                        count,
                        lba,
                        extend: ext,
                    };
                    return Sense::Ata {
                        key,
                        asc,
                        ascq,
                        regs,
                    };
                }
                i += 2 + len;
            }
            Sense::Scsi { key, asc, ascq }
        }
        0x70 | 0x71 => {
            if s.len() < 14 {
                return Sense::Empty;
            }
            let (key, asc, ascq) = (s[2] & 0x0f, s[12], s[13]);
            if (asc, ascq) == (0x00, 0x1d) {
                let regs = AtaRegisters {
                    error: s[3],
                    status: s[4],
                    device: s[5],
                    count: u16::from(s[6]),
                    lba: u64::from(s[9]) | (u64::from(s[10]) << 8) | (u64::from(s[11]) << 16),
                    extend: s[8] & 0x80 != 0,
                };
                Sense::Ata {
                    key,
                    asc,
                    ascq,
                    regs,
                }
            } else {
                Sense::Scsi { key, asc, ascq }
            }
        }
        _ => Sense::Empty,
    }
}

/// Output fields of an SG_IO call that decide success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SgStatus {
    pub scsi_status: u8,
    pub host_status: u16,
    pub driver_status: u16,
    pub resid: i32,
}

const SCSI_GOOD: u8 = 0x00;
const SCSI_CHECK_CONDITION: u8 = 0x02;
const KEY_NO_SENSE: u8 = 0x0;
const KEY_RECOVERED: u8 = 0x1;

/// Decide the outcome of an ATA PASS-THROUGH command from the SG_IO status, the
/// sense buffer and the residual count.
pub fn evaluate(
    st: &SgStatus,
    sense: &[u8],
    expected_len: usize,
) -> Result<AtaOutcome, TransportError> {
    // DRIVER_SENSE (08h) only says sense data is present; low bits are errors.
    if st.host_status != 0 || st.driver_status & 0x07 != 0 {
        return Err(TransportError::Host {
            scsi_status: st.scsi_status,
            host_status: st.host_status,
            driver_status: st.driver_status,
        });
    }
    let registers = match decode_sense(sense) {
        Sense::Ata {
            key,
            asc,
            ascq,
            regs,
        } => {
            if regs.failed() {
                return Err(TransportError::Ata(regs));
            }
            if key != KEY_NO_SENSE && key != KEY_RECOVERED {
                return Err(TransportError::Sense { key, asc, ascq });
            }
            Some(regs)
        }
        Sense::Scsi { key, asc, ascq } => {
            if key != KEY_NO_SENSE && key != KEY_RECOVERED {
                return Err(TransportError::Sense { key, asc, ascq });
            }
            None
        }
        Sense::Empty => {
            if st.scsi_status != SCSI_GOOD {
                return Err(TransportError::Host {
                    scsi_status: st.scsi_status,
                    host_status: st.host_status,
                    driver_status: st.driver_status,
                });
            }
            None
        }
    };
    if st.scsi_status != SCSI_GOOD && st.scsi_status != SCSI_CHECK_CONDITION {
        return Err(TransportError::Host {
            scsi_status: st.scsi_status,
            host_status: st.host_status,
            driver_status: st.driver_status,
        });
    }
    if st.resid != 0 {
        let resid = usize::try_from(st.resid).unwrap_or(expected_len);
        return Err(TransportError::ShortTransfer {
            expected: expected_len,
            got: expected_len.saturating_sub(resid),
        });
    }
    Ok(AtaOutcome { registers })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identify_cdb() {
        let c = AtaCommand::identify_device().cdb();
        assert_eq!(
            c,
            [0x85, 0x08, 0x2e, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xa0, 0xec, 0]
        );
    }

    #[test]
    fn smart_cdbs_carry_signature() {
        let c = AtaCommand::smart_read_data().cdb();
        assert_eq!(
            (c[4], c[6], c[8], c[10], c[12], c[14]),
            (0xd0, 1, 0, 0x4f, 0xc2, 0xb0)
        );
        let c = AtaCommand::smart_read_log(0x06).cdb();
        assert_eq!((c[4], c[8], c[10], c[12]), (0xd5, 0x06, 0x4f, 0xc2));
    }

    #[test]
    fn read_log_ext_cdb_places_page_bytes() {
        let c = AtaCommand::read_log_ext(0x04, 0x0102, 1).cdb();
        assert_eq!(c[1], 0x09, "PIO data-in + EXTEND");
        assert_eq!(c[8], 0x04, "log address in LBA(7:0)");
        assert_eq!(c[10], 0x02, "page (7:0) in LBA(15:8)");
        assert_eq!(c[9], 0x01, "page (15:8) in LBA(39:32)");
        assert_eq!((c[7], c[11], c[12]), (0, 0, 0));
        assert_eq!((c[5], c[6]), (0, 1));
        assert_eq!(c[13], 0x40);
        assert_eq!(c[14], 0x2f);
    }

    fn descriptor_sense(status: u8, error: u8, ext: bool) -> Vec<u8> {
        let mut s = vec![0x72, 0x01, 0x00, 0x1d, 0, 0, 0, 14];
        s.extend_from_slice(&[
            0x09,
            0x0c,
            u8::from(ext),
            error,
            0x00,
            0x01, // count
            0x00,
            0x11, // LBA 31:24 / 7:0
            0x00,
            0x22, // LBA 39:32 / 15:8
            0x00,
            0x33, // LBA 47:40 / 23:16
            0x40,
            status,
        ]);
        s
    }

    #[test]
    fn decodes_descriptor_ata_return() {
        match decode_sense(&descriptor_sense(0x50, 0, false)) {
            Sense::Ata {
                key,
                asc,
                ascq,
                regs,
            } => {
                assert_eq!((key, asc, ascq), (1, 0, 0x1d));
                assert_eq!(regs.status, 0x50);
                assert_eq!(regs.count, 1);
                assert_eq!(regs.lba, 0x33_2211);
                assert!(!regs.failed());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decodes_descriptor_ext_lba() {
        let mut s = descriptor_sense(0x50, 0, true);
        // High bytes: LBA 31:24 = AA, 39:32 = BB, 47:40 = CC.
        s[8 + 6] = 0xaa;
        s[8 + 8] = 0xbb;
        s[8 + 10] = 0xcc;
        let Sense::Ata { regs, .. } = decode_sense(&s) else {
            panic!()
        };
        assert_eq!(regs.lba, 0xccbb_aa33_2211);
    }

    #[test]
    fn decodes_fixed_ata_return() {
        let mut s = vec![0u8; 18];
        s[0] = 0x70;
        s[2] = 0x01;
        s[3] = 0x04; // error: ABRT
        s[4] = 0x51; // status: DRDY|DSC|ERR
        s[5] = 0xa0;
        s[6] = 0x01;
        s[7] = 10;
        s[9] = 0x06;
        s[12] = 0x00;
        s[13] = 0x1d;
        let Sense::Ata { regs, .. } = decode_sense(&s) else {
            panic!()
        };
        assert_eq!((regs.error, regs.status), (0x04, 0x51));
        assert!(regs.failed());
    }

    #[test]
    fn decode_garbage_and_truncated() {
        assert_eq!(decode_sense(&[]), Sense::Empty);
        assert_eq!(decode_sense(&[0x72, 0x05]), Sense::Empty);
        assert_eq!(decode_sense(&[0x00; 32]), Sense::Empty);
        // Descriptor header claims more than the buffer holds.
        let mut s = descriptor_sense(0x50, 0, false);
        s.truncate(12);
        assert!(matches!(decode_sense(&s), Sense::Scsi { .. }));
        // Illegal request, invalid opcode (bridge without pass-through support).
        let s = [0x70, 0, 0x05, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x20, 0x00];
        assert_eq!(
            decode_sense(&s),
            Sense::Scsi {
                key: 5,
                asc: 0x20,
                ascq: 0
            }
        );
    }

    fn check_condition() -> SgStatus {
        SgStatus {
            scsi_status: SCSI_CHECK_CONDITION,
            driver_status: 0x08,
            ..SgStatus::default()
        }
    }

    #[test]
    fn evaluate_success_and_errors() {
        let ok = evaluate(&check_condition(), &descriptor_sense(0x50, 0, false), 512).unwrap();
        assert_eq!(ok.registers.unwrap().status, 0x50);

        let err = evaluate(
            &check_condition(),
            &descriptor_sense(0x51, 0x04, false),
            512,
        );
        assert!(matches!(err, Err(TransportError::Ata(r)) if r.error == 0x04));

        let df = evaluate(&check_condition(), &descriptor_sense(0x70, 0, false), 512);
        assert!(matches!(df, Err(TransportError::Ata(_))));

        // Bridge ignored CK_COND: GOOD status and no sense is accepted without registers.
        let good = evaluate(&SgStatus::default(), &[], 512).unwrap();
        assert_eq!(good.registers, None);

        let host = SgStatus {
            host_status: 0x03,
            ..SgStatus::default()
        };
        assert!(matches!(
            evaluate(&host, &[], 512),
            Err(TransportError::Host { .. })
        ));

        let ill = [0x70, 0, 0x05, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x20, 0x00];
        assert!(matches!(
            evaluate(&check_condition(), &ill, 512),
            Err(TransportError::Sense { key: 5, .. })
        ));

        let short = SgStatus {
            resid: 256,
            ..check_condition()
        };
        assert!(matches!(
            evaluate(&short, &descriptor_sense(0x50, 0, false), 512),
            Err(TransportError::ShortTransfer {
                expected: 512,
                got: 256
            })
        ));

        // CHECK CONDITION without any sense data is not trusted.
        assert!(evaluate(&check_condition(), &[], 512).is_err());
    }
}
