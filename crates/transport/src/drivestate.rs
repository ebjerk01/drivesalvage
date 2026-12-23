// SPDX-License-Identifier: GPL-3.0-or-later
//! Drive-state primitives shared by `optical read` (the CLI's
//! `optical/drivestate.rs` session) and the privileged helper
//! (`crates/helper`), so both set and restore the read speed and the Read
//! Retry Count the same way:
//!
//! - [`send_speed`]: SET CD SPEED or SET STREAMING, `0` kB/s meaning the
//!   drive's default (SET CD SPEED FFFFh, SET STREAMING with RDD = 1);
//! - [`with_ua`]: a command once more after a UNIT ATTENTION (a reset or a
//!   medium change, reported once and consumed by the command it failed);
//! - [`read_page_01`] and [`same_page`]: page 01h and its comparison;
//! - [`restore_speed`] and [`restore_retry_count`]: the restore steps, with
//!   their outcome left to the caller to report.
//!
//! Every command goes through the [`Transport`] provided methods, so the
//! allow-list and the policy check apply as everywhere else.
//!
//! Provenance: MMC-6 6.39 SET CD SPEED, 6.41 SET STREAMING (Performance
//! Descriptor, RDD), 6.11 MODE SELECT (10) / 6.12 MODE SENSE (10), 7.3 the
//! Read/Write Error Recovery page (01h); SPC-4 sense keys 02h (NOT READY,
//! ASC 3Ah MEDIUM NOT PRESENT) and 06h (UNIT ATTENTION). Original code.

use drivesalvage_core::mmc::parse_mode_sense10;
use drivesalvage_core::Policy;

use crate::mmc::{self, PageControl, StreamingRequest, SPEED_OPTIMAL};
use crate::{MmcCommand, Transport, TransportError};

/// The policy drive-state commands are sent under.
pub const POLICY: Policy = Policy::ReadOnlyWithDriveState;

/// MODE SENSE (10) allocation for page 01h: the header and the largest page a
/// page length byte can describe.
pub const PAGE_01_ALLOC: u16 = (mmc::MODE_HEADER10_LEN + 2 + 255) as u16;

/// How a read speed is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedMethod {
    /// SET CD SPEED (MMC-6 6.39).
    SetCdSpeed,
    /// SET STREAMING with one Performance Descriptor (MMC-6 6.41).
    SetStreaming,
}

impl SpeedMethod {
    /// The method of a drive-state opcode.
    pub fn of_opcode(op: u8) -> Option<SpeedMethod> {
        match op {
            mmc::OP_SET_CD_SPEED => Some(SpeedMethod::SetCdSpeed),
            mmc::OP_SET_STREAMING => Some(SpeedMethod::SetStreaming),
            _ => None,
        }
    }

    /// Whether `cdb` / `data` ask for the drive's default speed: SET CD
    /// SPEED with read speed FFFFh, SET STREAMING with RDD = 1.
    pub fn is_default_request(self, cdb: &[u8], data: &[u8]) -> bool {
        match self {
            SpeedMethod::SetCdSpeed => {
                cdb.len() >= 4 && u16::from_be_bytes([cdb[2], cdb[3]]) == SPEED_OPTIMAL
            }
            SpeedMethod::SetStreaming => data.first() == Some(&0x04),
        }
    }
}

/// Sets the read speed to `kbps` (0 = the drive's default) with `method`;
/// SET STREAMING covers LBA 0 to `end_lba`. Sent under [`POLICY`].
pub fn send_speed<T: Transport + ?Sized>(
    dev: &mut T,
    method: SpeedMethod,
    kbps: u32,
    end_lba: u32,
) -> Result<(), TransportError> {
    match method {
        SpeedMethod::SetCdSpeed => {
            let v = if kbps == 0 {
                SPEED_OPTIMAL
            } else {
                u16::try_from(kbps).unwrap_or(SPEED_OPTIMAL - 1)
            };
            dev.mmc_drive_state(POLICY, &MmcCommand::set_cd_speed(v), &[])?;
        }
        SpeedMethod::SetStreaming => {
            let req = if kbps == 0 {
                StreamingRequest::RestoreDefaults
            } else {
                StreamingRequest::Read {
                    start_lba: 0,
                    end_lba,
                    kbps,
                }
            };
            dev.mmc_drive_state(
                POLICY,
                &MmcCommand::set_streaming_performance(),
                &req.to_bytes(),
            )?;
        }
    }
    Ok(())
}

/// Whether a command may be sent once more after a UNIT ATTENTION. Only
/// outside a read: during one, a unit attention must reach the reader, which
/// stops on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ua {
    Fail,
    RetryOnce,
}

/// UNIT ATTENTION (sense key 06h).
pub fn is_unit_attention(e: &TransportError) -> bool {
    matches!(e, TransportError::Sense { key: 0x06, .. })
}

/// NOT READY, MEDIUM NOT PRESENT: the drive has dropped the selected speed
/// with the medium (MMC-6 6.39.3, 6.41.3.1).
pub fn is_no_medium(e: &TransportError) -> bool {
    matches!(
        e,
        TransportError::Sense {
            key: 0x02,
            asc: 0x3a,
            ..
        }
    )
}

