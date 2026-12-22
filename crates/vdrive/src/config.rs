// SPDX-License-Identifier: GPL-3.0-or-later
//! How the virtual drive describes itself: INQUIRY and its VPD pages, the GET
//! CONFIGURATION feature list, and the MODE SENSE pages.
//!
//! The identity says what the device is (product `VIRTUAL OPTICAL`, vendor
//! `DSALVAGE` unless configured otherwise); the vendor and serial number are
//! configurable. Nothing here imitates a particular drive.
//!
//! Provenance: SPC-4 6.4 INQUIRY (standard data layout, VPD pages 00h, 80h, 83h
//! with a T10 vendor ID designator) and 6.11 MODE SENSE headers; MMC-6
//! (T10/1836-D revision 2g) 6.6 GET CONFIGURATION (Tables 87-91), the feature
//! descriptors of 5.3 (Profile List 0000h, Core 0001h, Morphing 0002h, Removable
//! Medium 0003h, Random Readable 0010h, Multi-Read 001Dh, CD Read 001Eh, DVD Read
//! 001Fh, BD Read 0040h, Real Time Streaming 0107h, Drive Serial Number 0108h),
//! and 7.3 Read/Write Error Recovery mode page 01h (Table 662, with the Read
//! Retry Count as the one changeable field, see [`crate::state`]); the CD/DVD
//! Capabilities and Mechanical Status page 2Ah from MMC-3 (T10/1363-D revision
//! 10g) Table 361. Original code.

use crate::medium::MediaKind;
use crate::sense::Sense;
use crate::state::DriveStateModel;

/// INQUIRY vendor identification.
pub const VENDOR: &[u8; 8] = b"DSALVAGE";
/// INQUIRY product identification.
pub const PRODUCT: &[u8; 16] = b"VIRTUAL OPTICAL ";
/// INQUIRY product revision level.
pub const REVISION: &[u8; 4] = b"VD01";
/// INQUIRY vendor-specific bytes 36-55.
pub const VENDOR_SPECIFIC: &[u8; 20] = b"drivesalvage vdrive ";
/// Length of the standard INQUIRY data.
pub const INQUIRY_LEN: usize = 96;
/// Peripheral device type 05h: CD/DVD device.
pub const DEVICE_TYPE: u8 = 0x05;
/// Event classes GET EVENT STATUS NOTIFICATION supports: operational change (1)
/// and media (4).
pub const EVENT_CLASSES: u8 = 0x12;

/// What the drive is configured with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveConfig {
    /// INQUIRY vendor identification: printable ASCII, at most 8 characters,
    /// padded with spaces (SPC-4 6.4.2); [`VENDOR`] by default. A system virtual
    /// drive uses its own (`DRVSALV` for users, `DSTEST` in tests).
    pub vendor: String,
    /// Serial number (INQUIRY VPD 80h, feature 0108h); printable ASCII.
    pub serial: String,
    /// Report POWER ON, RESET (06h/29h/00h) to the first command, as a drive
    /// does after power-up.
    pub power_on_reset: bool,
    /// Volatile settings: Read Retry Count default and changeability, and the
    /// test-only conditional sectors.
    pub drive_state: DriveStateModel,
}

impl Default for DriveConfig {
    fn default() -> DriveConfig {
        DriveConfig {
            vendor: String::from_utf8_lossy(VENDOR).into_owned(),
            serial: "VD00000001".into(),
            power_on_reset: false,
            drive_state: DriveStateModel::default(),
        }
    }
}

impl DriveConfig {
    /// The 8 vendor bytes INQUIRY reports: printable ASCII only, space padded;
    /// [`VENDOR`] when nothing printable is left.
    pub fn vendor_bytes(&self) -> [u8; 8] {
        let v: Vec<u8> = self
            .vendor
            .bytes()
            .filter(|b| (0x20..0x7f).contains(b))
            .take(8)
            .collect();
        if v.iter().all(|&b| b == b' ') {
            return *VENDOR;
        }
        let mut out = [b' '; 8];
        out[..v.len()].copy_from_slice(&v);
        out
    }

    fn serial_bytes(&self) -> Vec<u8> {
        let s: Vec<u8> = self
            .serial
            .bytes()
            .filter(|b| (0x20..0x7f).contains(b))
            .take(64)
            .collect();
        if s.is_empty() {
            b"0".to_vec()
        } else {
            s
        }
    }
}

pub(crate) fn be16(v: usize) -> [u8; 2] {
    (v.min(0xFFFF) as u16).to_be_bytes()
}

/// INQUIRY: standard data or a VPD page.
pub fn inquiry(cdb: &[u8], cfg: &DriveConfig) -> Result<Vec<u8>, Sense> {
    let evpd = cdb[1] & 0x01 != 0;
    if cdb[1] & 0x02 != 0 || (!evpd && cdb[2] != 0) {
        return Err(Sense::INVALID_FIELD);
    }
    if evpd {
        return vpd(cdb[2], cfg);
    }
    let mut d = vec![0u8; INQUIRY_LEN];
    d[0] = DEVICE_TYPE;
    d[1] = 0x80; // RMB: removable medium
    d[2] = 0x05; // SPC-3
    d[3] = 0x02; // response data format
    d[4] = (INQUIRY_LEN - 5) as u8;
    d[8..16].copy_from_slice(&cfg.vendor_bytes());
    d[16..32].copy_from_slice(PRODUCT);
    d[32..36].copy_from_slice(REVISION);
    d[36..56].copy_from_slice(VENDOR_SPECIFIC);
    Ok(d)
}

