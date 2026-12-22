// SPDX-License-Identifier: GPL-3.0-or-later
//! NVMe log pages: Error Information (01h), SMART / Health Information (02h) and
//! Firmware Slot Information (03h).
//!
//! Provenance: NVM Express Base Specification 2.0, Get Log Page:
//! - Error Information entry (64 bytes): 0-7 error count, 8-9 SQID, 10-11 CID,
//!   12-13 status field (bit 0 phase tag), 14-15 parameter error location, 16-23
//!   LBA, 24-27 NSID, 28 vendor specific information available, 29 transport type,
//!   32-39 command specific information, 40-41 transport type specific information.
//! - SMART / Health Information (512 bytes): 0 critical warning, 1-2 composite
//!   temperature (kelvin), 3 available spare, 4 spare threshold, 5 percentage used,
//!   6 endurance group critical warning summary, 32-47 data units read, 48-63 data
//!   units written (units of 1000 x 512 bytes), 64-79 host read commands, 80-95 host
//!   write commands, 96-111 controller busy time, 112-127 power cycles, 128-143
//!   power-on hours, 144-159 unsafe shutdowns, 160-175 media and data integrity
//!   errors, 176-191 error information log entries, 192-195 warning temperature
//!   time, 196-199 critical temperature time, 200-215 temperature sensors 1-8.
//! - Firmware Slot Information (512 bytes): byte 0 AFI (bits 2:0 active slot, bits
//!   6:4 slot activated at next reset), bytes 8-63 FRS1-FRS7 (8 ASCII bytes each).

use serde::Serialize;

