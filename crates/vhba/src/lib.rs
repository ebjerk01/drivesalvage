// SPDX-License-Identifier: GPL-3.0-or-later
//! System virtual optical drives (M9).
//!
//! - [`proto`], [`sys`], [`bridge`]: the userspace side of the Linux vhba
//!   kernel module. Each open of `/dev/vhba_ctl` is one SCSI target; the bridge
//!   hands every command the kernel queues to the `drivesalvage-vdrive` MMC
//!   engine and returns its status, sense data and data, so an image appears as
//!   a real `/dev/srN` (and `/dev/sgN`) that any program can use.
//! - [`medium`]: what a drive holds: any image `drivesalvage-formats` opens, or
//!   a `.dsr` project, with optional faithful replay of captured damage.
//! - [`drive`]: a running drive (one thread per drive), with eject, tray and
//!   disc changes.
//! - [`daemon`]: the user daemon that holds several drives and data views,
//!   controlled over a Unix socket, and brings them back at its next start.
//! - [`datamount`]: data mounts without vhba: a data track's 2048-byte user
//!   data as a file through FUSE, attached read-only with udisks2.
//!
//! Faithful replay only: a drive reports what was captured (failed reads and
//! their sense, raw sectors with C2), identifies itself as a virtual drive
//! (`VIRTUAL OPTICAL`, vendor `DRVSALV` by default) and does nothing to hide
//! from programs that refuse virtual drives.
//!
//! # Provenance
//!
//! The vhba control-device interface is taken from the public vhba kernel
//! module source (vhba-module 20250329, GPL-2.0-or-later), used as the interface
//! definition of a dependency; see [`proto`]. Everything else is original code
//! over the workspace's own crates, the Linux sysfs/proc ABI, the FUSE protocol
//! through the `fuser` crate, and the udisks2 D-Bus reference documentation. No
//! CDEmu or libMirage source was read.

pub mod bridge;
pub mod medium;
pub mod paths;
pub mod proto;

#[cfg(target_os = "linux")]
pub mod daemon;
#[cfg(target_os = "linux")]
pub mod datamount;
#[cfg(target_os = "linux")]
pub mod drive;
#[cfg(target_os = "linux")]
pub mod harness;
#[cfg(target_os = "linux")]
pub mod sys;
#[cfg(target_os = "linux")]
pub mod sysfs;

pub use medium::{DriveSpec, DEFAULT_VENDOR, TEST_VENDOR};
