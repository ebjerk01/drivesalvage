// SPDX-License-Identifier: GPL-3.0-or-later
//! Firmware status of an optical drive: the database's knowledge (chipset,
//! read offset, quirks) and the special-firmware status (LibreDrive,
//! OmniDrive), for `optical identify` and `diagnose`.
//!
//! [`special_firmware`] is the hook the optical read engine calls before it
//! sends anything firmware-specific (for example OmniDrive raw reads): `Some`
//! only when a publicly documented, read-only method has detected the
//! firmware from the identify data already collected. With the seed database
//! it is always `None` (see `drivesalvage_diag::special` for why).
//!
//! Nothing here sends a command: it works on a [`DriveReport`] that
//! `optical identify` collected with allow-listed commands.
//!
//! Provenance: original code.

use serde::Serialize;
use serde_json::json;

use drivesalvage_diag::facts::{self, OpticalFacts};
use drivesalvage_diag::special::{self as sf, SpecialStatus, Status};
use drivesalvage_diag::Db;
pub use drivesalvage_diag::{SpecialFirmware, SpecialFirmwareKind};

use super::DriveReport;
use crate::render::line;

/// The optical facts of a report (the same conversion `diagnose` uses).
pub fn optical_facts(r: &DriveReport) -> OpticalFacts {
    let doc = json!({ "command": "optical identify", "result": r });
    facts::from_documents(&[("optical identify".into(), doc)])
        .ok()
        .and_then(|f| f.optical)
        .unwrap_or_default()
}

/// The special firmware a drive is *known* to run, by a documented read-only
/// method; `None` means unknown or absent: send nothing firmware-specific.
pub fn special_firmware(r: &DriveReport) -> Option<SpecialFirmware> {
    sf::detect(&optical_facts(r), Db::builtin())
}

/// What `optical identify` reports about the drive's firmware.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FirmwareStatus {
    pub revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firmware_date: Option<String>,
    /// The database entry of the drive model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_drive: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chipset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_offset: Option<i32>,
    /// How the database entry was found (own INQUIRY, or an enclosure).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_by: Option<String>,
    /// The entry was matched by an enclosure's generic INQUIRY only.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub match_is_guess: bool,
    /// The drive can return wrong audio without C2 errors.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub c2_unreliable: bool,
    /// The drive cannot read into the lead-out (`Some(false)`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_out_overread: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quirks: Vec<String>,
    /// The USB bridge's database entry (`db/bridges.yaml`), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_bridge: Option<drivesalvage_diag::db::UsbBridge>,
    pub special_firmware: Vec<SpecialStatus>,
}

/// The firmware status of the drive in `r`.
pub fn firmware_status(r: &DriveReport) -> FirmwareStatus {
    let o = optical_facts(r);
    let db = Db::builtin();
    let m = drivesalvage_diag::engine::optical_drive_match(
        &o.vendor,
        &o.product,
        o.usb_id.as_deref(),
        db,
    );
    let d = m.as_ref().map(|m| m.drive);
    FirmwareStatus {
        matched_by: m.as_ref().map(|m| m.describe()),
        match_is_guess: m.as_ref().is_some_and(|m| m.is_guess()),
        c2_unreliable: d.is_some_and(|d| d.c2_unreliable),
        lead_out_overread: d.and_then(|d| d.lead_out_overread),
        usb_bridge: o.usb_id.as_deref().and_then(|u| db.usb_bridge(u)).cloned(),
        revision: o.revision.clone(),
        firmware_date: o.firmware_date.clone(),
        db_drive: d.map(|d| d.id.clone()),
        chipset: d
            .and_then(|d| d.chipset.as_deref())
            .and_then(|c| db.chipset(c))
            .map(|c| c.name.clone()),
        read_offset: d.and_then(|d| d.read_offset),
        quirks: d.map(|d| d.quirks.clone()).unwrap_or_default(),
        special_firmware: sf::statuses(&o, db),
    }
}

