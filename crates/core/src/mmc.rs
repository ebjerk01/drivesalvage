// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure parsers for the data that MMC read commands return from optical drives.
//!
//! Provenance: written from public standards only:
//! - SPC-4 (T10/1731-D): INQUIRY standard data (vendor 8-15, product 16-31,
//!   revision 32-35), Unit Serial Number VPD page 80h, the MODE SENSE (10)
//!   parameter header;
//! - MMC-6 (T10/1836-D revision 2g, public draft): GET CONFIGURATION response and
//!   feature header (6.5.2, Table 259), Profile List (5.3.1, Tables 90-92), Core
//!   (5.3.2), CD Read (5.3.8), DVD Read (5.3.9), BD Read (5.3.29), Real Time
//!   Streaming (5.3.39), Drive Serial Number (5.3.40), Firmware Information
//!   (5.3.43); READ CAPACITY response (Table 347); READ DISC INFORMATION standard
//!   disc information (Table 365); READ TOC/PMA/ATIP formats 0000b, 0001b and
//!   0010b (Tables 476, 481, 483, 484); READ TRACK INFORMATION (Table 494); the
//!   Read/Write Error Recovery mode page 01h (7.3, Table 662);
//! - MMC-3 revision 10g 6.3.11 (Table 361) for the legacy CD/DVD Capabilities and
//!   Mechanical Status page 2Ah, which MMC-6 Annex E.9 refers to.
//!
//! All multi-byte MMC fields are big-endian. No vendor code, firmware or other
//! tools' source was consulted.

use serde::Serialize;

use crate::parse::{need, printable, ParseError};

fn be16(b: &[u8], o: usize) -> u16 {
    match b.get(o..o + 2) {
        Some(s) => u16::from_be_bytes([s[0], s[1]]),
        None => 0,
    }
}

fn be32(b: &[u8], o: usize) -> u32 {
    match b.get(o..o + 4) {
        Some(s) => u32::from_be_bytes([s[0], s[1], s[2], s[3]]),
        None => 0,
    }
}

fn bit(b: u8, n: u8) -> bool {
    b & (1 << n) != 0
}

// ---------------------------------------------------------------- INQUIRY

/// INQUIRY standard data (SPC-4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Inquiry {
    /// Peripheral device type; 05h is a CD/DVD (MM) device.
    pub device_type: u8,
    /// Peripheral qualifier (0 = connected).
    pub qualifier: u8,
    pub removable: bool,
    /// Claimed standard version.
    pub version: u8,
    pub vendor: String,
    pub product: String,
    pub revision: String,
    /// Bytes 36-55 (vendor specific) as text, when returned and not blank.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_specific: Option<String>,
}

impl Inquiry {
    /// Whether the device type is the MMC one (05h).
    pub fn is_mmc(&self) -> bool {
        self.device_type == 0x05
    }
}

/// Parses INQUIRY standard data (at least 36 bytes).
pub fn parse_inquiry(b: &[u8]) -> Result<Inquiry, ParseError> {
    need("INQUIRY data", b, 36)?;
    let avail = (5 + usize::from(b[4])).min(b.len());
    let vendor_specific = (avail >= 56)
        .then(|| printable(&b[36..56]))
        .filter(|s| !s.is_empty());
    Ok(Inquiry {
        device_type: b[0] & 0x1f,
        qualifier: b[0] >> 5,
        removable: bit(b[1], 7),
        version: b[2],
        vendor: printable(&b[8..16]),
        product: printable(&b[16..32]),
        revision: printable(&b[32..36]),
        vendor_specific,
    })
}

/// Parses the Unit Serial Number VPD page (80h). `None` if empty.
pub fn parse_vpd_serial(b: &[u8]) -> Result<Option<String>, ParseError> {
    need("VPD page 80h", b, 4)?;
    if b[1] != 0x80 {
        return Err(ParseError::Invalid {
            what: "VPD page 80h",
            detail: format!("page code {:02x}h", b[1]),
        });
    }
    let end = (4 + usize::from(be16(b, 2))).min(b.len());
    let s = printable(&b[4..end]);
    Ok((!s.is_empty()).then_some(s))
}

// ------------------------------------------------------- GET CONFIGURATION

/// Name of an MMC profile (MMC-6 Table 92).
pub fn profile_name(p: u16) -> &'static str {
    match p {
        0x0000 => "none",
        0x0001 => "non-removable disk",
        0x0002 => "removable disk",
        0x0003 => "MO erasable",
        0x0004 => "optical write once",
        0x0005 => "AS-MO",
        0x0008 => "CD-ROM",
        0x0009 => "CD-R",
        0x000a => "CD-RW",
        0x0010 => "DVD-ROM",
        0x0011 => "DVD-R sequential",
        0x0012 => "DVD-RAM",
        0x0013 => "DVD-RW restricted overwrite",
        0x0014 => "DVD-RW sequential",
        0x0015 => "DVD-R DL sequential",
        0x0016 => "DVD-R DL layer jump",
        0x0017 => "DVD-RW DL",
        0x0018 => "DVD-Download",
        0x001a => "DVD+RW",
        0x001b => "DVD+R",
        0x002a => "DVD+RW DL",
        0x002b => "DVD+R DL",
        0x0040 => "BD-ROM",
        0x0041 => "BD-R SRM",
        0x0042 => "BD-R RRM",
        0x0043 => "BD-RE",
        0x0050 => "HD DVD-ROM",
        0x0051 => "HD DVD-R",
        0x0052 => "HD DVD-RAM",
        0x0053 => "HD DVD-RW",
        0x0058 => "HD DVD-R DL",
        0x005a => "HD DVD-RW DL",
        0xffff => "non-standard",
        _ => "reserved",
    }
}

/// Broad media family of a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaFamily {
    None,
    Cd,
    Dvd,
    Bd,
    HdDvd,
    Other,
}

/// The media family of profile `p`.
pub fn profile_family(p: u16) -> MediaFamily {
    match p {
        0x0000 => MediaFamily::None,
        0x0008..=0x000a => MediaFamily::Cd,
        0x0010..=0x002b => MediaFamily::Dvd,
        0x0040..=0x0043 => MediaFamily::Bd,
        0x0050..=0x005a => MediaFamily::HdDvd,
        _ => MediaFamily::Other,
    }
}

