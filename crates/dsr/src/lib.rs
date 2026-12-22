// SPDX-License-Identifier: GPL-3.0-or-later
//! The `.dsr` native recovery project format (M11 P0).
//!
//! A project is a directory, conventionally `name.dsr/`, that keeps everything an
//! optical recovery learns, so it can be resumed, continued with another drive,
//! re-merged with a better algorithm, verified, and exported:
//!
//! - `manifest.json` ([`manifest`]): the medium, layout (TOC), drives, passes with
//!   their read settings, observation logs with chunk checksums, the current
//!   resolution. Replaced atomically; unknown fields are preserved.
//! - `observations/*.dsm`: append-only sample stores (`drivesalvage-merge`,
//!   version 2) with every read: data, C2 pointers, failures with sense data,
//!   per-record timestamps, and opt-in subchannel/timing extensions.
//! - `resolved/gen-NNNNNN/` ([`resolve`]): the merged image, its GNU ddrescue
//!   mapfile, a per-LBA confidence and provenance report, a summary.
//! - `events.jsonl` ([`events`]): the case log.
//! - `extra/`: opt-in protection-significant data (subchannel, timing, DPM).
//!
//! The byte-level specification is `DSR-FORMAT.md` next to this crate's
//! `Cargo.toml`.
//!
//! [`Project`] creates, opens (with crash recovery) and changes a project;
//! [`Project::import_store`] and [`Project::import_image`] bring in existing
//! reads; [`Project::merge`] resolves; [`Project::export`] writes an image with
//! mapfile, a user-data image or BIN/CUE; [`verify()`] checks everything.
//!
//! No device I/O happens in this crate.
//!
//! # Provenance
//!
//! Our own design, from our own requirements (docs/ROADMAP.md, M11). Public
//! descriptions of other preservation formats were consulted for ideas only; no
//! code or text was copied. JSON per RFC 8259, timestamps per RFC 3339, mapfiles
//! per the public GNU ddrescue manual 1.30 chapter 8, CRC-32/ISO-HDLC per the
//! public CRC catalogue, sector layouts per ECMA-130.

pub mod checksum;
pub mod derived;
pub mod error;
pub mod events;
pub mod export;
pub mod export_ccd;
pub mod fsutil;
pub mod import;
pub mod manifest;
pub mod project;
pub mod resolve;
pub mod verify;

pub use derived::{Derived, DerivedReport};
pub use error::{Error, Result};
pub use export::{ExportKind, ExportPaths, ExportReport};
pub use import::{ImageImport, ImportReport, ImportedPass};
pub use manifest::{Layout, LayoutSession, LayoutTrack, Manifest, Options, Pass, PassSettings};
pub use project::{AddReport, CreateOptions, DriveInfo, Project};
pub use resolve::{MergeOptions, MergeOutcome};
pub use verify::{verify, LogCheck, VerifyReport};