fn vpd(page: u8, cfg: &DriveConfig) -> Result<Vec<u8>, Sense> {
    let mut d = vec![DEVICE_TYPE, page, 0, 0];
    match page {
        0x00 => d.extend_from_slice(&[0x00, 0x80, 0x83]),
        0x80 => d.extend_from_slice(&cfg.serial_bytes()),
        0x83 => {
            // One designator: T10 vendor ID based, ASCII.
            let mut id = cfg.vendor_bytes().to_vec();
            id.extend_from_slice(PRODUCT);
            id.extend_from_slice(&cfg.serial_bytes());
            d.extend_from_slice(&[0x02, 0x01, 0x00, id.len() as u8]);
            d.extend_from_slice(&id);
        }
        _ => return Err(Sense::INVALID_FIELD),
    }
    let n = d.len() - 4;
    d[2..4].copy_from_slice(&be16(n));
    Ok(d)
}

fn feature(code: u16, version: u8, persistent: bool, current: bool, data: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(4 + data.len());
    f.extend_from_slice(&code.to_be_bytes());
    f.push((version << 2) | (u8::from(persistent) << 1) | u8::from(current));
    f.push(data.len() as u8);
    f.extend_from_slice(data);
    f
}

/// The state GET CONFIGURATION reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigState {
    /// The medium's kind, if one is ready.
    pub current: Option<MediaKind>,
    /// Whether C2 error pointers can be returned (CD Read feature C2 flag).
    pub c2: bool,
}

fn features(state: ConfigState, cfg: &DriveConfig) -> Vec<(u16, Vec<u8>)> {
    let cur = state.current;
    let present = cur.is_some();
    let is = |k: &[MediaKind]| cur.is_some_and(|c| k.contains(&c));
    let cd = is(&[MediaKind::CdRom, MediaKind::CdR]);
    let mut out = Vec::new();

    let mut profiles = Vec::new();
    for k in MediaKind::ALL {
        profiles.extend_from_slice(&k.profile().to_be_bytes());
        profiles.push(u8::from(cur == Some(k)));
        profiles.push(0);
    }
    out.push((0x0000, feature(0x0000, 0, true, true, &profiles)));
    // Core: physical interface unspecified; INQ2 and DBE set.
    out.push((
        0x0001,
        feature(0x0001, 2, true, true, &[0, 0, 0, 0, 0x03, 0, 0, 0]),
    ));
    // Morphing: operational change events by polling.
    out.push((0x0002, feature(0x0002, 1, true, true, &[0x02, 0, 0, 0])));
    // Removable medium: tray, load, eject, lock.
    out.push((0x0003, feature(0x0003, 2, true, true, &[0x39, 0, 0, 0])));
    let blocking: u16 = match cur {
        Some(MediaKind::DvdRom) => 16,
        Some(MediaKind::BdRom) => 32,
        _ => 1,
    };
    let mut rr = 2048u32.to_be_bytes().to_vec();
    rr.extend_from_slice(&blocking.to_be_bytes());
    rr.extend_from_slice(&[0, 0]);
    out.push((0x0010, feature(0x0010, 0, false, present, &rr)));
    out.push((0x001D, feature(0x001D, 0, false, cd, &[])));
    let cd_read = if state.c2 { 0x03 } else { 0x01 }; // C2, CD-Text
    out.push((0x001E, feature(0x001E, 2, false, cd, &[cd_read, 0, 0, 0])));
    out.push((
        0x001F,
        feature(0x001F, 2, false, is(&[MediaKind::DvdRom]), &[0, 0, 0, 0]),
    ));
    let mut bd = [0u8; 28];
    bd[21] = 0x02; // class 0 BD-ROM, version 1
    out.push((
        0x0040,
        feature(0x0040, 1, false, is(&[MediaKind::BdRom]), &bd),
    ));
    // Real time streaming: SET CD SPEED and the 2Ah page work.
    out.push((0x0107, feature(0x0107, 5, false, present, &[0x0C, 0, 0, 0])));
    let mut serial = cfg.serial_bytes();
    serial.resize(serial.len().div_ceil(4) * 4, b' ');
    out.push((0x0108, feature(0x0108, 0, true, true, &serial)));
    out
}

/// GET CONFIGURATION.
pub fn configuration(cdb: &[u8], state: ConfigState, cfg: &DriveConfig) -> Result<Vec<u8>, Sense> {
    let rt = cdb[1] & 0x03;
    let start = u16::from_be_bytes([cdb[2], cdb[3]]);
    let mut d = vec![0u8; 8];
    d[6..8].copy_from_slice(&state.current.map_or(0, |k| k.profile()).to_be_bytes());
    for (code, f) in features(state, cfg) {
        let take = match rt {
            0 => code >= start,
            1 => code >= start && f[2] & 0x01 != 0,
            2 => code == start,
            _ => return Err(Sense::INVALID_FIELD),
        };
        if take {
            d.extend_from_slice(&f);
        }
    }
    let n = (d.len() - 4) as u32;
    d[0..4].copy_from_slice(&n.to_be_bytes());
    Ok(d)
}

