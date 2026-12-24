// SPDX-License-Identifier: GPL-3.0-or-later
//! What `diagnose` knows about a drive: a flat, interface-neutral summary of
//! identify data, SMART/health logs and optical capabilities.
//!
//! Facts are built from JSON documents only, whatever their origin: the
//! `--json` outputs of `identify`, `logs`, `optical identify` and
//! `vdrive probe`, a previous `diagnose --json`, or smartmontools'
//! `smartctl --json` output. The live `diagnose` serialises what it collected
//! into the same documents first, so a saved run and a live run go through the
//! same code.
//!
//! Every field is optional in spirit: a missing input becomes a `missing` note,
//! never a guess. Hostile JSON (wrong types, huge numbers) yields defaults.
//!
//! Provenance: original code. The field names are those of drivesalvage's own
//! JSON outputs; for smartctl, the JSON keys smartmontools 7.x documents in
//! its `smartctl --json` output (public, <https://www.smartmontools.org/>), used
//! as a black-box format (output observed, no source read).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Which kind of device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceClass {
    /// ATA/SATA (also behind USB through SAT).
    #[default]
    Ata,
    Nvme,
    /// SCSI/SAS (from smartctl output only).
    Scsi,
    /// CD/DVD/BD drive.
    Optical,
}

impl DeviceClass {
    pub fn name(self) -> &'static str {
        match self {
            DeviceClass::Ata => "ATA/SATA",
            DeviceClass::Nvme => "NVMe",
            DeviceClass::Scsi => "SCSI/SAS",
            DeviceClass::Optical => "optical (MMC)",
        }
    }
}

/// One SMART attribute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attr {
    pub id: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub value: u8,
    pub worst: u8,
    /// Only smartctl reports thresholds (drivesalvage does not read them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<u8>,
    pub raw: u64,
}

/// One self-test log entry, most recent first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfTest {
    pub test: String,
    /// Status code (0-15, ACS-4 self-test execution status).
    pub status: u8,
    pub status_text: String,
    pub lifetime_hours: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing_lba: Option<u64>,
}

/// DOWNLOAD MICROCODE capabilities (firmware metadata).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadMicrocode {
    pub supported: bool,
    pub dma_supported: bool,
    pub segmented_supported: bool,
    #[serde(default)]
    pub min_blocks: Option<u64>,
    #[serde(default)]
    pub max_blocks: Option<u64>,
}

/// ATA specifics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtaFacts {
    #[serde(default)]
    pub smart_supported: Option<bool>,
    #[serde(default)]
    pub smart_enabled: Option<bool>,
    #[serde(default)]
    pub attributes: Vec<Attr>,
    #[serde(default)]
    pub self_tests: Vec<SelfTest>,
    /// Device statistics: Percentage Used Endurance Indicator.
    #[serde(default)]
    pub endurance_used_percent: Option<u64>,
    #[serde(default)]
    pub download_microcode: Option<DownloadMicrocode>,
    #[serde(default)]
    pub smart_checksum_valid: Option<bool>,
}

/// One NVMe firmware slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    pub slot: u8,
    pub revision: String,
}

/// NVMe Firmware Slot log and Identify Controller FRMW.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareSlots {
    #[serde(default)]
    pub active_slot: Option<u8>,
    #[serde(default)]
    pub next_reset_slot: Option<u8>,
    #[serde(default)]
    pub slots: Vec<Slot>,
    #[serde(default)]
    pub slot_count: Option<u8>,
    #[serde(default)]
    pub slot1_read_only: Option<bool>,
    #[serde(default)]
    pub activation_without_reset: Option<bool>,
}

/// One NVMe error log entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeError {
    pub status: u64,
    pub lba: u64,
    pub nsid: u64,
}

/// NVMe specifics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeFacts {
    #[serde(default)]
    pub critical_warning: Option<u8>,
    #[serde(default)]
    pub available_spare: Option<u8>,
    #[serde(default)]
    pub spare_threshold: Option<u8>,
    #[serde(default)]
    pub percentage_used: Option<u8>,
    #[serde(default)]
    pub media_errors: Option<u64>,
    #[serde(default)]
    pub error_log_entries: Option<u64>,
    #[serde(default)]
    pub unsafe_shutdowns: Option<u64>,
    #[serde(default)]
    pub firmware: FirmwareSlots,
    #[serde(default)]
    pub recent_errors: Vec<NvmeError>,
}

