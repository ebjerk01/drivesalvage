// SPDX-License-Identifier: GPL-3.0-or-later
//! M12.1 firmware identification (standard commands only) and matching against
//! the database's firmware hashes.
//!
//! What a drive tells about its firmware through commands drivesalvage already
//! sends:
//! - ATA: the firmware revision (IDENTIFY DEVICE words 23-26) and the DOWNLOAD
//!   MICROCODE capabilities (words 69, 83, 119, 234, 235; ACS-4 7.12.7);
//! - NVMe: the revision (Identify Controller FR, bytes 64-71), the firmware
//!   slot count and slot 1 read-only flag (FRMW, byte 260) and the Firmware
//!   Slot log (03h): the revision held in each slot, the active slot and the
//!   one activated at the next reset (NVMe Base 2.0, 5.16.1.4);
//! - optical: INQUIRY product revision level (SPC-4) and the Firmware
//!   Information feature date (010Ch, MMC-6).
//!
//! No standard command reads firmware back, so a *hash* can only come from an
//! update package the user brings (`firmware hash-package`). Matching compares
//! the reported revision with the database's entries for the model, and any
//! hash candidates with the database's hashes.
//!
//! Provenance: original code over the cited standards.

use serde::{Deserialize, Serialize};

use crate::db::{Db, FirmwareImage};
use crate::facts::{DeviceClass, DownloadMicrocode, DriveFacts, FirmwareSlots};
use crate::glob;

/// A known image the database lists for this model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownImage {
    pub id: String,
    pub revision: String,
    pub sha256: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// This image's revision is the one the drive reports as running.
    pub running: bool,
    /// This image's revision sits in a (non-active) NVMe firmware slot.
    pub in_other_slot: bool,
}

impl KnownImage {
    fn new(e: &FirmwareImage, f: &DriveFacts) -> KnownImage {
        let rev = glob::normalize(&e.revision);
        let running = !f.firmware.is_empty() && rev == glob::normalize(&f.firmware);
        let in_other_slot = f.nvme.as_ref().is_some_and(|n| {
            n.firmware.slots.iter().any(|s| {
                Some(s.slot) != n.firmware.active_slot && glob::normalize(&s.revision) == rev
            })
        });
        KnownImage {
            id: e.id.clone(),
            revision: e.revision.clone(),
            sha256: e.sha256.clone(),
            size: e.size,
            package: e.package.clone(),
            running,
            in_other_slot,
        }
    }
}

/// What the drive reports about its firmware, and what the database knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareReport {
    pub model: String,
    pub revision: String,
    /// Where the revision comes from.
    pub revision_source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nvme_slots: Option<FirmwareSlots>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ata_download_microcode: Option<DownloadMicrocode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub optical_firmware_date: Option<String>,
    /// Database images for this model.
    pub known_images: Vec<KnownImage>,
    /// Plain-language observations.
    pub notes: Vec<String>,
}

/// Database images whose model patterns match.
pub fn images_for<'a>(db: &'a Db, model: &str) -> Vec<&'a FirmwareImage> {
    db.firmware
        .iter()
        .filter(|e| glob::any(&e.models, model))
        .collect()
}

