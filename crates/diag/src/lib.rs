// SPDX-License-Identifier: GPL-3.0-or-later
//! drivesalvage-diag: the community drive database (M3), `diagnose`, firmware
//! identification and hash matching (M12.1), and the special optical firmware
//! status (LibreDrive, OmniDrive).
//!
//! Nothing here talks to a device. Inputs are JSON documents (the outputs of
//! the read-only identify and log commands, live or saved) and, for
//! `firmware hash-package`, an update package the user supplies. The database
//! is compiled in from `db/` (see `build.rs`), so everything works offline.
//!
//! Provenance: original code. Sources per module.

pub mod carve;
pub mod db;
pub mod engine;
pub mod facts;
pub mod firmware;
pub mod glob;
pub mod special;

pub use db::Db;
pub use engine::{diagnose, Diagnosis, State};
pub use facts::DriveFacts;
pub use special::{SpecialFirmware, SpecialFirmwareKind};
