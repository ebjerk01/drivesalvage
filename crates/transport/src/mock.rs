// SPDX-License-Identifier: GPL-3.0-or-later
//! A mock transport for tests: replays canned replies and records which commands
//! reached the "device".
//!
//! Provenance: original test scaffolding; no standard content beyond the ATA ABRT
//! error and NVMe Invalid Field status used as defaults (ACS-4, NVMe Base 2.0).

use std::fmt;

use crate::ata::{AtaCommand, AtaOutcome, AtaRegisters, SgStatus};
use crate::mmc::{self, MmcCommand, MmcOutcome};
use crate::nvme::{NvmeAdminCommand, NvmeOutcome};
use crate::sealed::Checked;
use crate::{Transport, TransportError};

/// What a simulated MMC device answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MmcReply {
    /// GOOD status; the first `transferred` bytes of the buffer were filled.
    Good { transferred: usize },
    /// CHECK CONDITION with this sense data, after `transferred` bytes.
    Check { sense: Vec<u8>, transferred: usize },
}

impl MmcReply {
    /// CHECK CONDITION with fixed-format sense `key/asc/ascq`, no data.
    pub fn sense(key: u8, asc: u8, ascq: u8) -> MmcReply {
        MmcReply::Check {
            sense: mmc::fixed_sense(key, asc, ascq, None),
            transferred: 0,
        }
    }
}

/// A simulated optical drive. It only ever sees commands that passed the MMC
/// allow-list. The reply goes through the same status/sense/residual evaluation
/// as a real SG_IO reply ([`mmc::evaluate`]).
pub trait MmcDevice {
    /// Executes `cdb`, filling `buf` (empty for no-data commands).
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply;

    /// Executes a drive-state command with the parameter list `data` (empty for
    /// no-data commands). By default the device does not know the command:
    /// ILLEGAL REQUEST, INVALID COMMAND OPERATION CODE.
    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        let _ = (cdb, data);
        MmcReply::sense(mmc::KEY_ILLEGAL_REQUEST, 0x20, 0x00)
    }
}

struct MmcSlot(Box<dyn MmcDevice>);

impl fmt::Debug for MmcSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MmcDevice")
    }
}

/// A canned reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockReply {
    /// Success with this data. Shorter data produces a short-transfer error.
    Data(Vec<u8>),
    /// The ATA device completes with these status and error registers.
    AtaError { status: u8, error: u8 },
    /// The NVMe controller completes with this status field (phase tag removed).
    NvmeStatus(u16),
}

/// Mock device. Commands without a canned reply fail as the device would for an
/// unsupported command (ATA ABRT, NVMe Invalid Field in Command).
#[derive(Debug, Default)]
pub struct MockTransport {
    ata: Vec<(AtaCommand, MockReply)>,
    nvme: Vec<(NvmeAdminCommand, MockReply)>,
    mmc: Option<MmcSlot>,
    sent: Vec<&'static str>,
    data_out: Vec<(&'static str, Vec<u8>, Vec<u8>)>,
}

impl MockTransport {
    pub fn new() -> MockTransport {
        MockTransport::default()
    }

    pub fn on_ata(mut self, cmd: AtaCommand, reply: MockReply) -> MockTransport {
        self.ata.push((cmd, reply));
        self
    }

    pub fn on_nvme(mut self, cmd: NvmeAdminCommand, reply: MockReply) -> MockTransport {
        self.nvme.push((cmd, reply));
        self
    }

    /// Answer MMC commands with a simulated device. Without one, every MMC command
    /// fails with ILLEGAL REQUEST / INVALID COMMAND OPERATION CODE.
    pub fn with_mmc(mut self, dev: impl MmcDevice + 'static) -> MockTransport {
        self.mmc = Some(MmcSlot(Box::new(dev)));
        self
    }

    /// Allow-list names of the commands that passed the policy and reached the
    /// mock device, in order.
    pub fn sent(&self) -> &[&'static str] {
        &self.sent
    }