/// Optical drive and disc.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpticalFacts {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    #[serde(default)]
    pub vendor_specific: Option<String>,
    #[serde(default)]
    pub firmware_date: Option<String>,
    #[serde(default)]
    pub ready: bool,
    /// Sense of a not-ready drive, as text.
    #[serde(default)]
    pub not_ready: Option<String>,
    /// Sense key / ASC / ASCQ of a not-ready drive.
    #[serde(default)]
    pub not_ready_sense: Option<(u8, u8, u8)>,
    /// cd, dvd, bd, hd_dvd, none or other.
    #[serde(default)]
    pub media: String,
    #[serde(default)]
    pub current_profile: Option<String>,
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default)]
    pub raw_cd_read: bool,
    #[serde(default)]
    pub c2_pointers: Option<bool>,
    #[serde(default)]
    pub read_continuous: bool,
    #[serde(default)]
    pub protection_features: Vec<String>,
    #[serde(default)]
    pub blocks: Option<u64>,
    /// 0 empty, 1 incomplete, 2 finalized, 3 other.
    #[serde(default)]
    pub disc_status: Option<u8>,
    #[serde(default)]
    pub sessions: Option<u64>,
    #[serde(default)]
    pub tracks: u64,
    #[serde(default)]
    pub audio_tracks: u64,
    /// raw, cooked or none.
    #[serde(default)]
    pub read_method: String,
    #[serde(default)]
    pub read_retry_count: Option<u8>,
    /// USB `vvvv:pppp` of the bridge or enclosure in front of the drive
    /// (from sysfs), if any.
    #[serde(default)]
    pub usb_id: Option<String>,
}

/// Everything known about one drive.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveFacts {
    pub class: DeviceClass,
    pub model: String,
    pub serial: String,
    pub firmware: String,
    #[serde(default)]
    pub capacity_bytes: Option<u64>,
    /// True for solid state, false for rotating, None when not reported.
    #[serde(default)]
    pub solid_state: Option<bool>,
    #[serde(default)]
    pub rpm: Option<u64>,
    #[serde(default)]
    pub pci_vendor_id: Option<u16>,
    #[serde(default)]
    pub pci_subsystem_vendor_id: Option<u16>,
    /// Observations that the identify data is not a normal identity.
    #[serde(default)]
    pub identity_anomalies: Vec<String>,
    #[serde(default)]
    pub power_on_hours: Option<u64>,
    #[serde(default)]
    pub temperature_c: Option<i64>,
    /// smartctl's overall SMART verdict (drivesalvage does not compute one).
    #[serde(default)]
    pub smart_overall_passed: Option<bool>,
    /// The USB/SAT path was used (from the device's sysfs path, live only).
    #[serde(default)]
    pub usb: Option<bool>,
    /// USB `vvvv:pppp` of the bridge in front of a disk (from sysfs, live
    /// only); optical drives keep theirs in [`OpticalFacts::usb_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_id: Option<String>,
    #[serde(default)]
    pub ata: Option<AtaFacts>,
    #[serde(default)]
    pub nvme: Option<NvmeFacts>,
    #[serde(default)]
    pub optical: Option<OpticalFacts>,
    /// Where the facts came from (file names or the device).
    #[serde(default)]
    pub inputs: Vec<String>,
    /// What was not available (no logs given, SMART disabled, ...).
    #[serde(default)]
    pub missing: Vec<String>,
    /// Commands or steps that failed while collecting.
    #[serde(default)]
    pub step_errors: Vec<String>,
}

// ------------------------------------------------------------ JSON helpers

fn get<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cur = v;
    for k in path {
        cur = cur.get(*k)?;
    }
    (!cur.is_null()).then_some(cur)
}

fn s(v: &Value, path: &[&str]) -> Option<String> {
    get(v, path)
        .and_then(Value::as_str)
        .map(|x| x.trim().chars().take(256).collect())
}

fn u(v: &Value, path: &[&str]) -> Option<u64> {
    let x = get(v, path)?;
    x.as_u64().or_else(|| {
        x.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f.min(u64::MAX as f64) as u64)
    })
}

fn i(v: &Value, path: &[&str]) -> Option<i64> {
    get(v, path)?.as_i64()
}

fn u8_(v: &Value, path: &[&str]) -> Option<u8> {
    u(v, path).map(|x| x.min(255) as u8)
}

fn b(v: &Value, path: &[&str]) -> Option<bool> {
    get(v, path)?.as_bool()
}

fn arr<'a>(v: &'a Value, path: &[&str]) -> &'a [Value] {
    get(v, path)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Most array elements taken from any input list.
const MAX_ITEMS: usize = 256;

// ------------------------------------------------------------ building

/// What one input document turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocKind {
    AtaIdentify,
    AtaLogs,
    NvmeIdentify,
    NvmeLogs,
    Optical,
    Smartctl,
    Diagnose,
}

fn classify(v: &Value) -> Result<DocKind, String> {
    if v.get("smartctl").is_some() {
        return Ok(DocKind::Smartctl);
    }
    let cmd = v.get("command").and_then(Value::as_str).unwrap_or_default();
    let iface = v
        .get("interface")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match (cmd, iface) {
        ("identify", "ata") => Ok(DocKind::AtaIdentify),
        ("identify", "nvme") => Ok(DocKind::NvmeIdentify),
        ("logs", "ata") => Ok(DocKind::AtaLogs),
        ("logs", "nvme") => Ok(DocKind::NvmeLogs),
        ("optical identify" | "vdrive probe", _) => Ok(DocKind::Optical),
        ("diagnose" | "firmware identify", _) => Ok(DocKind::Diagnose),
        _ => Err(format!(
            "not a recognised document (expected the --json output of identify, logs, \
             optical identify, vdrive probe or diagnose, or smartctl --json); \
             command {cmd:?}, interface {iface:?}"
        )),
    }
}

