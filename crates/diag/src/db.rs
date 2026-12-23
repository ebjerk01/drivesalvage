// SPDX-License-Identifier: GPL-3.0-or-later
//! The community database: schema, loading and validation.
//!
//! The database is a directory of YAML files (`db/` in the repository). Each
//! file holds lists of entries of the kinds below; any file may hold any kind.
//! The schema is these types (unknown fields are refused) plus the semantic
//! checks in [`Db::validate`]; `docs/DB.md` documents both for contributors.
//! The files are compiled into the binary (see `build.rs`).
//!
//! What the database may hold: identity strings, failure descriptions, links
//! to public write-ups and **firmware hashes only**. It never holds firmware,
//! vendor tools or anything taken from them (docs/CLEANROOM.md).
//!
//! Provenance: original code.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::glob;

mod generated {
    include!(concat!(env!("OUT_DIR"), "/db_files.rs"));
}

/// The schema version this build reads.
pub const SCHEMA_VERSION: u32 = 1;

/// How sure an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// How serious a state or failure is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

/// What kind of public source a citation is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// A standard or specification.
    Standard,
    /// The manufacturer's own page, advisory or release notes.
    Vendor,
    /// A public registry (pci.ids, AccurateRip offsets).
    Registry,
    /// A project's public README or wiki.
    Readme,
    /// A community wiki.
    Wiki,
    /// Press coverage.
    Press,
    /// A public forum thread.
    Forum,
    /// A recovery company's public article (commercial interest).
    Lab,
    /// Our own observation of a drive we own (say which in `note`).
    Observation,
}

/// One citation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub url: String,
    pub title: String,
    pub kind: SourceKind,
    /// When the source was read (YYYY-MM-DD).
    pub accessed: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Drive interfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Iface {
    Sata,
    Pata,
    Nvme,
    Sas,
    Usb,
}

/// A controller family.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Controller {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub interfaces: Vec<Iface>,
    /// PCI vendor IDs (4 hex digits) that NVMe Identify Controller VID reports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pci_vendor_ids: Vec<String>,
    /// Model-string patterns of drives publicly reported with this controller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub seed: bool,
    pub confidence: Confidence,
    pub sources: Vec<Source>,
}

/// What kind of special identity a drive shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityKind {
    /// The controller's boot ROM answers; the firmware did not load.
    RomMode,
    /// A reduced firmware runs (safe mode, panic mode).
    SafeMode,
    /// A factory or fallback identity shown when the drive's own identity
    /// (on the medium or in a ROM) cannot be read.
    FactoryAlias,
    /// A documented failure state that changes the reported identity.
    FailureState,
}

/// The identity fields an entry matches. Every given criterion must hold; at
/// least one string criterion is required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityMatch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub serial: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub firmware: Vec<String>,
    /// The reported capacity is at most this many bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_max_bytes: Option<u64>,
}

/// A known ROM-mode, safe-mode or failure identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub id: String,
    pub kind: IdentityKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<String>,
    #[serde(rename = "match")]
    pub matches: IdentityMatch,
    pub severity: Severity,
    /// What the identity means, in plain language.
    pub meaning: String,
    /// What can and cannot be recovered.
    pub recoverable: String,
    /// The next safe step.
    pub next_step: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub do_not: Vec<String>,
    pub seed: bool,
    pub confidence: Confidence,
    pub sources: Vec<Source>,
}

/// When a firmware defect strikes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    /// The defect strikes when power-on hours reach this value.
    pub power_on_hours: u64,
}

/// A known failure mode of a model or firmware.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureMode {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub controllers: Vec<String>,
    /// Model-string patterns the failure applies to.
    pub models: Vec<String>,
    /// Firmware revisions publicly reported as affected (patterns).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected_firmware: Vec<String>,
    /// Firmware revisions publicly reported as fixed (patterns).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixed_firmware: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Trigger>,
    pub severity: Severity,
    pub symptoms: Vec<String>,
    pub explanation: String,
    pub recoverable: String,
    pub next_step: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub do_not: Vec<String>,
    pub seed: bool,
    pub confidence: Confidence,
    pub sources: Vec<Source>,
}

