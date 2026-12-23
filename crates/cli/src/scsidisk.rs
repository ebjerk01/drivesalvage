// SPDX-License-Identifier: GPL-3.0-or-later
//! SCSI disks as a first-class device type: what `identify --type scsi` and
//! `logs --type scsi` send, how a disk node is classified when `--type` is
//! not given, the transport path from sysfs, the health verdict, and the
//! human output. Generic over [`Transport`] so tests drive it with the mock.
//!
//! Provenance: command sequencing is our own; the commands and data come from
//! SPC-4 (INQUIRY 6.6, VPD pages 7.8, LOG SENSE 6.7 and the log pages of
//! 7.3), SBC-3 (READ CAPACITY 5.16/5.17, READ DEFECT DATA 5.13/5.14, VPD B0h/
//! B1h, log pages 11h and 15h) and SAT-3 (ATA Information VPD page 89h); the
//! parsers are in `drivesalvage_core::scsi`. The transport path is read from
//! the Linux sysfs ABI (`/sys/class/{block,scsi_generic,scsi_tape}/<name>/
//! device`, `/sys/class/scsi_host/hostN/proc_name`, the USB device attributes
//! `idVendor`, `idProduct`, `speed`, `manufacturer`, `product` and the
//! interface's `driver` link, `sas_address`). Every command is in
//! `drivesalvage_transport::allow_scsi::BLOCK_LIST` (Effect::Read). Nothing
//! here starts a self-test or a background scan, selects a log or a mode
//! page, or writes.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_core::ata::IdentifyDevice;
use drivesalvage_core::scsi::capacity::Capacity;
use drivesalvage_core::scsi::inquiry::StandardInquiry;
use drivesalvage_core::scsi::log::{
    self as lg, page, BackgroundScan, DefectHeader, ErrorCounters, InfoExceptions, SelfTest,
    StartStop, Temperature,
};
use drivesalvage_core::scsi::vpd::{
    self, AtaInformation, BlockCharacteristics, BlockLimits, DeviceIdentification,
};
use drivesalvage_core::Policy;
use drivesalvage_transport::scsi as cmd;
use drivesalvage_transport::{MmcCommand, ScsiTarget, Transport, TransportError};

use crate::args::Interface;
use crate::collect::StepError;
use crate::render::line;

/// Command timeout for identify and logs: a sick disk must not hang the
/// tool for the kernel's default 30 s on every query.
pub const QUERY_TIMEOUT_MS: u32 = 20_000;

fn step(s: &str, e: impl std::fmt::Display) -> StepError {
    StepError {
        step: s.to_owned(),
        error: e.to_string(),
    }
}

/// Sends one allow-listed data-in command; returns the bytes transferred.
/// A RECOVERED ERROR is a success (the data is good).
pub fn send<T: Transport>(
    t: &mut T,
    c: &MmcCommand,
    len: usize,
    name: &str,
) -> Result<Vec<u8>, StepError> {
    let mut buf = vec![0u8; len];
    let r = t
        .scsi(
            ScsiTarget::Block,
            Policy::ReadOnly,
            c,
            &mut buf,
            QUERY_TIMEOUT_MS,
        )
        .map_err(|e| step(name, e))?;
    if !r.is_success() {
        let msg = r.sense().map_or_else(
            || {
                format!(
                    "SCSI status {:02x}h ({})",
                    r.status,
                    cmd::status_name(r.status)
                )
            },
            |s| cmd::explain(&s),
        );
        return Err(step(name, msg));
    }
    buf.truncate(r.transferred.min(len));
    Ok(buf)
}

/// Where the disk sits: host adapter, driver, bus, USB bridge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TransportPath {
    /// Host:channel:target:LUN.
    pub hctl: String,
    /// The SCSI host (`host6`).
    pub host: String,
    /// The host's driver (`usb-storage`, `uas`, `mpt3sas`, `aic7xxx`, ...).
    pub host_driver: Option<String>,
    /// "USB", "SAS/RAID HBA", "parallel SCSI (SPI)", "ATA (libata)",
    /// "virtual", "other".
    pub bus: &'static str,
    pub usb: Option<UsbBridge>,
    pub sas_address: Option<String>,
    /// The sysfs SCSI device directory.
    pub sysfs: String,
}

/// The USB device in front of the SCSI device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UsbBridge {
    /// `vid:pid`, lower-case hex.
    pub id: String,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    /// Link speed in Mbit/s as sysfs reports it ("480", "5000").
    pub speed_mbps: Option<String>,
    /// The USB interface's driver: `usb-storage` (Bulk-Only) or `uas`.
    pub driver: Option<String>,
}