/// Name of a feature (MMC-6 5.3), for the ones a reader cares about.
pub fn feature_name(code: u16) -> &'static str {
    match code {
        0x0000 => "Profile List",
        0x0001 => "Core",
        0x0002 => "Morphing",
        0x0003 => "Removable Medium",
        0x0004 => "Write Protect",
        0x0010 => "Random Readable",
        0x001d => "Multi-Read",
        0x001e => "CD Read",
        0x001f => "DVD Read",
        0x0020 => "Random Writable",
        0x0021 => "Incremental Streaming Writable",
        0x0023 => "Formattable",
        0x0024 => "Hardware Defect Management",
        0x0025 => "Write Once",
        0x0026 => "Restricted Overwrite",
        0x0027 => "CD-RW CAV Write",
        0x0029 => "Enhanced Defect Reporting",
        0x002a => "DVD+RW",
        0x002b => "DVD+R",
        0x002c => "Rigid Restricted Overwrite",
        0x002d => "CD Track at Once",
        0x002e => "CD Mastering",
        0x002f => "DVD-R/-RW Write",
        0x0033 => "Layer Jump Recording",
        0x0035 => "Stop Long Operation",
        0x0037 => "CD-RW Media Write Support",
        0x0038 => "BD-R POW",
        0x003b => "DVD+R Dual Layer",
        0x0040 => "BD Read",
        0x0041 => "BD Write",
        0x0042 => "TSR",
        0x0080 => "Hybrid Disc",
        0x0100 => "Power Management",
        0x0101 => "S.M.A.R.T.",
        0x0102 => "Embedded Changer",
        0x0104 => "Microcode Upgrade",
        0x0105 => "Timeout",
        0x0106 => "DVD CSS",
        0x0107 => "Real Time Streaming",
        0x0108 => "Drive Serial Number",
        0x010a => "Disc Control Blocks",
        0x010b => "DVD CPRM",
        0x010c => "Firmware Information",
        0x010d => "AACS",
        0x010e => "DVD CSS Managed Recording",
        0x0113 => "SecurDisc",
        0xff00..=0xffff => "vendor specific",
        _ => "other",
    }
}

/// One feature descriptor (MMC-6 5.2.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Feature {
    pub code: u16,
    pub name: &'static str,
    pub version: u8,
    pub persistent: bool,
    pub current: bool,
    /// Feature-dependent bytes after the 4-byte descriptor header.
    #[serde(skip)]
    pub data: Vec<u8>,
}

/// A profile from the Profile List feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Profile {
    pub number: u16,
    pub name: &'static str,
    pub current: bool,
}

/// CD Read feature (001Eh) flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CdRead {
    pub current: bool,
    /// READ CD returns C2 error pointers.
    pub c2_flags: bool,
    pub cd_text: bool,
    /// READ CD supports the DAP bit.
    pub dap: bool,
}

/// DVD Read feature (001Fh) flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DvdRead {
    pub current: bool,
    pub multi110: bool,
    pub dual_r: bool,
    pub dual_rw: bool,
}

/// BD Read feature (0040h).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BdRead {
    pub current: bool,
    pub bca: bool,
}

/// Real Time Streaming feature (0107h) flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RealTimeStreaming {
    pub current: bool,
    /// SET CD SPEED supported.
    pub set_cd_speed: bool,
    /// Mode page 2Ah with write speed descriptors supported.
    pub mode_page_2a: bool,
    /// READ BUFFER CAPACITY with the Block bit.
    pub read_buffer_capacity_block: bool,
    pub write_speed_descriptors: bool,
    pub stream_writing: bool,
    pub set_minimum_performance: bool,
}

/// GET CONFIGURATION response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Configuration {
    pub current_profile: u16,
    pub current_profile_name: &'static str,
    pub media: MediaFamily,
    pub profiles: Vec<Profile>,
    /// Physical interface standard from the Core feature (MMC-6 Table 94).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub physical_interface: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cd_read: Option<CdRead>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dvd_read: Option<DvdRead>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bd_read: Option<BdRead>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub real_time_streaming: Option<RealTimeStreaming>,
    /// Drive Serial Number feature (0108h).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
    /// Firmware Information feature (010Ch), "CCYY-MM-DD hh:mm:ss" GMT.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firmware_date: Option<String>,
    /// Every feature descriptor returned, in order.
    pub features: Vec<Feature>,
    /// The response was cut short by the allocation length.
    pub truncated: bool,
}

impl Configuration {
    /// The feature with this code, if reported.
    pub fn feature(&self, code: u16) -> Option<&Feature> {
        self.features.iter().find(|f| f.code == code)
    }

    /// Copy-protection related features the drive reports (DVD CSS, CPRM, AACS,
    /// CSS managed recording): detected and reported only, never used.
    pub fn protection_features(&self) -> Vec<&Feature> {
        self.features
            .iter()
            .filter(|f| matches!(f.code, 0x0106 | 0x010b | 0x010d | 0x010e))
            .collect()
    }
}

fn ascii_digits(b: &[u8]) -> Option<String> {
    b.iter()
        .all(u8::is_ascii_digit)
        .then(|| b.iter().map(|&c| c as char).collect())
}

