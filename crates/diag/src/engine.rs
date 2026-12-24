// SPDX-License-Identifier: GPL-3.0-or-later
//! `diagnose`: match a drive's facts against the database and the standard
//! health indicators, then explain in plain language what is likely wrong,
//! what can be recovered and the next safe step.
//!
//! Rules are conservative. SMART raw values are vendor specific; only the
//! widely published conventional meanings are used (attributes 5, 10, 187,
//! 197, 198, 199), always worded as "conventionally". NVMe critical warning
//! bits, spare, percentage used and media errors follow NVMe Base 2.0
//! (5.16.1.3). ATA self-test status codes follow ACS-4 (Table 210). Advice
//! follows docs/SAFETY.md: image first, onto another disk; never repair the
//! original.
//!
//! Provenance: original code.

use serde::{Deserialize, Serialize};

use crate::db::{Confidence, Db, Identity, IdentityKind, OpticalDrive, Severity};
use crate::facts::{DeviceClass, DriveFacts, OpticalFacts};
use crate::firmware::{self, FirmwareReport};
use crate::glob;
use crate::special::{self, SpecialStatus};

/// The overall verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Nothing in the data read points to a fault.
    NoProblemFound,
    /// Readable now, with signs of wear or errors.
    Degraded,
    /// Failing: unreadable sectors, failed self-test, critical warnings.
    Failing,
    /// The drive shows a ROM-mode, safe-mode or failure identity.
    FirmwareFailure,
    /// Optical drive without a readable disc.
    NoMedium,
}

impl State {
    pub fn text(self) -> &'static str {
        match self {
            State::NoProblemFound => "no problem found in the data read",
            State::Degraded => "degraded: readable now, with warning signs",
            State::Failing => "failing",
            State::FirmwareFailure => {
                "firmware failure: the drive does not show its normal identity"
            }
            State::NoMedium => "no readable disc in the drive",
        }
    }
}

/// One observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub severity: Severity,
    /// Stable machine-readable code.
    pub code: String,
    pub title: String,
    pub detail: String,
}

/// A controller family match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerMatch {
    /// Always true: the controller is inferred, never read.
    pub is_guess: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub basis: String,
    pub confidence: Confidence,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
}

/// A matched ROM-mode/safe-mode/failure identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityHit {
    pub id: String,
    pub kind: IdentityKind,
    pub severity: Severity,
    pub confidence: Confidence,
    pub meaning: String,
    pub recoverable: String,
    pub next_step: String,
    pub do_not: Vec<String>,
    pub matched_on: String,
    pub sources: Vec<String>,
}

/// How a known failure mode applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Applies {
    /// The running revision is listed as affected.
    Affected,
    /// The model matches but the revision is in neither list.
    RevisionUnknown,
    /// The running revision is listed as fixed.
    Fixed,
}

/// A matched failure mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureHit {
    pub id: String,
    pub title: String,
    pub applies: Applies,
    pub severity: Severity,
    pub confidence: Confidence,
    pub explanation: String,
    pub symptoms: Vec<String>,
    pub recoverable: String,
    pub next_step: String,
    pub do_not: Vec<String>,
    /// For hour-triggered defects: trigger hours minus power-on hours.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hours_until_trigger: Option<i64>,
    pub sources: Vec<String>,
}

/// A next step; `command` is the exact command line when there is one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Database knowledge about an optical drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpticalInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chipset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_offset: Option<i32>,
    /// How the database entry was found (its own INQUIRY or an enclosure).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_by: Option<String>,
    /// The drive can return wrong audio without C2 errors.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub c2_unreliable: bool,
    pub quirks: Vec<String>,
    /// The USB bridge in front of the drive, with what is known about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_bridge: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usb_bridge_notes: Vec<String>,
    pub special_firmware: Vec<SpecialStatus>,
    pub sources: Vec<String>,
}

/// The full diagnosis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnosis {
    pub state: State,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controller: Option<ControllerMatch>,
    pub identities: Vec<IdentityHit>,
    pub failure_modes: Vec<FailureHit>,
    pub findings: Vec<Finding>,
    pub recoverable: Vec<String>,
    pub next_steps: Vec<Step>,
    pub do_not: Vec<String>,
    pub firmware: FirmwareReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub optical: Option<OpticalInfo>,
    /// The USB bridge in front of a disk, by its USB ID (`db/bridges.yaml`),
    /// with its notes. Optical drives have theirs in [`OpticalInfo`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_bridge: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usb_bridge_notes: Vec<String>,
    /// The facts the diagnosis is based on (feed back with --from-json).
    pub facts: DriveFacts,
    /// Every database entry cited, as "id: url".
    pub db_entries_used: Vec<String>,
    /// The diagnosis uses seed data (public sources, unverified on hardware).
    pub uses_seed_data: bool,
}

/// The database entry of an optical drive, by INQUIRY vendor and product,
/// else by the enclosure it is in (see [`optical_drive_match`]).
pub fn optical_drive<'a>(o: &OpticalFacts, db: &'a Db) -> Option<&'a OpticalDrive> {
    optical_drive_match(&o.vendor, &o.product, o.usb_id.as_deref(), db).map(|m| m.drive)
}

/// How a drive entry was matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum MatchBasis {
    /// The drive's own INQUIRY vendor and product.
    Inquiry,
    /// The USB ID of an enclosure listed for the drive.
    EnclosureUsb { usb_id: String, enclosure: String },
    /// The INQUIRY strings an enclosure listed for the drive reports.
    EnclosureInquiry { enclosure: String, ambiguous: bool },
}

/// A drive entry and how it matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DriveMatch<'a> {
    pub drive: &'a OpticalDrive,
    pub basis: MatchBasis,
}