fn read(p: &Path) -> Option<String> {
    fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// The bus a SCSI host driver serves.
pub fn bus_of_driver(d: &str) -> &'static str {
    match d {
        "usb-storage" | "uas" => "USB",
        "scsi_debug" => "virtual",
        d if d.starts_with("mpt")
            || d.starts_with("megaraid")
            || [
                "mpi3mr", "hpsa", "smartpqi", "aacraid", "isci", "pm80xx", "mvsas", "hisi_sas",
                "arcmsr", "3w-sas", "3w-9xxx", "esas2r", "qla2xxx", "lpfc",
            ]
            .contains(&d) =>
        {
            "SAS/RAID HBA"
        }
        "aic7xxx" | "aic79xx" | "sym53c8xx" | "qla1280" | "BusLogic" | "advansys" | "initio"
        | "dc395x" | "am53c974" | "a100u2w" | "atp870u" | "dmx3191d" | "53c700" | "mptspi" => {
            "parallel SCSI (SPI)"
        }
        d if d.contains("ahci")
            || d.starts_with("ata_")
            || d.starts_with("pata_")
            || d.starts_with("sata_") =>
        {
            "ATA (libata)"
        }
        _ => "other",
    }
}

/// The transport path of the SCSI device behind node `name` (`sdb`, `sg3`,
/// `nst0`), from `sys` (normally `/sys`). Reads sysfs only.
pub fn transport_path(sys: &Path, name: &str) -> Option<TransportPath> {
    let class = if name.starts_with("sg") {
        "scsi_generic"
    } else if name.starts_with("nst") || name.starts_with("st") {
        "scsi_tape"
    } else {
        "block"
    };
    let dev = fs::canonicalize(sys.join("class").join(class).join(name).join("device")).ok()?;
    let hctl = dev.file_name()?.to_str()?.to_owned();
    let host = dev
        .ancestors()
        .filter_map(|a| a.file_name()?.to_str())
        .find(|c| c.starts_with("host") && c[4..].bytes().all(|b| b.is_ascii_digit()))?
        .to_owned();
    let host_driver = read(&sys.join("class/scsi_host").join(&host).join("proc_name"));
    let mut usb = None;
    let mut prev: Option<&Path> = None;
    for a in dev.ancestors() {
        if a.join("idVendor").is_file() {
            let driver = prev
                .and_then(|i| fs::read_link(i.join("driver")).ok())
                .and_then(|l| l.file_name().map(|n| n.to_string_lossy().into_owned()));
            usb = Some(UsbBridge {
                id: format!(
                    "{}:{}",
                    read(&a.join("idVendor")).unwrap_or_default(),
                    read(&a.join("idProduct")).unwrap_or_default()
                ),
                manufacturer: read(&a.join("manufacturer")),
                product: read(&a.join("product")),
                speed_mbps: read(&a.join("speed")),
                driver,
            });
            break;
        }
        prev = Some(a);
    }
    let bus = match (&usb, host_driver.as_deref()) {
        (Some(_), _) => "USB",
        (None, Some(d)) => bus_of_driver(d),
        (None, None) => "other",
    };
    Some(TransportPath {
        sas_address: read(&dev.join("sas_address")),
        hctl,
        host,
        host_driver,
        bus,
        usb,
        sysfs: dev.display().to_string(),
    })
}

/// The kernel name of the node at `path` (`/dev/disk/by-id/...` resolved).
pub fn node_name(path: &Path) -> Option<String> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    real.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// `identify --type scsi`.
#[derive(Debug, Clone, Serialize)]
pub struct ScsiIdentify {
    /// "scsi", or "scsi+sat" when an ATA device answered behind a SAT layer.
    pub identity_path: &'static str,
    /// Why that path was used.
    pub identity_reason: String,
    pub inquiry: StandardInquiry,
    /// Supported VPD pages, `xxh`.
    pub vpd_pages: Vec<String>,
    pub serial: Option<String>,
    /// The logical unit's world wide name (VPD 83h NAA/EUI-64/SCSI name).
    pub wwn: Option<String>,
    pub device_identification: Option<DeviceIdentification>,
    pub block_limits: Option<BlockLimits>,
    pub characteristics: Option<BlockCharacteristics>,
    pub ata_information: Option<AtaInformation>,
    /// ATA IDENTIFY DEVICE through ATA PASS-THROUGH (SAT only).
    pub ata_identify: Option<IdentifyDevice>,
    pub capacity: Option<Capacity>,
    pub transport: Option<TransportPath>,
    pub errors: Vec<StepError>,
}

fn hexpages(p: &[u8]) -> Vec<String> {
    p.iter().map(|x| format!("{x:02x}h")).collect()
}

/// Standard INQUIRY, 96 bytes (36 minimum).
pub fn inquiry<T: Transport>(t: &mut T) -> Result<StandardInquiry, StepError> {
    let b = send(t, &cmd::inquiry(96), 96, "INQUIRY")?;
    StandardInquiry::parse(&b).map_err(|e| step("INQUIRY", e))
}

/// Supported VPD pages (empty when the page cannot be read).
pub fn vpd_pages<T: Transport>(t: &mut T, errors: &mut Vec<StepError>) -> Vec<u8> {
    match send(t, &cmd::inquiry_vpd(0, 252), 252, "INQUIRY VPD 00h")
        .and_then(|b| vpd::supported_pages(&b).map_err(|e| step("INQUIRY VPD 00h", e)))
    {
        Ok(p) => p,
        Err(e) => {
            errors.push(e);
            Vec::new()
        }
    }
}