/// A known firmware image: hashes and identity only, never the image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirmwareImage {
    pub id: String,
    pub vendor: String,
    /// Model-string patterns the image is for.
    pub models: Vec<String>,
    /// The revision string the drive reports when it runs this image.
    pub revision: String,
    /// SHA-256 of the carved image, 64 lower-case hex digits.
    pub sha256: String,
    pub size: u64,
    /// The update package's file name, as the vendor publishes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// SHA-256 of the whole package, so others can check they have the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_sha256: Option<String>,
    /// Where `firmware hash-package` found the image inside the package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carve_path: Option<String>,
    pub seed: bool,
    pub confidence: Confidence,
    pub sources: Vec<Source>,
}

/// An optical drive chipset family.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpticalChipset {
    pub id: String,
    pub name: String,
    pub vendor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub seed: bool,
    pub confidence: Confidence,
    pub sources: Vec<Source>,
}

/// An optical drive model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpticalDrive {
    pub id: String,
    pub name: String,
    /// INQUIRY vendor patterns.
    pub vendor: Vec<String>,
    /// INQUIRY product patterns.
    pub product: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chipset: Option<String>,
    /// Read offset correction in samples (AccurateRip convention).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_offset: Option<i32>,
    /// Audio write offset in samples (DAE Features / EAC convention: a disc
    /// burned without correction is ripped this many samples away from the
    /// source by an offset-corrected reader; negative is early).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_offset: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quirks: Vec<String>,
    /// The drive can return wrong audio samples without C2 error pointers
    /// (and identical on a re-read): C2 and test & copy do not prove a rip.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub c2_unreliable: bool,
    /// The drive reads audio sectors past the lead-out start (`false`: it
    /// refuses, so a positive read offset leaves the last samples unread).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_out_overread: Option<bool>,
    /// Enclosures that hold this drive and report their own INQUIRY.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enclosures: Vec<Enclosure>,
    /// Special firmware (ids) publicly documented for this drive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub special_firmware: Vec<String>,
    pub seed: bool,
    pub confidence: Confidence,
    pub sources: Vec<Source>,
}

/// An external enclosure (a USB bridge in front of the drive) that reports
/// its own INQUIRY instead of the drive's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enclosure {
    pub name: String,
    /// USB `vvvv:pppp` (lower-case hex) of the enclosure, read from sysfs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usb_ids: Vec<String>,
    /// INQUIRY vendor patterns the enclosure reports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vendor: Vec<String>,
    /// INQUIRY product patterns the enclosure reports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub product: Vec<String>,
    /// The INQUIRY strings alone do not identify the drive inside (other
    /// enclosures of the brand report the same strings with other drives):
    /// a match by INQUIRY only is a guess.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inquiry_ambiguous: bool,
}

/// A USB bridge (or an enclosure whose bridge chip is unknown): how it
/// passes commands and errors through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsbBridge {
    pub id: String,
    pub name: String,
    /// USB `vvvv:pppp` (lower-case hex).
    pub usb_ids: Vec<String>,
    /// The bridge chip, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chip: Option<String>,
    /// USB 2.0 (480 Mbit/s) or 3.x.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_speed: Option<String>,
    /// SCSI / ATA Translation (ATA PASS-THROUGH) works through it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sat: Option<bool>,
    /// A read of an unreadable sector can hold the bridge about this many
    /// seconds before it answers or resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_hang_seconds: Option<u32>,
    /// A command timeout ends in a USB reset of the bridge (the device may
    /// re-enumerate).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resets_on_timeout: bool,
    /// An unreadable sector can come back as GOOD status with fewer bytes
    /// than asked (a short transfer) instead of a MEDIUM ERROR.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub short_transfer_on_error: bool,
    /// A one-sector READ CD with C2 error flags (2646 bytes) is cut short
    /// even on good sectors; the C2 and block error layout (2648) works.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub c2_single_sector_short: bool,
    /// Plain-language facts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub seed: bool,
    pub confidence: Confidence,
    pub sources: Vec<Source>,
}