/// Parses a GET CONFIGURATION response (feature header and descriptors).
pub fn parse_configuration(b: &[u8]) -> Result<Configuration, ParseError> {
    need("GET CONFIGURATION header", b, 8)?;
    let data_len = be32(b, 0) as usize;
    let avail = data_len.saturating_add(4);
    let end = avail.min(b.len());
    let current_profile = be16(b, 6);
    let mut c = Configuration {
        current_profile,
        current_profile_name: profile_name(current_profile),
        media: profile_family(current_profile),
        profiles: Vec::new(),
        physical_interface: None,
        cd_read: None,
        dvd_read: None,
        bd_read: None,
        real_time_streaming: None,
        serial_number: None,
        firmware_date: None,
        features: Vec::new(),
        truncated: avail > b.len(),
    };
    let mut i = 8;
    while i + 4 <= end {
        let code = be16(b, i);
        let flags = b[i + 2];
        let add = usize::from(b[i + 3]);
        let data_end = (i + 4 + add).min(end);
        if i + 4 + add > end {
            c.truncated = true;
        }
        let d = &b[i + 4..data_end];
        let current = bit(flags, 0);
        let at = |k: usize| d.get(k).copied().unwrap_or(0);
        match code {
            0x0000 => {
                for p in d.as_chunks::<4>().0 {
                    let number = u16::from_be_bytes([p[0], p[1]]);
                    c.profiles.push(Profile {
                        number,
                        name: profile_name(number),
                        current: bit(p[2], 0),
                    });
                }
            }
            0x0001 if d.len() >= 4 => c.physical_interface = Some(be32(d, 0)),
            0x001e => {
                c.cd_read = Some(CdRead {
                    current,
                    c2_flags: bit(at(0), 1),
                    cd_text: bit(at(0), 0),
                    dap: bit(at(0), 7),
                })
            }
            0x001f => {
                c.dvd_read = Some(DvdRead {
                    current,
                    multi110: bit(at(0), 0),
                    dual_r: bit(at(2), 0),
                    dual_rw: bit(at(2), 1),
                })
            }
            0x0040 => {
                c.bd_read = Some(BdRead {
                    current,
                    bca: bit(at(0), 0),
                })
            }
            0x0107 => {
                let f = at(0);
                c.real_time_streaming = Some(RealTimeStreaming {
                    current,
                    set_minimum_performance: bit(f, 5),
                    read_buffer_capacity_block: bit(f, 4),
                    set_cd_speed: bit(f, 3),
                    mode_page_2a: bit(f, 2),
                    write_speed_descriptors: bit(f, 1),
                    stream_writing: bit(f, 0),
                })
            }
            0x0108 => {
                let s = printable(d);
                c.serial_number = (!s.is_empty()).then_some(s);
            }
            0x010c if d.len() >= 12 => {
                // Century, year, month, day, hour, minute (and second): two
                // ASCII digits each.
                let f: Vec<Option<String>> = d
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| ascii_digits(p))
                    .collect();
                if let [Some(cc), Some(yy), Some(mo), Some(dd), Some(hh), Some(mi), rest @ ..] =
                    f.as_slice()
                {
                    let ss = rest
                        .first()
                        .cloned()
                        .flatten()
                        .unwrap_or_else(|| "00".into());
                    c.firmware_date = Some(format!("{cc}{yy}-{mo}-{dd} {hh}:{mi}:{ss}"));
                }
            }
            _ => {}
        }
        c.features.push(Feature {
            code,
            name: feature_name(code),
            version: (flags >> 2) & 0x0f,
            persistent: bit(flags, 1),
            current,
            data: d.to_vec(),
        });
        i += 4 + add;
    }
    Ok(c)
}

// ------------------------------------------------------------- MODE SENSE

/// One mode page from a MODE SENSE (10) response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModePage {
    pub code: u8,
    /// Parameters savable.
    pub ps: bool,
    /// The whole page including its 2-byte header (byte 0 = page code).
    pub bytes: Vec<u8>,
}

/// Splits a MODE SENSE (10) response into pages, skipping any block descriptors.
pub fn parse_mode_sense10(b: &[u8]) -> Result<Vec<ModePage>, ParseError> {
    need("MODE SENSE (10) header", b, 8)?;
    let end = (2 + usize::from(be16(b, 0))).min(b.len());
    let mut i = 8 + usize::from(be16(b, 6));
    let mut pages = Vec::new();
    while i + 2 <= end {
        let code = b[i] & 0x3f;
        let len = usize::from(b[i + 1]);
        let stop = (i + 2 + len).min(end);
        pages.push(ModePage {
            code,
            ps: bit(b[i], 7),
            bytes: b[i..stop].to_vec(),
        });
        i += 2 + len;
    }
    Ok(pages)
}

/// The legacy CD/DVD Capabilities and Mechanical Status page 2Ah (MMC-3 Table 361).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CapabilitiesPage {
    pub cd_r_read: bool,
    pub cd_rw_read: bool,
    pub method2: bool,
    pub dvd_rom_read: bool,
    pub dvd_r_read: bool,
    pub dvd_ram_read: bool,
    pub cd_r_write: bool,
    pub cd_rw_write: bool,
    pub dvd_r_write: bool,
    pub dvd_ram_write: bool,
    pub multi_session: bool,
    pub mode2_form1: bool,
    pub mode2_form2: bool,
    /// READ CD of CD-DA supported.
    pub cdda_commands: bool,
    /// CD-DA reads can be restarted without losing position.
    pub cdda_accurate: bool,
    pub rw_supported: bool,
    pub rw_deinterleaved: bool,
    /// READ CD returns C2 error pointers.
    pub c2_pointers: bool,
    pub isrc: bool,
    pub upc: bool,
    pub bar_code: bool,
    /// Loading mechanism type (0 caddy, 1 tray, 2 pop-up, 4/5 changer).
    pub loading_mechanism: u8,
    pub eject: bool,
    pub lock_state: bool,
    /// Buffer size in KiB, if reported.
    pub buffer_kib: u16,
}

/// Parses page 2Ah (the page bytes from [`parse_mode_sense10`]).
pub fn parse_capabilities_page(p: &[u8]) -> Result<CapabilitiesPage, ParseError> {
    need("mode page 2Ah", p, 14)?;
    if p[0] & 0x3f != 0x2a {
        return Err(ParseError::Invalid {
            what: "mode page 2Ah",
            detail: format!("page code {:02x}h", p[0] & 0x3f),
        });
    }
    Ok(CapabilitiesPage {
        cd_r_read: bit(p[2], 0),
        cd_rw_read: bit(p[2], 1),
        method2: bit(p[2], 2),
        dvd_rom_read: bit(p[2], 3),
        dvd_r_read: bit(p[2], 4),
        dvd_ram_read: bit(p[2], 5),
        cd_r_write: bit(p[3], 0),
        cd_rw_write: bit(p[3], 1),
        dvd_r_write: bit(p[3], 4),
        dvd_ram_write: bit(p[3], 5),
        mode2_form1: bit(p[4], 4),
        mode2_form2: bit(p[4], 5),
        multi_session: bit(p[4], 6),
        cdda_commands: bit(p[5], 0),
        cdda_accurate: bit(p[5], 1),
        rw_supported: bit(p[5], 2),
        rw_deinterleaved: bit(p[5], 3),
        c2_pointers: bit(p[5], 4),
        isrc: bit(p[5], 5),
        upc: bit(p[5], 6),
        bar_code: bit(p[5], 7),
        loading_mechanism: p[6] >> 5,
        eject: bit(p[6], 3),
        lock_state: bit(p[6], 1),
        buffer_kib: be16(p, 12),
    })
}