fn vpd_page<T: Transport>(
    t: &mut T,
    pages: &[u8],
    page: u8,
    len: u16,
    errors: &mut Vec<StepError>,
) -> Option<Vec<u8>> {
    if !pages.contains(&page) {
        return None;
    }
    let name = format!("INQUIRY VPD {page:02x}h");
    match send(t, &cmd::inquiry_vpd(page, len), usize::from(len), &name) {
        Ok(b) => Some(b),
        Err(e) => {
            errors.push(e);
            None
        }
    }
}

/// READ CAPACITY (10), then (16) when the disk is too large for (10) or
/// claims SPC-3 or later (protection and physical block size).
pub fn capacity<T: Transport>(
    t: &mut T,
    version: u8,
    errors: &mut Vec<StepError>,
) -> Option<Capacity> {
    let ten = send(t, &cmd::read_capacity10(), 8, "READ CAPACITY (10)")
        .and_then(|b| Capacity::parse10(&b).map_err(|e| step("READ CAPACITY (10)", e)));
    let want16 = match &ten {
        Ok(c) => c.needs_16 || version >= 5,
        Err(_) => true,
    };
    if want16 {
        match send(t, &cmd::read_capacity16(), 32, "READ CAPACITY (16)")
            .and_then(|b| Capacity::parse16(&b).map_err(|e| step("READ CAPACITY (16)", e)))
        {
            Ok(c) => return Some(c),
            Err(e) => {
                if ten.as_ref().is_ok_and(|c| !c.needs_16) {
                    // (16) is optional before SBC-3; (10) is enough.
                } else {
                    errors.push(e);
                }
            }
        }
    }
    match ten {
        Ok(c) if !c.needs_16 => Some(c),
        Ok(_) => None,
        Err(e) => {
            errors.push(e);
            None
        }
    }
}

/// Signs of a SAT layer (an ATA device behind SCSI): INQUIRY vendor "ATA"
/// (libata, many HBAs, SAT-2 6.4.2) or the ATA Information VPD page.
pub fn sat_hint(q: &StandardInquiry, pages: &[u8]) -> Option<&'static str> {
    if q.vendor.eq_ignore_ascii_case("ATA") {
        Some("INQUIRY vendor is \"ATA\" (a SAT layer, e.g. libata)")
    } else if pages.contains(&vpd::ATA_INFORMATION) {
        Some("VPD page 89h (ATA Information) is supported")
    } else {
        None
    }
}

/// `identify --type scsi`: INQUIRY, the VPD pages the disk lists, READ
/// CAPACITY, and ATA IDENTIFY through pass-through when a SAT layer is
/// present. Only INQUIRY failing is fatal.
pub fn scsi_identify<T: Transport>(
    t: &mut T,
    transport: Option<TransportPath>,
) -> Result<ScsiIdentify, StepError> {
    let q = inquiry(t)?;
    let mut errors = Vec::new();
    let pages = vpd_pages(t, &mut errors);
    let serial = vpd_page(t, &pages, vpd::UNIT_SERIAL, 252, &mut errors)
        .and_then(|b| vpd::unit_serial(&b).ok().flatten());
    let devid = vpd_page(t, &pages, vpd::DEVICE_ID, 1024, &mut errors)
        .and_then(|b| DeviceIdentification::parse(&b).ok());
    let block_limits = vpd_page(t, &pages, vpd::BLOCK_LIMITS, 64, &mut errors)
        .and_then(|b| BlockLimits::parse(&b).ok());
    let characteristics = vpd_page(t, &pages, vpd::BLOCK_CHARACTERISTICS, 64, &mut errors)
        .and_then(|b| BlockCharacteristics::parse(&b).ok());
    let ata_information = vpd_page(
        t,
        &pages,
        vpd::ATA_INFORMATION,
        vpd::ATA_INFORMATION_LEN as u16,
        &mut errors,
    )
    .and_then(|b| AtaInformation::parse(&b).ok());
    let capacity = if q.is_disk() {
        capacity(t, q.version, &mut errors)
    } else {
        None
    };
    let hint = sat_hint(&q, &pages);
    let mut ata_identify = None;
    // ATA IDENTIFY is probed on every disk, as `detect` does: many USB
    // bridges translate ATA PASS-THROUGH without announcing a SAT layer
    // (no VPD 89h, the INQUIRY strings cut from the ATA model).
    let probe = if q.is_disk() {
        Some(crate::collect::ata_identify(t))
    } else {
        None
    };
    let (identity_path, identity_reason) = match (hint, probe) {
        (Some(why), Some(Ok(a))) => {
            ata_identify = Some(a.identify);
            (
                "scsi+sat",
                format!(
                    "{why}; ATA IDENTIFY DEVICE through ATA PASS-THROUGH answered, so the ATA \
                     identity is shown too (logs --type ata reads its SMART data)"
                ),
            )
        }
        (None, Some(Ok(a))) => {
            let split = bridge_split(&q, &a.identify.model);
            ata_identify = Some(a.identify);
            (
                "scsi+sat",
                format!(
                    "no SAT layer is announced (INQUIRY vendor is not \"ATA\", no VPD page \
                     89h), but ATA IDENTIFY DEVICE through ATA PASS-THROUGH answered: an ATA \
                     disk behind a bridge. The ATA identity is the disk's own; INQUIRY{split} \
                     and VPD 80h/83h describe the bridge (logs --type ata reads its SMART data)"
                ),
            )
        }
        (Some(why), Some(Err(e))) => (
            "scsi",
            format!(
                "{why}, but ATA IDENTIFY through ATA PASS-THROUGH failed ({}): the SCSI \
                 identity is used",
                e.error
            ),
        ),
        (None, Some(Err(_))) => (
            "scsi",
            "no SAT layer (INQUIRY vendor is not \"ATA\", no VPD page 89h, ATA \
             PASS-THROUGH not taken): a native SCSI device, identified by INQUIRY and its VPD \
             pages"
                .to_owned(),
        ),
        (_, None) => (
            "scsi",
            format!(
                "a {} (not a disk): identified by INQUIRY and its VPD pages",
                q.peripheral_type_name
            ),
        ),
    };
    Ok(ScsiIdentify {
        identity_path,
        identity_reason,
        wwn: devid.as_ref().and_then(|d| d.lu_name().map(str::to_owned)),
        vpd_pages: hexpages(&pages),
        inquiry: q,
        serial,
        device_identification: devid,
        block_limits,
        characteristics,
        ata_information,
        ata_identify,
        capacity,
        transport,
        errors,
    })
}