/// One line per special firmware.
pub fn status_word(s: &SpecialStatus) -> &'static str {
    match s.status {
        Status::Detected => "detected",
        Status::NotDetected => "not detected",
        Status::Unknown => "unknown",
    }
}

/// Human-readable lines for `optical identify`.
pub fn render_status(o: &mut String, s: &FirmwareStatus) {
    if let Some(d) = &s.db_drive {
        line(o, "Database entry", d);
    }
    if let Some(m) = &s.matched_by {
        line(o, "Matched", m);
    }
    if s.c2_unreliable {
        line(
            o,
            "C2 pointers",
            "unreliable on this drive: it can return wrong audio without C2 errors; verify \
             audio rips with AccurateRip or a second drive (audio compare)",
        );
    }
    if s.lead_out_overread == Some(false) {
        line(o, "Lead-out", "not readable on this drive");
    }
    if let Some(b) = &s.usb_bridge {
        line(
            o,
            "USB bridge",
            format!("{} (USB {})", b.name, b.usb_ids.join(", ")),
        );
        for n in &b.notes {
            line(o, "Bridge note", n);
        }
    }
    if let Some(c) = &s.chipset {
        line(o, "Chipset", c);
    }
    if let Some(off) = s.read_offset {
        line(o, "Read offset", format!("{off:+} samples (AccurateRip)"));
    }
    for q in &s.quirks {
        line(o, "Quirk", q);
    }
    let shown = s
        .special_firmware
        .iter()
        .filter(|sp| sp.status != Status::Unknown || sp.candidate_hardware)
        .count();
    if shown == 0 && !s.special_firmware.is_empty() {
        let names: Vec<&str> = s
            .special_firmware
            .iter()
            .map(|sp| sp.name.as_str())
            .collect();
        line(
            o,
            "Special firmware",
            format!(
                "unknown: {} not expected on this drive (model not in the database) and \
                 not detectable read-only",
                names.join(", ")
            ),
        );
    }
    for sp in &s.special_firmware {
        if sp.status == Status::Unknown && !sp.candidate_hardware {
            continue;
        }
        line(
            o,
            &sp.name,
            format!(
                "{}: {}",
                status_word(sp),
                sp.reason.split_whitespace().collect::<Vec<_>>().join(" ")
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::optical::probe;
    use drivesalvage_vdrive::{in_process, DriveConfig, VirtualDrive};

    #[test]
    fn virtual_drive_has_no_special_firmware() {
        let mut dev = in_process(VirtualDrive::new(DriveConfig::default()));
        let r = probe::probe(&mut dev).unwrap();
        assert_eq!(special_firmware(&r), None);
        let s = firmware_status(&r);
        assert_eq!(s.revision, r.inquiry.revision);
        assert!(s.db_drive.is_none());
        assert!(s
            .special_firmware
            .iter()
            .all(|x| x.status == Status::Unknown && !x.candidate_hardware));
        let mut o = String::new();
        render_status(&mut o, &s);
        assert!(
            o.contains("Special firmware") && o.contains("unknown") && o.lines().count() == 1,
            "one line for an unknown drive: {o}"
        );
    }

    #[test]
    fn bw16d1ht_reports_unknown_with_reason() {
        let mut dev = in_process(VirtualDrive::new(DriveConfig::default()));
        let mut r = probe::probe(&mut dev).unwrap();
        r.inquiry.vendor = "ASUS".into();
        r.inquiry.product = "BW-16D1HT".into();
        r.inquiry.revision = "3.02".into();
        assert_eq!(special_firmware(&r), None);
        let s = firmware_status(&r);
        assert_eq!(s.read_offset, Some(6));
        let mut o = String::new();
        render_status(&mut o, &s);
        assert!(o.contains("OmniDrive") && o.contains("unknown"), "{o}");
        assert!(o.contains("MediaTek MT1959"), "{o}");
    }
}