impl DriveMatch<'_> {
    /// The match is a guess: an enclosure's generic INQUIRY strings, which
    /// other enclosures of the brand report with other drives inside.
    pub fn is_guess(&self) -> bool {
        matches!(
            self.basis,
            MatchBasis::EnclosureInquiry {
                ambiguous: true,
                ..
            }
        )
    }

    /// One line: how the entry was found.
    pub fn describe(&self) -> String {
        match &self.basis {
            MatchBasis::Inquiry => format!("{} (by its INQUIRY)", self.drive.id),
            MatchBasis::EnclosureUsb { usb_id, enclosure } => {
                format!("{} (inside the {enclosure}, USB {usb_id})", self.drive.id)
            }
            MatchBasis::EnclosureInquiry {
                enclosure,
                ambiguous,
            } => format!(
                "{} (the INQUIRY of the {enclosure}{})",
                self.drive.id,
                if *ambiguous {
                    "; a guess: other units of this enclosure brand report the same strings \
                     with other drives inside, check the read offset"
                } else {
                    ""
                }
            ),
        }
    }
}

/// The database entry of an optical drive: by its own INQUIRY vendor and
/// product first, then by the USB ID of an enclosure that holds it
/// (`usb_id`, `vvvv:pppp` from sysfs), then by the INQUIRY strings such an
/// enclosure reports in place of the drive's.
pub fn optical_drive_match<'a>(
    vendor: &str,
    product: &str,
    usb_id: Option<&str>,
    db: &'a Db,
) -> Option<DriveMatch<'a>> {
    if let Some(d) = db
        .optical_drives
        .iter()
        .find(|d| glob::any(&d.vendor, vendor) && glob::any(&d.product, product))
    {
        return Some(DriveMatch {
            drive: d,
            basis: MatchBasis::Inquiry,
        });
    }
    if let Some(u) = usb_id.map(|u| u.trim().to_ascii_lowercase()) {
        for d in &db.optical_drives {
            if let Some(e) = d.enclosures.iter().find(|e| e.usb_ids.contains(&u)) {
                return Some(DriveMatch {
                    drive: d,
                    basis: MatchBasis::EnclosureUsb {
                        usb_id: u,
                        enclosure: e.name.clone(),
                    },
                });
            }
        }
    }
    for d in &db.optical_drives {
        if let Some(e) = d.enclosures.iter().find(|e| {
            !e.vendor.is_empty()
                && !e.product.is_empty()
                && glob::any(&e.vendor, vendor)
                && glob::any(&e.product, product)
        }) {
            return Some(DriveMatch {
                drive: d,
                basis: MatchBasis::EnclosureInquiry {
                    enclosure: e.name.clone(),
                    ambiguous: e.inquiry_ambiguous,
                },
            });
        }
    }
    None
}

fn urls(s: &[crate::db::Source]) -> Vec<String> {
    s.iter().map(|x| x.url.clone()).collect()
}

fn identity_matches(i: &Identity, f: &DriveFacts) -> Option<String> {
    let m = &i.matches;
    let mut on = Vec::new();
    for (pats, val, name) in [
        (&m.model, &f.model, "model"),
        (&m.serial, &f.serial, "serial"),
        (&m.firmware, &f.firmware, "firmware"),
    ] {
        if pats.is_empty() {
            continue;
        }
        if !glob::any(pats, val) {
            return None;
        }
        on.push(format!("{name} {val:?}"));
    }
    if let Some(max) = m.capacity_max_bytes {
        match f.capacity_bytes {
            Some(c) if c <= max => on.push(format!("capacity {c} bytes")),
            Some(_) => return None,
            // Unknown capacity: the string criteria alone decide.
            None => {}
        }
    }
    (!on.is_empty()).then(|| on.join(", "))
}

fn controller_match(f: &DriveFacts, db: &Db) -> Option<ControllerMatch> {
    // Database: model patterns first (more specific), then the PCI vendor ID.
    if let Some(c) = db
        .controllers
        .iter()
        .find(|c| !f.model.is_empty() && glob::any(&c.model_patterns, &f.model))
    {
        return Some(ControllerMatch {
            is_guess: true,
            id: Some(c.id.clone()),
            name: c.name.clone(),
            basis: format!(
                "model {:?} matches a pattern of database entry {}",
                f.model, c.id
            ),
            confidence: c.confidence,
            sources: urls(&c.sources),
        });
    }
    if let Some(vid) = f.pci_vendor_id {
        let hex = format!("{vid:04x}");
        if let Some(c) = db
            .controllers
            .iter()
            .find(|c| c.pci_vendor_ids.contains(&hex))
        {
            return Some(ControllerMatch {
                is_guess: true,
                id: Some(c.id.clone()),
                name: c.name.clone(),
                basis: format!(
                    "PCI vendor ID {hex} (Identify Controller VID) is database entry {}",
                    c.id
                ),
                confidence: c.confidence.min(Confidence::Medium),
                sources: urls(&c.sources),
            });
        }
        let name = drivesalvage_core::guess::pci_vendor_name(vid)?;
        return Some(ControllerMatch {
            is_guess: true,
            id: None,
            name: format!("unknown controller of a {name} drive"),
            basis: format!("PCI vendor ID {hex} is {name} (pci.ids); no controller entry"),
            confidence: Confidence::Low,
            sources: Vec::new(),
        });
    }
    if f.solid_state == Some(false) {
        return Some(ControllerMatch {
            is_guess: true,
            id: None,
            name: "hard disk (the maker's own HDD controller)".into(),
            basis: format!(
                "the drive reports {} rpm",
                f.rpm.map_or("a rotation rate".into(), |r| r.to_string())
            ),
            confidence: Confidence::High,
            sources: Vec::new(),
        });
    }
    None
}