use super::{ERROR_ENTRY_LEN, LOG_PAGE_LEN};
use crate::parse::{le128, le16, le32, le64, need, printable, ParseError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SmartHealthLog {
    pub critical_warning: u8,
    /// Names of the critical-warning bits that are set.
    pub critical_warnings: Vec<&'static str>,
    pub temperature_kelvin: u16,
    pub available_spare_percent: u8,
    pub available_spare_threshold_percent: u8,
    /// Can exceed 100.
    pub percentage_used: u8,
    pub endurance_group_warning: u8,
    pub data_units_read: u128,
    pub data_units_written: u128,
    pub host_read_commands: u128,
    pub host_write_commands: u128,
    pub controller_busy_minutes: u128,
    pub power_cycles: u128,
    pub power_on_hours: u128,
    pub unsafe_shutdowns: u128,
    pub media_errors: u128,
    pub error_log_entries: u128,
    pub warning_temperature_minutes: u32,
    pub critical_temperature_minutes: u32,
    /// Sensors 1-8 in kelvin; zero means not implemented and is omitted.
    pub temperature_sensors_kelvin: Vec<(u8, u16)>,
}

/// Bytes per NVMe "data unit" (1000 units of 512 bytes).
pub const DATA_UNIT_BYTES: u128 = 512_000;

fn kelvin_to_celsius(k: u16) -> i32 {
    i32::from(k) - 273
}

impl SmartHealthLog {
    pub fn parse(buf: &[u8]) -> Result<SmartHealthLog, ParseError> {
        need("SMART / Health log", buf, LOG_PAGE_LEN)?;
        let b = &buf[..LOG_PAGE_LEN];
        const BITS: [&str; 6] = [
            "available spare below threshold",
            "temperature outside threshold",
            "NVM subsystem reliability degraded",
            "media placed in read-only mode",
            "volatile memory backup failed",
            "persistent memory region read-only or unreliable",
        ];
        let cw = b[0];
        let critical_warnings = BITS
            .iter()
            .enumerate()
            .filter(|(i, _)| cw & (1 << i) != 0)
            .map(|(_, n)| *n)
            .collect();
        let temperature_sensors_kelvin = (0..8)
            .map(|i| ((i + 1) as u8, le16(b, 200 + 2 * i)))
            .filter(|&(_, k)| k != 0)
            .collect();
        Ok(SmartHealthLog {
            critical_warning: cw,
            critical_warnings,
            temperature_kelvin: le16(b, 1),
            available_spare_percent: b[3],
            available_spare_threshold_percent: b[4],
            percentage_used: b[5],
            endurance_group_warning: b[6],
            data_units_read: le128(b, 32),
            data_units_written: le128(b, 48),
            host_read_commands: le128(b, 64),
            host_write_commands: le128(b, 80),
            controller_busy_minutes: le128(b, 96),
            power_cycles: le128(b, 112),
            power_on_hours: le128(b, 128),
            unsafe_shutdowns: le128(b, 144),
            media_errors: le128(b, 160),
            error_log_entries: le128(b, 176),
            warning_temperature_minutes: le32(b, 192),
            critical_temperature_minutes: le32(b, 196),
            temperature_sensors_kelvin,
        })
    }

    /// Composite temperature in degrees Celsius (None if the field is zero).
    pub fn temperature_celsius(&self) -> Option<i32> {
        (self.temperature_kelvin != 0).then(|| kelvin_to_celsius(self.temperature_kelvin))
    }

    pub fn bytes_read(&self) -> u128 {
        self.data_units_read.saturating_mul(DATA_UNIT_BYTES)
    }

    pub fn bytes_written(&self) -> u128 {
        self.data_units_written.saturating_mul(DATA_UNIT_BYTES)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorLogEntry {
    pub error_count: u64,
    pub sqid: u16,
    pub cid: u16,
    /// Status field without the phase tag (bits 15:1 of bytes 12-13).
    pub status: u16,
    /// Status code type (bits 10:8 of `status`).
    pub status_code_type: u8,
    /// Status code (bits 7:0 of `status`).
    pub status_code: u8,
    pub do_not_retry: bool,
    pub parameter_error_location: u16,
    pub lba: u64,
    pub nsid: u32,
    pub vendor_info_available: u8,
    pub transport_type: u8,
    pub command_specific: u64,
}

/// Parse an Error Information log. Entries whose error count is zero are empty and
/// skipped. A trailing partial entry is an error.
pub fn parse_error_log(buf: &[u8]) -> Result<Vec<ErrorLogEntry>, ParseError> {
    need("Error Information log", buf, ERROR_ENTRY_LEN)?;
    if !buf.len().is_multiple_of(ERROR_ENTRY_LEN) {
        return Err(ParseError::Invalid {
            what: "Error Information log",
            detail: format!("length {} is not a multiple of 64", buf.len()),
        });
    }
    Ok(buf
        .as_chunks::<ERROR_ENTRY_LEN>()
        .0
        .iter()
        .filter_map(|e| {
            let error_count = le64(e, 0);
            if error_count == 0 {
                return None;
            }
            let status = le16(e, 12) >> 1;
            Some(ErrorLogEntry {
                error_count,
                sqid: le16(e, 8),
                cid: le16(e, 10),
                status,
                status_code_type: ((status >> 8) & 0x7) as u8,
                status_code: status as u8,
                do_not_retry: status & 0x4000 != 0,
                parameter_error_location: le16(e, 14),
                lba: le64(e, 16),
                nsid: le32(e, 24),
                vendor_info_available: e[28],
                transport_type: e[29],
                command_specific: le64(e, 32),
            })
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FirmwareSlotLog {
    pub afi: u8,
    pub active_slot: u8,
    /// Slot that becomes active at the next reset (None if not indicated).
    pub next_reset_slot: Option<u8>,
    /// Slots 1-7 with a nonblank revision.
    pub slots: Vec<FirmwareSlot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FirmwareSlot {
    pub slot: u8,
    pub revision: String,
}

impl FirmwareSlotLog {
    pub fn parse(buf: &[u8]) -> Result<FirmwareSlotLog, ParseError> {
        need("Firmware Slot log", buf, LOG_PAGE_LEN)?;
        let afi = buf[0];
        let next = (afi >> 4) & 0x7;
        let slots = (1..=7u8)
            .filter_map(|s| {
                let o = 8 * usize::from(s);
                let rev = printable(&buf[o..o + 8]);
                (!rev.is_empty()).then_some(FirmwareSlot {
                    slot: s,
                    revision: rev,
                })
            })
            .collect();
        Ok(FirmwareSlotLog {
            afi,
            active_slot: afi & 0x7,
            next_reset_slot: (next != 0).then_some(next),
            slots,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put128(b: &mut [u8], at: usize, v: u128) {
        b[at..at + 16].copy_from_slice(&v.to_le_bytes());
    }

    #[test]
    fn parses_smart_health() {
        let mut b = [0u8; 512];
        b[0] = 0b0000_1001;
        b[1..3].copy_from_slice(&310u16.to_le_bytes());
        b[3] = 100;
        b[4] = 10;
        b[5] = 3;
        put128(&mut b, 32, 1_000);
        put128(&mut b, 48, 2_000);
        put128(&mut b, 112, 1_234);
        put128(&mut b, 128, 5_678);
        put128(&mut b, 144, 42);
        put128(&mut b, 160, 7);
        put128(&mut b, 176, u128::MAX);
        b[192..196].copy_from_slice(&5u32.to_le_bytes());
        b[200..202].copy_from_slice(&305u16.to_le_bytes());
        b[204..206].copy_from_slice(&320u16.to_le_bytes());
        let s = SmartHealthLog::parse(&b).unwrap();
        assert_eq!(
            s.critical_warnings,
            vec![
                "available spare below threshold",
                "media placed in read-only mode"
            ]
        );
        assert_eq!(s.temperature_celsius(), Some(37));
        assert_eq!(s.available_spare_percent, 100);
        assert_eq!(s.percentage_used, 3);
        assert_eq!(s.bytes_read(), 512_000_000);
        assert_eq!(s.bytes_written(), 1_024_000_000);
        assert_eq!(s.power_cycles, 1_234);
        assert_eq!(s.power_on_hours, 5_678);
        assert_eq!(s.unsafe_shutdowns, 42);
        assert_eq!(s.media_errors, 7);
        assert_eq!(s.error_log_entries, u128::MAX);
        assert_eq!(s.warning_temperature_minutes, 5);
        assert_eq!(s.temperature_sensors_kelvin, vec![(1, 305), (3, 320)]);
    }

    #[test]
    fn smart_health_edge_cases() {
        let s = SmartHealthLog::parse(&[0u8; 512]).unwrap();
        assert_eq!(s.temperature_celsius(), None);
        assert!(s.critical_warnings.is_empty());
        let f = SmartHealthLog::parse(&[0xffu8; 512]).unwrap();
        assert_eq!(f.critical_warnings.len(), 6);
        assert_eq!(
            f.bytes_read(),
            u128::MAX,
            "saturates instead of overflowing"
        );
        assert!(SmartHealthLog::parse(&[0u8; 200]).is_err());
    }

    #[test]
    fn parses_error_log() {
        let mut b = vec![0u8; 3 * 64];
        // Entry 0: count 9, SQID 0, CID 0x1234, status SCT 2 / SC 81h with DNR, phase 1.
        b[0..8].copy_from_slice(&9u64.to_le_bytes());
        b[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
        let status: u16 = 0x4000 | (2 << 8) | 0x81;
        b[12..14].copy_from_slice(&((status << 1) | 1).to_le_bytes());
        b[16..24].copy_from_slice(&0xdead_beefu64.to_le_bytes());
        b[24..28].copy_from_slice(&1u32.to_le_bytes());
        // Entry 1 empty; entry 2: count 3.
        b[128..136].copy_from_slice(&3u64.to_le_bytes());
        let e = parse_error_log(&b).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].error_count, 9);
        assert_eq!(e[0].cid, 0x1234);
        assert_eq!(e[0].status_code_type, 2);
        assert_eq!(e[0].status_code, 0x81);
        assert!(e[0].do_not_retry);
        assert_eq!(e[0].lba, 0xdead_beef);
        assert_eq!(e[0].nsid, 1);
        assert_eq!(e[1].error_count, 3);
    }

    #[test]
    fn error_log_malformed() {
        assert!(parse_error_log(&[]).is_err());
        assert!(parse_error_log(&[0u8; 63]).is_err());
        assert!(matches!(
            parse_error_log(&[0u8; 100]),
            Err(ParseError::Invalid { .. })
        ));
        assert!(parse_error_log(&[0u8; 64]).unwrap().is_empty());
    }

    #[test]
    fn parses_firmware_slots() {
        let mut b = [0u8; 512];
        b[0] = 0x21; // active slot 1, next reset slot 2
        b[8..16].copy_from_slice(b"FWREV001");
        b[16..24].copy_from_slice(b"FWREV002");
        b[56..64].copy_from_slice(b"        ");
        let f = FirmwareSlotLog::parse(&b).unwrap();
        assert_eq!(f.active_slot, 1);
        assert_eq!(f.next_reset_slot, Some(2));
        assert_eq!(f.slots.len(), 2);
        assert_eq!(f.slots[1].revision, "FWREV002");
        let e = FirmwareSlotLog::parse(&[0u8; 512]).unwrap();
        assert_eq!(e.next_reset_slot, None);
        assert!(e.slots.is_empty());
        assert!(FirmwareSlotLog::parse(&[0u8; 63]).is_err());
    }
}