/// Builds the firmware report of a drive.
pub fn identify(f: &DriveFacts, db: &Db) -> FirmwareReport {
    let mut notes = Vec::new();
    let revision_source = match f.class {
        DeviceClass::Ata => "ATA IDENTIFY DEVICE words 23-26",
        DeviceClass::Nvme => "NVMe Identify Controller, Firmware Revision (bytes 64-71)",
        DeviceClass::Scsi => "SCSI INQUIRY product revision level (from smartctl)",
        DeviceClass::Optical => "SCSI INQUIRY product revision level",
    }
    .to_string();
    if f.firmware.trim().is_empty() {
        notes.push(
            "the drive reports an empty firmware revision: a drive whose firmware did not load \
             often does"
                .into(),
        );
    }
    let nvme_slots = f.nvme.as_ref().map(|n| n.firmware.clone());
    if let Some(s) = &nvme_slots {
        if let (Some(a), Some(n)) = (s.active_slot, s.next_reset_slot) {
            if a != n {
                notes.push(format!(
                    "slot {n} becomes active at the next reset (now slot {a}): a firmware \
                     update is pending activation; the next power cycle changes the firmware"
                ));
            }
        }
        if let Some(a) = s.active_slot {
            match s.slots.iter().find(|x| x.slot == a) {
                Some(x) if glob::normalize(&x.revision) != glob::normalize(&f.firmware) => {
                    notes.push(format!(
                        "the active slot {a} holds {:?} but Identify Controller reports {:?}",
                        x.revision, f.firmware
                    ));
                }
                Some(_) => {}
                None if !s.slots.is_empty() => notes.push(format!(
                    "the Firmware Slot log names slot {a} as active but lists no revision for it"
                )),
                None => {}
            }
        }
        if s.slots.is_empty() && s.active_slot.is_none() {
            notes.push("the Firmware Slot log was not read (run logs, or diagnose live)".into());
        }
    }
    let ata_download_microcode = f.ata.as_ref().and_then(|a| a.download_microcode);
    if let Some(d) = ata_download_microcode {
        if !d.supported {
            notes.push(
                "IDENTIFY reports no DOWNLOAD MICROCODE support: firmware can only be changed \
                 through vendor tools, if at all"
                    .into(),
            );
        }
    }
    let known: Vec<KnownImage> = images_for(db, &f.model)
        .into_iter()
        .map(|e| KnownImage::new(e, f))
        .collect();
    if known.is_empty() {
        notes.push(format!(
            "the database has no firmware hashes for {:?} yet; `firmware hash-package` on the \
             vendor's update package makes an entry to contribute (docs/DB.md)",
            f.model
        ));
    } else if !known.iter().any(|k| k.running) {
        notes.push(format!(
            "revision {:?} is not among the {} known image(s) for this model",
            f.firmware,
            known.len()
        ));
    }
    FirmwareReport {
        model: f.model.clone(),
        revision: f.firmware.clone(),
        revision_source,
        nvme_slots,
        ata_download_microcode,
        optical_firmware_date: f.optical.as_ref().and_then(|o| o.firmware_date.clone()),
        known_images: known,
        notes,
    }
}

/// A hash to look up (from `firmware hash-package`, or given by hand).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub sha256: String,
    pub size: Option<u64>,
    /// Where it came from (package path and carve path).
    pub origin: String,
}

/// The verdict for one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// A known image of this model, the revision the drive runs.
    RunningImage,
    /// A known image of this model, another revision.
    OtherRevision,
    /// A known image, but of another model.
    OtherModel,
    /// Not in the database.
    Unknown,
}

/// One candidate's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateMatch {
    pub candidate: Candidate,
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_revision: Option<String>,
    pub explanation: String,
}

/// `firmware match`: the drive's revision and the candidates against the DB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchReport {
    pub firmware: FirmwareReport,
    pub candidates: Vec<CandidateMatch>,
    /// One-line conclusion.
    pub conclusion: String,
}

