// SPDX-License-Identifier: GPL-3.0-or-later
//! The project manifest (`manifest.json`): what the project holds and how it was
//! acquired. Format in `DSR-FORMAT.md`.
//!
//! Every object keeps the fields this version does not know in its `extra` map,
//! and writes them back unchanged, so a project written by a newer drivesalvage
//! survives being updated by an older one (forward compatibility).
//!
//! Provenance: our own design; JSON per RFC 8259 through `serde_json`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The `format` value of every manifest.
pub const FORMAT_NAME: &str = "drivesalvage-recovery-project";
/// The newest manifest format version this crate reads and writes.
pub const FORMAT_VERSION: u32 = 1;
/// The checksum algorithm name used in [`Chunks`].
pub const CHECKSUM_ALGORITHM: &str = "crc32-iso-hdlc";
/// Default checksum chunk size: 16 MiB.
pub const DEFAULT_CHUNK_SIZE: u64 = 16 << 20;

/// Unknown fields of a JSON object, preserved on rewrite.
pub type Extra = Map<String, Value>;

/// The whole manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// Always [`FORMAT_NAME`].
    pub format: String,
    /// Manifest format version; readers refuse a newer one.
    pub format_version: u32,
    /// Creation time, RFC 3339 UTC.
    pub created: String,
    /// Time of the last manifest write, RFC 3339 UTC.
    pub updated: String,
    /// Incremented on every manifest write.
    pub generation: u64,
    /// The tool that wrote the manifest last.
    pub tool: ToolInfo,
    /// The medium being recovered.
    pub medium: Medium,
    /// Opt-in preservation of protection-significant data.
    #[serde(default)]
    pub options: Options,
    /// Sessions and tracks, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<Layout>,
    /// Drives that contributed observations.
    #[serde(default)]
    pub drives: Vec<Drive>,
    /// Passes (runs over the medium, or imports), by unique id.
    #[serde(default)]
    pub passes: Vec<Pass>,
    /// Observation logs (sample stores).
    #[serde(default)]
    pub observations: Vec<ObservationLog>,
    /// The current resolved image, if a merge has run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Resolved>,
    /// Other files of the project, e.g. opt-in measurement data under `extra/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extras: Vec<TrackedFile>,
    /// The case log (events), relative path.
    pub events: String,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// Name and version of a tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInfo {
    /// Tool name, e.g. `drivesalvage`.
    pub name: String,
    /// Tool version.
    pub version: String,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The medium.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Medium {
    /// `cd`, `dvd`, `bd`, `hd-dvd`, `other` or `unknown`.
    pub kind: String,
    /// Bytes per observed sector: 2352 (raw CD), 2048 (cooked), ...
    pub sector_size: u32,
    /// `[first, end)` LBAs of the medium, if known (READ CAPACITY or TOC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lba_range: Option<[i64; 2]>,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// Opt-in ("grey") data preservation. Off unless the operator turned it on.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Options {
    /// Keep subchannel data with each read (record extensions 1 and 2).
    #[serde(default)]
    pub preserve_subchannel: bool,
    /// Keep per-read timing (record extension 3) and timing measurements.
    #[serde(default)]
    pub preserve_timing: bool,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// Sessions and tracks of the medium.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Layout {
    /// Where it came from: `toc` (READ TOC), `import`, `user`, ...
    pub source: String,
    /// Sessions, ascending.
    #[serde(default)]
    pub sessions: Vec<LayoutSession>,
    /// Tracks, ascending.
    #[serde(default)]
    pub tracks: Vec<LayoutTrack>,
    /// The drive's answers as read (formatted and raw TOC, session info), kept
    /// verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// One session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutSession {
    /// Session number, from 1.
    pub number: u8,
    /// Lead-out LBA, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leadout: Option<i64>,
    /// TOC disc type (A0h PSEC: 00h, 10h CD-I, 20h CD-ROM XA), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_type: Option<u8>,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// One track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutTrack {
    /// Track number, 1..=99.
    pub number: u8,
    /// Session number.
    pub session: u8,
    /// `audio`, `mode1`, `mode2` or `data` (data, mode unknown).
    pub mode: String,
    /// Q subchannel CONTROL nibble, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<u8>,
    /// LBA of index 01.
    pub start: i64,
    /// One past the last LBA (the next track's start or the lead-out).
    pub end: i64,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A drive that contributed observations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Drive {
    /// Index used by passes.
    pub id: u32,
    /// The identity string the observation records carry (vendor, product,
    /// revision, serial for real drives).
    pub identity: String,
    /// INQUIRY vendor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// INQUIRY product.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    /// INQUIRY revision (firmware).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Unit serial number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Read offset in samples (audio), if measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_offset: Option<i64>,
    /// When this drive was first recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seen: Option<String>,
    /// The full identify report, as the tool printed it (JSON), if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identify: Option<Value>,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A pass: one run over (part of) the medium with one drive and one set of
/// settings, or one import. Its id is the `pass` field of its observation records
/// and is unique within the project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pass {
    /// Pass id, unique in the project, from 1.
    pub id: u32,
    /// Drive id ([`Drive::id`]), if one drive produced the pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<u32>,
    /// `read`, `import-store`, `import-image` or `adopted` (found in a log
    /// without a manifest entry, after a crash).
    pub kind: String,
    /// Observation log holding its records (relative path).
    pub log: String,
    /// Start time, RFC 3339 UTC, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    /// End time, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// Records of this pass.
    #[serde(default)]
    pub samples: u64,
    /// Read settings.
    #[serde(default)]
    pub settings: PassSettings,
    /// For imports: where the observations came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Value>,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// Read settings of a pass. Absent = unknown.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PassSettings {
    /// The read method string the records carry (e.g. `read-cd-raw-c2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_method: Option<String>,
    /// `raw` or `cooked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Requested speed in kB/s; 0 = the drive's choice (or its maximum). With
    /// drive-state changes, `extra` also carries what the drive reported back
    /// (`speed_accepted_kbps`) and the retry-phase speed
    /// (`retry_speed_requested_kbps`, `retry_speed_accepted_kbps`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_requested_kbps: Option<u32>,
    /// C2 field requested: `none`, `flags`, `flags-and-block-error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c2: Option<String>,
    /// C2 bit order: `msb` or `lsb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c2_order: Option<String>,
    /// C2 byte shift.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c2_shift: Option<i64>,
    /// The drive's read retry count (MODE SENSE page 01h) in effect for the
    /// pass: as found, or as set for the run (`extra.drive_retry_count_set`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_retry_count: Option<u32>,
    /// Skip LBAs with at least this many samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_samples: Option<u32>,
    /// Sectors per forward read command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk: Option<u32>,
    /// Retries went from the last LBA down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverse: Option<bool>,
    /// `[first, end)` LBAs the pass covered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<[i64; 2]>,
    /// Read command timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u32>,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// Chunk checksums of a file's first `size` bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chunks {
    /// [`CHECKSUM_ALGORITHM`].
    pub algorithm: String,
    /// Bytes per chunk (the last chunk may be shorter).
    pub chunk_size: u64,
    /// One lowercase hex CRC per chunk.
    pub sums: Vec<String>,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// An observation log: a sample store file (`crates/merge/FORMAT.md`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationLog {
    /// Relative path, e.g. `observations/log-0001.dsm`.
    pub path: String,
    /// Sample store format version of the file.
    pub store_version: u16,
    /// Sector size of the file.
    pub sector_size: u32,
    /// Records in the committed part.
    pub records: u64,
    /// Bytes of the file committed by this manifest (header + records).
    pub committed_bytes: u64,
    /// Checksums of the committed bytes.
    pub checksums: Chunks,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A file whose whole content is checksummed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackedFile {
    /// Relative path.
    pub path: String,
    /// What it is: `image`, `mapfile`, `report`, `summary`, `subchannel`, ...
    pub role: String,
    /// Size in bytes.
    pub size: u64,
    /// Checksums of the whole file.
    pub checksums: Chunks,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The state of one observation log a resolution was computed from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogState {
    /// Relative path of the log.
    pub path: String,
    /// Its records then.
    pub records: u64,
    /// Its committed bytes then.
    pub committed_bytes: u64,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The current resolved image: the merge of all observations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Resolved {
    /// Directory, relative, e.g. `resolved/gen-000003`.
    pub path: String,
    /// Resolution number, incremented on every merge.
    pub generation: u64,
    /// When it was computed.
    pub computed: String,
    /// Sector check used: `cd-edc-ecc`, `cd-edc-ecc-no-address`, `cooked`, `none`.
    pub checker: String,
    /// Bytes per sector of the image.
    pub sector_size: u32,
    /// LBA at image byte 0.
    pub first_lba: i64,
    /// One past the last LBA in the image.
    pub end_lba: i64,
    /// Counts by outcome (verified, repaired, searched, best_guess, no_data,
    /// untried, ...).
    pub summary: Value,
    /// The observation logs as they were merged.
    pub inputs: Vec<LogState>,
    /// The image, mapfile, report and summary files.
    pub files: Vec<TrackedFile>,
    /// Unknown fields.
    #[serde(flatten)]
    pub extra: Extra,
}

impl Resolved {
    /// The file with `role`.
    pub fn file(&self, role: &str) -> Option<&TrackedFile> {
        self.files.iter().find(|f| f.role == role)
    }
}

impl Manifest {
    /// The drive with `identity`.
    pub fn drive_by_identity(&self, identity: &str) -> Option<&Drive> {
        self.drives.iter().find(|d| d.identity == identity)
    }

    /// The pass with `id`.
    pub fn pass(&self, id: u32) -> Option<&Pass> {
        self.passes.iter().find(|p| p.id == id)
    }

    /// One more than the highest pass id in the manifest (1 if none).
    pub fn next_pass_id(&self) -> u32 {
        self.passes
            .iter()
            .map(|p| p.id)
            .max()
            .map_or(1, |m| m.saturating_add(1))
    }
}
