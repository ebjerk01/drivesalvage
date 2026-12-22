// SPDX-License-Identifier: GPL-3.0-or-later
//! Disc library and searchable catalogue for batch disc archiving.
//!
//! A library is a folder (`LIB/`) holding one folder per archived disc, in the
//! same layout the desktop app's Disc backup page writes (a `disc.dsr`
//! recovery project, the exported image, `file-report.json`, the extracted
//! `files/` and a work log), plus a catalogue:
//!
//! ```text
//! LIB/library.json                 marks the folder as a library
//! LIB/<Label>-<stamp>/             one disc (backup layout)
//! LIB/<Label>-<stamp>/archive-disc.json   the disc's identity, state and notes
//! LIB/catalogue/discs/<id>.json    one catalogue entry per disc
//! LIB/catalogue/index.json         summary rows of every disc
//! LIB/catalogue/thumbs/<id>/N.png  photo thumbnails
//! LIB/catalogue/batch.jsonl        what each batch run did (history only)
//! LIB/batches/<id>.json|.txt|.html one report per batch ([`batch`])
//! LIB/presets.json                 named batch settings ([`preset`])
//! ```
//!
//! `archive-disc.json` in each disc folder is the source of truth: everything
//! under `catalogue/` is derived from the disc folders and can be rebuilt
//! ([`catalogue::rebuild`]). Every file is written atomically (a temporary
//! file, then a rename), so an interruption leaves the previous version.
//!
//! This crate does no device I/O: the batch engine (`drivesalvage archive
//! run`, crates/cli/src/archive.rs) reads the discs with the backup engine and
//! records them here.
//!
//! Provenance: original code. The volume descriptor fields used for disc
//! identity are from ECMA-119 (4th edition) 8.4 and 8.4.26.1; thumbnails use
//! this workspace's `drivesalvage-salvage` decoders.

pub mod batch;
pub mod catalogue;
pub mod check;
pub mod clock;
pub mod export;
pub mod fingerprint;
pub mod fsutil;
pub mod library;
pub mod model;
pub mod preset;
pub mod search;
pub mod thumbs;

pub use catalogue::{build_entry, rebuild, Catalogue};
pub use fingerprint::{Fingerprint, TocTrack, Volume};
pub use library::Library;
pub use model::{
    Damage, DiscRecord, Entry, FileRow, IndexRow, Protection, ProtectionStatus, State,
};

/// Errors are plain, actionable messages.
pub type Result<T> = std::result::Result<T, String>;