/// " (vendor \"EXAMPLE-\" + product \"SSD-512GB\" is the bridge's split of the
/// ATA model)" when the INQUIRY strings are the ATA model cut at 8
/// characters, as many USB bridges make them; else "".
fn bridge_split(q: &StandardInquiry, model: &str) -> String {
    let (v, p) = (q.vendor.trim(), q.product.trim());
    let joined: String = format!("{v}{p}").split_whitespace().collect();
    let m: String = model.split_whitespace().collect();
    if !v.is_empty() && !p.is_empty() && joined.len() >= 8 && m.starts_with(&joined) {
        format!(" (vendor \"{v}\" + product \"{p}\" is the bridge's split of the ATA model)")
    } else {
        String::new()
    }
}

/// How `identify` and `logs` should treat an sd/sg node when `--type` is
/// not given, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detection {
    pub interface: Interface,
    pub reason: String,
}

/// Classifies a disk node: an ATA device that answers ATA IDENTIFY through
/// SAT stays on the ATA path (as before); anything else gets the SCSI path.
/// INQUIRY first (a tape or other non-disk device is never asked an ATA
/// command), then ATA IDENTIFY once: USB bridges often pass it through
/// without saying so, and a SCSI disk refuses it with ILLEGAL REQUEST, which
/// changes nothing. A SAT hint (vendor "ATA", VPD 89h) only explains the
/// result; some SCSI targets list VPD 89h without passing ATA commands.
pub fn detect<T: Transport>(t: &mut T) -> Detection {
    let q = match inquiry(t) {
        Ok(q) => q,
        Err(e) => {
            return Detection {
                interface: Interface::Ata,
                reason: format!("INQUIRY failed ({}); trying ATA", e.error),
            }
        }
    };
    if !q.is_disk() {
        return Detection {
            interface: Interface::Scsi,
            reason: format!("peripheral device type: {}", q.peripheral_type_name),
        };
    }
    let mut ignore = Vec::new();
    let pages = if q.vendor.eq_ignore_ascii_case("ATA") {
        Vec::new()
    } else {
        vpd_pages(t, &mut ignore)
    };
    let hint = sat_hint(&q, &pages);
    let mut b = vec![0u8; 512];
    match t.ata_pio_in(
        &drivesalvage_transport::AtaCommand::identify_device(),
        &mut b,
    ) {
        Ok(_) => Detection {
            interface: Interface::Ata,
            reason: format!(
                "ATA IDENTIFY through ATA PASS-THROUGH answered ({})",
                hint.unwrap_or("a bridge that passes ATA commands without saying so")
            ),
        },
        Err(e) => Detection {
            interface: Interface::Scsi,
            reason: format!(
                "{} {}: ATA PASS-THROUGH not answered ({e}){}; using SCSI commands",
                q.vendor,
                q.product,
                hint.map(|h| format!(", although {h}")).unwrap_or_default()
            ),
        },
    }
}

/// Overall health of a disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Health {
    /// "good", "watch", "failing" or "unknown".
    pub verdict: &'static str,
    pub reasons: Vec<String>,
}