    /// Drive-state commands that reached the mock device, in order: allow-list
    /// name, CDB and parameter list.
    pub fn data_out(&self) -> &[(&'static str, Vec<u8>, Vec<u8>)] {
        &self.data_out
    }

    /// Number of commands that reached the mock device.
    pub fn io_count(&self) -> usize {
        self.sent.len()
    }
}

fn fill(reply: Option<&MockReply>, buf: &mut [u8]) -> Result<(), MockReply> {
    match reply {
        Some(MockReply::Data(d)) => {
            let n = d.len().min(buf.len());
            buf[..n].copy_from_slice(&d[..n]);
            if n < buf.len() {
                Err(MockReply::Data(vec![0; n]))
            } else {
                Ok(())
            }
        }
        Some(other) => Err(other.clone()),
        None => Err(MockReply::AtaError {
            status: 0x51,
            error: 0x04,
        }),
    }
}

impl Transport for MockTransport {
    fn raw_ata_pio_in(
        &mut self,
        proof: Checked,
        cmd: &AtaCommand,
        buf: &mut [u8],
    ) -> Result<AtaOutcome, TransportError> {
        self.sent.push(proof.entry().name);
        let reply = self.ata.iter().find(|(c, _)| c == cmd).map(|(_, r)| r);
        let ok_regs = AtaRegisters {
            error: 0,
            status: 0x50,
            device: cmd.device,
            count: 0,
            lba: 0,
            extend: cmd.extend,
        };
        match fill(reply, buf) {
            Ok(()) => Ok(AtaOutcome {
                registers: Some(ok_regs),
            }),
            Err(MockReply::Data(d)) => Err(TransportError::ShortTransfer {
                expected: buf.len(),
                got: d.len(),
            }),
            Err(MockReply::AtaError { status, error }) => Err(TransportError::Ata(AtaRegisters {
                status,
                error,
                ..ok_regs
            })),
            Err(MockReply::NvmeStatus(_)) => Err(TransportError::NotSupported(
                "NVMe reply for an ATA command",
            )),
        }
    }

    fn raw_nvme_admin(
        &mut self,
        proof: Checked,
        cmd: &NvmeAdminCommand,
        buf: &mut [u8],
    ) -> Result<NvmeOutcome, TransportError> {
        self.sent.push(proof.entry().name);
        let reply = self.nvme.iter().find(|(c, _)| c == cmd).map(|(_, r)| r);
        match fill(reply, buf) {
            Ok(()) => Ok(NvmeOutcome { result: 0 }),
            Err(MockReply::Data(d)) => Err(TransportError::ShortTransfer {
                expected: buf.len(),
                got: d.len(),
            }),
            Err(MockReply::NvmeStatus(status)) => Err(TransportError::Nvme { status }),
            // No reply registered: Invalid Field in Command (SCT 0, SC 02h), DNR.
            Err(MockReply::AtaError { .. }) => Err(TransportError::Nvme { status: 0x4002 }),
        }
    }

    fn raw_mmc_in(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        buf: &mut [u8],
        exact: bool,
    ) -> Result<MmcOutcome, TransportError> {
        self.sent.push(proof.entry().name);
        let reply = match &mut self.mmc {
            Some(dev) => dev.0.execute(cmd.cdb(), buf),
            None => MmcReply::sense(mmc::KEY_ILLEGAL_REQUEST, 0x20, 0x00),
        };
        let (scsi_status, driver_status, sense, transferred) = match reply {
            MmcReply::Good { transferred } => (0x00, 0, Vec::new(), transferred),
            MmcReply::Check { sense, transferred } => (0x02, 0x08, sense, transferred),
        };
        let st = SgStatus {
            scsi_status,
            host_status: 0,
            driver_status,
            resid: i32::try_from(buf.len().saturating_sub(transferred)).unwrap_or(i32::MAX),
        };
        mmc::evaluate(&st, &sense, buf.len(), exact)
    }

    fn raw_scsi_in(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        buf: &mut [u8],
        _timeout_ms: u32,
    ) -> Result<MmcOutcome, TransportError> {
        self.raw_mmc_in(proof, cmd, buf, true)
    }

    fn raw_scsi_cmd(
        &mut self,
        proof: Checked,
        _target: crate::ScsiTarget,
        cmd: &MmcCommand,
        buf: &mut [u8],
        _timeout_ms: u32,
    ) -> Result<crate::ScsiResponse, TransportError> {
        self.sent.push(proof.entry().name);
        let reply = match &mut self.mmc {
            Some(dev) => dev.0.execute(cmd.cdb(), buf),
            None => MmcReply::sense(mmc::KEY_ILLEGAL_REQUEST, 0x20, 0x00),
        };
        Ok(match reply {
            MmcReply::Good { transferred } => crate::ScsiResponse {
                status: 0,
                transferred: transferred.min(buf.len()),
                sense_bytes: Vec::new(),
            },
            MmcReply::Check { sense, transferred } => crate::ScsiResponse {
                status: 2,
                transferred: transferred.min(buf.len()),
                sense_bytes: sense,
            },
        })
    }