/// How a special firmware can be detected without sending anything new.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum Detection {
    /// No public, read-only detection method is documented.
    None { why: String },
    /// The INQUIRY revision matches one of these patterns.
    InquiryRevision { patterns: Vec<String> },
    /// The INQUIRY vendor-specific bytes (36-55) match one of these patterns.
    InquiryVendorSpecific { patterns: Vec<String> },
}

/// A third-party drive firmware or firmware mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecialFirmware {
    pub id: String,
    pub name: String,
    /// Chipsets the project's public documentation names.
    pub chipsets: Vec<String>,
    pub detection: Detection,
    /// What it adds, per its public documentation.
    pub capabilities: Vec<String>,
    pub seed: bool,
    pub confidence: Confidence,
    pub sources: Vec<Source>,
}

/// One database file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbFile {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub controllers: Vec<Controller>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<Identity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_modes: Vec<FailureMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub firmware: Vec<FirmwareImage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optical_chipsets: Vec<OpticalChipset>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optical_drives: Vec<OpticalDrive>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub special_firmware: Vec<SpecialFirmware>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usb_bridges: Vec<UsbBridge>,
}

/// A problem found while loading or validating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DbError {
    /// The file (path below db/).
    pub file: String,
    /// The entry id, if the problem is in one entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    pub message: String,
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.entry {
            Some(e) => write!(f, "{}: {e}: {}", self.file, self.message),
            None => write!(f, "{}: {}", self.file, self.message),
        }
    }
}

/// The loaded database: every file's entries, merged.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Db {
    pub controllers: Vec<Controller>,
    pub identities: Vec<Identity>,
    pub failure_modes: Vec<FailureMode>,
    pub firmware: Vec<FirmwareImage>,
    pub optical_chipsets: Vec<OpticalChipset>,
    pub optical_drives: Vec<OpticalDrive>,
    pub special_firmware: Vec<SpecialFirmware>,
    pub usb_bridges: Vec<UsbBridge>,
    /// Which file each entry id came from.
    #[serde(skip)]
    origin: BTreeMap<String, String>,
    /// Files loaded.
    pub files: Vec<String>,
}

/// Largest database file accepted (a file is text; this guards `db validate DIR`).
const MAX_FILE: u64 = 1 << 20;
/// Most files read from a directory.
const MAX_FILES: usize = 4096;