/// Builds facts from JSON documents (name, parsed JSON). All documents must
/// describe the same drive.
pub fn from_documents(docs: &[(String, Value)]) -> Result<DriveFacts, String> {
    if docs.is_empty() {
        return Err("no input documents".into());
    }
    let mut f = DriveFacts::default();
    let mut have_identify = false;
    let mut have_logs = false;
    let mut class: Option<DeviceClass> = None;
    for (name, v) in docs {
        let kind = classify(v).map_err(|e| format!("{name}: {e}"))?;
        if v.get("fatal_error").is_some() && v.get("result").is_none() {
            return Err(format!(
                "{name}: the saved run failed ({}); nothing to diagnose in it",
                v.pointer("/fatal_error/error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            ));
        }
        let this_class = match kind {
            DocKind::AtaIdentify | DocKind::AtaLogs => DeviceClass::Ata,
            DocKind::NvmeIdentify | DocKind::NvmeLogs => DeviceClass::Nvme,
            DocKind::Optical => DeviceClass::Optical,
            DocKind::Smartctl => smartctl_class(v),
            DocKind::Diagnose => {
                let facts = v
                    .pointer("/result/facts")
                    .cloned()
                    .ok_or_else(|| format!("{name}: no result.facts in the diagnose output"))?;
                let prev: DriveFacts = serde_json::from_value(facts)
                    .map_err(|e| format!("{name}: result.facts: {e}"))?;
                prev.class
            }
        };
        if let Some(c) = class {
            if c != this_class {
                return Err(format!(
                    "{name}: describes a {} device but an earlier input a {} device",
                    this_class.name(),
                    c.name()
                ));
            }
        }
        class = Some(this_class);
        f.class = this_class;
        let before = (f.model.clone(), f.serial.clone());
        let mut g = DriveFacts::default();
        match kind {
            DocKind::AtaIdentify => {
                ata_identify(&mut g, v);
                have_identify = true;
            }
            DocKind::AtaLogs => {
                ata_logs(&mut g, v);
                have_logs = true;
            }
            DocKind::NvmeIdentify => {
                nvme_identify(&mut g, v);
                have_identify = true;
            }
            DocKind::NvmeLogs => {
                nvme_logs(&mut g, v);
                have_logs = true;
            }
            DocKind::Optical => {
                optical(&mut g, v);
                have_identify = true;
                have_logs = true;
            }
            DocKind::Smartctl => {
                smartctl(&mut g, v);
                have_identify = true;
                have_logs = true;
            }
            DocKind::Diagnose => {
                // Validated above.
                g = serde_json::from_value(v.pointer("/result/facts").cloned().unwrap_or_default())
                    .unwrap_or_default();
                g.inputs.clear();
                have_identify = true;
                have_logs = true;
            }
        }
        g.class = this_class;
        if !before.0.is_empty()
            && !g.model.is_empty()
            && (before.0 != g.model || before.1 != g.serial)
        {
            return Err(format!(
                "{name}: describes {} (serial {}) but an earlier input {} (serial {}); \
                 give the outputs of one drive",
                g.model, g.serial, before.0, before.1
            ));
        }
        merge(&mut f, g);
        f.inputs.push(name.clone());
    }
    if !have_identify {
        f.missing.push(
            "no identify output: identity-based matches (ROM-mode identities, capacity) are limited"
                .into(),
        );
    }
    if !have_logs {
        f.missing.push(
            "no logs output: SMART/health data was not available, so wear and bad-sector \
             findings are missing"
                .into(),
        );
    }
    Ok(f)
}

/// Fills `a`'s empty fields from `b`, appends lists.
fn merge(a: &mut DriveFacts, b: DriveFacts) {
    fn take<T>(x: &mut Option<T>, y: Option<T>) {
        if x.is_none() {
            *x = y;
        }
    }
    fn text(x: &mut String, y: String) {
        if x.is_empty() {
            *x = y;
        }
    }
    text(&mut a.model, b.model);
    text(&mut a.serial, b.serial);
    text(&mut a.firmware, b.firmware);
    take(&mut a.capacity_bytes, b.capacity_bytes);
    take(&mut a.solid_state, b.solid_state);
    take(&mut a.rpm, b.rpm);
    take(&mut a.pci_vendor_id, b.pci_vendor_id);
    take(&mut a.pci_subsystem_vendor_id, b.pci_subsystem_vendor_id);
    take(&mut a.power_on_hours, b.power_on_hours);
    take(&mut a.temperature_c, b.temperature_c);
    take(&mut a.smart_overall_passed, b.smart_overall_passed);
    take(&mut a.usb, b.usb);
    take(&mut a.usb_id, b.usb_id);
    a.identity_anomalies.extend(b.identity_anomalies);
    a.missing.extend(b.missing);
    a.step_errors.extend(b.step_errors);
    match (&mut a.ata, b.ata) {
        (Some(x), Some(y)) => {
            take(&mut x.smart_supported, y.smart_supported);
            take(&mut x.smart_enabled, y.smart_enabled);
            if x.attributes.is_empty() {
                x.attributes = y.attributes;
            }
            if x.self_tests.is_empty() {
                x.self_tests = y.self_tests;
            }
            take(&mut x.endurance_used_percent, y.endurance_used_percent);
            take(&mut x.download_microcode, y.download_microcode);
            take(&mut x.smart_checksum_valid, y.smart_checksum_valid);
        }
        (x @ None, y) => *x = y,
        _ => {}
    }
    match (&mut a.nvme, b.nvme) {
        (Some(x), Some(y)) => {
            take(&mut x.critical_warning, y.critical_warning);
            take(&mut x.available_spare, y.available_spare);
            take(&mut x.spare_threshold, y.spare_threshold);
            take(&mut x.percentage_used, y.percentage_used);
            take(&mut x.media_errors, y.media_errors);
            take(&mut x.error_log_entries, y.error_log_entries);
            take(&mut x.unsafe_shutdowns, y.unsafe_shutdowns);
            let (fx, fy) = (&mut x.firmware, y.firmware);
            take(&mut fx.active_slot, fy.active_slot);
            take(&mut fx.next_reset_slot, fy.next_reset_slot);
            if fx.slots.is_empty() {
                fx.slots = fy.slots;
            }
            take(&mut fx.slot_count, fy.slot_count);
            take(&mut fx.slot1_read_only, fy.slot1_read_only);
            take(
                &mut fx.activation_without_reset,
                fy.activation_without_reset,
            );
            if x.recent_errors.is_empty() {
                x.recent_errors = y.recent_errors;
            }
        }
        (x @ None, y) => *x = y,
        _ => {}
    }
    if a.optical.is_none() {
        a.optical = b.optical;
    }
}

fn errors_of(f: &mut DriveFacts, r: &Value) {
    for e in arr(r, &["errors"]).iter().take(MAX_ITEMS) {
        let step = s(e, &["step"]).unwrap_or_default();
        let err = s(e, &["error"]).unwrap_or_default();
        f.step_errors.push(format!("{step}: {err}"));
    }
    for n in arr(r, &["notes"]).iter().take(MAX_ITEMS) {
        if let Some(t) = n.as_str() {
            if t.contains("not supported") || t.contains("disabled") {
                f.missing.push(t.chars().take(300).collect());
            }
        }
    }
}

fn ata_identify(f: &mut DriveFacts, v: &Value) {
    let id = get(v, &["result", "identify"]).unwrap_or(&Value::Null);
    f.model = s(id, &["model"]).unwrap_or_default();
    f.serial = s(id, &["serial"]).unwrap_or_default();
    f.firmware = s(id, &["firmware"]).unwrap_or_default();
    f.capacity_bytes = u(id, &["capacity_bytes"]);
    match s(id, &["rotation", "kind"]).as_deref() {
        Some("non_rotating") => f.solid_state = Some(true),
        Some("rpm") => {
            f.solid_state = Some(false);
            f.rpm = u(id, &["rotation", "value"]);
        }
        _ => {}
    }
    f.identity_anomalies = arr(id, &["anomalies"])
        .iter()
        .take(MAX_ITEMS)
        .filter_map(|a| a.as_str().map(str::to_string))
        .collect();
    let dm = get(id, &["download_microcode"]).map(|d| DownloadMicrocode {
        supported: b(d, &["supported"]).unwrap_or(false),
        dma_supported: b(d, &["dma_supported"]).unwrap_or(false),
        segmented_supported: b(d, &["segmented_supported"]).unwrap_or(false),
        min_blocks: u(d, &["min_blocks"]),
        max_blocks: u(d, &["max_blocks"]),
    });
    f.ata = Some(AtaFacts {
        smart_supported: b(id, &["smart_supported"]),
        smart_enabled: b(id, &["smart_enabled"]),
        download_microcode: dm,
        ..AtaFacts::default()
    });
}

fn ata_logs(f: &mut DriveFacts, v: &Value) {
    let r = get(v, &["result"]).unwrap_or(&Value::Null);
    f.model = s(r, &["model"]).unwrap_or_default();
    f.serial = s(r, &["serial"]).unwrap_or_default();
    f.firmware = s(r, &["firmware"]).unwrap_or_default();
    errors_of(f, r);
    let mut a = AtaFacts::default();
    if let Some(sm) = get(r, &["smart"]) {
        a.attributes = arr(sm, &["attributes"])
            .iter()
            .take(MAX_ITEMS)
            .filter_map(|x| {
                Some(Attr {
                    id: u8_(x, &["id"])?,
                    name: s(x, &["conventional_name"]),
                    value: u8_(x, &["value"]).unwrap_or(0),
                    worst: u8_(x, &["worst"]).unwrap_or(0),
                    threshold: None,
                    raw: u(x, &["raw"]).unwrap_or(0),
                })
            })
            .collect();
        // Checksum serialises as {"state": "valid" | "invalid", ...}.
        a.smart_checksum_valid = s(sm, &["checksum", "state"]).map(|t| t == "valid");
    } else {
        f.missing.push("SMART data was not read".into());
    }
    if let Some(st) = get(r, &["self_test_log"]) {
        a.self_tests = arr(st, &["entries"])
            .iter()
            .take(MAX_ITEMS)
            .map(|x| {
                let status = u8_(x, &["status"]).unwrap_or(0) & 0x0f;
                SelfTest {
                    test: s(x, &["test_name"]).unwrap_or_default(),
                    status,
                    status_text: s(x, &["status_text"]).unwrap_or_default(),
                    lifetime_hours: u(x, &["lifetime_hours"]).unwrap_or(0),
                    failing_lba: (3..=8)
                        .contains(&status)
                        .then(|| u(x, &["failing_lba"]))
                        .flatten(),
                }
            })
            .collect();
    }
    for page in arr(r, &["device_statistics"]).iter().take(MAX_ITEMS) {
        for st in arr(page, &["statistics"]).iter().take(MAX_ITEMS) {
            let name = s(st, &["name"]).unwrap_or_default().to_lowercase();
            if b(st, &["valid"]) == Some(false) {
                continue;
            }
            if name.contains("percentage used endurance") {
                a.endurance_used_percent = u(st, &["value"]);
            } else if name.contains("power-on hours") && f.power_on_hours.is_none() {
                f.power_on_hours = u(st, &["value"]);
            } else if name.contains("current temperature") && f.temperature_c.is_none() {
                f.temperature_c = i(st, &["celsius"]);
            }
        }
    }
    if f.power_on_hours.is_none() {
        // Attribute 9 by convention; vendors pack extra fields into the high bytes.
        f.power_on_hours = a
            .attributes
            .iter()
            .find(|x| x.id == 9)
            .map(|x| x.raw & 0xffff_ffff);
    }
    if f.temperature_c.is_none() {
        f.temperature_c = a
            .attributes
            .iter()
            .find(|x| x.id == 194)
            .map(|x| (x.raw & 0xff) as i64);
    }
    f.ata = Some(a);
}

fn nvme_identify(f: &mut DriveFacts, v: &Value) {
    let r = get(v, &["result"]).unwrap_or(&Value::Null);
    let c = get(r, &["controller"]).unwrap_or(&Value::Null);
    f.model = s(c, &["model"]).unwrap_or_default();
    f.serial = s(c, &["serial"]).unwrap_or_default();
    f.firmware = s(c, &["firmware"]).unwrap_or_default();
    f.solid_state = Some(true);
    f.pci_vendor_id = u(c, &["vid"]).and_then(|x| u16::try_from(x).ok());
    f.pci_subsystem_vendor_id = u(c, &["ssvid"]).and_then(|x| u16::try_from(x).ok());
    f.capacity_bytes = u(r, &["namespace", "size_bytes"])
        .or_else(|| u(c, &["total_capacity_bytes"]).filter(|x| *x > 0));
    f.identity_anomalies = arr(c, &["anomalies"])
        .iter()
        .chain(arr(r, &["namespace", "anomalies"]))
        .take(MAX_ITEMS)
        .filter_map(|a| a.as_str().map(str::to_string))
        .collect();
    errors_of(f, r);
    f.nvme = Some(NvmeFacts {
        firmware: FirmwareSlots {
            slot_count: u8_(c, &["frmw", "slots"]),
            slot1_read_only: b(c, &["frmw", "slot1_read_only"]),
            activation_without_reset: b(c, &["frmw", "activation_without_reset"]),
            ..FirmwareSlots::default()
        },
        ..NvmeFacts::default()
    });
}

fn nvme_logs(f: &mut DriveFacts, v: &Value) {
    let r = get(v, &["result"]).unwrap_or(&Value::Null);
    f.model = s(r, &["model"]).unwrap_or_default();
    f.serial = s(r, &["serial"]).unwrap_or_default();
    f.firmware = s(r, &["firmware"]).unwrap_or_default();
    f.solid_state = Some(true);
    errors_of(f, r);
    let mut n = NvmeFacts::default();
    if let Some(h) = get(r, &["smart_health"]) {
        n.critical_warning = u8_(h, &["critical_warning"]);
        n.available_spare = u8_(h, &["available_spare_percent"]);
        n.spare_threshold = u8_(h, &["available_spare_threshold_percent"]);
        n.percentage_used = u8_(h, &["percentage_used"]);
        n.media_errors = u(h, &["media_errors"]);
        n.error_log_entries = u(h, &["error_log_entries"]);
        n.unsafe_shutdowns = u(h, &["unsafe_shutdowns"]);
        f.power_on_hours = u(h, &["power_on_hours"]);
        f.temperature_c = u(h, &["temperature_kelvin"])
            .filter(|k| *k > 0)
            .map(|k| k as i64 - 273);
    } else {
        f.missing
            .push("the NVMe SMART / Health log was not read".into());
    }
    if let Some(fw) = get(r, &["firmware_slots"]) {
        n.firmware.active_slot = u8_(fw, &["active_slot"]);
        n.firmware.next_reset_slot = u8_(fw, &["next_reset_slot"]);
        n.firmware.slots = arr(fw, &["slots"])
            .iter()
            .take(7)
            .filter_map(|x| {
                Some(Slot {
                    slot: u8_(x, &["slot"])?,
                    revision: s(x, &["revision"])?,
                })
            })
            .collect();
    }
    n.recent_errors = arr(r, &["error_log"])
        .iter()
        .filter(|e| u(e, &["error_count"]).unwrap_or(0) != 0)
        .take(16)
        .map(|e| NvmeError {
            status: u(e, &["status"]).unwrap_or(0),
            lba: u(e, &["lba"]).unwrap_or(0),
            nsid: u(e, &["nsid"]).unwrap_or(0),
        })
        .collect();
    f.nvme = Some(n);
}

fn optical(f: &mut DriveFacts, v: &Value) {
    let r = get(v, &["result"]).unwrap_or(&Value::Null);
    let inq = get(r, &["inquiry"]).unwrap_or(&Value::Null);
    let mut o = OpticalFacts {
        vendor: s(inq, &["vendor"]).unwrap_or_default(),
        product: s(inq, &["product"]).unwrap_or_default(),
        revision: s(inq, &["revision"]).unwrap_or_default(),
        vendor_specific: s(inq, &["vendor_specific"]),
        firmware_date: s(r, &["configuration", "firmware_date"]),
        ready: b(r, &["ready"]).unwrap_or(false),
        media: s(r, &["summary", "media"]).unwrap_or_else(|| "none".into()),
        current_profile: s(r, &["configuration", "current_profile_name"]),
        profiles: arr(r, &["configuration", "profiles"])
            .iter()
            .take(MAX_ITEMS)
            .filter_map(|p| s(p, &["name"]))
            .collect(),
        raw_cd_read: b(r, &["summary", "raw_cd_read"]).unwrap_or(false),
        c2_pointers: b(r, &["summary", "c2_pointers"]),
        read_continuous: b(r, &["summary", "read_continuous"]).unwrap_or(false),
        protection_features: arr(r, &["summary", "protection_features"])
            .iter()
            .take(MAX_ITEMS)
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect(),
        blocks: u(r, &["capacity", "last_lba"]).map(|l| l + 1),
        disc_status: u8_(r, &["disc", "disc_status"]),
        sessions: u(r, &["disc", "sessions"]),
        tracks: arr(r, &["toc", "tracks"]).len() as u64,
        audio_tracks: arr(r, &["toc", "tracks"])
            .iter()
            .filter(|t| b(t, &["control", "data"]) == Some(false))
            .count() as u64,
        read_method: s(r, &["summary", "auto_read_method"]).unwrap_or_default(),
        read_retry_count: u8_(r, &["error_recovery", "read_retry_count"]),
        usb_id: s(r, &["usb_id"]),
        ..OpticalFacts::default()
    };
    if let Some(n) = get(r, &["not_ready"]) {
        let (k, a, q) = (
            u8_(n, &["key"]).unwrap_or(0),
            u8_(n, &["asc"]).unwrap_or(0),
            u8_(n, &["ascq"]).unwrap_or(0),
        );
        o.not_ready_sense = Some((k, a, q));
        o.not_ready = Some(match s(n, &["description"]) {
            Some(d) => format!("sense {k:X}h/{a:02X}h/{q:02X}h: {d}"),
            None => format!("sense {k:X}h/{a:02X}h/{q:02X}h"),
        });
    }
    f.model = format!("{} {}", o.vendor, o.product).trim().to_string();
    f.firmware = o.revision.clone();
    f.serial = s(r, &["serial"]).unwrap_or_default();
    f.capacity_bytes = u(r, &["capacity", "last_lba"])
        .and_then(|l| u(r, &["capacity", "block_len"]).map(|bl| (l + 1).saturating_mul(bl)));
    errors_of(f, r);
    f.optical = Some(o);
}

fn smartctl_class(v: &Value) -> DeviceClass {
    match s(v, &["device", "protocol"]).as_deref() {
        Some("NVMe") => DeviceClass::Nvme,
        Some("SCSI") => DeviceClass::Scsi,
        _ => DeviceClass::Ata,
    }
}

fn smartctl(f: &mut DriveFacts, v: &Value) {
    f.model = s(v, &["model_name"])
        .or_else(|| {
            let vendor = s(v, &["scsi_vendor"]).unwrap_or_default();
            let product = s(v, &["scsi_product"])?;
            Some(format!("{vendor} {product}").trim().to_string())
        })
        .unwrap_or_default();
    f.serial = s(v, &["serial_number"]).unwrap_or_default();
    f.firmware = s(v, &["firmware_version"])
        .or_else(|| s(v, &["scsi_revision"]))
        .unwrap_or_default();
    f.capacity_bytes = u(v, &["user_capacity", "bytes"]);
    match u(v, &["rotation_rate"]) {
        Some(0) => f.solid_state = Some(true),
        Some(r) => {
            f.solid_state = Some(false);
            f.rpm = Some(r);
        }
        None => {}
    }
    f.power_on_hours = u(v, &["power_on_time", "hours"]);
    f.temperature_c = i(v, &["temperature", "current"]);
    f.smart_overall_passed = b(v, &["smart_status", "passed"]);
    if let Some(m) = arr(v, &["smartctl", "messages"]).first() {
        if let Some(t) = s(m, &["string"]) {
            f.step_errors.push(format!("smartctl: {t}"));
        }
    }
    match smartctl_class(v) {
        DeviceClass::Nvme => {
            f.solid_state = Some(true);
            f.pci_vendor_id = u(v, &["nvme_pci_vendor", "id"]).and_then(|x| u16::try_from(x).ok());
            f.pci_subsystem_vendor_id =
                u(v, &["nvme_pci_vendor", "subsystem_id"]).and_then(|x| u16::try_from(x).ok());
            let h = get(v, &["nvme_smart_health_information_log"]).unwrap_or(&Value::Null);
            f.nvme = Some(NvmeFacts {
                critical_warning: u8_(h, &["critical_warning"]),
                available_spare: u8_(h, &["available_spare"]),
                spare_threshold: u8_(h, &["available_spare_threshold"]),
                percentage_used: u8_(h, &["percentage_used"]),
                media_errors: u(h, &["media_errors"]),
                error_log_entries: u(h, &["num_err_log_entries"]),
                unsafe_shutdowns: u(h, &["unsafe_shutdowns"]),
                ..NvmeFacts::default()
            });
            if f.power_on_hours.is_none() {
                f.power_on_hours = u(h, &["power_on_hours"]);
            }
        }
        DeviceClass::Ata => {
            let attributes = arr(v, &["ata_smart_attributes", "table"])
                .iter()
                .take(MAX_ITEMS)
                .filter_map(|x| {
                    Some(Attr {
                        id: u8_(x, &["id"])?,
                        name: s(x, &["name"]),
                        value: u8_(x, &["value"]).unwrap_or(0),
                        worst: u8_(x, &["worst"]).unwrap_or(0),
                        threshold: u8_(x, &["thresh"]),
                        raw: u(x, &["raw", "value"]).unwrap_or(0),
                    })
                })
                .collect();
            let self_tests = arr(v, &["ata_smart_self_test_log", "standard", "table"])
                .iter()
                .take(MAX_ITEMS)
                .map(|x| {
                    let byte = u(x, &["status", "value"]).unwrap_or(0);
                    let status = ((byte >> 4) & 0x0f) as u8;
                    SelfTest {
                        test: s(x, &["type", "string"]).unwrap_or_default(),
                        status,
                        status_text: s(x, &["status", "string"]).unwrap_or_default(),
                        lifetime_hours: u(x, &["lifetime_hours"]).unwrap_or(0),
                        failing_lba: (3..=8).contains(&status).then(|| u(x, &["lba"])).flatten(),
                    }
                })
                .collect();
            f.ata = Some(AtaFacts {
                smart_supported: b(v, &["smart_support", "available"]),
                smart_enabled: b(v, &["smart_support", "enabled"]),
                attributes,
                self_tests,
                ..AtaFacts::default()
            });
        }
        DeviceClass::Scsi | DeviceClass::Optical => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(v: Value) -> Vec<(String, Value)> {
        vec![("t.json".into(), v)]
    }

    #[test]
    fn ata_identify_and_logs_merge() {
        let id = json!({"command":"identify","interface":"ata","result":{"identify":{
            "model":"M","serial":"S","firmware":"F","capacity_bytes":1000,
            "rotation":{"kind":"rpm","value":7200},"smart_supported":true,"smart_enabled":true,
            "anomalies":["x"],
            "download_microcode":{"supported":true,"dma_supported":false,"segmented_supported":true,"min_blocks":1,"max_blocks":null}}}});
        let logs = json!({"command":"logs","interface":"ata","result":{"model":"M","serial":"S","firmware":"F",
            "smart":{"attributes":[{"id":5,"value":100,"worst":100,"raw":8,"conventional_name":"reallocated sector count"},{"id":9,"value":1,"worst":1,"raw":4294967396u64}]},
            "self_test_log":{"entries":[{"test_name":"short","status":7,"status_text":"failed, read element","lifetime_hours":12,"failing_lba":4242}]},
            "device_statistics":[{"statistics":[{"name":"Percentage Used Endurance Indicator","value":17,"valid":true}]}],
            "notes":["SMART self-test logging is not supported"],"errors":[{"step":"X","error":"ABRT"}]}});
        let f = from_documents(&[("a".into(), id), ("b".into(), logs)]).unwrap();
        assert_eq!(f.class, DeviceClass::Ata);
        assert_eq!(
            (f.model.as_str(), f.rpm, f.solid_state),
            ("M", Some(7200), Some(false))
        );
        let a = f.ata.unwrap();
        assert_eq!(a.attributes.len(), 2);
        assert_eq!(f.power_on_hours, Some(100), "high bytes masked");
        assert_eq!(a.self_tests[0].failing_lba, Some(4242));
        assert_eq!(a.endurance_used_percent, Some(17));
        assert_eq!(a.smart_enabled, Some(true));
        assert!(a.download_microcode.unwrap().segmented_supported);
        assert_eq!(f.step_errors, vec!["X: ABRT".to_string()]);
        assert!(f.missing.iter().any(|m| m.contains("self-test")));
        assert_eq!(f.inputs, vec!["a", "b"]);
    }

    #[test]
    fn mismatched_drives_are_refused() {
        let a = json!({"command":"identify","interface":"ata","result":{"identify":{"model":"A","serial":"1"}}});
        let b = json!({"command":"logs","interface":"ata","result":{"model":"B","serial":"2"}});
        let e = from_documents(&[("a".into(), a.clone()), ("b".into(), b)]).unwrap_err();
        assert!(e.contains("one drive"), "{e}");
        let n = json!({"command":"logs","interface":"nvme","result":{"model":"A","serial":"1"}});
        let e = from_documents(&[("a".into(), a), ("n".into(), n)]).unwrap_err();
        assert!(e.contains("NVMe"), "{e}");
    }

    #[test]
    fn unknown_and_failed_documents() {
        assert!(from_documents(&doc(json!({"hello":1})))
            .unwrap_err()
            .contains("not a recognised"));
        let failed = json!({"command":"identify","interface":"ata","fatal_error":{"step":"IDENTIFY DEVICE","error":"EIO"}});
        assert!(from_documents(&doc(failed)).unwrap_err().contains("EIO"));
        assert!(from_documents(&[]).is_err());
    }

    #[test]
    fn smartctl_ata_and_nvme() {
        let v = json!({"smartctl":{"version":[7,4]},"device":{"protocol":"ATA"},"model_name":"WDC WD10EZEX",
            "serial_number":"WD-1","firmware_version":"01.01A01","user_capacity":{"bytes":1000204886016u64},
            "rotation_rate":7200,"power_on_time":{"hours":12000},"smart_status":{"passed":true},
            "ata_smart_attributes":{"table":[{"id":197,"name":"Current_Pending_Sector","value":200,"worst":200,"thresh":0,"raw":{"value":24}}]},
            "ata_smart_self_test_log":{"standard":{"table":[{"type":{"string":"Extended offline"},"status":{"value":121,"string":"Completed: read failure"},"lifetime_hours":11990,"lba":123456}]}}});
        let f = from_documents(&doc(v)).unwrap();
        let a = f.ata.unwrap();
        assert_eq!(a.attributes[0].threshold, Some(0));
        assert_eq!(a.self_tests[0].status, 7);
        assert_eq!(a.self_tests[0].failing_lba, Some(123456));
        assert_eq!(f.power_on_hours, Some(12000));
        assert!(f.missing.is_empty());

        let v = json!({"smartctl":{},"device":{"protocol":"NVMe"},"model_name":"X","nvme_pci_vendor":{"id":5015,"subsystem_id":5015},
            "nvme_smart_health_information_log":{"critical_warning":8,"available_spare":100,"percentage_used":3,"media_errors":0,"power_on_hours":77}});
        let f = from_documents(&doc(v)).unwrap();
        assert_eq!(f.class, DeviceClass::Nvme);
        assert_eq!(f.pci_vendor_id, Some(0x1397));
        assert_eq!(f.nvme.unwrap().critical_warning, Some(8));
        assert_eq!(f.power_on_hours, Some(77));
    }

    #[test]
    fn hostile_values_do_not_panic() {
        let v = json!({"command":"logs","interface":"nvme","result":{"model":7,"smart_health":{
            "critical_warning":1e300,"temperature_kelvin":-5,"power_on_hours":"x"},
            "firmware_slots":{"slots":[{"slot":999,"revision":"A"},{"slot":1}]},
            "error_log":[{"error_count":1,"status":-1}]}});
        let f = from_documents(&doc(v)).unwrap();
        let n = f.nvme.unwrap();
        assert_eq!(n.critical_warning, Some(255));
        assert_eq!(n.firmware.slots.len(), 1);
        assert_eq!(f.temperature_c, None);
    }
}
