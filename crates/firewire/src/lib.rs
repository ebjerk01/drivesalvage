// SPDX-License-Identifier: GPL-3.0-or-later
//! IEEE 1394 (FireWire) access for DV camcorders.
//!
//! - [`bus`]: the [`Bus`] trait every backend implements: node discovery,
//!   quadlet reads and compare-swap locks, FCP transactions (AV/C commands and
//!   responses) and isochronous reception. [`linux::LinuxBus`] talks to the
//!   kernel's firewire-core character devices (`/dev/fw*`); [`sim::SimBus`] is a
//!   simulated camcorder for tests and demonstrations.
//! - [`unit::Camcorder`]: the only way the rest of drivesalvage sends anything.
//!   Every AV/C frame and every register access is checked against the
//!   compile-time allow-list in [`allow`] and the [`drivesalvage_core::Policy`]
//!   before it reaches a backend.
//! - [`avc`], [`cmp`], [`cip`], [`rom`]: pure encoders and decoders.
//!
//! # Safety classes
//!
//! AV/C status and inquiry commands and register reads are
//! [`Effect::Read`](drivesalvage_core::Effect::Read). Tape transport control
//! (PLAY, PAUSE, WIND rewind/fast forward/stop) and the playback connection
//! (oPCR lock, IRM channel and bandwidth) are
//! [`Effect::TapeMotion`](drivesalvage_core::Effect::TapeMotion), permitted only
//! by [`Policy::ReadOnlyWithTapeMotion`](drivesalvage_core::Policy). RECORD,
//! INPUT SIGNAL MODE control, LOAD MEDIUM, POWER, vendor-dependent commands and
//! everything else are not in the allow-list and are refused before any I/O.
//!
//! # Provenance
//!
//! Written from public documents only:
//!
//! - Linux UAPI headers `linux/firewire-cdev.h` and `linux/firewire-constants.h`
//!   (kernel 7.0, read from the `linux-libc-dev` package): ioctl numbers, struct
//!   layouts, event formats.
//! - IEEE 1394-1995/1394a-2000 and ISO/IEC 13213 (CSR architecture): register
//!   space, configuration ROM layout, transaction and response codes.
//! - IEC 61883-1 (CIP header, CMP plug control registers oMPR/oPCR, bandwidth
//!   allocation units), IEC 61883-2 (SD-DVCR stream), IEC 61883-4 (MPEG2-TS
//!   source packets).
//! - 1394 Trade Association: AV/C Digital Interface Command Set General
//!   Specification 4.2 (frame format, UNIT INFO, SUBUNIT INFO, PLUG INFO,
//!   response codes) and AV/C Tape Recorder/Player Subunit Specification 2.1
//!   (PLAY, WIND, RECORD, TRANSPORT STATE, TIME CODE, MEDIUM INFO, OUTPUT and
//!   INPUT SIGNAL MODE opcodes and operands).
//!
//! No libraw1394, libiec61883, libavc1394, dvgrab or other implementation source
//! was read. Not yet validated on real hardware (no FireWire controller and
//! camcorder were available for testing); validated against [`sim`] only.

pub mod allow;
pub mod avc;
pub mod bus;
pub mod cip;
pub mod cmp;
pub mod rom;
pub mod sim;
pub mod unit;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
mod sys;

pub use bus::{Bus, BusError, IsoEvent, IsoPacket, NodeInfo};
pub use unit::{Camcorder, Connection, UnitError};