/// Runs `f`, once more after a unit attention when `ua` allows it.
pub fn with_ua<R>(
    ua: Ua,
    mut f: impl FnMut() -> Result<R, TransportError>,
) -> Result<R, TransportError> {
    match f() {
        Err(e) if ua == Ua::RetryOnce && is_unit_attention(&e) => f(),
        r => r,
    }
}

/// Why page 01h could not be read.
#[derive(Debug)]
pub enum PageError {
    /// MODE SENSE (10) failed.
    Transport(TransportError),
    /// The reply could not be parsed.
    Parse(String),
    /// The reply holds no usable page 01h.
    Missing,
}

impl std::fmt::Display for PageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PageError::Transport(e) => write!(f, "{e}"),
            PageError::Parse(s) => f.write_str(s),
            PageError::Missing => f.write_str("the drive returned no page 01h"),
        }
    }
}

/// The current page 01h (MODE SENSE (10)), including its 2-byte header.
pub fn read_page_01<T: Transport + ?Sized>(dev: &mut T, ua: Ua) -> Result<Vec<u8>, PageError> {
    let alloc = usize::from(PAGE_01_ALLOC);
    let b = with_ua(ua, || {
        let mut buf = vec![0u8; alloc];
        let out = dev.mmc_in(
            &MmcCommand::mode_sense10(PageControl::Current, 0x01, PAGE_01_ALLOC),
            &mut buf,
        )?;
        buf.truncate(out.transferred);
        Ok(buf)
    })
    .map_err(PageError::Transport)?;
    let pages = parse_mode_sense10(&b).map_err(|e| PageError::Parse(e.to_string()))?;
    pages
        .into_iter()
        .find(|p| p.code == 0x01 && p.bytes.len() >= 4)
        .map(|p| p.bytes)
        .ok_or(PageError::Missing)
}

/// Page 01h equality, ignoring the PS bit (reserved in MODE SELECT).
pub fn same_page(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && !a.is_empty() && a[0] & 0x3f == b[0] & 0x3f && a[1..] == b[1..]
}

/// What [`restore_speed`] did.
#[derive(Debug)]
pub enum SpeedRestore {
    /// The drive was asked for its default speed and accepted.
    Done,
    /// No medium: the drive dropped the selected speed with it.
    NoMedium,
    /// The drive refused, or the command could not be sent.
    Failed(TransportError),
}

/// Returns the drive to its default speed with `method` (once more after a
/// unit attention).
pub fn restore_speed<T: Transport + ?Sized>(dev: &mut T, method: SpeedMethod) -> SpeedRestore {
    match with_ua(Ua::RetryOnce, || send_speed(dev, method, 0, 0)) {
        Ok(()) => SpeedRestore::Done,
        Err(e) if is_no_medium(&e) => SpeedRestore::NoMedium,
        Err(e) => SpeedRestore::Failed(e),
    }
}

/// What [`restore_retry_count`] did.
#[derive(Debug)]
pub struct RetryRestore {
    /// Setting the original count failed.
    pub set_error: Option<TransportError>,
    /// Page 01h read back after the restore.
    pub after: Result<Vec<u8>, PageError>,
}

impl RetryRestore {
    /// The page read back equals `original` (the restore is verified).
    pub fn verified(&self, original: &[u8]) -> bool {
        self.set_error.is_none() && matches!(&self.after, Ok(p) if same_page(p, original))
    }
}

/// Sets the Read Retry Count back to `original[3]` (once more after a unit
/// attention) and reads page 01h back.
pub fn restore_retry_count<T: Transport + ?Sized>(dev: &mut T, original: &[u8]) -> RetryRestore {
    let count = original.get(3).copied().unwrap_or(0);
    let set_error = with_ua(Ua::RetryOnce, || {
        dev.mmc_set_read_retry_count(POLICY, count)
    })
    .err();
    let after = read_page_01(dev, Ua::RetryOnce);
    RetryRestore { set_error, after }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_requests() {
        let cd = MmcCommand::set_cd_speed(SPEED_OPTIMAL);
        assert!(SpeedMethod::SetCdSpeed.is_default_request(cd.cdb(), &[]));
        let cd = MmcCommand::set_cd_speed(706);
        assert!(!SpeedMethod::SetCdSpeed.is_default_request(cd.cdb(), &[]));
        let st = MmcCommand::set_streaming_performance();
        let rdd = StreamingRequest::RestoreDefaults.to_bytes();
        assert!(SpeedMethod::SetStreaming.is_default_request(st.cdb(), &rdd));
        let read = StreamingRequest::Read {
            start_lba: 0,
            end_lba: 9,
            kbps: 1385,
        }
        .to_bytes();
        assert!(!SpeedMethod::SetStreaming.is_default_request(st.cdb(), &read));
        assert_eq!(
            SpeedMethod::of_opcode(mmc::OP_SET_CD_SPEED),
            Some(SpeedMethod::SetCdSpeed)
        );
        assert_eq!(SpeedMethod::of_opcode(mmc::OP_MODE_SELECT10), None);
    }

    #[test]
    fn pages_compare_without_ps() {
        assert!(same_page(&[0x81, 2, 0, 5], &[0x01, 2, 0, 5]));
        assert!(!same_page(&[0x01, 2, 0, 5], &[0x01, 2, 0, 4]));
        assert!(!same_page(&[], &[]));
    }
}