    fn raw_mmc_out(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        data: &[u8],
    ) -> Result<MmcOutcome, TransportError> {
        let name = proof.entry().name;
        self.sent.push(name);
        self.data_out
            .push((name, cmd.cdb().to_vec(), data.to_vec()));
        let reply = match &mut self.mmc {
            Some(dev) => dev.0.execute_out(cmd.cdb(), data),
            None => MmcReply::sense(mmc::KEY_ILLEGAL_REQUEST, 0x20, 0x00),
        };
        let (scsi_status, driver_status, sense) = match reply {
            MmcReply::Good { .. } => (0x00, 0, Vec::new()),
            MmcReply::Check { sense, .. } => (0x02, 0x08, sense),
        };
        let st = SgStatus {
            scsi_status,
            host_status: 0,
            driver_status,
            resid: 0,
        };
        mmc::evaluate(&st, &sense, data.len(), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_and_records() {
        let mut t = MockTransport::new()
            .on_ata(AtaCommand::identify_device(), MockReply::Data(vec![7; 512]))
            .on_nvme(
                NvmeAdminCommand::identify(0x01, 0),
                MockReply::NvmeStatus(0x0002),
            );
        let mut b = [0u8; 512];
        t.ata_pio_in(&AtaCommand::identify_device(), &mut b)
            .unwrap();
        assert_eq!(b[511], 7);
        let e = t.ata_pio_in(&AtaCommand::smart_read_data(), &mut b);
        assert!(matches!(e, Err(TransportError::Ata(r)) if r.error == 0x04));
        let mut n = [0u8; 4096];
        let e = t.nvme_admin(&NvmeAdminCommand::identify(0x01, 0), &mut n);
        assert!(matches!(e, Err(TransportError::Nvme { status: 2 })));
        assert_eq!(
            t.sent(),
            &[
                "IDENTIFY DEVICE",
                "SMART READ DATA",
                "NVMe Identify Controller"
            ]
        );
    }

    struct Echo;
    impl MmcDevice for Echo {
        fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
            match cdb[0] {
                0x12 => {
                    buf.fill(0x41);
                    MmcReply::Good { transferred: 36 }
                }
                0x28 => MmcReply::sense(3, 0x11, 0x00),
                _ => MmcReply::Good { transferred: 0 },
            }
        }
    }

    #[test]
    fn mmc_device_replies_are_evaluated() {
        let mut t = MockTransport::new().with_mmc(Echo);
        let mut b = [0u8; 96];
        let r = t.mmc_in(&MmcCommand::inquiry(96), &mut b).unwrap();
        assert_eq!(r.transferred, 36);
        let mut d = [0u8; 2048];
        let e = t.mmc_in(&MmcCommand::read10(5, 1), &mut d);
        assert!(matches!(
            e,
            Err(TransportError::Sense {
                key: 3,
                asc: 0x11,
                ..
            })
        ));
        // A read that returns less than asked is a short transfer.
        let e = t.mmc_in(&MmcCommand::read12(5, 1), &mut d);
        assert!(matches!(e, Err(TransportError::ShortTransfer { .. })));
        t.mmc_in(&MmcCommand::test_unit_ready(), &mut []).unwrap();
        assert_eq!(
            t.sent(),
            &["INQUIRY", "READ (10)", "READ (12)", "TEST UNIT READY"]
        );
        // Without a device: invalid opcode.
        let mut t = MockTransport::new();
        let e = t.mmc_in(&MmcCommand::test_unit_ready(), &mut []);
        assert!(matches!(e, Err(TransportError::Sense { key: 5, .. })));
    }

    #[test]
    fn short_data_is_a_short_transfer() {
        let mut t = MockTransport::new()
            .on_ata(AtaCommand::identify_device(), MockReply::Data(vec![1; 100]));
        let mut b = [0u8; 512];
        let e = t.ata_pio_in(&AtaCommand::identify_device(), &mut b);
        assert!(matches!(
            e,
            Err(TransportError::ShortTransfer {
                expected: 512,
                got: 100
            })
        ));
    }
}
