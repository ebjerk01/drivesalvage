// SPDX-License-Identifier: GPL-3.0-or-later
//! Volatile drive settings: the read speed (SET CD SPEED, SET STREAMING) and
//! the Read Retry Count of mode page 01h (MODE SELECT (10)).
//!
//! - Both return to their defaults at power-on ([`crate::VirtualDrive::power_cycle`]);
//!   the speed also when the medium is removed or changed (MMC-6 6.39.3: "that
//!   speed shall be maintained until the current medium is removed"; 6.41.3.1:
//!   "The Drive resets the performance as default at medium change").
//! - Saving is not supported: MODE SELECT with SP = 1 is INVALID FIELD IN CDB
//!   and MODE SENSE of saved values SAVING PARAMETERS NOT SUPPORTED.
//! - The only changeable mode parameter is the Read Retry Count (changeable
//!   mask FFh), and only if [`DriveStateModel::retry_count_changeable`].
//! - The drive supports a few read speeds per medium and selects the slowest
//!   one at or above a request (6.39.2.3: the request is the minimum the host
//!   requires), or its fastest for higher requests.
//! - Test-only, opt-in: [`ConditionalSector`] makes sectors readable only at
//!   low speed or with a high retry count, to test that a host applies its
//!   settings where it should. It has no effect unless configured.
//!
//! Provenance: MMC-6 (T10/1836-D revision 2g) 6.11 MODE SELECT (10), 6.39 SET
//! CD SPEED, 6.41 SET STREAMING (Table 625 Performance Descriptor), 7.2 mode
//! parameter list and 7.3 page 01h (Table 662); SPC-4 MODE SELECT (PF, SP,
//! changeable values, PARAMETER LIST LENGTH ERROR and INVALID FIELD IN PARAMETER
//! LIST); 1x rates from ECMA-130 (CD: 75 sectors of 2352 bytes per second),
//! ECMA-267 (DVD: 11.08 Mbit/s of user data) and the public BD-ROM format
//! description (36 Mbit/s). Original code.

use std::ops::Range;

use crate::medium::MediaKind;

/// Read speeds the virtual drive supports, in kB/s (1000 bytes per second):
/// CD 4x-40x, DVD 2x-16x, BD 2x-8x.
pub fn supported_speeds(kind: MediaKind) -> &'static [u32] {
    match kind {
        MediaKind::CdRom | MediaKind::CdR => &[706, 1_411, 2_822, 4_234, 5_645, 7_056],
        MediaKind::DvdRom => &[2_770, 5_540, 11_080, 16_620, 22_160],
        MediaKind::BdRom => &[9_000, 18_000, 27_000, 36_000],
    }
}

/// The fastest read speed for `kind`: the default.
pub fn max_speed(kind: MediaKind) -> u32 {
    supported_speeds(kind).last().copied().unwrap_or(0)
}

/// The speed the drive selects for a request of `kbps`: the slowest supported
/// speed at or above it, or the fastest.
pub fn select_speed(kind: MediaKind, kbps: u32) -> u32 {
    let s = supported_speeds(kind);
    s.iter()
        .copied()
        .find(|&v| v >= kbps)
        .unwrap_or_else(|| max_speed(kind))
}

/// Sectors that read only under conditions (test-only, opt-in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionalSector {
    pub lbas: Range<i64>,
    /// Reads fail unless the current read speed is at most this (kB/s).
    pub max_speed_kbps: Option<u32>,
    /// Reads fail unless the Read Retry Count is at least this.
    pub min_retry_count: Option<u8>,
}

/// How the drive's volatile settings behave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveStateModel {
    /// Read Retry Count at power-on (page 01h byte 3).
    pub default_read_retry_count: u8,
    /// Whether MODE SELECT may change the Read Retry Count.
    pub retry_count_changeable: bool,
    /// Test-only: sectors that read only at low speed or with many retries.
    pub conditional: Vec<ConditionalSector>,
}

impl Default for DriveStateModel {
    fn default() -> DriveStateModel {
        DriveStateModel {
            default_read_retry_count: 0,
            retry_count_changeable: true,
            conditional: Vec::new(),
        }
    }
}

/// The current values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DriveState {
    /// Selected read speed in kB/s; `None` = the default (fastest).
    pub speed: Option<u32>,
    pub retry_count: u8,
}

impl DriveState {
    pub fn power_on(model: &DriveStateModel) -> DriveState {
        DriveState {
            speed: None,
            retry_count: model.default_read_retry_count,
        }
    }
}

impl DriveStateModel {
    /// Whether a read of `lba` fails at `speed` kB/s with `retry_count` retries.
    pub fn read_fails(&self, lba: i64, speed: u32, retry_count: u8) -> bool {
        self.conditional.iter().any(|c| {
            c.lbas.contains(&lba)
                && (c.max_speed_kbps.is_some_and(|m| speed > m)
                    || c.min_retry_count.is_some_and(|m| retry_count < m))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_selection() {
        assert_eq!(select_speed(MediaKind::CdRom, 176), 706);
        assert_eq!(select_speed(MediaKind::CdRom, 1_411), 1_411);
        assert_eq!(select_speed(MediaKind::CdRom, 1_412), 2_822);
        assert_eq!(select_speed(MediaKind::CdRom, 60_000), 7_056);
        assert_eq!(select_speed(MediaKind::DvdRom, 1_385), 2_770);
        assert_eq!(max_speed(MediaKind::BdRom), 36_000);
    }

    #[test]
    fn conditional_reads() {
        let m = DriveStateModel {
            conditional: vec![ConditionalSector {
                lbas: 10..12,
                max_speed_kbps: Some(1_411),
                min_retry_count: Some(8),
            }],
            ..DriveStateModel::default()
        };
        assert!(!m.read_fails(9, 7_056, 0));
        assert!(m.read_fails(10, 7_056, 8));
        assert!(m.read_fails(11, 1_411, 7));
        assert!(!m.read_fails(11, 706, 8));
    }
}