/// The Read/Write Error Recovery mode page 01h (MMC-6 Table 662).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ErrorRecoveryPage {
    pub awre: bool,
    pub arre: bool,
    /// Transfer block: unrecovered blocks are transferred before CHECK CONDITION.
    pub tb: bool,
    /// Read continuous: no delays for error recovery (data may be fabricated).
    pub rc: bool,
    /// Post error: report recovered errors.
    pub per: bool,
    pub dte: bool,
    /// Disable correction.
    pub dcr: bool,
    pub read_retry_count: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_retry_count: Option<u8>,
}

/// Parses page 01h (the page bytes from [`parse_mode_sense10`]).
pub fn parse_error_recovery_page(p: &[u8]) -> Result<ErrorRecoveryPage, ParseError> {
    need("mode page 01h", p, 4)?;
    if p[0] & 0x3f != 0x01 {
        return Err(ParseError::Invalid {
            what: "mode page 01h",
            detail: format!("page code {:02x}h", p[0] & 0x3f),
        });
    }
    Ok(ErrorRecoveryPage {
        awre: bit(p[2], 7),
        arre: bit(p[2], 6),
        tb: bit(p[2], 5),
        rc: bit(p[2], 4),
        per: bit(p[2], 2),
        dte: bit(p[2], 1),
        dcr: bit(p[2], 0),
        read_retry_count: p[3],
        write_retry_count: p.get(8).copied(),
    })
}

// -------------------------------------------------------- GET PERFORMANCE

/// One nominal performance descriptor of GET PERFORMANCE Type 00h (MMC-6 6.7.3.2,
/// Table 295). Performance is in units of 1000 bytes/s (2352-byte sectors on CD,
/// 2048-byte sectors on other media).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Performance {
    pub start_lba: u32,
    pub start_kbps: u32,
    pub end_lba: u32,
    pub end_kbps: u32,
}

/// Parses a GET PERFORMANCE Type 00h response for nominal read performance
/// (MMC-6 Tables 292, 293 and 295). A header with Write or Except set is
/// refused: it describes something else.
pub fn parse_performance(b: &[u8]) -> Result<Vec<Performance>, ParseError> {
    need("performance header", b, 8)?;
    if b[4] & 0x03 != 0 {
        return Err(ParseError::Invalid {
            what: "performance header",
            detail: format!(
                "Write/Except bits {:02b}, expected nominal read data",
                b[4] & 0x03
            ),
        });
    }
    let end = (4 + be32(b, 0) as usize).min(b.len());
    let mut out = Vec::new();
    let mut i = 8;
    while i + 16 <= end {
        out.push(Performance {
            start_lba: be32(b, i),
            start_kbps: be32(b, i + 4),
            end_lba: be32(b, i + 8),
            end_kbps: be32(b, i + 12),
        });
        i += 16;
    }
    Ok(out)
}

// ---------------------------------------------------------- READ CAPACITY

/// READ CAPACITY response (MMC-6 Table 347).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Capacity {
    /// Last readable LBA.
    pub last_lba: u32,
    pub block_len: u32,
}

impl Capacity {
    /// Number of blocks (last LBA + 1).
    pub fn blocks(&self) -> u64 {
        u64::from(self.last_lba) + 1
    }
}

/// Parses READ CAPACITY data (8 bytes).
pub fn parse_capacity(b: &[u8]) -> Result<Capacity, ParseError> {
    need("READ CAPACITY data", b, 8)?;
    Ok(Capacity {
        last_lba: be32(b, 0),
        block_len: be32(b, 4),
    })
}

// ---------------------------------------------------------------- TOC

/// Q sub-channel CONTROL field meanings (MMC-6 4.2.3.x, ECMA-130 22.3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Control {
    pub raw: u8,
    /// Data track (bit 2); otherwise audio.
    pub data: bool,
    /// Digital copy permitted (bit 1).
    pub copy_permitted: bool,
    /// Audio with pre-emphasis, or data recorded incrementally (bit 0).
    pub preemphasis_or_incremental: bool,
    /// Four-channel audio (bit 3).
    pub four_channel: bool,
}

impl Control {
    pub fn new(raw: u8) -> Control {
        Control {
            raw: raw & 0x0f,
            data: bit(raw, 2),
            copy_permitted: bit(raw, 1),
            preemphasis_or_incremental: bit(raw, 0),
            four_channel: bit(raw, 3),
        }
    }
}

/// One track descriptor of a formatted TOC (format 0000b).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TocTrack {
    /// Track number; AAh is the lead-out.
    pub number: u8,
    pub adr: u8,
    pub control: Control,
    /// Start address (LBA form).
    pub start_lba: i64,
}

/// Formatted TOC (format 0000b, LBA addresses).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Toc {
    pub first_track: u8,
    pub last_track: u8,
    /// Tracks without the lead-out.
    pub tracks: Vec<TocTrack>,
    /// Lead-out start (track AAh), if present.
    pub lead_out_lba: Option<i64>,
}

impl Toc {
    /// The LBA range of track `i` in [`Toc::tracks`]: up to the next track or the
    /// lead-out.
    pub fn track_range(&self, i: usize) -> Option<(i64, i64)> {
        let t = self.tracks.get(i)?;
        let end = match self.tracks.get(i + 1) {
            Some(n) => n.start_lba,
            None => self.lead_out_lba?,
        };
        Some((t.start_lba, end))
    }