impl Db {
    /// The database compiled into this build. Panics only if the compiled-in
    /// files do not parse, which the test suite rules out.
    pub fn builtin() -> &'static Db {
        use std::sync::OnceLock;
        static DB: OnceLock<Db> = OnceLock::new();
        DB.get_or_init(|| {
            let (db, errors) = Db::from_sources(generated::FILES.iter().copied());
            debug_assert!(errors.is_empty(), "built-in database: {errors:?}");
            db
        })
    }

    /// The compiled-in files (path below db/, YAML text).
    pub fn builtin_files() -> &'static [(&'static str, &'static str)] {
        generated::FILES
    }

    /// Parses files; returns what parsed and every parse error. Run
    /// [`Db::validate`] for the semantic checks.
    pub fn from_sources<'a>(
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> (Db, Vec<DbError>) {
        let mut db = Db::default();
        let mut errors = Vec::new();
        for (name, text) in files {
            db.files.push(name.to_string());
            match serde_yaml::from_str::<DbFile>(text) {
                Ok(f) => {
                    if f.schema != SCHEMA_VERSION {
                        errors.push(DbError {
                            file: name.into(),
                            entry: None,
                            message: format!(
                                "schema {} is not supported (this build reads schema {SCHEMA_VERSION})",
                                f.schema
                            ),
                        });
                        continue;
                    }
                    db.add(name, f);
                }
                Err(e) => errors.push(DbError {
                    file: name.into(),
                    entry: None,
                    message: e.to_string(),
                }),
            }
        }
        (db, errors)
    }

    /// Loads every `*.yaml` below `dir` (for `db validate DIR`).
    pub fn from_dir(dir: &Path) -> Result<(Db, Vec<DbError>), String> {
        let mut paths = Vec::new();
        walk(dir, dir, &mut paths, 0)?;
        paths.sort();
        let mut texts = Vec::new();
        for (rel, p) in &paths {
            let meta = std::fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
            if meta.len() > MAX_FILE {
                return Err(format!(
                    "{}: {} bytes; database files are text of at most {MAX_FILE} bytes",
                    p.display(),
                    meta.len()
                ));
            }
            let t = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
            texts.push((rel.clone(), t));
        }
        if texts.is_empty() {
            return Err(format!("{}: no .yaml files found", dir.display()));
        }
        Ok(Db::from_sources(
            texts.iter().map(|(a, b)| (a.as_str(), b.as_str())),
        ))
    }

    fn add(&mut self, file: &str, f: DbFile) {
        let mut note = |id: &str| {
            self.origin
                .entry(id.to_string())
                .or_insert_with(|| file.to_string());
        };
        f.controllers.iter().for_each(|e| note(&e.id));
        f.identities.iter().for_each(|e| note(&e.id));
        f.failure_modes.iter().for_each(|e| note(&e.id));
        f.firmware.iter().for_each(|e| note(&e.id));
        f.optical_chipsets.iter().for_each(|e| note(&e.id));
        f.optical_drives.iter().for_each(|e| note(&e.id));
        f.special_firmware.iter().for_each(|e| note(&e.id));
        f.usb_bridges.iter().for_each(|e| note(&e.id));
        self.controllers.extend(f.controllers);
        self.identities.extend(f.identities);
        self.failure_modes.extend(f.failure_modes);
        self.firmware.extend(f.firmware);
        self.optical_chipsets.extend(f.optical_chipsets);
        self.optical_drives.extend(f.optical_drives);
        self.special_firmware.extend(f.special_firmware);
        self.usb_bridges.extend(f.usb_bridges);
    }

    /// Number of entries of every kind.
    pub fn len(&self) -> usize {
        self.entries().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every entry as (kind, id, name or title, seed, sources).
    pub fn entries(&self) -> Vec<EntryRef<'_>> {
        let mut v = Vec::new();
        for e in &self.controllers {
            v.push(EntryRef::new(
                "controller",
                &e.id,
                &e.name,
                e.seed,
                e.confidence,
                &e.sources,
            ));
        }
        for e in &self.identities {
            v.push(EntryRef::new(
                "identity",
                &e.id,
                &e.meaning,
                e.seed,
                e.confidence,
                &e.sources,
            ));
        }
        for e in &self.failure_modes {
            v.push(EntryRef::new(
                "failure_mode",
                &e.id,
                &e.title,
                e.seed,
                e.confidence,
                &e.sources,
            ));
        }
        for e in &self.firmware {
            v.push(EntryRef::new(
                "firmware",
                &e.id,
                &e.revision,
                e.seed,
                e.confidence,
                &e.sources,
            ));
        }
        for e in &self.optical_chipsets {
            v.push(EntryRef::new(
                "optical_chipset",
                &e.id,
                &e.name,
                e.seed,
                e.confidence,
                &e.sources,
            ));
        }
        for e in &self.optical_drives {
            v.push(EntryRef::new(
                "optical_drive",
                &e.id,
                &e.name,
                e.seed,
                e.confidence,
                &e.sources,
            ));
        }
        for e in &self.special_firmware {
            v.push(EntryRef::new(
                "special_firmware",
                &e.id,
                &e.name,
                e.seed,
                e.confidence,
                &e.sources,
            ));
        }
        for e in &self.usb_bridges {
            v.push(EntryRef::new(
                "usb_bridge",
                &e.id,
                &e.name,
                e.seed,
                e.confidence,
                &e.sources,
            ));
        }
        v
    }

    /// The file an entry came from.
    pub fn origin(&self, id: &str) -> Option<&str> {
        self.origin.get(id).map(String::as_str)
    }

    pub fn controller(&self, id: &str) -> Option<&Controller> {
        self.controllers.iter().find(|c| c.id == id)
    }

    pub fn chipset(&self, id: &str) -> Option<&OpticalChipset> {
        self.optical_chipsets.iter().find(|c| c.id == id)
    }

    pub fn special(&self, id: &str) -> Option<&SpecialFirmware> {
        self.special_firmware.iter().find(|c| c.id == id)
    }

    /// The USB bridge entry for USB `vvvv:pppp` (any case).
    pub fn usb_bridge(&self, usb_id: &str) -> Option<&UsbBridge> {
        let want = usb_id.trim().to_ascii_lowercase();
        self.usb_bridges.iter().find(|b| b.usb_ids.contains(&want))
    }

    /// Every semantic problem (the parse errors come from loading).
    pub fn validate(&self) -> Vec<DbError> {
        let mut v = Validator {
            db: self,
            errors: Vec::new(),
        };
        v.run();
        v.errors
    }
}