/// What the mode pages report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeState {
    /// C2 error pointers can be returned.
    pub c2: bool,
    /// Removal is prevented.
    pub locked: bool,
    /// Current Read Retry Count.
    pub read_retry_count: u8,
    /// MODE SELECT may change the Read Retry Count.
    pub retry_changeable: bool,
    /// Fastest read speed for the medium, kB/s.
    pub max_read_kbps: u32,
    /// Current read speed, kB/s.
    pub read_kbps: u32,
}

/// Mode page 01h (MMC-6 Table 662): every parameter zero (RC=0: errors are
/// reported, not covered up) except the Read Retry Count; the changeable mask
/// is FFh for the Read Retry Count when it can be changed, else all zero.
pub fn page_01(changeable: bool, st: &ModeState) -> Vec<u8> {
    let mut p = vec![0u8; 12];
    p[0] = 0x01;
    p[1] = 0x0A;
    p[3] = match (changeable, st.retry_changeable) {
        (true, true) => 0xFF,
        (true, false) => 0,
        (false, _) => st.read_retry_count,
    };
    p
}

fn speed16(kbps: u32) -> [u8; 2] {
    (kbps.min(0xFFFF) as u16).to_be_bytes()
}

/// Mode page 2Ah (CD/DVD capabilities and mechanical status).
fn page_2a(changeable: bool, st: &ModeState) -> Vec<u8> {
    let mut p = vec![0u8; 26];
    p[0] = 0x2A;
    p[1] = 0x18;
    if changeable {
        return p;
    }
    p[2] = 0x0B; // reads CD-R, CD-RW, DVD-ROM
    p[4] = 0x70; // multi-session, Mode 2 Form 2, Form 1
    p[5] = 0x67 | if st.c2 { 0x10 } else { 0 }; // UPC, ISRC, R-W, CD-DA accurate, CD-DA
    p[6] = 0x29 | if st.locked { 0x02 } else { 0 }; // tray, eject, lock (state)
    p[8..10].copy_from_slice(&speed16(st.max_read_kbps)); // obsolete max read speed
    p[12..14].copy_from_slice(&2048u16.to_be_bytes()); // buffer KiB
    p[14..16].copy_from_slice(&speed16(st.read_kbps)); // obsolete current read speed
    p
}

/// MODE SENSE (6) when `ten` is false, else MODE SENSE (10). No block
/// descriptors; pages 01h and 2Ah (3Fh for both).
pub fn mode_sense(cdb: &[u8], ten: bool, st: &ModeState) -> Result<Vec<u8>, Sense> {
    let pc = cdb[2] >> 6;
    let page = cdb[2] & 0x3F;
    let subpage = cdb[3];
    if pc == 3 {
        return Err(Sense::SAVING_NOT_SUPPORTED);
    }
    if subpage != 0 && !(page == 0x3F && subpage == 0xFF) {
        return Err(Sense::INVALID_FIELD);
    }
    let changeable = pc == 1;
    let mut pages = Vec::new();
    match page {
        0x01 => pages.extend(page_01(changeable, st)),
        0x2A => pages.extend(page_2a(changeable, st)),
        0x3F => {
            pages.extend(page_01(changeable, st));
            pages.extend(page_2a(changeable, st));
        }
        _ => return Err(Sense::INVALID_FIELD),
    }
    let mut d = if ten { vec![0u8; 8] } else { vec![0u8; 4] };
    d.extend(pages);
    if ten {
        let n = d.len() - 2;
        d[0..2].copy_from_slice(&be16(n));
    } else {
        d[0] = (d.len() - 1) as u8;
    }
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_is_configurable_and_sanitised() {
        let cdb = [0x12, 0, 0, 0, 96, 0];
        let d = inquiry(&cdb, &DriveConfig::default()).unwrap();
        assert_eq!(&d[8..16], b"DSALVAGE");
        let cfg = DriveConfig {
            vendor: "DSTEST".into(),
            ..DriveConfig::default()
        };
        let d = inquiry(&cdb, &cfg).unwrap();
        assert_eq!(&d[8..16], b"DSTEST  ");
        let vpd = inquiry(&[0x12, 1, 0x83, 0, 255, 0], &cfg).unwrap();
        assert_eq!(&vpd[8..16], b"DSTEST  ");
        for (v, want) in [
            ("A\u{e9}\x01VERYLONGNAME", *b"AVERYLON"),
            ("", *VENDOR),
            ("   ", *VENDOR),
        ] {
            let cfg = DriveConfig {
                vendor: v.into(),
                ..DriveConfig::default()
            };
            assert_eq!(cfg.vendor_bytes(), want, "{v:?}");
        }
    }
}
