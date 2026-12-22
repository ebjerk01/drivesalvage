// SPDX-License-Identifier: GPL-3.0-or-later
//! Special optical-drive firmware (LibreDrive, OmniDrive): status reporting and
//! the detection hook other modules use before sending anything special.
//!
//! Rule (project policy): detect only by methods the projects' own
//! public documentation describes, and only with commands already on the
//! allow-list. Where no such method exists the status is **unknown** and the
//! report says why. The database entry of each firmware (`db/optical/`) holds
//! the method and its citation; this module only applies it.
//!
//! As of 2026-12-22 neither project documents a read-only identity marker:
//! - OmniDrive's README and wiki (<https://github.com/RibShark/OmniDrive>,
//!   wiki page "Custom ATAPI Commands") document the firmware's own command but
//!   no INQUIRY string or other identity a host could read;
//! - LibreDrive is a mode MakeMKV enables; MakeMKV's forum documents the status
//!   MakeMKV shows, not a method another program could use.
//!
//! So [`detect`] returns `None` for every drive with the seed database. A
//! future database entry with a documented `inquiry_revision` or
//! `inquiry_vendor_specific` method makes it return `Some` without code
//! changes.
//!
//! Provenance: original code; facts from the cited public READMEs and forum
//! posts only (no firmware, no private research).

use serde::{Deserialize, Serialize};

use crate::db::{Db, Detection};
use crate::facts::OpticalFacts;
use crate::glob;

/// Which special firmware. Kept deliberately small and stable: the optical
/// read engine matches on it to decide whether firmware-specific commands may
/// be sent at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecialFirmwareKind {
    /// MakeMKV's LibreDrive mode.
    LibreDrive,
    /// RibShark's OmniDrive firmware (raw reads through READ DISC RAW, C0h).
    OmniDrive,
}

impl SpecialFirmwareKind {
    /// The database id of the firmware's entry.
    pub fn db_id(self) -> &'static str {
        match self {
            SpecialFirmwareKind::LibreDrive => "libredrive",
            SpecialFirmwareKind::OmniDrive => "omnidrive",
        }
    }

    fn from_db_id(id: &str) -> Option<Self> {
        match id {
            "libredrive" => Some(SpecialFirmwareKind::LibreDrive),
            "omnidrive" => Some(SpecialFirmwareKind::OmniDrive),
            _ => None,
        }
    }
}

/// A positive detection: the drive runs this firmware, established by a
/// publicly documented, read-only method. `basis` says which.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecialFirmware {
    pub kind: SpecialFirmwareKind,
    pub basis: String,
}

/// The status of one special firmware for one drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Detected by a documented method.
    Detected,
    /// A documented method exists and says no.
    NotDetected,
    /// No documented read-only method: cannot tell.
    Unknown,
}

/// The report line for one special firmware.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecialStatus {
    pub id: String,
    pub name: String,
    pub status: Status,
    /// The drive is a model or chipset the firmware's documentation names.
    pub candidate_hardware: bool,
    /// Why the status is what it is.
    pub reason: String,
    /// Capabilities per the firmware's public documentation.
    pub capabilities: Vec<String>,
    pub sources: Vec<String>,
}

/// Positive detection only. The optical engine must treat `None` as "do not
/// send firmware-specific commands" (an explicit operator override is that
/// engine's decision, recorded in its own log).
pub fn detect(o: &OpticalFacts, db: &Db) -> Option<SpecialFirmware> {
    statuses(o, db)
        .into_iter()
        .filter(|s| s.status == Status::Detected)
        .find_map(|s| {
            Some(SpecialFirmware {
                kind: SpecialFirmwareKind::from_db_id(&s.id)?,
                basis: s.reason,
            })
        })
}

