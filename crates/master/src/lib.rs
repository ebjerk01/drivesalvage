// SPDX-License-Identifier: GPL-3.0-or-later
//! Offline disc image mastering: ISO 9660 (interchange levels 1-3) with Joliet
//! and Rock Ridge, UDF 1.02 / 2.01 / 2.50 / 2.60, ISO 9660 + UDF bridge images
//! that share file data, El Torito boot entries for BIOS and UEFI, and hybrid
//! images with an MBR or GPT for USB sticks.
//!
//! ```no_run
//! use drivesalvage_master::{plan, Options, ScanOptions, Time, Tree, UdfRevision};
//! # fn main() -> Result<(), drivesalvage_master::MasterError> {
//! let scan = Tree::from_dir("photos".as_ref(), &ScanOptions::default())?;
//! let mut tree = scan.tree;
//! let t = Time::parse("2024-01-01T00:00:00Z").unwrap();
//! tree.set_times(t);
//! let mut o = Options::new(t);
//! o.joliet = true;
//! o.rock_ridge = true;
//! o.udf = Some(UdfRevision::V250);
//! let p = plan(&tree, &o)?;
//! println!("{} bytes", p.size_bytes());
//! p.write_iso("photos.iso".as_ref(), false, &mut |_| {})?;
//! # Ok(()) }
//! ```
//!
//! - [`tree`]: the input (from a directory, or built in code; file data from
//!   paths, memory or sparse descriptions).
//! - [`plan()`]: the layout, its size and a [`Summary`], before anything is
//!   written.
//! - [`output`]: a `Read + Seek` view of the image, ISO and BIN/CUE writers.
//!
//! The output is deterministic: the same tree and options give the same bytes
//! (set every time with [`Tree::set_times`] or clamp with
//! [`Tree::clamp_times`] and give [`Options::volume_time`]).
//!
//! # Provenance
//!
//! Clean-room implementation from public standards only: ECMA-119 4th edition
//! (ISO 9660), the Microsoft Joliet specification (1995), IEEE P1281 / P1282
//! draft 1.12 (SUSP / Rock Ridge), ECMA-167 3rd edition and OSTA UDF 1.02, 2.01,
//! 2.50 and 2.60, the El Torito specification 1.0 (Phoenix/IBM 1995), the UEFI
//! specification 2.10 (El Torito platform EFh, protective MBR, GPT), the
//! mkisofs(8) and isohybrid(1) manuals for the boot information table and the
//! hybrid partition type, and ECMA-130 via `drivesalvage-cdsector` for BIN
//! output. Each module cites the clauses it uses. No code of libisofs, xorriso,
//! genisoimage/mkisofs, mkudffs, the Linux kernel or any other mastering tool
//! was read or copied. `drivesalvage-discfs` (the reader) is the test oracle.
//!
//! # Safety
//!
//! Output is image files only; nothing is written to a disc or device. Inputs
//! are opened read-only. An output is never written inside the source tree,
//! never replaces an input, and never replaces an existing file without
//! `force`; it is written to a temporary file and renamed into place.

pub mod boot;
mod bytes;
pub mod error;
mod flat;
mod iso;
mod names;
pub mod output;
pub mod plan;
mod rrip;
pub mod time;
pub mod tree;
mod udf;

pub use boot::{BootEntry, BootImage, Hybrid, PartitionScheme, Platform};
pub use error::MasterError;
pub use output::{ImageReader, Progress, Written};
pub use plan::{plan, Area, BootInfo, Options, Oversize, Plan, Summary, UdfRevision, VolumeIds};
pub use time::Time;
pub use tree::{
    Dir, File, Meta, Node, Scan, ScanOptions, Source, Sparse, Special, SpecialKind, Symlink, Tree,
};

/// UDF symbolic link targets as recorded (ECMA-167 4/14.16.1 path components),
/// for tests and tools that check an image.
pub fn udf_path_components(target: &str) -> Vec<u8> {
    udf::path_components(target)
}