/// `logs --type scsi`.
#[derive(Debug, Clone, Serialize)]
pub struct ScsiLogs {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub serial: Option<String>,
    pub supported_pages: Vec<String>,
    pub write_errors: Option<ErrorCounters>,
    pub read_errors: Option<ErrorCounters>,
    pub verify_errors: Option<ErrorCounters>,
    pub non_medium_errors: Option<u64>,
    pub temperature: Option<Temperature>,
    pub start_stop: Option<StartStop>,
    pub self_tests: Option<Vec<SelfTest>>,
    pub endurance_used_percent: Option<u8>,
    pub background_scan: Option<BackgroundScan>,
    pub info_exceptions: Option<InfoExceptions>,
    /// Grown defect list entries (READ DEFECT DATA).
    pub grown_defects: Option<DefectHeader>,
    pub health: Health,
    pub notes: Vec<String>,
    pub errors: Vec<StepError>,
}

/// Reads log page `p` (cumulative values). Page 15h can be long: its header
/// is read first.
fn log_page<T: Transport>(t: &mut T, p: u8) -> Result<Vec<u8>, StepError> {
    let name = format!("LOG SENSE {p:02x}h ({})", lg::page_name(p));
    let len: u16 = if p == page::BACKGROUND_SCAN {
        let h = send(t, &cmd::log_sense(p, 4), 4, &name)?;
        let n = h.get(2..4).map_or(0, |x| u16::from_be_bytes([x[0], x[1]]));
        n.saturating_add(4).max(4)
    } else {
        1024
    };
    send(t, &cmd::log_sense(p, len), usize::from(len), &name)
}

/// The grown defect count: READ DEFECT DATA (10), or (12) when (10) is
/// refused or its 16-bit length is saturated.
fn grown_defects<T: Transport>(t: &mut T) -> Result<DefectHeader, StepError> {
    let ten = send(t, &cmd::read_defect10(4), 4, "READ DEFECT DATA (10)")
        .and_then(|b| DefectHeader::parse(&b, false).map_err(|e| step("READ DEFECT DATA (10)", e)));
    match ten {
        Ok(h) if h.list_bytes < 0xfff0 => Ok(h),
        other => {
            let twelve =
                send(t, &cmd::read_defect12(4), 8, "READ DEFECT DATA (12)").and_then(|b| {
                    DefectHeader::parse(&b, true).map_err(|e| step("READ DEFECT DATA (12)", e))
                });
            match (twelve, other) {
                (Ok(h), _) => Ok(h),
                (Err(_), Ok(h)) => Ok(h),
                (Err(e), Err(_)) => Err(e),
            }
        }
    }
}

/// `logs --type scsi`: page 00h, then each decoded page the disk lists, then
/// the grown defect count. Only INQUIRY failing is fatal.
pub fn scsi_logs<T: Transport>(t: &mut T) -> Result<ScsiLogs, StepError> {
    let q = inquiry(t)?;
    let mut errors = Vec::new();
    let mut notes = Vec::new();
    let vpages = vpd_pages(t, &mut errors);
    let serial = vpd_page(t, &vpages, vpd::UNIT_SERIAL, 252, &mut errors)
        .and_then(|b| vpd::unit_serial(&b).ok().flatten());
    let sat = sat_hint(&q, &vpages);
    if let Some(why) = sat {
        notes.push(format!(
            "{why}: if an ATA device sits behind this SAT layer, `logs --type ata` reads its \
             SMART data, which the SCSI log pages of a SAT layer only summarise"
        ));
    }
    let pages = match log_page(t, page::SUPPORTED).and_then(|b| {
        lg::supported_pages(&b).map_err(|e| step("LOG SENSE 00h (supported log pages)", e))
    }) {
        Ok(p) => p,
        Err(e) => {
            errors.push(e);
            notes.push("the disk did not list its log pages; none were read".into());
            Vec::new()
        }
    };
    let mut get = |p: u8, errors: &mut Vec<StepError>| -> Option<Vec<u8>> {
        if !pages.contains(&p) {
            return None;
        }
        match log_page(t, p) {
            Ok(b) => Some(b),
            Err(e) => {
                errors.push(e);
                None
            }
        }
    };
    let counters = |b: Option<Vec<u8>>, p| b.and_then(|b| ErrorCounters::parse(&b, p).ok());
    let write_errors = counters(get(page::WRITE_ERRORS, &mut errors), page::WRITE_ERRORS);
    let read_errors = counters(get(page::READ_ERRORS, &mut errors), page::READ_ERRORS);
    let verify_errors = counters(get(page::VERIFY_ERRORS, &mut errors), page::VERIFY_ERRORS);
    let non_medium_errors =
        get(page::NON_MEDIUM, &mut errors).and_then(|b| lg::non_medium_errors(&b).ok().flatten());
    let temperature = get(page::TEMPERATURE, &mut errors).and_then(|b| Temperature::parse(&b).ok());
    let start_stop = get(page::START_STOP, &mut errors).and_then(|b| StartStop::parse(&b).ok());
    let self_tests = get(page::SELF_TEST, &mut errors).and_then(|b| lg::self_tests(&b).ok());
    let endurance_used_percent =
        get(page::SOLID_STATE, &mut errors).and_then(|b| lg::endurance_used(&b).ok().flatten());
    let background_scan =
        get(page::BACKGROUND_SCAN, &mut errors).and_then(|b| BackgroundScan::parse(&b).ok());
    let info_exceptions = get(page::INFO_EXCEPTIONS, &mut errors)
        .and_then(|b| InfoExceptions::parse(&b).ok().flatten());
    let grown = if q.is_disk() && sat.is_some() {
        // SAT does not translate READ DEFECT DATA: not sent to an ATA disk.
        notes.push(
            "grown defect list not read: a SAT layer does not translate READ DEFECT DATA \
             (the ATA SMART reallocated sector count is the equivalent)"
                .into(),
        );
        None
    } else if q.is_disk() {
        match grown_defects(t) {
            Ok(h) => Some(h),
            Err(e) => {
                notes.push(format!("grown defect list not available: {}", e.error));
                None
            }
        }
    } else {
        None
    };
    let mut l = ScsiLogs {
        vendor: q.vendor,
        product: q.product,
        revision: q.revision,
        serial,
        supported_pages: hexpages(&pages),
        write_errors,
        read_errors,
        verify_errors,
        non_medium_errors,
        temperature,
        start_stop,
        self_tests,
        endurance_used_percent,
        background_scan,
        info_exceptions,
        grown_defects: grown,
        health: Health {
            verdict: "unknown",
            reasons: Vec::new(),
        },
        notes,
        errors,
    };
    l.health = health(&l);
    Ok(l)
}

