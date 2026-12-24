// SPDX-License-Identifier: GPL-3.0-or-later
//! What `identify` and `logs` send, and in which order. Generic over [`Transport`]
//! so that tests can drive it with the mock.
//!
//! Provenance: command sequencing follows the feature bits that ACS-4 IDENTIFY
//! DEVICE data and NVMe Base 2.0 Identify Controller define (SMART supported and
//! enabled, GPL supported, ELPE, number of namespaces). Every command used is in
//! `drivesalvage_transport::allow::ALLOW_LIST`.
//!
//! The sequences keep the command count small: a failing drive should not be asked
//! more than necessary. Nothing here enables SMART, starts a test or clears a log.

use serde::Serialize;

use drivesalvage_core::ata::{
    devstats, logdir, DeviceStatisticsPage, IdentifyDevice, LogDirectory, SelfTestLog, SmartData,
};
use drivesalvage_core::guess::{self, Guess};
use drivesalvage_core::nvme::{
    log as nvlog, ErrorLogEntry, FirmwareSlotLog, IdentifyController, IdentifyNamespace,
    SmartHealthLog,
};
use drivesalvage_transport::nvme as tn;
use drivesalvage_transport::{AtaCommand, NvmeAdminCommand, Transport};

use crate::args::{Interface, Op};

/// A step that failed, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepError {
    pub step: String,
    pub error: String,
}