fn find(fs: &mut Vec<Finding>, severity: Severity, code: &str, title: String, detail: String) {
    fs.push(Finding {
        severity,
        code: code.into(),
        title,
        detail,
    });
}

fn ata_findings(f: &DriveFacts, out: &mut Vec<Finding>) {
    let Some(a) = &f.ata else { return };
    let ssd = f.solid_state == Some(true);
    if a.smart_supported == Some(false) {
        find(
            out,
            Severity::Info,
            "smart-unsupported",
            "SMART is not supported".into(),
            "the drive reports no SMART feature set, so its own health counters are unavailable"
                .into(),
        );
    } else if a.smart_enabled == Some(false) {
        find(out, Severity::Info, "smart-disabled", "SMART is disabled".into(),
            "drivesalvage does not enable it (that changes drive state); health counters are unavailable".into());
    }
    if a.smart_checksum_valid == Some(false) {
        find(out, Severity::Warning, "smart-checksum", "SMART data checksum is wrong".into(),
            "the 512-byte SMART page failed its checksum: the values below may be garbage, which itself suggests firmware or transfer trouble".into());
    }
    for x in &a.attributes {
        let name = x
            .name
            .clone()
            .unwrap_or_else(|| format!("attribute {}", x.id));
        if let Some(t) = x.threshold {
            if t > 0 && x.value <= t {
                find(out, Severity::Critical, "smart-threshold",
                    format!("SMART attribute {} ({name}) is at or below its failure threshold", x.id),
                    format!("normalised value {} <= threshold {t}: the drive's own failure prediction has tripped", x.value));
            }
        }
        let raw = x.raw & 0xffff_ffff;
        match x.id {
            5 if raw > 0 => find(out, Severity::Warning, "reallocated",
                format!("{raw} {} reallocated", if ssd { "blocks" } else { "sectors" }),
                "attribute 5 conventionally counts sectors the drive has replaced with spares; the drive coped so far, but a growing count means the medium is degrading".into()),
            10 if raw > 0 && !ssd => find(out, Severity::Critical, "spin-retry",
                format!("{raw} spin-up retries"),
                "attribute 10 conventionally counts failed spin-up attempts: a motor, power or stuck-head problem; every power-on is a risk".into()),
            187 if raw > 0 => find(out, Severity::Warning, "reported-uncorrectable",
                format!("{raw} uncorrectable errors reported to the host"),
                "attribute 187 conventionally counts reads the drive could not correct".into()),
            197 if raw > 0 => find(out, Severity::Critical, "pending",
                format!("{raw} sectors pending (currently unreadable)"),
                "attribute 197 conventionally counts sectors that failed to read and wait for reallocation: reads of those LBAs fail now, and stressing the drive can make more fail".into()),
            198 if raw > 0 => find(out, Severity::Critical, "offline-uncorrectable",
                format!("{raw} sectors uncorrectable in the offline scan"),
                "attribute 198 conventionally counts sectors the drive's own scan could not read".into()),
            199 if raw > 0 => find(out, Severity::Warning, "crc",
                format!("{raw} interface CRC errors"),
                "attribute 199 conventionally counts transfer errors on the cable or USB bridge, not the medium: use another cable, port or bridge for imaging".into()),
            _ => {}
        }
    }
    for (k, t) in a.self_tests.iter().enumerate() {
        if !(3..=8).contains(&t.status) {
            continue;
        }
        let lba = t
            .failing_lba
            .map(|l| format!(" at LBA {l}"))
            .unwrap_or_default();
        let (sev, which) = if k == 0 {
            (Severity::Critical, "the most recent self-test")
        } else {
            (Severity::Warning, "an earlier self-test")
        };
        find(
            out,
            sev,
            "self-test-failed",
            format!("{which} failed: {}{lba}", t.status_text),
            format!(
                "{} test at {} power-on hours (status {:X}h)",
                t.test, t.lifetime_hours, t.status
            ),
        );
        break;
    }
    if let Some(p) = a.endurance_used_percent {
        if p >= 100 {
            find(out, Severity::Warning, "endurance", format!("{p} % of the rated endurance used"),
                "the drive is past its rated write endurance (device statistics); it may switch to read-only or fail without warning".into());
        } else if p >= 90 {
            find(
                out,
                Severity::Info,
                "endurance",
                format!("{p} % of the rated endurance used"),
                "close to the rated write endurance (device statistics)".into(),
            );
        }
    }
}