/// Compares candidates with the database for this drive.
pub fn match_candidates(f: &DriveFacts, db: &Db, candidates: &[Candidate]) -> MatchReport {
    let firmware = identify(f, db);
    let mut out = Vec::new();
    for c in candidates {
        let h = c.sha256.to_ascii_lowercase();
        let hit = db.firmware.iter().find(|e| e.sha256 == h);
        let (verdict, explanation) = match hit {
            None => (
                Verdict::Unknown,
                "not in the database (a new image, a container, or not firmware)".to_string(),
            ),
            Some(e) if !glob::any(&e.models, &f.model) => (
                Verdict::OtherModel,
                format!(
                    "known image {} for {} (revision {}), not for {:?}: do not use it with \
                     this drive",
                    e.id,
                    e.models.join(", "),
                    e.revision,
                    f.model
                ),
            ),
            Some(e) if glob::normalize(&e.revision) == glob::normalize(&f.firmware) => (
                Verdict::RunningImage,
                format!(
                    "known image {} of revision {}: the revision the drive reports running",
                    e.id, e.revision
                ),
            ),
            Some(e) => (
                Verdict::OtherRevision,
                format!(
                    "known image {} of revision {}; the drive reports {:?}",
                    e.id, e.revision, f.firmware
                ),
            ),
        };
        if let (Some(e), Some(sz)) = (hit, c.size) {
            if e.size != sz {
                // Same hash, different size cannot happen for SHA-256 in practice;
                // a mismatch means a bad database entry.
                out.push(CandidateMatch {
                    candidate: c.clone(),
                    verdict: Verdict::Unknown,
                    entry: Some(e.id.clone()),
                    entry_revision: Some(e.revision.clone()),
                    explanation: format!(
                        "hash matches entry {} but its size is {} and the candidate's {sz}: \
                         the database entry is wrong",
                        e.id, e.size
                    ),
                });
                continue;
            }
        }
        out.push(CandidateMatch {
            candidate: c.clone(),
            verdict,
            entry: hit.map(|e| e.id.clone()),
            entry_revision: hit.map(|e| e.revision.clone()),
            explanation,
        });
    }
    let conclusion = if out.iter().any(|m| m.verdict == Verdict::RunningImage) {
        format!(
            "the package holds the image of revision {} that the drive runs",
            f.firmware
        )
    } else if let Some(m) = out.iter().find(|m| m.verdict == Verdict::OtherRevision) {
        format!(
            "the package holds a known image of this model, revision {}, not the running {}",
            m.entry_revision.as_deref().unwrap_or("?"),
            f.firmware
        )
    } else if out.iter().any(|m| m.verdict == Verdict::OtherModel) {
        "the package holds images of other models only".to_string()
    } else if candidates.is_empty() {
        if firmware.known_images.iter().any(|k| k.running) {
            format!("revision {} is a known image for this model", f.firmware)
        } else {
            format!("revision {} has no known image in the database", f.firmware)
        }
    } else {
        "no candidate is in the database".to_string()
    };
    MatchReport {
        firmware,
        candidates: out,
        conclusion,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{NvmeFacts, Slot};

    const DB: &str = r#"
schema: 1
firmware:
  - id: test-fw-a
    vendor: Example
    models: ["TEST SSD*"]
    revision: "FW1"
    sha256: "1111111111111111111111111111111111111111111111111111111111111111"
    size: 4096
    seed: false
    confidence: high
    sources: [{url: "https://example.org/fw", title: t, kind: vendor, accessed: 2026-12-22}]
  - id: test-fw-b
    vendor: Example
    models: ["TEST SSD*"]
    revision: "FW2"
    sha256: "2222222222222222222222222222222222222222222222222222222222222222"
    size: 4096
    seed: false
    confidence: high
    sources: [{url: "https://example.org/fw", title: t, kind: vendor, accessed: 2026-12-22}]
  - id: test-fw-other
    vendor: Example
    models: ["OTHER*"]
    revision: "X1"
    sha256: "3333333333333333333333333333333333333333333333333333333333333333"
    size: 10
    seed: false
    confidence: high
    sources: [{url: "https://example.org/fw", title: t, kind: vendor, accessed: 2026-12-22}]
"#;

    fn drive() -> DriveFacts {
        DriveFacts {
            class: DeviceClass::Nvme,
            model: "TEST SSD 1TB".into(),
            firmware: "FW1".into(),
            nvme: Some(NvmeFacts {
                firmware: FirmwareSlots {
                    active_slot: Some(1),
                    next_reset_slot: Some(2),
                    slots: vec![
                        Slot {
                            slot: 1,
                            revision: "FW1".into(),
                        },
                        Slot {
                            slot: 2,
                            revision: "FW2".into(),
                        },
                    ],
                    ..FirmwareSlots::default()
                },
                ..NvmeFacts::default()
            }),
            ..DriveFacts::default()
        }
    }

    fn cand(h: &str, size: u64) -> Candidate {
        Candidate {
            sha256: h.repeat(64),
            size: Some(size),
            origin: "pkg".into(),
        }
    }

    #[test]
    fn identify_reports_slots_and_known_images() {
        let (db, e) = Db::from_sources([("t.yaml", DB)]);
        assert!(e.is_empty() && db.validate().is_empty());
        let r = identify(&drive(), &db);
        assert_eq!(r.known_images.len(), 2);
        assert!(r.known_images[0].running && !r.known_images[0].in_other_slot);
        assert!(r.known_images[1].in_other_slot);
        assert!(
            r.notes.iter().any(|n| n.contains("next reset")),
            "{:?}",
            r.notes
        );
    }

    #[test]
    fn verdicts() {
        let (db, _) = Db::from_sources([("t.yaml", DB)]);
        let m = match_candidates(
            &drive(),
            &db,
            &[
                cand("1", 4096),
                cand("2", 4096),
                cand("3", 10),
                cand("4", 1),
                cand("1", 5),
            ],
        );
        let v: Vec<Verdict> = m.candidates.iter().map(|c| c.verdict).collect();
        assert_eq!(
            v,
            vec![
                Verdict::RunningImage,
                Verdict::OtherRevision,
                Verdict::OtherModel,
                Verdict::Unknown,
                Verdict::Unknown
            ]
        );
        assert!(m.candidates[4].explanation.contains("entry is wrong"));
        assert!(m.conclusion.contains("runs"));
        let m = match_candidates(&drive(), &db, &[]);
        assert!(m.conclusion.contains("known image"));
        let mut d = drive();
        d.model = "NOBODY".into();
        let r = identify(&d, &db);
        assert!(r.notes.iter().any(|n| n.contains("no firmware hashes")));
    }
}
