// SPDX-License-Identifier: GPL-3.0-or-later
//! drivesalvage-gui: the Slint edition of the desktop app (preview). The
//! design system ("console") is in `ui/`, the page logic in [`backup`] and
//! friends, the engine adapter in [`backend`]. See docs/GUI.md.
//!
//! Provenance: original code over the Slint Rust API.
#![deny(unsafe_code)]

/// The compiled Slint UI. Slint's generated code needs `unsafe` (allowed
/// here only); every other module forbids it.
#[allow(unsafe_code, clippy::all, unused_qualifications)]
pub mod ui {
    slint::include_modules!();
}

pub mod app;
pub mod audio;
pub mod backend;
pub mod backup;
pub mod drives;
pub mod human;
pub mod library;
pub mod library_x;
pub mod map;
pub mod mapview;
pub mod pages;
pub mod runner;
pub mod settings;
pub mod shots;
pub mod status;
pub mod theme;
pub mod tree;
pub mod worklog;
// Wave B: Disk rescue, Files, Images, Salvage, Diagnose.
pub mod diagnose;
pub mod files;
pub mod images;
pub mod rescue;
pub mod salvage;
// Wave C: Burn, Error correction, Virtual drives, Tape capture, Create
// image, Settings, About, File backup.
pub mod about;
pub mod burn;
pub mod create;
pub mod ecc;
pub mod fbackup;
pub mod prefs;
pub mod tape;
pub mod vdrives;
// Data tapes & archives.
pub mod archives;
pub mod archtree;
