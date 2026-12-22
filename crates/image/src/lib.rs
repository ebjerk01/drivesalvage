// SPDX-License-Identifier: GPL-3.0-or-later
//! Imaging support for drivesalvage: the native ddrescue-compatible imaging
//! engine ([`engine`]), GNU ddrescue mapfiles, map statistics, and imaging plans
//! with safety pre-checks and a case log.
//!
//! # Provenance
//!
//! Written from the public GNU ddrescue manual, version 1.30 (1 January 2026),
//! <https://www.gnu.org/software/ddrescue/manual/ddrescue_manual.html>. Each module
//! names the chapters it uses. No ddrescue, OpenSuperClone or HDDSuperClone source
//! code was read. Linux facts (`stat`, `/sys/dev/block`, `/proc/self/mountinfo`)
//! come from the public kernel ABI documentation and man pages.
//!
//! # Safety
//!
//! Nothing in this crate runs ddrescue. [`plan::ImagePlan`] only builds argument
//! vectors; [`safety::preflight`] and [`safety::prepare`] only call `stat` and
//! `realpath`, read sysfs and procfs, read an existing mapfile that `stat` shows
//! to be a regular file, call `statvfs` on a directory and, for a device source,
//! run the read-only queries `lsblk` and `zpool list` ([`zfs`]).
//! [`caselog::CaseLog`] appends to a regular file only.
//!
//! The engine reads its source through [`source::BlockSource`], which has no write
//! method; [`source::PreadSource`] opens files and devices `O_RDONLY` (optionally
//! `O_DIRECT`) and only calls `pread` and `lseek`. Opening a device is the
//! caller's decision: the CLI refuses device sources unless the operator passes
//! `--allow-device-source`.
//!
//! With `--wait-reconnect` ([`reconnect`]) the engine waits for a source that
//! went away and reopens it read-only only after an exact identity match and a
//! new pass of the safety checks. With `--read-timeout` ([`scsi_timeout`]) the
//! CLI writes the kernel's SCSI command timeout of the source disk in sysfs (a
//! host setting, not a drive command) and restores it on every way out.
//!
//! `unsafe` code exists only in [`signal`] (installing the Ctrl-C/SIGTERM
//! handler with `sigaction`); everywhere else it is denied.

pub mod caselog;
pub mod engine;
pub mod fault;
pub mod mapfile;
pub mod plan;
pub mod reconnect;
pub mod rescuemap;
pub mod safety;
pub mod scsi_timeout;
pub mod signal;
pub mod source;
pub mod stats;
pub mod zfs;

pub use caselog::{CaseEvent, CaseLog, SmartPhase, SmartSnapshot};
pub use engine::{
    rescue, rescue_with, AtomicMapfile, Clock, Direction, EngineEvent, EventKind, MonotonicClock,
    Observer, Progress, Reconnect, ReconnectCtx, ReconnectOutcome, Rescue, RescueError,
    RescueOptions, RescueReport, RunEnd, Sink,
};
pub use mapfile::{Block, BlockStatus, CurrentStatus, LoadError, Mapfile, MapfileError, Phase};
pub use plan::{ImageOptions, ImagePlan, PlannedPass};
pub use reconnect::{
    Candidate, DeviceFinder, DriveIdentity, IdentityMethod, ReconnectOptions, Reconnector,
};
pub use rescuemap::{Domain, RescueMap};
pub use safety::{preflight, prepare, Check, LinuxProbe, Outcome, PreflightReport, Probe};
pub use source::{BlockSource, PreadSource, ReadError};
pub use stats::{ClusterOptions, ClusterReport, ErrorCluster, HeatMap, MapReport, MapStats};