impl StepError {
    fn new(step: impl Into<String>, e: impl std::fmt::Display) -> StepError {
        StepError {
            step: step.into(),
            error: e.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AtaIdentify {
    pub identify: IdentifyDevice,
    pub controller_guess: Guess,
    /// How the disk is attached when that is not plain SATA (a USB bridge,
    /// from sysfs and `db/bridges.yaml`); set by the live CLI only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NvmeIdentify {
    pub controller: IdentifyController,
    pub pci_vendor_name: Option<&'static str>,
    pub pci_subsystem_vendor_name: Option<&'static str>,
    pub namespace_id: Option<u32>,
    pub namespace: Option<IdentifyNamespace>,
    pub controller_guess: Guess,
    pub errors: Vec<StepError>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AtaLogs {
    pub model: String,
    pub serial: String,
    pub firmware: String,
    pub smart: Option<SmartData>,
    pub self_test_log: Option<SelfTestLog>,
    pub log_directory: Option<LogDirectory>,
    pub device_statistics: Vec<DeviceStatisticsPage>,
    pub notes: Vec<String>,
    pub errors: Vec<StepError>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NvmeLogs {
    pub model: String,
    pub serial: String,
    pub firmware: String,
    pub smart_health: Option<SmartHealthLog>,
    pub error_log: Option<Vec<ErrorLogEntry>>,
    pub firmware_slots: Option<FirmwareSlotLog>,
    pub notes: Vec<String>,
    pub errors: Vec<StepError>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Report {
    AtaIdentify(AtaIdentify),
    NvmeIdentify(NvmeIdentify),
    AtaLogs(AtaLogs),
    NvmeLogs(NvmeLogs),
    ScsiIdentify(Box<crate::scsidisk::ScsiIdentify>),
    ScsiLogs(Box<crate::scsidisk::ScsiLogs>),
}

impl Report {
    /// Non-fatal step failures.
    pub fn errors(&self) -> &[StepError] {
        match self {
            Report::AtaIdentify(_) => &[],
            Report::NvmeIdentify(r) => &r.errors,
            Report::AtaLogs(r) => &r.errors,
            Report::NvmeLogs(r) => &r.errors,
            Report::ScsiIdentify(r) => &r.errors,
            Report::ScsiLogs(r) => &r.errors,
        }
    }
}

/// Run `op` against a device. `nsid` is the namespace the device node maps to, if
/// known (NVMe namespace block devices). Returns an error only if the first,
/// identifying command fails.
pub fn execute<T: Transport>(
    t: &mut T,
    op: Op,
    iface: Interface,
    nsid: Option<u32>,
) -> Result<Report, StepError> {
    Ok(match (op, iface) {
        (Op::Identify, Interface::Ata) => Report::AtaIdentify(ata_identify(t)?),
        (Op::Identify, Interface::Nvme) => Report::NvmeIdentify(nvme_identify(t, nsid)?),
        (Op::Logs, Interface::Ata) => Report::AtaLogs(ata_logs(t)?),
        (Op::Logs, Interface::Nvme) => Report::NvmeLogs(nvme_logs(t)?),
        (Op::Identify, Interface::Scsi) => {
            Report::ScsiIdentify(Box::new(crate::scsidisk::scsi_identify(t, None)?))
        }
        (Op::Logs, Interface::Scsi) => Report::ScsiLogs(Box::new(crate::scsidisk::scsi_logs(t)?)),
    })
}

fn read_ata<T: Transport>(t: &mut T, cmd: AtaCommand, step: &str) -> Result<Vec<u8>, StepError> {
    let mut buf = vec![0u8; usize::from(cmd.count) * 512];
    t.ata_pio_in(&cmd, &mut buf)
        .map_err(|e| StepError::new(step, e))?;
    Ok(buf)
}

fn read_nvme<T: Transport>(
    t: &mut T,
    cmd: NvmeAdminCommand,
    len: usize,
    step: &str,
) -> Result<Vec<u8>, StepError> {
    let mut buf = vec![0u8; len];
    t.nvme_admin(&cmd, &mut buf)
        .map_err(|e| StepError::new(step, e))?;
    Ok(buf)
}

fn identify_device<T: Transport>(t: &mut T) -> Result<IdentifyDevice, StepError> {
    const STEP: &str = "IDENTIFY DEVICE";
    let b = read_ata(t, AtaCommand::identify_device(), STEP)?;
    IdentifyDevice::parse(&b).map_err(|e| StepError::new(STEP, e))
}

fn identify_controller<T: Transport>(t: &mut T) -> Result<IdentifyController, StepError> {
    const STEP: &str = "Identify Controller";
    let cmd = NvmeAdminCommand::identify(tn::CNS_CONTROLLER, 0);
    let b = read_nvme(t, cmd, 4096, STEP)?;
    IdentifyController::parse(&b).map_err(|e| StepError::new(STEP, e))
}

pub fn ata_identify<T: Transport>(t: &mut T) -> Result<AtaIdentify, StepError> {
    let identify = identify_device(t)?;
    let controller_guess = guess::guess_ata(&identify);
    Ok(AtaIdentify {
        identify,
        controller_guess,
        connection: None,
    })
}

pub fn nvme_identify<T: Transport>(
    t: &mut T,
    nsid: Option<u32>,
) -> Result<NvmeIdentify, StepError> {
    let controller = identify_controller(t)?;
    let mut errors = Vec::new();
    // A namespace node names its NSID; for the controller node use NSID 1.
    let namespace_id = nsid.or((controller.namespaces >= 1).then_some(1));
    let namespace = namespace_id.and_then(|ns| {
        let step = format!("Identify Namespace {ns}");
        read_nvme(
            t,
            NvmeAdminCommand::identify(tn::CNS_NAMESPACE, ns),
            4096,
            &step,
        )
        .and_then(|b| IdentifyNamespace::parse(&b).map_err(|e| StepError::new(&step, e)))
        .map_err(|e| errors.push(e))
        .ok()
    });
    Ok(NvmeIdentify {
        pci_vendor_name: guess::pci_vendor_name(controller.vid),
        pci_subsystem_vendor_name: guess::pci_vendor_name(controller.ssvid),
        controller_guess: guess::guess_nvme(&controller),
        controller,
        namespace_id,
        namespace,
        errors,
    })
}

pub fn ata_logs<T: Transport>(t: &mut T) -> Result<AtaLogs, StepError> {
    let id = identify_device(t)?;
    Ok(ata_logs_for(t, id))
}

/// The `logs` sequence after IDENTIFY DEVICE, for a caller that already has
/// the identity (`diagnose` sends IDENTIFY once for both).
pub fn ata_logs_for<T: Transport>(t: &mut T, id: IdentifyDevice) -> AtaLogs {
    let mut notes = Vec::new();
    let mut errors = Vec::new();

    let mut smart = None;
    let mut self_test_log = None;
    if !id.smart_supported {
        notes.push("SMART is not supported according to IDENTIFY DEVICE".to_string());
    } else if !id.smart_enabled {
        notes.push(
            "SMART is disabled; drivesalvage does not enable it because that changes \
             drive state"
                .to_string(),
        );
    } else {
        const STEP: &str = "SMART READ DATA";
        smart = read_ata(t, AtaCommand::smart_read_data(), STEP)
            .and_then(|b| SmartData::parse(&b).map_err(|e| StepError::new(STEP, e)))
            .map_err(|e| errors.push(e))
            .ok();
        if id.smart_self_test_supported {
            const STEP: &str = "SMART READ LOG 06h (self-test log)";
            self_test_log = read_ata(t, AtaCommand::smart_read_log(0x06), STEP)
                .and_then(|b| SelfTestLog::parse(&b).map_err(|e| StepError::new(STEP, e)))
                .map_err(|e| errors.push(e))
                .ok();
        } else {
            notes.push("SMART self-test logging is not supported".to_string());
        }
    }

    let mut log_directory = None;
    let mut device_statistics = Vec::new();
    if id.gpl_supported {
        const STEP: &str = "READ LOG EXT 00h (log directory)";
        log_directory = read_ata(t, AtaCommand::read_log_ext(0x00, 0, 1), STEP)
            .and_then(|b| LogDirectory::parse(&b).map_err(|e| StepError::new(STEP, e)))
            .map_err(|e| errors.push(e))
            .ok();
    } else {
        notes.push(
            "General Purpose Logging is not supported; log directory and device \
             statistics skipped"
                .to_string(),
        );
    }
    let stat_pages = log_directory
        .as_ref()
        .map_or(0, |d| d.pages(logdir::DEVICE_STATISTICS));
    if log_directory.is_some() && stat_pages == 0 {
        notes.push("the device statistics log is not supported".to_string());
    }
    if stat_pages > 0 {
        const STEP: &str = "READ LOG EXT 04h page 00h (device statistics page list)";
        let list = read_ata(t, AtaCommand::read_log_ext(0x04, 0, 1), STEP)
            .and_then(|b| devstats::parse_supported_pages(&b).map_err(|e| StepError::new(STEP, e)));
        match list {
            Ok(pages) => {
                for p in pages {
                    if u16::from(p) >= stat_pages {
                        notes.push(format!(
                            "device statistics page {p:02X}h is listed but beyond the {stat_pages} \
                             pages in the log directory; not read"
                        ));
                        continue;
                    }
                    let step = format!("READ LOG EXT 04h page {p:02X}h");
                    match read_ata(t, AtaCommand::read_log_ext(0x04, u16::from(p), 1), &step)
                        .and_then(|b| {
                            DeviceStatisticsPage::parse(&b, p).map_err(|e| StepError::new(&step, e))
                        }) {
                        Ok(page) => device_statistics.push(page),
                        Err(e) => errors.push(e),
                    }
                }
            }
            Err(e) => errors.push(e),
        }
    }

    AtaLogs {
        model: id.model,
        serial: id.serial,
        firmware: id.firmware,
        smart,
        self_test_log,
        log_directory,
        device_statistics,
        notes,
        errors,
    }
}

/// Most Error Information entries read (one 4096-byte transfer).
const MAX_ERROR_ENTRIES: u16 = 64;

pub fn nvme_logs<T: Transport>(t: &mut T) -> Result<NvmeLogs, StepError> {
    let ctrl = identify_controller(t)?;
    Ok(nvme_logs_for(t, ctrl))
}

/// The `logs` sequence after Identify Controller, for a caller that already
/// has it (`diagnose`).
pub fn nvme_logs_for<T: Transport>(t: &mut T, ctrl: IdentifyController) -> NvmeLogs {
    let mut notes = Vec::new();
    let mut errors = Vec::new();

    // Controller-scope logs are read with the broadcast NSID, which NVMe allows for
    // every log page used here.
    const SMART_STEP: &str = "Get Log Page 02h (SMART / Health)";
    let smart_health = read_nvme(
        t,
        NvmeAdminCommand::get_log_page(tn::LID_SMART, tn::NSID_ALL, 512),
        512,
        SMART_STEP,
    )
    .and_then(|b| SmartHealthLog::parse(&b).map_err(|e| StepError::new(SMART_STEP, e)))
    .map_err(|e| errors.push(e))
    .ok();

    let entries = ctrl.error_log_entries.min(MAX_ERROR_ENTRIES);
    if ctrl.error_log_entries > MAX_ERROR_ENTRIES {
        notes.push(format!(
            "the controller keeps {} error log entries; reading the newest {MAX_ERROR_ENTRIES}",
            ctrl.error_log_entries
        ));
    }
    let len = usize::from(entries) * 64;
    const ERR_STEP: &str = "Get Log Page 01h (Error Information)";
    let error_log = read_nvme(
        t,
        NvmeAdminCommand::get_log_page(tn::LID_ERROR, tn::NSID_ALL, len),
        len,
        ERR_STEP,
    )
    .and_then(|b| nvlog::parse_error_log(&b).map_err(|e| StepError::new(ERR_STEP, e)))
    .map_err(|e| errors.push(e))
    .ok();

    const FW_STEP: &str = "Get Log Page 03h (Firmware Slot)";
    let firmware_slots = read_nvme(
        t,
        NvmeAdminCommand::get_log_page(tn::LID_FW_SLOT, tn::NSID_ALL, 512),
        512,
        FW_STEP,
    )
    .and_then(|b| FirmwareSlotLog::parse(&b).map_err(|e| StepError::new(FW_STEP, e)))
    .map_err(|e| errors.push(e))
    .ok();

    NvmeLogs {
        model: ctrl.model,
        serial: ctrl.serial,
        firmware: ctrl.firmware,
        smart_health,
        error_log,
        firmware_slots,
        notes,
        errors,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use drivesalvage_transport::mock::{MockReply, MockTransport};

    fn put_word(b: &mut [u8], w: usize, v: u16) {
        b[w * 2..w * 2 + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn put_ata_string(b: &mut [u8], first: usize, words: usize, s: &str) {
        let mut c: Vec<u8> = s.bytes().collect();
        c.resize(words * 2, b' ');
        for i in 0..words {
            put_word(
                b,
                first + i,
                (u16::from(c[2 * i]) << 8) | u16::from(c[2 * i + 1]),
            );
        }
    }

    /// IDENTIFY DEVICE data for an SSD with SMART, self-test log and GPL.
    pub(crate) fn ata_identify_data(smart_enabled: bool) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        put_ata_string(&mut b, 10, 10, "TESTSERIAL");
        put_ata_string(&mut b, 23, 4, "FW1");
        put_ata_string(&mut b, 27, 20, "Samsung SSD 870 EVO 1TB");
        put_word(&mut b, 49, 0x0200);
        put_word(&mut b, 82, 0x0001);
        put_word(&mut b, 83, 0x4400);
        put_word(&mut b, 84, 0x4023);
        put_word(&mut b, 85, u16::from(smart_enabled));
        put_word(&mut b, 87, 0x4023);
        put_word(&mut b, 100, 0xb0b0);
        put_word(&mut b, 101, 0x7470);
        put_word(&mut b, 217, 1);
        b
    }

    fn smart_data() -> Vec<u8> {
        let mut b = vec![0u8; 512];
        b[0] = 1;
        b[2] = 9; // power-on hours
        b[3] = 0x32;
        b[5] = 99;
        b[6] = 99;
        b[7] = 0x10;
        b[8] = 0x27;
        b
    }

    fn log_dir() -> Vec<u8> {
        let mut b = vec![0u8; 512];
        put_word(&mut b, 0, 1);
        put_word(&mut b, 4, 3); // device statistics: pages 0..2
        b
    }

    fn stat_page(page: u8) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        b[0] = 1;
        b[2] = page;
        if page == 0 {
            b[8] = 3;
            b[9..12].copy_from_slice(&[0, 1, 7]);
        } else {
            let q: u64 = (0xc0 << 56) | 42;
            b[8..16].copy_from_slice(&q.to_le_bytes());
        }
        b
    }

    fn ata_mock(smart_enabled: bool) -> MockTransport {
        MockTransport::new()
            .on_ata(
                AtaCommand::identify_device(),
                MockReply::Data(ata_identify_data(smart_enabled)),
            )
            .on_ata(AtaCommand::smart_read_data(), MockReply::Data(smart_data()))
            .on_ata(
                AtaCommand::smart_read_log(0x06),
                MockReply::Data(vec![0; 512]),
            )
            .on_ata(
                AtaCommand::read_log_ext(0, 0, 1),
                MockReply::Data(log_dir()),
            )
            .on_ata(
                AtaCommand::read_log_ext(4, 0, 1),
                MockReply::Data(stat_page(0)),
            )
            .on_ata(
                AtaCommand::read_log_ext(4, 1, 1),
                MockReply::Data(stat_page(1)),
            )
    }

    #[test]
    fn ata_identify_reports_guess() {
        let mut t = ata_mock(true);
        let r = ata_identify(&mut t).unwrap();
        assert_eq!(r.identify.model, "Samsung SSD 870 EVO 1TB");
        assert!(r.controller_guess.is_guess);
        assert!(r.controller_guess.family.unwrap().contains("Samsung"));
        assert_eq!(t.sent(), &["IDENTIFY DEVICE"]);
    }

    #[test]
    fn ata_logs_full_sequence() {
        let mut t = ata_mock(true);
        let r = ata_logs(&mut t).unwrap();
        assert_eq!(r.smart.as_ref().unwrap().attributes[0].raw, 10_000);
        assert!(r.self_test_log.is_some());
        assert_eq!(r.log_directory.as_ref().unwrap().pages(4), 3);
        assert_eq!(
            r.device_statistics.len(),
            1,
            "page 1 read; page 7 beyond count"
        );
        assert_eq!(r.device_statistics[0].statistics[0].value, 42);
        assert!(r.notes.iter().any(|n| n.contains("07h")));
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(
            t.sent(),
            &[
                "IDENTIFY DEVICE",
                "SMART READ DATA",
                "SMART READ LOG (SMART self-test log)",
                "READ LOG EXT (General Purpose Log Directory)",
                "READ LOG EXT (Device Statistics)",
                "READ LOG EXT (Device Statistics)",
            ]
        );
    }

    #[test]
    fn smart_disabled_is_not_enabled_or_read() {
        let mut t = ata_mock(false);
        let r = ata_logs(&mut t).unwrap();
        assert!(r.smart.is_none());
        assert!(r.notes.iter().any(|n| n.contains("disabled")));
        assert!(!t.sent().iter().any(|s| s.starts_with("SMART")));
    }

    #[test]
    fn ata_step_failures_are_collected() {
        // Device statistics page 1 has no canned reply: the mock aborts it.
        let mut t = MockTransport::new()
            .on_ata(
                AtaCommand::identify_device(),
                MockReply::Data(ata_identify_data(true)),
            )
            .on_ata(
                AtaCommand::smart_read_data(),
                MockReply::AtaError {
                    status: 0x51,
                    error: 0x04,
                },
            )
            .on_ata(
                AtaCommand::read_log_ext(0, 0, 1),
                MockReply::Data(log_dir()),
            )
            .on_ata(
                AtaCommand::read_log_ext(4, 0, 1),
                MockReply::Data(stat_page(0)),
            );
        let r = ata_logs(&mut t).unwrap();
        let steps: Vec<&str> = r.errors.iter().map(|e| e.step.as_str()).collect();
        assert_eq!(
            steps,
            vec![
                "SMART READ DATA",
                "SMART READ LOG 06h (self-test log)",
                "READ LOG EXT 04h page 01h"
            ]
        );
        assert!(r.errors[0].error.contains("ABRT"));
    }

    #[test]
    fn identify_failure_is_fatal() {
        let mut t = MockTransport::new();
        let e = execute(&mut t, Op::Logs, Interface::Ata, None).unwrap_err();
        assert_eq!(e.step, "IDENTIFY DEVICE");
        let e = execute(&mut t, Op::Identify, Interface::Nvme, None).unwrap_err();
        assert_eq!(e.step, "Identify Controller");
    }

    pub(crate) fn nvme_ctrl_data() -> Vec<u8> {
        let mut b = vec![0u8; 4096];
        b[0..2].copy_from_slice(&0x144du16.to_le_bytes());
        b[2..4].copy_from_slice(&0x144du16.to_le_bytes());
        b[4..24].copy_from_slice(b"S0TESTSERIAL        ");
        let mut mn = b"SAMSUNG MZVLB512HAJQ-00000".to_vec();
        mn.resize(40, b' ');
        b[24..64].copy_from_slice(&mn);
        b[64..72].copy_from_slice(b"EXA7301Q");
        b[73..76].copy_from_slice(&[0x38, 0x25, 0x00]);
        b[260] = 0x06;
        b[262] = 127; // 128 error log entries
        b[516] = 1;
        b
    }

    fn nvme_ns_data() -> Vec<u8> {
        let mut b = vec![0u8; 4096];
        b[0..8].copy_from_slice(&1_000_215_216u64.to_le_bytes());
        b[8..16].copy_from_slice(&1_000_215_216u64.to_le_bytes());
        b[128..132].copy_from_slice(&0x0009_0000u32.to_le_bytes());
        b
    }

    fn nvme_mock() -> MockTransport {
        let mut smart = vec![0u8; 512];
        smart[1..3].copy_from_slice(&313u16.to_le_bytes());
        smart[5] = 4;
        let mut errlog = vec![0u8; 64 * 64];
        errlog[0] = 5;
        let mut fw = vec![0u8; 512];
        fw[0] = 1;
        fw[8..16].copy_from_slice(b"EXA7301Q");
        MockTransport::new()
            .on_nvme(
                NvmeAdminCommand::identify(tn::CNS_CONTROLLER, 0),
                MockReply::Data(nvme_ctrl_data()),
            )
            .on_nvme(
                NvmeAdminCommand::identify(tn::CNS_NAMESPACE, 1),
                MockReply::Data(nvme_ns_data()),
            )
            .on_nvme(
                NvmeAdminCommand::get_log_page(tn::LID_SMART, tn::NSID_ALL, 512),
                MockReply::Data(smart),
            )
            .on_nvme(
                NvmeAdminCommand::get_log_page(tn::LID_ERROR, tn::NSID_ALL, 4096),
                MockReply::Data(errlog),
            )
            .on_nvme(
                NvmeAdminCommand::get_log_page(tn::LID_FW_SLOT, tn::NSID_ALL, 512),
                MockReply::Data(fw),
            )
    }

    #[test]
    fn nvme_identify_controller_and_namespace() {
        let mut t = nvme_mock();
        let r = nvme_identify(&mut t, None).unwrap();
        assert_eq!(r.controller.model, "SAMSUNG MZVLB512HAJQ-00000");
        assert_eq!(r.pci_vendor_name, Some("Samsung Electronics"));
        assert_eq!(r.namespace_id, Some(1));
        assert_eq!(
            r.namespace.as_ref().unwrap().size_bytes,
            Some(1_000_215_216 * 512)
        );
        assert!(r.errors.is_empty());
        assert!(r.controller_guess.is_guess);

        // A namespace node mapping to NSID 2 that the mock does not know.
        let mut t = nvme_mock();
        let r = nvme_identify(&mut t, Some(2)).unwrap();
        assert!(r.namespace.is_none());
        assert_eq!(r.errors[0].step, "Identify Namespace 2");
    }

    #[test]
    fn nvme_logs_sequence() {
        let mut t = nvme_mock();
        let r = nvme_logs(&mut t).unwrap();
        assert_eq!(
            r.smart_health.as_ref().unwrap().temperature_celsius(),
            Some(40)
        );
        assert_eq!(r.error_log.as_ref().unwrap().len(), 1);
        assert_eq!(
            r.firmware_slots.as_ref().unwrap().slots[0].revision,
            "EXA7301Q"
        );
        assert!(r.notes.iter().any(|n| n.contains("128")));
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(
            t.sent(),
            &[
                "NVMe Identify Controller",
                "NVMe Get Log Page (SMART / Health Information)",
                "NVMe Get Log Page (Error Information)",
                "NVMe Get Log Page (Firmware Slot Information)",
            ]
        );
    }
}