    /// [`Toc::track_range`] for a multi-session disc: the last track of a
    /// session ends at that session's lead-out (raw TOC A2h point), not at
    /// the next session's first track, which lies past the lead-out, the
    /// next lead-in and the pregap. Without a raw TOC, READ TRACK
    /// INFORMATION's session number and track size are used.
    pub fn track_range_in(
        &self,
        i: usize,
        sessions: &[RawSession],
        infos: &[TrackInfo],
    ) -> Option<(i64, i64)> {
        let (start, end) = self.track_range(i)?;
        let t = self.tracks[i];
        if let Some(s) = sessions.iter().find(|s| s.last_track == Some(t.number)) {
            if let Some(lo) = s.lead_out_lba.filter(|&lo| start < lo && lo < end) {
                return Some((start, lo));
            }
            return Some((start, end));
        }
        let info = |n: u8| infos.iter().find(|x| x.track == u16::from(n));
        if let (Some(next), Some(me)) = (self.tracks.get(i + 1), info(t.number)) {
            let other = info(next.number).is_some_and(|x| x.session != me.session);
            let size_end = start + i64::from(me.size);
            if other && me.size > 0 && size_end < end {
                return Some((start, size_end));
            }
        }
        Some((start, end))
    }
}

/// Parses a formatted TOC returned with MSF = 0.
pub fn parse_toc(b: &[u8]) -> Result<Toc, ParseError> {
    need("TOC header", b, 4)?;
    let end = (2 + usize::from(be16(b, 0))).min(b.len());
    let mut toc = Toc {
        first_track: b[2],
        last_track: b[3],
        tracks: Vec::new(),
        lead_out_lba: None,
    };
    let mut i = 4;
    while i + 8 <= end {
        let t = TocTrack {
            number: b[i + 2],
            adr: b[i + 1] >> 4,
            control: Control::new(b[i + 1]),
            start_lba: i64::from(be32(b, i + 4) as i32),
        };
        if t.number == 0xaa {
            toc.lead_out_lba = Some(t.start_lba);
        } else {
            toc.tracks.push(t);
        }
        i += 8;
    }
    Ok(toc)
}

/// Multi-session information (format 0001b, LBA form).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SessionInfo {
    pub first_session: u8,
    pub last_session: u8,
    pub first_track_last_session: u8,
    pub adr: u8,
    pub control: Control,
    pub last_session_start_lba: i64,
}

/// Parses TOC format 0001b returned with MSF = 0.
pub fn parse_session_info(b: &[u8]) -> Result<SessionInfo, ParseError> {
    need("TOC session info", b, 12)?;
    Ok(SessionInfo {
        first_session: b[2],
        last_session: b[3],
        first_track_last_session: b[6],
        adr: b[5] >> 4,
        control: Control::new(b[5]),
        last_session_start_lba: i64::from(be32(b, 8) as i32),
    })
}

/// One raw TOC descriptor (format 0010b, MMC-6 Table 483).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RawTocEntry {
    pub session: u8,
    pub adr: u8,
    pub control: u8,
    pub tno: u8,
    pub point: u8,
    pub min: u8,
    pub sec: u8,
    pub frame: u8,
    pub zero: u8,
    pub pmin: u8,
    pub psec: u8,
    pub pframe: u8,
}

impl RawTocEntry {
    /// PMIN:PSEC:PFRAME as an LBA (MSF minus the 150-frame offset).
    pub fn p_lba(&self) -> i64 {
        (i64::from(self.pmin) * 60 + i64::from(self.psec)) * 75 + i64::from(self.pframe) - 150
    }
}

/// A session summarised from the raw TOC's A0h/A1h/A2h points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RawSession {
    pub number: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_track: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_track: Option<u8>,
    /// A0h PSEC: 00h CD-DA/CD-ROM, 10h CD-I, 20h CD-ROM XA.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc_type: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_out_lba: Option<i64>,
}

/// Raw TOC (format 0010b).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RawToc {
    pub first_session: u8,
    pub last_session: u8,
    pub entries: Vec<RawTocEntry>,
}

impl RawToc {
    /// Per-session summary, ascending by session number.
    pub fn sessions(&self) -> Vec<RawSession> {
        let mut out: Vec<RawSession> = Vec::new();
        for e in &self.entries {
            if e.adr != 1 {
                continue;
            }
            let s = match out.iter_mut().find(|s| s.number == e.session) {
                Some(s) => s,
                None => {
                    out.push(RawSession {
                        number: e.session,
                        first_track: None,
                        last_track: None,
                        disc_type: None,
                        lead_out_lba: None,
                    });
                    out.last_mut().expect("just pushed")
                }
            };
            match e.point {
                0xa0 => {
                    s.first_track = Some(e.pmin);
                    s.disc_type = Some(e.psec);
                }
                0xa1 => s.last_track = Some(e.pmin),
                0xa2 => s.lead_out_lba = Some(e.p_lba()),
                _ => {}
            }
        }
        out.sort_by_key(|s| s.number);
        out
    }
}

/// Parses a raw TOC (format 0010b).
pub fn parse_raw_toc(b: &[u8]) -> Result<RawToc, ParseError> {
    need("raw TOC header", b, 4)?;
    let end = (2 + usize::from(be16(b, 0))).min(b.len());
    let mut t = RawToc {
        first_session: b[2],
        last_session: b[3],
        entries: Vec::new(),
    };
    let mut i = 4;
    while i + 11 <= end {
        let d = &b[i..i + 11];
        t.entries.push(RawTocEntry {
            session: d[0],
            adr: d[1] >> 4,
            control: d[1] & 0x0f,
            tno: d[2],
            point: d[3],
            min: d[4],
            sec: d[5],
            frame: d[6],
            zero: d[7],
            pmin: d[8],
            psec: d[9],
            pframe: d[10],
        });
        i += 11;
    }
    Ok(t)
}

// -------------------------------------------------------- DISC / TRACK INFO

/// Standard disc information (MMC-6 Table 365).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DiscInfo {
    pub erasable: bool,
    /// State of last session: 0 empty, 1 incomplete, 2 damaged/reserved, 3 complete.
    pub last_session_state: u8,
    /// Disc status: 0 empty, 1 incomplete, 2 finalized, 3 others.
    pub disc_status: u8,
    pub first_track: u8,
    pub sessions: u16,
    pub first_track_last_session: u16,
    pub last_track_last_session: u16,
    pub unrestricted_use: bool,
    /// Disc type: 00h CD-DA or CD-ROM, 10h CD-I, 20h CD-ROM XA, FFh undefined.
    pub disc_type: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc_id: Option<u32>,
    /// Background format status (0-3).
    pub bg_format_status: u8,
    /// CD: Last Possible Lead-out Start Address (bytes 20-23, MSF) as an
    /// LBA: the capacity of a blank or appendable CD-R/RW. `None` when the
    /// drive reports FFh (finalized disc) or the data is short.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_possible_leadout: Option<i64>,
}