/// A summary view of one entry.
#[derive(Debug, Clone, Serialize)]
pub struct EntryRef<'a> {
    pub kind: &'static str,
    pub id: &'a str,
    pub label: &'a str,
    pub seed: bool,
    pub confidence: Confidence,
    pub sources: &'a [Source],
}

impl<'a> EntryRef<'a> {
    fn new(
        kind: &'static str,
        id: &'a str,
        label: &'a str,
        seed: bool,
        confidence: Confidence,
        sources: &'a [Source],
    ) -> Self {
        EntryRef {
            kind,
            id,
            label,
            seed,
            confidence,
            sources,
        }
    }
}

fn walk(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, std::path::PathBuf)>,
    depth: usize,
) -> Result<(), String> {
    if depth > 8 {
        return Err(format!("{}: directories nested too deeply", dir.display()));
    }
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for e in rd {
        let e = e.map_err(|e| format!("{}: {e}", dir.display()))?;
        let ft = e.file_type().map_err(|e| e.to_string())?;
        let p = e.path();
        if ft.is_dir() {
            walk(root, &p, out, depth + 1)?;
        } else if ft.is_file() && p.extension().is_some_and(|x| x == "yaml" || x == "yml") {
            if out.len() >= MAX_FILES {
                return Err(format!(
                    "more than {MAX_FILES} files below {}",
                    root.display()
                ));
            }
            let rel = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, p));
        }
    }
    Ok(())
}

