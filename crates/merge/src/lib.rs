// SPDX-License-Identifier: GPL-3.0-or-later
//! Multi-pass merge engine for optical disc recovery.
//!
//! A damaged disc rarely returns the same wrong bytes twice, and CD drives say which
//! bytes they doubt (C2 error pointers). Combining many reads of a sector — from
//! different passes, speeds or drives — recovers sectors that no single read gets.
//!
//! - [`sample`]: the data model, one [`ReadSample`] per read attempt;
//! - [`store`]: an append-only, crash-safe file of samples ([`SampleStore`]) with
//!   per-record timestamps and extensions ([`RecordMeta`]),
//!   format in `FORMAT.md`;
//! - [`check`]: the [`SectorCheck`] trait a sector codec implements (EDC/ECC for
//!   CD); [`NoCheck`] when nothing can be checked; [`CookedCheck`] for 2048-byte
//!   reads the drive already corrected;
//! - [`merge`]: the per-sector algorithm ([`Merger`]);
//! - [`run`]: whole-range merging, the merged image, a GNU ddrescue mapfile, a
//!   JSONL report and summary statistics;
//! - [`plan`]: which LBAs are still worth re-reading.
//!
//! No device I/O happens in this crate.
//!
//! # Guarantee
//!
//! A sector is reported Verified, Repaired or Searched only if the checker said
//! [`CheckResult::Valid`] for exactly the bytes written to the image. The engine
//! never accepts `Unknown`, and it re-checks every repair. The residual risk of a
//! wrong sector is therefore the checker's false-positive rate times the number of
//! candidates tried (at most `search_budget` + a few per sector). See README.md.
//!
//! # Provenance
//!
//! Our own design, from public sources only: the MMC-6 draft (T10/1836-D) READ CD
//! C2 error pointer layout; the GNU ddrescue manual 1.30 chapter 8 for mapfiles
//! (through `drivesalvage-image`); textbook erasure decoding and CRC-32. The author
//! read no firmware, vendor tools, or other recovery tools' source code.

pub mod cd;
pub mod check;
pub mod cooked;
pub mod crc32;
pub mod dvd;
pub mod merge;
pub mod plan;
pub mod run;
pub mod sample;
pub mod store;

pub use cd::CdCheck;
pub use check::{CheckResult, NoCheck, RepairResult, SectorCheck};
pub use cooked::{CookedCheck, COOKED_SECTOR};
pub use dvd::{DvdRawCheck, DVD_RAW_SECTOR};
pub use merge::{
    Class, MergeConfig, Merger, RepairMethod, SectorResult, SectorStatus, DEFAULT_AGREE_READS,
};
pub use plan::{plan_retries, retry_lbas, RetryOptions, RetryRange};
pub use run::{
    mapfile_status, merge_range, merge_to_files, Contributor, DriveStats, ImageSink, MemSamples,
    MergeError, MergeRun, MergeSink, OutputPaths, PassStats, ReportSink, RunOptions, SampleSource,
    SectorSummary, SourceStats, StoreSet, Summary,
};
pub use sample::{c2_count, c2_flagged, c2_len, c2_set, ReadOutcome, ReadSample, SourceId};
pub use store::{Extension, OpenReport, Record, RecordMeta, SampleStore, StoreError};