/// Name of a disc status value.
pub fn disc_status_name(s: u8) -> &'static str {
    match s & 3 {
        0 => "empty",
        1 => "incomplete",
        2 => "finalized",
        _ => "other",
    }
}

/// Parses standard disc information (at least 12 bytes).
pub fn parse_disc_info(b: &[u8]) -> Result<DiscInfo, ParseError> {
    need("disc information", b, 12)?;
    let data_type = b[2] >> 5;
    if data_type != 0 {
        return Err(ParseError::Invalid {
            what: "disc information",
            detail: format!("data type {data_type}, expected 0 (standard)"),
        });
    }
    let did_v = bit(b[7], 7);
    Ok(DiscInfo {
        erasable: bit(b[2], 4),
        last_session_state: (b[2] >> 2) & 3,
        disc_status: b[2] & 3,
        first_track: b[3],
        sessions: u16::from_be_bytes([b[9], b[4]]),
        first_track_last_session: u16::from_be_bytes([b[10], b[5]]),
        last_track_last_session: u16::from_be_bytes([b[11], b[6]]),
        unrestricted_use: bit(b[7], 5),
        disc_type: b[8],
        disc_id: (did_v && b.len() >= 16).then(|| be32(b, 12)),
        bg_format_status: b[7] & 3,
        last_possible_leadout: (b.len() >= 24 && b[21] != 0xff && b[21] < 100)
            .then(|| (i64::from(b[21]) * 60 + i64::from(b[22])) * 75 + i64::from(b[23]) - 150),
    })
}

/// Track information (MMC-6 Table 494).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TrackInfo {
    pub track: u16,
    pub session: u16,
    pub damage: bool,
    pub copy: bool,
    /// Track mode: the CONTROL nibble for CD.
    pub track_mode: u8,
    pub reserved_track: bool,
    pub blank: bool,
    pub packet: bool,
    pub fixed_packet: bool,
    /// Data mode: 1 Mode 1, 2 Mode 2, Fh unknown.
    pub data_mode: u8,
    pub start_lba: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_writable: Option<u32>,
    pub free_blocks: u32,
    pub size: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_recorded: Option<u32>,
}

