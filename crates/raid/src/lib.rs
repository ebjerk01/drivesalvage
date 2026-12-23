// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only virtual assembly of multi-disk volumes.
//!
//! - [`source`]: member images (with their ddrescue mapfiles) and block
//!   devices, opened read-only; windows; every source knows its bad bytes.
//! - [`md`]: Linux md superblocks 0.90, 1.0, 1.1 and 1.2.
//! - [`geometry`]: levels (linear, RAID 0/1/4/5/6/10), parity rotations,
//!   chunk placement, and the layout text of `raid assemble --layout`.
//! - [`array`]: an assembled array as a source, rebuilding missing or
//!   unreadable members' bytes from parity or copies ([`gf`] for RAID-6).
//! - [`lvm`]: LVM2 labels, text metadata (and older copies of it), LVs.
//! - [`scan`]: what a set of members holds, assembled.
//! - [`guess`]: RAID parameters without metadata (hardware RAID, lost
//!   superblocks): ranked candidate layouts from self-locating structures
//!   and parity.
//! - [`volume`]: volume files (`.dsvol`) that `disk` commands open.
//!
//! Nothing here writes: members are opened read-only, and outputs are made by
//! the CLI as new files.
//!
//! Provenance: original code; each module cites what it was written from.

pub mod array;
pub mod geometry;
pub mod gf;
pub mod guess;
pub mod lvm;
pub mod md;
pub mod scan;
pub mod source;
pub mod volume;

#[cfg(test)]
mod tests;

pub use array::{Array, ArrayState};
pub use geometry::{Geometry, LayoutSpec, Level, Parity, R10};
pub use source::{FileSource, Reader, Shared, Source};
pub use volume::{RaidChoice, Volume, VolumeSpec};