/// The verdict: "failing" when the disk predicts its own failure, its last
/// self-test failed, a background scan found unreassigned errors, or it has
/// 100 or more grown defects or uncorrected errors; "watch" for any grown
/// defect, uncorrected error, other informational exception, endurance of
/// 90 % or more, or a temperature above 60 C; "unknown" when no health
/// page could be read.
pub fn health(l: &ScsiLogs) -> Health {
    let mut reasons = Vec::new();
    let mut level = 0u8; // 0 good, 1 watch, 2 failing
    let mut flag = |lv: u8, why: String| {
        level = level.max(lv);
        reasons.push(why);
    };
    let mut known = false;
    if let Some(ie) = &l.info_exceptions {
        known = true;
        if ie.failure_predicted {
            flag(2, format!("the disk predicts its own failure: {}", ie.text));
        } else if ie.asc != 0 {
            flag(1, format!("informational exception: {}", ie.text));
        }
    }
    if let Some(t) = l.self_tests.as_ref().and_then(|v| v.first()) {
        known = true;
        if t.failed() {
            flag(
                2,
                format!(
                    "last self-test ({}) {}{}",
                    t.kind,
                    t.result_text,
                    t.first_failure_lba
                        .map(|l| format!(" at LBA {l}"))
                        .unwrap_or_default()
                ),
            );
        }
    }
    if let Some(h) = &l.grown_defects {
        if let Some(n) = h.count {
            known = true;
            if n >= 100 {
                flag(2, format!("{n} grown defects"));
            } else if n > 0 {
                flag(1, format!("{n} grown defects"));
            }
        }
    }
    for (what, c) in [
        ("read", &l.read_errors),
        ("write", &l.write_errors),
        ("verify", &l.verify_errors),
    ] {
        if let Some(n) = c.as_ref().and_then(|c| c.total_uncorrected) {
            known = true;
            if n >= 100 {
                flag(2, format!("{n} uncorrected {what} errors"));
            } else if n > 0 {
                flag(1, format!("{n} uncorrected {what} errors"));
            }
        }
    }
    if let Some(b) = &l.background_scan {
        let pending = b
            .defects
            .iter()
            .filter(|d| matches!(d.reassign_status, 1 | 4 | 7))
            .count();
        if pending > 0 {
            known = true;
            flag(
                2,
                format!("background scan found {pending} unreadable block(s) not reassigned"),
            );
        }
    }
    if let Some(p) = l.endurance_used_percent {
        known = true;
        if p >= 100 {
            flag(2, format!("{p}% of rated endurance used"));
        } else if p >= 90 {
            flag(1, format!("{p}% of rated endurance used"));
        }
    }
    if let Some(c) = l.temperature.as_ref().and_then(|t| t.current_c) {
        if c > 60 {
            flag(1, format!("temperature {c} C"));
        }
    }
    Health {
        verdict: match (known, level) {
            (false, 0) => "unknown",
            (_, 0) => "good",
            (_, 1) => "watch",
            _ => "failing",
        },
        reasons,
    }
}

// ------------------------------------------------------------------ output

fn opt<T: std::fmt::Display>(v: &Option<T>) -> String {
    v.as_ref()
        .map_or_else(|| "-".to_owned(), ToString::to_string)
}

fn errors_text(out: &mut String, errs: &[StepError]) {
    if errs.is_empty() {
        return;
    }
    let _ = writeln!(out, "\nSteps that failed:");
    for e in errs {
        let _ = writeln!(out, "  {}: {}", e.step, e.error);
    }
}