/// Parses track information (at least 28 bytes).
pub fn parse_track_info(b: &[u8]) -> Result<TrackInfo, ParseError> {
    need("track information", b, 28)?;
    let lra_v = bit(b[7], 1);
    let nwa_v = bit(b[7], 0);
    let msb = |i: usize| b.get(i).copied().unwrap_or(0);
    Ok(TrackInfo {
        track: u16::from_be_bytes([msb(32), b[2]]),
        session: u16::from_be_bytes([msb(33), b[3]]),
        damage: bit(b[5], 5),
        copy: bit(b[5], 4),
        track_mode: b[5] & 0x0f,
        reserved_track: bit(b[6], 7),
        blank: bit(b[6], 6),
        packet: bit(b[6], 5),
        fixed_packet: bit(b[6], 4),
        data_mode: b[6] & 0x0f,
        start_lba: be32(b, 8),
        next_writable: nwa_v.then(|| be32(b, 12)),
        free_blocks: be32(b, 16),
        size: be32(b, 24),
        last_recorded: (lra_v && b.len() >= 32).then(|| be32(b, 28)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(s: &str, n: usize) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.resize(n, b' ');
        v
    }

    #[test]
    fn inquiry_fields() {
        let mut b = vec![0x05, 0x80, 0x05, 0x32, 91, 0, 0, 0];
        b.extend(pad("ASUS", 8));
        b.extend(pad("BW-16D1HT", 16));
        b.extend(pad("3.10", 4));
        b.extend(pad("KM1J9IC2209", 20));
        b.resize(96, 0);
        let i = parse_inquiry(&b).unwrap();
        assert!(i.is_mmc() && i.removable);
        assert_eq!(
            (i.vendor.as_str(), i.product.as_str(), i.revision.as_str()),
            ("ASUS", "BW-16D1HT", "3.10")
        );
        assert_eq!(i.vendor_specific.as_deref(), Some("KM1J9IC2209"));
        // Only 36 bytes: no vendor-specific text.
        let mut short = b[..36].to_vec();
        short[4] = 31;
        assert_eq!(parse_inquiry(&short).unwrap().vendor_specific, None);
        assert!(parse_inquiry(&b[..35]).is_err());
    }

    #[test]
    fn vpd_serial() {
        let mut b = vec![0x05, 0x80, 0, 8];
        b.extend_from_slice(b"  SN1234");
        assert_eq!(parse_vpd_serial(&b).unwrap().as_deref(), Some("SN1234"));
        assert_eq!(parse_vpd_serial(&[0x05, 0x80, 0, 0]).unwrap(), None);
        assert!(parse_vpd_serial(&[0x05, 0x83, 0, 0]).is_err());
    }

    fn feature(code: u16, flags: u8, data: &[u8]) -> Vec<u8> {
        let mut v = code.to_be_bytes().to_vec();
        v.push(flags);
        v.push(data.len() as u8);
        v.extend_from_slice(data);
        v
    }

    /// A GET CONFIGURATION response for a BD writer with a DVD-R loaded.
    pub(crate) fn config_bytes() -> Vec<u8> {
        let mut body = Vec::new();
        body.extend(feature(
            0x0000,
            0x03,
            &[0, 0x43, 0, 0, 0, 0x11, 1, 0, 0, 0x08, 0, 0],
        ));
        body.extend(feature(0x0001, 0x0b, &[0, 0, 0, 2, 3, 0, 0, 0]));
        body.extend(feature(0x001e, 0x08, &[0x83, 0, 0, 0]));
        body.extend(feature(0x001f, 0x09, &[0x01, 0, 0x03, 0]));
        body.extend(feature(0x0040, 0x04, &[0x01; 28]));
        body.extend(feature(0x0107, 0x15, &[0x0f, 0, 0, 0]));
        body.extend(feature(0x0108, 0x01, b"SN0000000042"));
        body.extend(feature(0x010c, 0x03, b"20190131120000\0\0"));
        body.extend(feature(0x010d, 0x08, &[1, 0, 0, 0]));
        let mut b = ((body.len() + 4) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(&[0, 0, 0x00, 0x11]);
        b.extend(body);
        b
    }

    #[test]
    fn a_sessions_last_track_ends_at_its_lead_out() {
        let tr = |number, start_lba| TocTrack {
            number,
            adr: 1,
            control: Control::new(0x10),
            start_lba,
        };
        // An Enhanced CD: 10 audio tracks, then a data session at 182 745.
        let toc = Toc {
            first_track: 1,
            last_track: 11,
            tracks: vec![tr(9, 100_000), tr(10, 140_355), tr(11, 182_745)],
            lead_out_lba: Some(359_502),
        };
        let s1 = RawSession {
            number: 1,
            first_track: Some(1),
            last_track: Some(10),
            disc_type: Some(0),
            lead_out_lba: Some(171_345),
        };
        assert_eq!(toc.track_range(1), Some((140_355, 182_745)));
        assert_eq!(toc.track_range_in(1, &[s1], &[]), Some((140_355, 171_345)));
        assert_eq!(toc.track_range_in(0, &[s1], &[]), Some((100_000, 140_355)));
        assert_eq!(toc.track_range_in(2, &[s1], &[]), Some((182_745, 359_502)));
        // No raw TOC: the track information's session and size.
        let info = |track, session, size| TrackInfo {
            track,
            session,
            damage: false,
            copy: false,
            track_mode: 0,
            reserved_track: false,
            blank: false,
            packet: false,
            fixed_packet: false,
            data_mode: 0x0f,
            start_lba: 0,
            next_writable: None,
            free_blocks: 0,
            size,
            last_recorded: None,
        };
        let infos = [info(10, 1, 30_990), info(11, 2, 176_757)];
        assert_eq!(toc.track_range_in(1, &[], &infos), Some((140_355, 171_345)));
        assert_eq!(toc.track_range_in(9, &[], &infos), None);
    }

    #[test]
    fn every_mmc6_profile_has_a_name() {
        // MMC-6 Table 91: every defined profile number.
        let defined = [
            0x0001, 0x0002, 0x0003, 0x0004, 0x0005, 0x0008, 0x0009, 0x000a, 0x0010, 0x0011, 0x0012,
            0x0013, 0x0014, 0x0015, 0x0016, 0x0017, 0x0018, 0x001a, 0x001b, 0x002a, 0x002b, 0x0040,
            0x0041, 0x0042, 0x0043, 0x0050, 0x0051, 0x0052, 0x0053, 0x0058, 0x005a, 0xffff,
        ];
        for p in defined {
            assert_ne!(profile_name(p), "reserved", "{p:04x}");
        }
        assert_eq!(profile_name(0x0008), "CD-ROM");
        assert_eq!(profile_name(0x0006), "reserved");
    }

    #[test]
    fn configuration() {
        let c = parse_configuration(&config_bytes()).unwrap();
        assert_eq!(c.current_profile, 0x11);
        assert_eq!(c.current_profile_name, "DVD-R sequential");
        assert_eq!(c.media, MediaFamily::Dvd);
        assert_eq!(c.profiles.len(), 3);
        assert!(c.profiles[1].current && !c.profiles[0].current);
        assert_eq!(c.physical_interface, Some(2));
        let cd = c.cd_read.unwrap();
        assert!(cd.c2_flags && cd.cd_text && cd.dap && !cd.current);
        let dvd = c.dvd_read.unwrap();
        assert!(dvd.current && dvd.multi110 && dvd.dual_r && dvd.dual_rw);
        assert!(!c.bd_read.unwrap().current);
        let rts = c.real_time_streaming.unwrap();
        assert!(
            rts.current && rts.set_cd_speed && rts.mode_page_2a && !rts.set_minimum_performance
        );
        assert_eq!(c.serial_number.as_deref(), Some("SN0000000042"));
        assert_eq!(c.firmware_date.as_deref(), Some("2019-01-31 12:00:00"));
        assert_eq!(c.protection_features().len(), 1);
        assert_eq!(c.protection_features()[0].name, "AACS");
        assert!(!c.truncated);
        // A cut-off response is flagged, never a panic.
        let b = config_bytes();
        for n in 8..b.len() {
            let c = parse_configuration(&b[..n]).unwrap();
            assert!(c.truncated, "{n}");
        }
        assert!(parse_configuration(&b[..7]).is_err());
        assert_eq!(profile_family(0x0009), MediaFamily::Cd);
        assert_eq!(profile_family(0x0041), MediaFamily::Bd);
        assert_eq!(profile_family(0), MediaFamily::None);
    }

    #[test]
    fn mode_pages() {
        // Header (data length, 2 reserved... block descriptor length 0), page 01h,
        // page 2Ah.
        let p01 = [0x81, 0x0a, 0x25, 0x05, 0, 0, 0, 0, 0x03, 0, 0, 0];
        let mut p2a = vec![0x2a, 0x1c, 0x3f, 0x37, 0x71, 0x13, 0x29, 0];
        p2a.resize(30, 0);
        p2a[12] = 0x08;
        p2a[13] = 0x00;
        let mut b = vec![0, 0, 0, 0, 0, 0, 0, 0];
        b.extend_from_slice(&p01);
        b.extend_from_slice(&p2a);
        let len = (b.len() - 2) as u16;
        b[0..2].copy_from_slice(&len.to_be_bytes());
        let pages = parse_mode_sense10(&b).unwrap();
        assert_eq!(pages.len(), 2);
        assert!(pages[0].ps);
        let er = parse_error_recovery_page(&pages[0].bytes).unwrap();
        assert!(er.tb && !er.rc && er.per && er.dcr);
        assert_eq!(er.read_retry_count, 5);
        assert_eq!(er.write_retry_count, Some(3));
        let cap = parse_capabilities_page(&pages[1].bytes).unwrap();
        assert!(cap.cd_r_read && cap.dvd_ram_read && cap.method2);
        assert!(cap.c2_pointers && cap.cdda_commands && cap.cdda_accurate);
        assert!(!cap.bar_code && !cap.isrc);
        assert!(cap.multi_session && cap.mode2_form1 && cap.mode2_form2);
        assert_eq!(cap.loading_mechanism, 1);
        assert!(cap.eject);
        assert_eq!(cap.buffer_kib, 2048);
        assert!(parse_capabilities_page(&pages[0].bytes).is_err());
        // A block descriptor is skipped.
        let mut bd = vec![0, 0, 0, 0, 0, 0, 0, 8];
        bd.extend_from_slice(&[0; 8]);
        bd.extend_from_slice(&p01);
        let len = (bd.len() - 2) as u16;
        bd[0..2].copy_from_slice(&len.to_be_bytes());
        assert_eq!(parse_mode_sense10(&bd).unwrap()[0].code, 1);
    }

    #[test]
    fn capacity() {
        let c = parse_capacity(&[0, 0x1a, 0xc6, 0x2f, 0, 0, 8, 0]).unwrap();
        assert_eq!(c.last_lba, 1_754_671);
        assert_eq!(c.blocks(), 1_754_672);
        assert_eq!(c.block_len, 2048);
    }

    fn desc(adr_ctl: u8, track: u8, lba: i32) -> Vec<u8> {
        let mut v = vec![0, adr_ctl, track, 0];
        v.extend_from_slice(&lba.to_be_bytes());
        v
    }

    #[test]
    fn formatted_toc() {
        let mut body = Vec::new();
        body.extend(desc(0x10, 1, 0));
        body.extend(desc(0x14, 2, 15_000));
        body.extend(desc(0x14, 0xaa, 20_000));
        let mut b = ((body.len() + 2) as u16).to_be_bytes().to_vec();
        b.extend_from_slice(&[1, 2]);
        b.extend(body);
        let t = parse_toc(&b).unwrap();
        assert_eq!((t.first_track, t.last_track), (1, 2));
        assert_eq!(t.tracks.len(), 2);
        assert!(!t.tracks[0].control.data && t.tracks[1].control.data);
        assert_eq!(t.tracks[1].adr, 1);
        assert_eq!(t.lead_out_lba, Some(20_000));
        assert_eq!(t.track_range(0), Some((0, 15_000)));
        assert_eq!(t.track_range(1), Some((15_000, 20_000)));
        assert_eq!(t.track_range(2), None);
    }

    #[test]
    fn session_info_and_raw_toc() {
        let s = parse_session_info(&[0, 10, 1, 2, 0, 0x14, 3, 0, 0, 0, 0x2e, 0xe0]).unwrap();
        assert_eq!((s.first_session, s.last_session), (1, 2));
        assert_eq!(s.first_track_last_session, 3);
        assert_eq!(s.last_session_start_lba, 12_000);
        assert!(s.control.data);

        let e = |sess: u8, point: u8, p: [u8; 3]| {
            vec![sess, 0x14, 0, point, 0, 0, 0, 0, p[0], p[1], p[2]]
        };
        let mut body = Vec::new();
        body.extend(e(1, 0xa0, [1, 0x20, 0]));
        body.extend(e(1, 0xa1, [2, 0, 0]));
        body.extend(e(1, 0xa2, [4, 0, 0]));
        body.extend(e(1, 1, [0, 2, 0]));
        body.extend(e(2, 0xa0, [3, 0, 0]));
        body.extend(e(2, 0xa1, [3, 0, 0]));
        body.extend(e(2, 0xa2, [10, 0, 0]));
        let mut b = ((body.len() + 2) as u16).to_be_bytes().to_vec();
        b.extend_from_slice(&[1, 2]);
        b.extend(body);
        let t = parse_raw_toc(&b).unwrap();
        assert_eq!(t.entries.len(), 7);
        assert_eq!(t.entries[3].p_lba(), 0);
        let s = t.sessions();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].first_track, Some(1));
        assert_eq!(s[0].last_track, Some(2));
        assert_eq!(s[0].disc_type, Some(0x20));
        assert_eq!(s[0].lead_out_lba, Some(4 * 60 * 75 - 150));
        assert_eq!(s[1].first_track, Some(3));
    }

    #[test]
    fn disc_and_track_info() {
        let mut b = vec![0, 32, 0x0e, 1, 1, 1, 1, 0x20, 0x00, 0, 0, 0];
        b.resize(34, 0);
        let d = parse_disc_info(&b).unwrap();
        assert_eq!(d.disc_status, 2);
        assert_eq!(disc_status_name(d.disc_status), "finalized");
        assert_eq!(d.last_session_state, 3);
        assert_eq!(d.sessions, 1);
        assert!(d.unrestricted_use && !d.erasable);
        assert_eq!(d.disc_id, None);
        let mut bad = b.clone();
        bad[2] = 0x20;
        assert!(parse_disc_info(&bad).is_err());

        let mut t = vec![0, 46, 1, 1, 0, 0x04, 0x01, 0x02];
        t.extend_from_slice(&0u32.to_be_bytes());
        t.extend_from_slice(&0u32.to_be_bytes());
        t.extend_from_slice(&0u32.to_be_bytes());
        t.extend_from_slice(&0u32.to_be_bytes());
        t.extend_from_slice(&1_754_672u32.to_be_bytes());
        t.extend_from_slice(&1_754_671u32.to_be_bytes());
        t.resize(48, 0);
        let ti = parse_track_info(&t).unwrap();
        assert_eq!((ti.track, ti.session), (1, 1));
        assert_eq!(ti.track_mode, 4);
        assert_eq!(ti.data_mode, 1);
        assert_eq!(ti.size, 1_754_672);
        assert_eq!(ti.last_recorded, Some(1_754_671));
        assert_eq!(ti.next_writable, None);
        assert!(parse_track_info(&t[..27]).is_err());
    }

    #[test]
    fn performance_descriptors() {
        let mut b = vec![0u8; 8];
        for v in [0u32, 2_822, 359_999, 7_056] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        b[0..4].copy_from_slice(&20u32.to_be_bytes());
        let p = parse_performance(&b).unwrap();
        assert_eq!(
            p,
            vec![Performance {
                start_lba: 0,
                start_kbps: 2_822,
                end_lba: 359_999,
                end_kbps: 7_056
            }]
        );
        // Header only; a truncated descriptor is dropped.
        assert!(parse_performance(&b[..8]).unwrap().is_empty());
        assert!(parse_performance(&b[..20]).unwrap().is_empty());
        // Exception or write data is not nominal read performance.
        let mut x = b.clone();
        x[4] = 0x01;
        assert!(parse_performance(&x).is_err());
        assert!(parse_performance(&b[..7]).is_err());
    }
}