/// The status of every special firmware in the database for this drive.
pub fn statuses(o: &OpticalFacts, db: &Db) -> Vec<SpecialStatus> {
    let drive = crate::engine::optical_drive(o, db);
    db.special_firmware
        .iter()
        .map(|sf| {
            let by_model = drive.is_some_and(|d| d.special_firmware.contains(&sf.id));
            let by_chipset = drive
                .and_then(|d| d.chipset.as_deref())
                .is_some_and(|c| sf.chipsets.iter().any(|x| x == c));
            let candidate_hardware = by_model || by_chipset;
            let hw = match (drive, candidate_hardware) {
                (Some(d), true) => format!(
                    "{} is hardware {}'s public documentation names",
                    d.name, sf.name
                ),
                (Some(d), false) => format!("{} is not hardware {} documents", d.name, sf.name),
                (None, _) => "the drive model is not in the database".to_string(),
            };
            let (status, how) = match &sf.detection {
                Detection::None { why } => (Status::Unknown, why.clone()),
                Detection::InquiryRevision { patterns } => {
                    if glob::any(patterns, &o.revision) {
                        (
                            Status::Detected,
                            format!(
                                "INQUIRY revision {:?} matches the documented marker",
                                o.revision
                            ),
                        )
                    } else {
                        (
                            Status::NotDetected,
                            format!(
                                "INQUIRY revision {:?} lacks the documented marker",
                                o.revision
                            ),
                        )
                    }
                }
                Detection::InquiryVendorSpecific { patterns } => {
                    let vs = o.vendor_specific.as_deref().unwrap_or("");
                    if glob::any(patterns, vs) {
                        (
                            Status::Detected,
                            format!(
                                "INQUIRY vendor-specific bytes {vs:?} match the documented marker"
                            ),
                        )
                    } else {
                        (
                            Status::NotDetected,
                            "INQUIRY vendor-specific bytes lack the documented marker".to_string(),
                        )
                    }
                }
            };
            SpecialStatus {
                id: sf.id.clone(),
                name: sf.name.clone(),
                status,
                candidate_hardware,
                reason: format!("{how} ({hw})"),
                capabilities: sf.capabilities.clone(),
                sources: sf.sources.iter().map(|s| s.url.clone()).collect(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bw16() -> OpticalFacts {
        OpticalFacts {
            vendor: "ASUS".into(),
            product: "BW-16D1HT".into(),
            revision: "3.02".into(),
            ..OpticalFacts::default()
        }
    }

    #[test]
    fn seed_db_reports_unknown_never_detected() {
        let db = Db::builtin();
        let st = statuses(&bw16(), db);
        let omni = st
            .iter()
            .find(|s| s.id == "omnidrive")
            .expect("omnidrive entry");
        assert_eq!(omni.status, Status::Unknown);
        assert!(omni.candidate_hardware, "{omni:?}");
        assert!(omni.reason.contains("C0h"), "{}", omni.reason);
        let libre = st
            .iter()
            .find(|s| s.id == "libredrive")
            .expect("libredrive entry");
        assert_eq!(libre.status, Status::Unknown);
        assert_eq!(detect(&bw16(), db), None);
        let other = OpticalFacts {
            vendor: "DSTEST".into(),
            product: "VIRTUAL".into(),
            ..OpticalFacts::default()
        };
        assert!(statuses(&other, db).iter().all(|s| !s.candidate_hardware));
    }

    #[test]
    fn documented_marker_detects() {
        let yaml = r#"
schema: 1
optical_chipsets:
  - {id: chip-x, name: X, vendor: V, seed: false, confidence: low,
     sources: [{url: "https://example.org", title: t, kind: readme, accessed: 2026-12-22}]}
special_firmware:
  - id: omnidrive
    name: OmniDrive
    chipsets: [chip-x]
    detection: {method: inquiry_revision, patterns: ["*OMNI*"]}
    capabilities: [raw reads]
    seed: false
    confidence: low
    sources: [{url: "https://example.org", title: t, kind: readme, accessed: 2026-12-22}]
"#;
        let (db, errs) = Db::from_sources([("t.yaml", yaml)]);
        assert!(errs.is_empty(), "{errs:?}");
        assert!(db.validate().is_empty(), "{:?}", db.validate());
        let mut o = bw16();
        assert_eq!(detect(&o, &db), None);
        o.revision = "OMNI1".into();
        let d = detect(&o, &db).unwrap();
        assert_eq!(d.kind, SpecialFirmwareKind::OmniDrive);
        assert!(d.basis.contains("OMNI1"));
    }
}