impl TransportPath {
    /// One line: "USB 152d:2338, 480 Mbit/s, usb-storage, host6 6:0:0:0" or
    /// "SAS/RAID HBA, mpt3sas, host0 0:0:1:0".
    pub fn summary(&self) -> String {
        let mut parts = vec![self.bus.to_string()];
        if let Some(u) = &self.usb {
            parts[0] = format!("USB {}", u.id);
            if let Some(s) = &u.speed_mbps {
                parts.push(format!("{s} Mbit/s"));
            }
        }
        if let Some(d) = &self.host_driver {
            parts.push(d.clone());
        }
        parts.push(format!("{} {}", self.host, self.hctl));
        parts.join(", ")
    }
}

fn transport_text(o: &mut String, t: &TransportPath) {
    line(o, "Transport", format!("{} ({} {})", t.bus, t.host, t.hctl));
    if let Some(d) = &t.host_driver {
        line(o, "Host driver", d);
    }
    if let Some(u) = &t.usb {
        let name = [u.manufacturer.as_deref(), u.product.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        line(
            o,
            "USB bridge",
            format!(
                "{} {}{}{}",
                u.id,
                name,
                u.speed_mbps
                    .as_deref()
                    .map(|s| format!(", {s} Mbit/s"))
                    .unwrap_or_default(),
                u.driver
                    .as_deref()
                    .map(|d| format!(", {d}"))
                    .unwrap_or_default()
            ),
        );
    }
    if let Some(s) = &t.sas_address {
        line(o, "SAS address", s);
    }
}

/// Human output of `identify --type scsi`.
pub fn render_identify(r: &ScsiIdentify) -> String {
    let mut o = String::new();
    let q = &r.inquiry;
    line(&mut o, "Vendor", &q.vendor);
    line(&mut o, "Product", &q.product);
    line(&mut o, "Revision", &q.revision);
    line(&mut o, "Serial", opt(&r.serial));
    line(&mut o, "Device type", q.peripheral_type_name);
    line(
        &mut o,
        "Standard",
        format!("{} (version {:02x}h)", q.version_name, q.version),
    );
    if q.removable {
        line(&mut o, "Removable medium", "yes");
    }
    if let Some(w) = &r.wwn {
        line(&mut o, "World wide name", w);
    }
    if let Some(c) = &r.capacity {
        line(
            &mut o,
            "Capacity",
            format!(
                "{} ({} blocks of {} bytes)",
                crate::render::human_bytes(c.bytes),
                c.blocks,
                c.block_len
            ),
        );
        if let Some(p) = c
            .physical_block_len
            .filter(|p| *p != u64::from(c.block_len))
        {
            line(&mut o, "Physical block", format!("{p} bytes"));
        }
        if let Some(p) = &c.protection {
            line(
                &mut o,
                "Protection info",
                match p.kind {
                    Some(k) => format!("type {k} enabled"),
                    None => "off".into(),
                },
            );
        }
        if c.lbpme == Some(true) {
            line(&mut o, "Thin provisioned", "yes");
        }
    }
    if let Some(c) = &r.characteristics {
        line(&mut o, "Rotation", &c.rotation);
        line(&mut o, "Form factor", c.form_factor);
    }
    if let Some(l) = &r.block_limits {
        if l.max_transfer_blocks != 0 {
            line(
                &mut o,
                "Max transfer",
                format!("{} blocks", l.max_transfer_blocks),
            );
        }
    }
    if let Some(t) = &r.transport {
        transport_text(&mut o, t);
    }
    line(&mut o, "Identity path", r.identity_path);
    line(&mut o, "  why", &r.identity_reason);
    if let Some(a) = &r.ata_information {
        line(
            &mut o,
            "SAT layer",
            format!("{} {} {}", a.sat_vendor, a.sat_product, a.sat_revision),
        );
    }
    if let Some(a) = &r.ata_identify {
        line(&mut o, "ATA model", &a.model);
        line(&mut o, "ATA serial", &a.serial);
        line(&mut o, "ATA firmware", &a.firmware);
    }
    if let Some(d) = &r.device_identification {
        let _ = writeln!(o, "\nDevice identification (VPD 83h):");
        for x in &d.designators {
            let _ = writeln!(
                o,
                "  {:<13} {:<22} {}{}",
                x.association,
                x.kind,
                x.value,
                x.protocol.map(|p| format!(" ({p})")).unwrap_or_default()
            );
        }
    }
    line(&mut o, "\nVPD pages", r.vpd_pages.join(" "));
    errors_text(&mut o, &r.errors);
    o
}

fn counters_text(o: &mut String, what: &str, c: &ErrorCounters) {
    let _ = writeln!(
        o,
        "  {what:<7} corrected {:>8}  (fast {}, delayed {}, rereads {})  uncorrected {:>5}  \
         processed {}",
        opt(&c.total_corrected),
        opt(&c.corrected_without_delay),
        opt(&c.corrected_with_delay),
        opt(&c.total_rewrites_or_rereads),
        opt(&c.total_uncorrected),
        c.bytes_processed
            .map(|b| crate::render::human_bytes(u128::from(b)))
            .unwrap_or_else(|| "-".into())
    );
}

/// Human output of `logs --type scsi`.
pub fn render_logs(l: &ScsiLogs) -> String {
    let mut o = String::new();
    line(&mut o, "Vendor", &l.vendor);
    line(&mut o, "Product", &l.product);
    line(&mut o, "Revision", &l.revision);
    line(&mut o, "Serial", opt(&l.serial));
    let verdict = l.health.verdict.to_uppercase();
    if l.health.reasons.is_empty() {
        line(&mut o, "Health", verdict);
    } else {
        line(
            &mut o,
            "Health",
            format!("{verdict}: {}", l.health.reasons.join("; ")),
        );
    }
    if let Some(t) = &l.temperature {
        line(
            &mut o,
            "Temperature",
            format!(
                "{} C (reference {})",
                opt(&t.current_c),
                t.reference_c
                    .map(|c| format!("{c} C"))
                    .unwrap_or_else(|| "-".into())
            ),
        );
    }
    if let Some(h) = &l.grown_defects {
        line(
            &mut o,
            "Grown defects",
            h.count
                .map(|c| c.to_string())
                .unwrap_or_else(|| format!("{} bytes of list (vendor format)", h.list_bytes)),
        );
    }
    if let Some(n) = l.non_medium_errors {
        line(&mut o, "Non-medium errors", n);
    }
    if let Some(p) = l.endurance_used_percent {
        line(&mut o, "Endurance used", format!("{p}%"));
    }
    if let Some(s) = &l.start_stop {
        if let Some(m) = &s.manufactured {
            line(&mut o, "Manufactured", m);
        }
        if let Some(c) = s.start_stop_cycles {
            line(
                &mut o,
                "Start-stop cycles",
                format!("{c} of {}", opt(&s.specified_start_stop_cycles)),
            );
        }
        if let Some(c) = s.load_unload_cycles {
            line(
                &mut o,
                "Load-unload cycles",
                format!("{c} of {}", opt(&s.specified_load_unload_cycles)),
            );
        }
    }
    if let Some(ie) = &l.info_exceptions {
        line(&mut o, "Exceptions", &ie.text);
    }
    if l.read_errors.is_some() || l.write_errors.is_some() || l.verify_errors.is_some() {
        let _ = writeln!(o, "\nError counters:");
        for (w, c) in [
            ("read", &l.read_errors),
            ("write", &l.write_errors),
            ("verify", &l.verify_errors),
        ] {
            if let Some(c) = c {
                counters_text(&mut o, w, c);
            }
        }
    }
    if let Some(t) = &l.self_tests {
        let _ = writeln!(
            o,
            "\nSelf-test results (most recent first; none started by us):"
        );
        if t.is_empty() {
            let _ = writeln!(o, "  none recorded");
        }
        for x in t {
            let _ = writeln!(
                o,
                "  #{:<3} {:<20} {:<28} at {} h{}{}",
                x.number,
                x.kind,
                x.result_text,
                x.power_on_hours,
                x.first_failure_lba
                    .map(|l| format!(", first failure LBA {l}"))
                    .unwrap_or_default(),
                x.sense
                    .as_deref()
                    .map(|s| format!(", {s}"))
                    .unwrap_or_default()
            );
        }
    }
    if let Some(b) = &l.background_scan {
        let _ = writeln!(o, "\nBackground scan:");
        let _ = writeln!(
            o,
            "  status {}, {} scans, {} medium scans, progress {}",
            b.status_text.unwrap_or("-"),
            opt(&b.scans_performed),
            opt(&b.medium_scans_performed),
            b.progress_percent
                .map(|p| format!("{p:.1}%"))
                .unwrap_or_else(|| "-".into())
        );
        for d in b.defects.iter().take(20) {
            let _ = writeln!(o, "  LBA {:>12}  {}  ({})", d.lba, d.sense, d.reassign_text);
        }
        if b.defects.len() > 20 {
            let _ = writeln!(o, "  ... {} more", b.defects.len() - 20);
        }
    }
    line(&mut o, "\nLog pages", l.supported_pages.join(" "));
    for n in &l.notes {
        let _ = writeln!(o, "note: {n}");
    }
    errors_text(&mut o, &l.errors);
    o
}

/// The SCSI device directory in sysfs for a block device name, for tests
/// and the app (`/sys/class/block/<name>/device`).
pub fn scsi_device_dir(sys: &Path, name: &str) -> Option<PathBuf> {
    fs::canonicalize(sys.join("class/block").join(name).join("device")).ok()
}

/// `Ok` when `e` is the SCSI equivalent of "not supported" (ILLEGAL
/// REQUEST): a probe that may fail without being an error.
pub fn is_unsupported(e: &TransportError) -> bool {
    matches!(e, TransportError::Sense { key: 5, .. })
}

#[cfg(test)]
mod tests;
