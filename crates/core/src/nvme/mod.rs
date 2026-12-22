// SPDX-License-Identifier: GPL-3.0-or-later
//! Parsers for NVMe admin command data returned by read-only commands.
//!
//! Provenance: NVM Express Base Specification 2.0 (and later 2.x revisions, which
//! keep these layouts): Identify Controller data structure (CNS 01h), the I/O
//! command set independent fields of Identify Namespace (CNS 00h, NVM Command Set
//! Specification 1.0 for the LBA format fields), and the Error Information (01h),
//! SMART / Health Information (02h) and Firmware Slot Information (03h) log pages.
//! No vendor code, firmware or third-party tool source was consulted.
//!
//! All multi-byte fields are little-endian. Every parser checks the buffer length
//! first and never panics on short or malformed input.

pub mod identify;
pub mod log;

pub use identify::{IdentifyController, IdentifyNamespace};
pub use log::{ErrorLogEntry, FirmwareSlotLog, SmartHealthLog};

/// Size of an Identify data structure.
pub const IDENTIFY_LEN: usize = 4096;
/// Size of the SMART / Health and Firmware Slot log pages.
pub const LOG_PAGE_LEN: usize = 512;
/// Size of one Error Information log entry.
pub const ERROR_ENTRY_LEN: usize = 64;