struct Validator<'a> {
    db: &'a Db,
    errors: Vec<DbError>,
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Validator<'_> {
    fn err(&mut self, id: &str, msg: impl Into<String>) {
        self.errors.push(DbError {
            file: self.db.origin(id).unwrap_or("?").to_string(),
            entry: Some(id.to_string()),
            message: msg.into(),
        });
    }

    fn text(&mut self, id: &str, field: &str, s: &str) {
        let t = s.trim();
        if t.is_empty() {
            self.err(id, format!("{field} is empty"));
        } else if t.len() > 4000 {
            self.err(id, format!("{field} is longer than 4000 characters"));
        } else if t.contains("TODO") || t.contains("FIXME") || t.contains("FILL-IN") {
            self.err(
                id,
                format!("{field} contains a TODO/FIXME/FILL-IN placeholder"),
            );
        }
    }

    fn usb_ids(&mut self, id: &str, ids: &[String]) {
        for u in ids {
            let ok = u.is_ascii()
                && u.len() == 9
                && u.as_bytes()[4] == b':'
                && is_hex(&u[..4], 4)
                && is_hex(&u[5..], 4);
            if !ok {
                self.err(
                    id,
                    format!("usb id {u:?} is not vvvv:pppp in lower-case hex"),
                );
            }
        }
    }

    fn patterns(&mut self, id: &str, field: &str, ps: &[String]) {
        for p in ps {
            if p.len() > 80 {
                self.err(
                    id,
                    format!("{field} pattern {p:?} is longer than 80 characters"),
                );
            }
            if glob::literal_len(p) < 3 {
                self.err(
                    id,
                    format!("{field} pattern {p:?} needs at least 3 literal characters"),
                );
            }
            if p.chars().any(|c| c.is_control()) {
                self.err(
                    id,
                    format!("{field} pattern {p:?} contains a control character"),
                );
            }
        }
    }

    fn sources(&mut self, id: &str, sources: &[Source]) {
        if sources.is_empty() {
            self.err(
                id,
                "no sources: every entry cites at least one public source",
            );
        }
        for s in sources {
            // Our own observations may cite the repository's documentation.
            let doc = s.kind == SourceKind::Observation && s.url.starts_with("docs/");
            if !(s.url.starts_with("https://") || s.url.starts_with("http://") || doc) {
                self.err(id, format!("source url {:?} is not an http(s) URL", s.url));
            }
            if s.url.chars().any(char::is_whitespace) {
                self.err(id, format!("source url {:?} contains white space", s.url));
            }
            self.text(id, "source title", &s.title);
            let d = s.accessed.as_bytes();
            let date_ok = d.len() == 10
                && d[4] == b'-'
                && d[7] == b'-'
                && d.iter()
                    .enumerate()
                    .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
            if !date_ok {
                self.err(
                    id,
                    format!("source accessed {:?} is not YYYY-MM-DD", s.accessed),
                );
            }
        }
    }

    fn run(&mut self) {
        let db = self.db;
        // Ids: unique across every kind, lower-case kebab.
        let mut seen = BTreeSet::new();
        for e in db.entries() {
            let ok = !e.id.is_empty()
                && e.id.len() <= 64
                && e.id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !e.id.starts_with('-')
                && !e.id.ends_with('-');
            if !ok {
                self.err(e.id, "id must be 1-64 characters of a-z, 0-9 and inner '-'");
            }
            if !seen.insert(e.id.to_string()) {
                self.err(e.id, "duplicate id");
            }
            self.sources(e.id, e.sources);
        }
        let controllers: BTreeSet<&str> = db.controllers.iter().map(|c| c.id.as_str()).collect();
        let chipsets: BTreeSet<&str> = db.optical_chipsets.iter().map(|c| c.id.as_str()).collect();
        let specials: BTreeSet<&str> = db.special_firmware.iter().map(|c| c.id.as_str()).collect();

        for c in &db.controllers {
            self.text(&c.id, "name", &c.name);
            self.text(&c.id, "vendor", &c.vendor);
            if c.interfaces.is_empty() {
                self.err(&c.id, "interfaces is empty");
            }
            for v in &c.pci_vendor_ids {
                if !is_hex(v, 4) {
                    self.err(
                        &c.id,
                        format!("pci_vendor_id {v:?} is not 4 lower-case hex digits"),
                    );
                }
            }
            self.patterns(&c.id, "model", &c.model_patterns);
        }
        for i in &db.identities {
            let m = &i.matches;
            if m.model.is_empty() && m.serial.is_empty() && m.firmware.is_empty() {
                self.err(&i.id, "match needs at least one of model, serial, firmware");
            }
            self.patterns(&i.id, "model", &m.model);
            self.patterns(&i.id, "serial", &m.serial);
            self.patterns(&i.id, "firmware", &m.firmware);
            if let Some(c) = &i.controller {
                if !controllers.contains(c.as_str()) {
                    self.err(&i.id, format!("controller {c:?} is not in the database"));
                }
            }
            self.text(&i.id, "meaning", &i.meaning);
            self.text(&i.id, "recoverable", &i.recoverable);
            self.text(&i.id, "next_step", &i.next_step);
        }
        for f in &db.failure_modes {
            self.text(&f.id, "title", &f.title);
            if f.models.is_empty() {
                self.err(&f.id, "models is empty");
            }
            self.patterns(&f.id, "model", &f.models);
            self.patterns(&f.id, "affected_firmware", &f.affected_firmware);
            self.patterns(&f.id, "fixed_firmware", &f.fixed_firmware);
            for c in &f.controllers {
                if !controllers.contains(c.as_str()) {
                    self.err(&f.id, format!("controller {c:?} is not in the database"));
                }
            }
            for a in &f.affected_firmware {
                if f.fixed_firmware
                    .iter()
                    .any(|x| glob::normalize(x) == glob::normalize(a))
                {
                    self.err(
                        &f.id,
                        format!("firmware {a:?} is listed as affected and fixed"),
                    );
                }
            }
            if f.symptoms.is_empty() {
                self.err(&f.id, "symptoms is empty");
            }
            for s in &f.symptoms {
                self.text(&f.id, "symptom", s);
            }
            self.text(&f.id, "explanation", &f.explanation);
            self.text(&f.id, "recoverable", &f.recoverable);
            self.text(&f.id, "next_step", &f.next_step);
        }
        let mut hashes = BTreeMap::new();
        for f in &db.firmware {
            if !is_hex(&f.sha256, 64) {
                self.err(&f.id, "sha256 must be 64 lower-case hex digits");
            }
            if let Some(p) = &f.package_sha256 {
                if !is_hex(p, 64) {
                    self.err(&f.id, "package_sha256 must be 64 lower-case hex digits");
                }
            }
            if f.size == 0 {
                self.err(&f.id, "size is zero");
            }
            if let Some(prev) = hashes.insert(f.sha256.clone(), f.id.clone()) {
                self.err(&f.id, format!("sha256 is the same as entry {prev}"));
            }
            self.text(&f.id, "revision", &f.revision);
            self.text(&f.id, "vendor", &f.vendor);
            if f.models.is_empty() {
                self.err(&f.id, "models is empty");
            }
            self.patterns(&f.id, "model", &f.models);
        }
        for c in &db.optical_chipsets {
            self.text(&c.id, "name", &c.name);
            self.text(&c.id, "vendor", &c.vendor);
        }
        for d in &db.optical_drives {
            self.text(&d.id, "name", &d.name);
            if d.vendor.is_empty() || d.product.is_empty() {
                self.err(&d.id, "vendor and product patterns are required");
            }
            self.patterns(&d.id, "vendor", &d.vendor);
            self.patterns(&d.id, "product", &d.product);
            if let Some(c) = &d.chipset {
                if !chipsets.contains(c.as_str()) {
                    self.err(&d.id, format!("chipset {c:?} is not in the database"));
                }
            }
            for s in &d.special_firmware {
                if !specials.contains(s.as_str()) {
                    self.err(
                        &d.id,
                        format!("special_firmware {s:?} is not in the database"),
                    );
                }
            }
            if let Some(o) = d.read_offset {
                if o.unsigned_abs() > 3000 {
                    self.err(&d.id, format!("read_offset {o} is outside +-3000 samples"));
                }
            }
            if let Some(o) = d.write_offset {
                if o.unsigned_abs() > 3000 {
                    self.err(&d.id, format!("write_offset {o} is outside +-3000 samples"));
                }
            }
            for q in &d.quirks {
                self.text(&d.id, "quirk", q);
            }
            for e in &d.enclosures {
                self.text(&d.id, "enclosure name", &e.name);
                if e.usb_ids.is_empty() && (e.vendor.is_empty() || e.product.is_empty()) {
                    self.err(
                        &d.id,
                        "an enclosure needs usb_ids or INQUIRY vendor and product patterns",
                    );
                }
                self.usb_ids(&d.id, &e.usb_ids);
                self.patterns(&d.id, "enclosure vendor", &e.vendor);
                self.patterns(&d.id, "enclosure product", &e.product);
            }
        }
        let mut usb_seen: BTreeMap<&str, &str> = BTreeMap::new();
        for b in &db.usb_bridges {
            self.text(&b.id, "name", &b.name);
            if b.usb_ids.is_empty() {
                self.err(&b.id, "usb_ids is empty");
            }
            self.usb_ids(&b.id, &b.usb_ids);
            for u in &b.usb_ids {
                if let Some(prev) = usb_seen.insert(u.as_str(), b.id.as_str()) {
                    self.err(&b.id, format!("usb id {u} is also in entry {prev}"));
                }
            }
            for n in &b.notes {
                self.text(&b.id, "note", n);
            }
        }
        for s in &db.special_firmware {
            self.text(&s.id, "name", &s.name);
            for c in &s.chipsets {
                if !chipsets.contains(c.as_str()) {
                    self.err(&s.id, format!("chipset {c:?} is not in the database"));
                }
            }
            match &s.detection {
                Detection::None { why } => self.text(&s.id, "detection.why", why),
                Detection::InquiryRevision { patterns }
                | Detection::InquiryVendorSpecific { patterns } => {
                    if patterns.is_empty() {
                        self.err(&s.id, "detection patterns are empty");
                    }
                    self.patterns(&s.id, "detection", patterns);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
schema: 1
controllers:
  - id: test-ctrl
    name: Test controller
    vendor: Example
    interfaces: [sata]
    pci_vendor_ids: ["abcd"]
    seed: true
    confidence: low
    sources:
      - url: https://example.org/a
        title: A write-up
        kind: forum
        accessed: 2026-12-22
"#;

    #[test]
    fn parses_and_validates() {
        let (db, errs) = Db::from_sources([("t.yaml", GOOD)]);
        assert!(errs.is_empty(), "{errs:?}");
        assert!(db.validate().is_empty(), "{:?}", db.validate());
        assert_eq!(db.len(), 1);
        assert_eq!(db.origin("test-ctrl"), Some("t.yaml"));
    }

    #[test]
    fn unknown_fields_are_refused() {
        let bad = GOOD.replace("    seed: true", "    seed: true\n    firmware_blob: AAAA");
        let (_, errs) = Db::from_sources([("t.yaml", bad.as_str())]);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].message.contains("firmware_blob"), "{}", errs[0]);
    }

    #[test]
    fn semantic_errors() {
        let bad = GOOD
            .replace("test-ctrl", "Test_Ctrl")
            .replace("\"abcd\"", "\"ABCD1\"")
            .replace("https://example.org/a", "ftp://x")
            .replace("2026-12-22", "22.12.2026");
        let (db, errs) =
            Db::from_sources([("t.yaml", bad.as_str()), ("u.yaml", GOOD), ("v.yaml", GOOD)]);
        assert!(errs.is_empty());
        let v: Vec<String> = db.validate().iter().map(ToString::to_string).collect();
        let all = v.join("\n");
        for want in [
            "id must be",
            "pci_vendor_id",
            "not an http",
            "YYYY-MM-DD",
            "duplicate id",
        ] {
            assert!(all.contains(want), "missing {want:?} in\n{all}");
        }
    }

    #[test]
    fn wrong_schema_version() {
        let (_, errs) = Db::from_sources([("t.yaml", "schema: 2\n")]);
        assert!(errs[0].message.contains("schema 2"));
    }

    #[test]
    fn hostile_yaml_does_not_panic() {
        let mut seed = 0x1234_5678_u64;
        let base = GOOD.as_bytes().to_vec();
        for i in 0..400 {
            let mut b = base.clone();
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let n = (seed as usize) % b.len();
            if i % 2 == 0 {
                b.truncate(n);
            } else {
                b[n] ^= 1 << ((seed >> 40) % 8);
            }
            let s = String::from_utf8_lossy(&b);
            let (db, _) = Db::from_sources([("f.yaml", s.as_ref())]);
            let _ = db.validate();
        }
        // Deep nesting and alias bombs are refused by the YAML parser.
        let deep = "[".repeat(10_000);
        let _ = Db::from_sources([("d.yaml", deep.as_str())]);
        let bomb = "a: &a [x,x,x,x,x,x,x,x,x]\nb: &b [*a,*a,*a,*a,*a,*a,*a,*a,*a]\nc: &c [*b,*b,*b,*b,*b,*b,*b,*b,*b]\nd: &d [*c,*c,*c,*c,*c,*c,*c,*c,*c]\ne: &e [*d,*d,*d,*d,*d,*d,*d,*d,*d]\nf: &f [*e,*e,*e,*e,*e,*e,*e,*e,*e]\ng: &g [*f,*f,*f,*f,*f,*f,*f,*f,*f]\n";
        let (_, errs) = Db::from_sources([("b.yaml", bomb)]);
        assert!(!errs.is_empty());
    }
}