fn nvme_findings(f: &DriveFacts, out: &mut Vec<Finding>) {
    let Some(n) = &f.nvme else { return };
    if let Some(cw) = n.critical_warning {
        let bits: [(u8, Severity, &str, &str, &str); 6] = [
            (0, Severity::Critical, "spare-low", "available spare below threshold",
             "the drive has nearly run out of replacement blocks"),
            (1, Severity::Warning, "temperature", "temperature outside the allowed range",
             "cool the drive before and while imaging (a heatsink or airflow); hot NVMe drives throttle or drop off the bus"),
            (2, Severity::Critical, "reliability-degraded", "NVM subsystem reliability degraded",
             "significant media-related or internal errors (NVMe critical warning bit 2)"),
            (3, Severity::Critical, "read-only", "the drive has put itself in read-only mode",
             "writes fail; reads usually still work: this is the drive protecting your data, image it now"),
            (4, Severity::Warning, "volatile-backup", "volatile memory backup has failed",
             "the power-loss protection of the drive's cache failed"),
            (5, Severity::Warning, "pmr-read-only", "persistent memory region is read-only",
             "NVMe critical warning bit 5"),
        ];
        for (bit, sev, code, title, detail) in bits {
            if cw & (1 << bit) != 0 {
                find(
                    out,
                    sev,
                    code,
                    format!("critical warning: {title}"),
                    detail.into(),
                );
            }
        }
    }
    if let (Some(s), Some(t)) = (n.available_spare, n.spare_threshold) {
        if s < t && n.critical_warning.unwrap_or(0) & 1 == 0 {
            find(
                out,
                Severity::Critical,
                "spare-low",
                format!("available spare {s} % is below the threshold {t} %"),
                "the drive has nearly run out of replacement blocks".into(),
            );
        }
    }
    if let Some(m) = n.media_errors.filter(|m| *m > 0) {
        find(out, Severity::Critical, "media-errors", format!("{m} unrecovered media errors"),
            "NVMe counts reads (or writes) whose data the drive could not recover: some LBAs are unreadable".into());
    }
    if let Some(p) = n.percentage_used {
        if p >= 100 {
            find(
                out,
                Severity::Warning,
                "endurance",
                format!("{p} % of the rated endurance used"),
                "the drive is past its rated write endurance; it may switch to read-only".into(),
            );
        } else if p >= 90 {
            find(
                out,
                Severity::Info,
                "endurance",
                format!("{p} % of the rated endurance used"),
                "close to the rated write endurance".into(),
            );
        }
    }
    if !n.recent_errors.is_empty() {
        let lbas: Vec<String> = n
            .recent_errors
            .iter()
            .take(5)
            .map(|e| e.lba.to_string())
            .collect();
        find(
            out,
            Severity::Info,
            "error-log",
            format!("{} entries in the error log", n.recent_errors.len()),
            format!(
                "recent errors (LBA where given: {}); many are harmless host-side errors",
                lbas.join(", ")
            ),
        );
    }
}

fn identity_findings(f: &DriveFacts, out: &mut Vec<Finding>) {
    let mut fatal = false;
    for a in &f.identity_anomalies {
        let critical = a.contains("all 512 bytes")
            || a.contains("capacity is zero")
            || a.contains("zero sectors");
        fatal |= critical;
        find(out, if critical { Severity::Critical } else { Severity::Warning }, "identity-anomaly",
            format!("identify data anomaly: {a}"),
            "a drive whose firmware did not load often returns empty, all-ones or contradictory identify data".into());
    }
    if f.class != DeviceClass::Optical && !fatal {
        if let Some(c) = f.capacity_bytes {
            if c > 0 && c < 64 << 20 {
                find(out, Severity::Critical, "tiny-capacity", format!("the drive reports only {c} bytes"),
                    "failed SSDs commonly report a tiny capacity (a few KB or MB) when their firmware or translation tables cannot load".into());
            }
        }
    }
    if f.class != DeviceClass::Optical && f.model.trim().is_empty() {
        find(out, Severity::Critical, "no-model", "the drive reports no model string".into(),
            "a normal drive always names its model; an empty one suggests a controller without firmware".into());
    }
    if let Some(t) = f.temperature_c {
        if (70..200).contains(&t) {
            find(
                out,
                Severity::Warning,
                "hot",
                format!("drive temperature {t} °C"),
                "cool the drive before and during imaging".into(),
            );
        }
    }
    if f.smart_overall_passed == Some(false) {
        find(
            out,
            Severity::Critical,
            "smart-failed",
            "the drive's overall SMART self-assessment is FAILED".into(),
            "reported by smartctl: the drive predicts its own failure".into(),
        );
    }
    for e in &f.step_errors {
        find(
            out,
            Severity::Info,
            "step-error",
            format!("a read-only query failed: {e}"),
            "some data could not be collected; a failing drive often aborts log reads".into(),
        );
    }
}

fn optical_findings(o: &OpticalFacts, out: &mut Vec<Finding>) {
    if !o.ready {
        let (code, title) = match o.not_ready_sense {
            Some((2, 0x3a, _)) => ("no-disc", "no disc in the drive".to_string()),
            Some((2, 0x04, _)) => (
                "becoming-ready",
                "the drive is still spinning up or reading the disc".to_string(),
            ),
            _ => (
                "not-ready",
                format!(
                    "the drive is not ready ({})",
                    o.not_ready.as_deref().unwrap_or("no sense")
                ),
            ),
        };
        find(out, Severity::Info, code, title,
            "insert the disc, wait until the drive stops blinking and run diagnose again; a disc the drive never recognises may be badly damaged or of a type it cannot read".into());
        return;
    }
    if o.disc_status == Some(0) {
        find(
            out,
            Severity::Info,
            "blank",
            "the disc is blank".into(),
            "there is nothing on it to recover".into(),
        );
    }
    if o.media == "cd" {
        match (o.raw_cd_read, o.c2_pointers) {
            (true, Some(true)) => find(out, Severity::Info, "c2", "raw CD reads with C2 error pointers".into(),
                "the best case for damaged CDs: every bad byte is flagged by the drive, and re-reads are merged per sector".into()),
            (true, _) => find(out, Severity::Warning, "no-c2", "raw CD reads without C2 error pointers".into(),
                "damaged sectors are found by EDC/ECC instead; audio errors cannot be flagged, so prefer a drive with C2 pointers for damaged audio CDs".into()),
            (false, _) => find(out, Severity::Warning, "no-raw", "no raw CD reads".into(),
                "only cooked 2048-byte reads: audio tracks and damaged sectors are harder to recover; use another drive if you can".into()),
        }
        if o.audio_tracks > 0 {
            find(
                out,
                Severity::Info,
                "audio",
                format!("{} audio track(s)", o.audio_tracks),
                "audio needs the drive's read offset for bit-exact copies".into(),
            );
        }
    }
    if o.read_continuous {
        find(out, Severity::Warning, "read-continuous", "the drive's RC bit is set (mode page 01h)".into(),
            "with Read Continuous the drive may return made-up data instead of an error; drivesalvage refuses cooked reads until it is cleared".into());
    }
    if !o.protection_features.is_empty() {
        find(
            out,
            Severity::Info,
            "protection",
            format!("protection features: {}", o.protection_features.join(", ")),
            "reported only; drivesalvage does not decrypt anything".into(),
        );
    }
}

fn q(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+:=".contains(&b))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// The image command for a disk.
fn image_command(f: &DriveFacts, dev: &str, failing: bool) -> String {
    let mut c = format!(
        "drivesalvage image {} /mnt/OTHER-DISK/drive.img /mnt/OTHER-DISK/drive.map --allow-device-source --idirect --case-log /mnt/OTHER-DISK/drive.case.jsonl",
        q(dev)
    );
    if failing || f.usb == Some(true) {
        c.push_str(" --wait-reconnect");
    }
    if failing && f.class == DeviceClass::Ata {
        c.push_str(" --read-timeout 10");
    }
    c
}

fn steps_for_disk(
    f: &DriveFacts,
    dev: &str,
    state: State,
    out: &mut Vec<Step>,
    dont: &mut Vec<String>,
) {
    let failing = state == State::Failing;
    let img = image_command(f, dev, failing);
    out.push(Step {
        text: "Check the plan and the safety pre-checks first (reads and writes nothing). Replace /mnt/OTHER-DISK with a folder on a different physical disk with enough free space.".into(),
        command: Some(format!("{img} --dry-run")),
    });
    out.push(Step {
        text: if failing {
            "Image the drive once, fast areas first; unreadable areas are skipped and retried in later phases. Ctrl-C saves the mapfile; the same command resumes.".into()
        } else {
            "Image the drive (or back up the files you need) before anything else.".into()
        },
        command: Some(img),
    });
    out.push(Step {
        text: "See what was recovered and where the bad areas are.".into(),
        command: Some("drivesalvage map stats /mnt/OTHER-DISK/drive.map".into()),
    });
    out.push(Step {
        text: "Work on a copy of the image (file system repair, file carving), never on the drive."
            .into(),
        command: None,
    });
    dont.push("Do not run fsck, chkdsk or any repair tool on the drive: they write to it and can destroy what is left. Image first, repair a copy of the image.".into());
    dont.push("Do not write anything to the drive, and do not save the image onto it.".into());
    if f.solid_state == Some(true) {
        dont.push("Do not leave the SSD mounted or attached to a system that sends TRIM (fstrim timers, discard mounts): trimmed blocks read back as zeros.".into());
    }
    if failing && f.solid_state != Some(true) {
        dont.push("If the drive clicks, buzzes or does not spin up, power it off: mechanical faults get worse with every power-on and need a clean-room lab.".into());
    }
}

fn steps_for_optical(o: &OpticalFacts, dev: &str, out: &mut Vec<Step>, dont: &mut Vec<String>) {
    if !o.ready || o.disc_status == Some(0) {
        out.push(Step {
            text: "Insert the disc (or check it is a recorded disc of a type the drive reads), then run diagnose again.".into(),
            command: Some(format!("drivesalvage diagnose {}", q(dev))),
        });
        return;
    }
    let mode = if o.media == "cd" && o.raw_cd_read {
        "raw"
    } else {
        "cooked"
    };
    out.push(Step {
        text: "Read the disc into a recovery project: pass 1 reads forward, later passes re-read only missing sectors. Run it again (or with another drive) to add more reads.".into(),
        command: Some(format!("drivesalvage optical read {} --project disc.dsr --mode {mode} --passes 3", q(dev))),
    });
    out.push(Step {
        text: "Merge every read of every sector.".into(),
        command: Some("drivesalvage dsr merge disc.dsr".into()),
    });
    let export = if o.media == "cd" {
        "drivesalvage dsr export disc.dsr -o disc.cue --format cue"
    } else {
        "drivesalvage dsr export disc.dsr -o disc.iso --format image --map disc.map"
    };
    out.push(Step {
        text: "Export the image and list intact and damaged files.".into(),
        command: Some(export.into()),
    });
    dont.push("Do not polish or resurface the disc before the first full read: reads first, then physical repair if sectors are still missing.".into());
}

/// Diagnoses a drive. `device` is the device path for the suggested commands
/// (use a placeholder such as `<DEVICE>` for saved inputs).
pub fn diagnose(f: &DriveFacts, db: &Db, device: &str) -> Diagnosis {
    let mut findings = Vec::new();
    let mut used = Vec::new();
    let mut seed = false;
    let mut cite = |id: &str, s: &[crate::db::Source], is_seed: bool, used: &mut Vec<String>| {
        seed |= is_seed;
        for x in s {
            used.push(format!("{id}: {}", x.url));
        }
    };

    // Identities (ROM mode, safe mode, failure aliases).
    let mut identities = Vec::new();
    if f.class != DeviceClass::Optical {
        for i in &db.identities {
            if let Some(on) = identity_matches(i, f) {
                cite(&i.id, &i.sources, i.seed, &mut used);
                identities.push(IdentityHit {
                    id: i.id.clone(),
                    kind: i.kind,
                    severity: i.severity,
                    confidence: i.confidence,
                    meaning: i.meaning.trim().to_string(),
                    recoverable: i.recoverable.trim().to_string(),
                    next_step: i.next_step.trim().to_string(),
                    do_not: i.do_not.clone(),
                    matched_on: on,
                    sources: urls(&i.sources),
                });
            }
        }
    }

    // Failure modes of the model and firmware.
    let mut failure_modes = Vec::new();
    for m in &db.failure_modes {
        if f.model.is_empty() || !glob::any(&m.models, &f.model) {
            continue;
        }
        let applies = if glob::any(&m.affected_firmware, &f.firmware) {
            Applies::Affected
        } else if glob::any(&m.fixed_firmware, &f.firmware) {
            Applies::Fixed
        } else {
            Applies::RevisionUnknown
        };
        cite(&m.id, &m.sources, m.seed, &mut used);
        let hours_until_trigger = match (&m.trigger, f.power_on_hours) {
            (Some(t), Some(h)) => Some(t.power_on_hours as i64 - h.min(i64::MAX as u64) as i64),
            _ => None,
        };
        let severity = match applies {
            Applies::Affected => m.severity,
            Applies::RevisionUnknown => m.severity.min(Severity::Warning),
            Applies::Fixed => Severity::Info,
        };
        failure_modes.push(FailureHit {
            id: m.id.clone(),
            title: m.title.clone(),
            applies,
            severity,
            confidence: m.confidence,
            explanation: m.explanation.trim().to_string(),
            symptoms: m.symptoms.clone(),
            recoverable: m.recoverable.trim().to_string(),
            next_step: m.next_step.trim().to_string(),
            do_not: m.do_not.clone(),
            hours_until_trigger,
            sources: urls(&m.sources),
        });
    }

    let controller = if f.class == DeviceClass::Optical {
        None
    } else {
        controller_match(f, db)
    };
    if let Some(c) = controller.as_ref().and_then(|c| c.id.as_deref()) {
        if let Some(e) = db.controller(c) {
            cite(&e.id, &e.sources, e.seed, &mut used);
        }
    }

    let disk_bridge = f
        .usb_id
        .as_deref()
        .filter(|_| f.optical.is_none())
        .and_then(|u| db.usb_bridge(u));
    if let Some(b) = disk_bridge {
        cite(&b.id, &b.sources, b.seed, &mut used);
    }
    identity_findings(f, &mut findings);
    ata_findings(f, &mut findings);
    nvme_findings(f, &mut findings);
    let mut optical = None;
    if let Some(o) = &f.optical {
        optical_findings(o, &mut findings);
        let m = optical_drive_match(&o.vendor, &o.product, o.usb_id.as_deref(), db);
        let d = m.as_ref().map(|m| m.drive);
        let bridge = o.usb_id.as_deref().and_then(|u| db.usb_bridge(u));
        if let Some(b) = bridge {
            cite(&b.id, &b.sources, b.seed, &mut used);
        }
        let mut quirks = Vec::new();
        let mut sources = Vec::new();
        let mut chipset = None;
        if let Some(d) = d {
            cite(&d.id, &d.sources, d.seed, &mut used);
            quirks = d.quirks.clone();
            sources = urls(&d.sources);
            if let Some(c) = d.chipset.as_deref().and_then(|c| db.chipset(c)) {
                cite(&c.id, &c.sources, c.seed, &mut used);
                chipset = Some(c.name.clone());
            }
        }
        let sf = special::statuses(o, db);
        for s in &sf {
            if s.candidate_hardware {
                if let Some(e) = db.special(&s.id) {
                    cite(&e.id, &e.sources, e.seed, &mut used);
                }
            }
        }
        optical = Some(OpticalInfo {
            drive: d.map(|d| d.name.clone()),
            chipset,
            read_offset: d.and_then(|d| d.read_offset),
            matched_by: m.as_ref().map(DriveMatch::describe),
            c2_unreliable: d.is_some_and(|d| d.c2_unreliable),
            quirks,
            usb_bridge: bridge.map(|b| format!("{} (USB {})", b.name, b.usb_ids.join(", "))),
            usb_bridge_notes: bridge.map(|b| b.notes.clone()).unwrap_or_default(),
            special_firmware: sf,
            sources,
        });
    }

    // The verdict.
    let worst = findings.iter().map(|x| x.severity).max();
    let identity_critical = identities.iter().any(|i| i.severity == Severity::Critical);
    let state = if identity_critical
        || findings.iter().any(|x| {
            matches!(x.code.as_str(), "tiny-capacity" | "no-model")
                || (x.code == "identity-anomaly" && x.severity == Severity::Critical)
        }) {
        State::FirmwareFailure
    } else if f.optical.as_ref().is_some_and(|o| !o.ready) {
        State::NoMedium
    } else if worst == Some(Severity::Critical)
        || failure_modes.iter().any(|m| {
            m.applies == Applies::Affected
                && m.severity == Severity::Critical
                && m.hours_until_trigger.is_some_and(|h| h <= 0)
        })
    {
        State::Failing
    } else if worst == Some(Severity::Warning)
        || identities.iter().any(|i| i.severity == Severity::Warning)
        || failure_modes.iter().any(|m| m.applies == Applies::Affected)
    {
        State::Degraded
    } else {
        State::NoProblemFound
    };

    let mut recoverable = Vec::new();
    let mut next_steps = Vec::new();
    let mut do_not = Vec::new();
    for i in &identities {
        recoverable.push(i.recoverable.clone());
        next_steps.push(Step {
            text: i.next_step.clone(),
            command: None,
        });
        do_not.extend(i.do_not.iter().cloned());
    }
    for m in failure_modes.iter().filter(|m| m.applies != Applies::Fixed) {
        let when = match m.hours_until_trigger {
            Some(h) if h > 0 => format!(" (the trigger is {h} power-on hours away)"),
            Some(_) => " (the trigger point has been reached)".to_string(),
            None => String::new(),
        };
        let prefix = match m.applies {
            Applies::Affected => "Known defect of this firmware",
            _ => "Known defect of this model (firmware revision not listed, check it)",
        };
        recoverable.push(format!("{prefix}: {}{when}. {}", m.title, m.recoverable));
        next_steps.push(Step {
            text: m.next_step.clone(),
            command: None,
        });
        do_not.extend(m.do_not.iter().cloned());
    }
    match state {
        State::FirmwareFailure => {
            if identities.is_empty() {
                recoverable.push("The drive does not show a normal identity, so its data is not reachable through standard commands. The data is usually still on the medium; getting at it needs controller-level work (a specialist lab, or a drivesalvage controller plug-in when one exists for this controller).".into());
                next_steps.push(Step { text: "Power the drive off and keep it off until you decide on a lab or a controller-specific tool; note the identity shown here.".into(), command: None });
            }
            do_not.push("Do not run firmware updaters, vendor 'repair' or mass-production tools, secure erase or format: they usually re-initialise the drive and destroy the translation tables that map your data.".into());
        }
        State::Failing => recoverable.push("Most data is usually recoverable from a failing drive if it is imaged once, carefully, now: every extra hour of use can make more sectors unreadable.".into()),
        State::Degraded => recoverable.push("The data is readable now. Image or back it up soon, while it still is.".into()),
        State::NoProblemFound => if f.class != DeviceClass::Optical {
            recoverable.push("Nothing in the identify and health data points to a hardware fault. If files are missing or the disk will not mount, the problem is likely logical (file system, partition table, deletion): image first, then work on the image.".into())
        } else {
            recoverable.push("The drive and disc answer normally. Damaged areas, if any, show up when the disc is read.".into())
        },
        State::NoMedium => recoverable.push("No disc can be read yet.".into()),
    }
    if f.class != DeviceClass::Optical && state != State::FirmwareFailure {
        steps_for_disk(f, device, state, &mut next_steps, &mut do_not);
    }
    if let Some(o) = &f.optical {
        steps_for_optical(o, device, &mut next_steps, &mut do_not);
    }
    do_not.dedup();
    used.sort();
    used.dedup();

    let firmware = firmware::identify(f, db);
    let summary = {
        let what = if f.model.is_empty() {
            "The drive".to_string()
        } else {
            f.model.clone()
        };
        let first = identities
            .first()
            .map(|i| i.meaning.clone())
            .or_else(|| {
                findings
                    .iter()
                    .filter(|x| x.severity >= Severity::Warning)
                    .max_by_key(|x| x.severity)
                    .map(|x| x.title.clone())
            })
            .unwrap_or_else(|| "nothing points to a fault".into());
        format!("{what}: {}. {}", state.text(), first.trim_end_matches('.'))
    };
    Diagnosis {
        state,
        summary,
        controller,
        identities,
        failure_modes,
        findings,
        recoverable,
        next_steps,
        do_not,
        firmware,
        optical,
        usb_bridge: disk_bridge.map(|b| format!("{} (USB {})", b.name, b.usb_ids.join(", "))),
        usb_bridge_notes: disk_bridge.map(|b| b.notes.clone()).unwrap_or_default(),
        facts: f.clone(),
        db_entries_used: used,
        uses_seed_data: seed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{AtaFacts, Attr, NvmeFacts, SelfTest};

    fn ata(model: &str, fw: &str) -> DriveFacts {
        DriveFacts {
            class: DeviceClass::Ata,
            model: model.into(),
            serial: "S1".into(),
            firmware: fw.into(),
            capacity_bytes: Some(500_107_862_016),
            solid_state: Some(true),
            ata: Some(AtaFacts::default()),
            ..DriveFacts::default()
        }
    }

    #[test]
    fn diagnosis_json_reads_back() {
        // A controller guessed from pci.ids has no sources, which the JSON
        // leaves out; reading it back (the UI does) must still work.
        let mut f = ata("Healthy SSD", "1.0");
        f.pci_vendor_id = Some(0x144d);
        let d = diagnose(&f, Db::builtin(), "/dev/sdz");
        let json = serde_json::to_string(&d).unwrap();
        let back: Diagnosis = serde_json::from_str(&json).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn healthy_ssd_gets_image_advice() {
        let d = diagnose(&ata("Healthy SSD", "1.0"), Db::builtin(), "/dev/sdz");
        assert_eq!(d.state, State::NoProblemFound);
        let cmds: Vec<&str> = d
            .next_steps
            .iter()
            .filter_map(|s| s.command.as_deref())
            .collect();
        assert!(
            cmds[0].starts_with("drivesalvage image /dev/sdz ") && cmds[0].ends_with("--dry-run")
        );
        assert!(d.do_not.iter().any(|x| x.contains("fsck")));
        assert!(d.do_not.iter().any(|x| x.contains("TRIM")));
    }

    #[test]
    fn pending_sectors_and_failed_self_test_mean_failing() {
        let mut f = ata("WDC WD10EZEX-00BN5A0", "01.01A01");
        f.solid_state = Some(false);
        f.rpm = Some(7200);
        f.usb = Some(true);
        f.ata = Some(AtaFacts {
            attributes: vec![Attr {
                id: 197,
                name: None,
                value: 200,
                worst: 200,
                threshold: None,
                raw: 24,
            }],
            self_tests: vec![SelfTest {
                test: "short".into(),
                status: 7,
                status_text: "failed, read element".into(),
                lifetime_hours: 9,
                failing_lba: Some(77),
            }],
            ..AtaFacts::default()
        });
        let d = diagnose(&f, Db::builtin(), "/dev/sdb");
        assert_eq!(d.state, State::Failing);
        assert!(d.findings.iter().any(|x| x.code == "pending"));
        assert!(d.findings.iter().any(|x| x.title.contains("LBA 77")));
        let img = d.next_steps[1].command.as_deref().unwrap();
        assert!(
            img.contains("--wait-reconnect") && img.contains("--read-timeout 10"),
            "{img}"
        );
        assert!(d.do_not.iter().any(|x| x.contains("clicks")));
        assert_eq!(d.controller.unwrap().confidence, Confidence::High);
    }

    #[test]
    fn satafirm_identity_is_firmware_failure() {
        let mut f = ata("SATAFIRM   S11", "SBFM61.3");
        f.capacity_bytes = Some(0);
        let d = diagnose(&f, Db::builtin(), "/dev/sdc");
        assert_eq!(d.state, State::FirmwareFailure, "{d:#?}");
        assert_eq!(d.identities[0].id, "phison-satafirm-s11");
        assert!(
            d.next_steps.iter().all(|s| s.command.is_none()),
            "no image command for a ROM-mode drive"
        );
        assert!(d
            .do_not
            .iter()
            .any(|x| x.to_lowercase().contains("firmware")));
        assert!(d.uses_seed_data);
        assert!(!d.db_entries_used.is_empty());
    }

    #[test]
    fn tiny_capacity_without_db_match() {
        let mut f = ata("WEIRD", "X");
        f.capacity_bytes = Some(33 * 1024);
        let d = diagnose(&f, Db::builtin(), "<DEVICE>");
        assert_eq!(d.state, State::FirmwareFailure);
        assert!(d.recoverable[0].contains("controller-level"));
    }

    #[test]
    fn disk_behind_a_known_usb_bridge_names_it() {
        let db = Db::builtin();
        let mut f = ata("SOME SSD", "1");
        f.usb = Some(true);
        f.usb_id = Some("152d:2338".into());
        let d = diagnose(&f, db, "/dev/sdx");
        let b = d.usb_bridge.as_deref().unwrap_or_default();
        assert!(
            b.contains("JM20337") && b.ends_with("(USB 152d:2338)"),
            "{b}"
        );
        assert!(!d.usb_bridge_notes.is_empty());
        assert!(d
            .db_entries_used
            .iter()
            .any(|u| u.starts_with("jmicron-jm20337:")));
        // An unknown bridge: nothing named.
        f.usb_id = Some("ffff:0001".into());
        let d = diagnose(&f, db, "/dev/sdx");
        assert!(d.usb_bridge.is_none() && d.usb_bridge_notes.is_empty());
    }

    #[test]
    fn nvme_read_only_and_media_errors() {
        let f = DriveFacts {
            class: DeviceClass::Nvme,
            model: "Some NVMe".into(),
            firmware: "1".into(),
            solid_state: Some(true),
            pci_vendor_id: Some(0x1987),
            nvme: Some(NvmeFacts {
                critical_warning: Some(0b1000),
                media_errors: Some(3),
                available_spare: Some(5),
                spare_threshold: Some(10),
                ..NvmeFacts::default()
            }),
            ..DriveFacts::default()
        };
        let d = diagnose(&f, Db::builtin(), "/dev/nvme1n1");
        assert_eq!(d.state, State::Failing);
        for c in ["read-only", "media-errors", "spare-low"] {
            assert!(d.findings.iter().any(|x| x.code == c), "{c}");
        }
        let img = d.next_steps[1].command.as_deref().unwrap();
        assert!(
            !img.contains("--read-timeout"),
            "NVMe has no SCSI timeout: {img}"
        );
        assert!(d.controller.unwrap().name.contains("Phison"));
    }

    #[test]
    fn hour_bug_counts_down() {
        let mut f = ata("M4-CT256M4SSD2", "0009");
        f.power_on_hours = Some(5000);
        let d = diagnose(&f, Db::builtin(), "/dev/sdd");
        let m = d
            .failure_modes
            .iter()
            .find(|m| m.id == "crucial-m4-5184-hours")
            .expect("m4 entry");
        assert_eq!(m.applies, Applies::Affected);
        assert_eq!(m.hours_until_trigger, Some(184));
        assert_eq!(d.state, State::Degraded);
        let f2 = DriveFacts {
            firmware: "0309".into(),
            ..f
        };
        let d = diagnose(&f2, Db::builtin(), "/dev/sdd");
        let m = d
            .failure_modes
            .iter()
            .find(|m| m.id == "crucial-m4-5184-hours")
            .unwrap();
        assert_eq!(m.applies, Applies::Fixed);
        assert_eq!(d.state, State::NoProblemFound);
    }

    #[test]
    fn optical_no_disc_and_known_drive() {
        let f = DriveFacts {
            class: DeviceClass::Optical,
            model: "ASUS BW-16D1HT".into(),
            firmware: "3.02".into(),
            optical: Some(OpticalFacts {
                vendor: "ASUS".into(),
                product: "BW-16D1HT".into(),
                revision: "3.02".into(),
                not_ready_sense: Some((2, 0x3a, 0)),
                ..OpticalFacts::default()
            }),
            ..DriveFacts::default()
        };
        let d = diagnose(&f, Db::builtin(), "/dev/sr0");
        assert_eq!(d.state, State::NoMedium);
        let o = d.optical.unwrap();
        assert_eq!(o.read_offset, Some(6));
        assert!(o.chipset.unwrap().contains("MT1959"));
        assert!(o
            .special_firmware
            .iter()
            .all(|s| s.status == special::Status::Unknown));
        assert!(d.findings.iter().any(|x| x.code == "no-disc"));
    }
}
