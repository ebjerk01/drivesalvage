// SPDX-License-Identifier: GPL-3.0-or-later
//! `optical identify`: what the drive is, what it can read, and what disc is in it.
//!
//! Provenance: original code over the MMC parsers in `drivesalvage-core::mmc`
//! (written from MMC-6, MMC-3 6.3.11 and SPC-4) and the allow-listed MMC commands
//! of `drivesalvage-transport`. Only reads: INQUIRY, GET CONFIGURATION, MODE SENSE
//! (10) of pages 2Ah and 01h, TEST UNIT READY, READ CAPACITY, READ DISC
//! INFORMATION, READ TOC/PMA/ATIP and READ TRACK INFORMATION. No sector is read.

use serde::Serialize;

use drivesalvage_core::mmc::{
    parse_capabilities_page, parse_capacity, parse_configuration, parse_disc_info,
    parse_error_recovery_page, parse_inquiry, parse_mode_sense10, parse_raw_toc,
    parse_session_info, parse_toc, parse_track_info, parse_vpd_serial, CapabilitiesPage, Capacity,
    Configuration, DiscInfo, ErrorRecoveryPage, Inquiry, MediaFamily, RawSession, SessionInfo, Toc,
    TrackInfo,
};
use drivesalvage_transport::mmc::{asc_description, PageControl, TrackAddress};
use drivesalvage_transport::{MmcCommand, Transport, TransportError};

/// Largest GET CONFIGURATION response asked for (MMC-6 6.5.2: up to 65 530).
const CONFIG_ALLOC: u16 = 8192;
/// Most READ TRACK INFORMATION commands sent by identify.
const MAX_TRACK_QUERIES: u16 = 99;

/// A failed step, kept in the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepError {
    pub step: &'static str,
    pub error: String,
}

/// SCSI sense for a not-ready drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SenseOut {
    pub key: u8,
    pub asc: u8,
    pub ascq: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<&'static str>,
}

impl SenseOut {
    pub fn new(key: u8, asc: u8, ascq: u8) -> SenseOut {
        SenseOut {
            key,
            asc,
            ascq,
            description: asc_description(asc, ascq),
        }
    }
}

/// How the reader would read this disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadMethod {
    /// READ CD, 2352-byte sectors (with C2 pointers when supported).
    Raw,
    /// READ (10), 2048-byte sectors corrected by the drive.
    Cooked,
    /// No readable medium.
    None,
}

/// The capability summary of the drive and disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub media: MediaFamily,
    /// READ CD can return C2 error pointers (CD Read feature or page 2Ah).
    pub c2_pointers: Option<bool>,
    /// The drive can read raw CD sectors (CD Read feature present).
    pub raw_cd_read: bool,
    /// What `optical read --mode auto` would use for this disc.
    pub auto_read_method: ReadMethod,
    /// Copy-protection features the drive reports (detected only, never used).
    pub protection_features: Vec<String>,
    /// Page 01h has RC (read continuous) set: cooked reads may return fabricated
    /// data, so the reader refuses them.
    pub read_continuous: bool,
}

/// Everything `optical identify` learns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DriveReport {
    pub inquiry: Inquiry,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configuration: Option<Configuration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities_page: Option<CapabilitiesPage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_recovery: Option<ErrorRecoveryPage>,
    pub ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_ready: Option<SenseOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<Capacity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc: Option<DiscInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toc: Option<Toc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<SessionInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub raw_toc_sessions: Vec<RawSession>,
    /// The raw TOC (format 0010b) as the drive returned it, for CloneCD export.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_toc: Option<drivesalvage_core::mmc::RawToc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<TrackInfo>,
    /// A recordable CD's ATIP (blank or appendable CD-R/RW).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub atip: Option<drivesalvage_core::atip::Atip>,
    /// Steps not sent, or whose failure is normal for this disc (READ TOC on
    /// blank media answers INVALID FIELD IN CDB, 24h/00h).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<StepError>,
    pub summary: Capabilities,
    /// Steps that failed; the rest of the report is still valid.
    pub errors: Vec<StepError>,
    /// USB `vvvv:pppp` of the bridge or enclosure in front of the drive, from
    /// sysfs (set by the caller that knows the device node).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_id: Option<String>,
}

impl DriveReport {
    /// Drive identity for sample sources: vendor, product, revision and serial.
    pub fn drive_id(&self) -> String {
        let i = &self.inquiry;
        let mut s = format!("{} {} {}", i.vendor, i.product, i.revision);
        if let Some(sn) = &self.serial {
            s.push_str(" SN:");
            s.push_str(sn);
        }
        s
    }

    /// Number of blocks on the disc, from READ CAPACITY.
    pub fn blocks(&self) -> Option<u64> {
        self.capacity.map(|c| c.blocks())
    }
}

/// Renders a transport error, naming the additional sense code when known.
pub fn describe(e: &TransportError) -> String {
    match e {
        TransportError::Sense { asc, ascq, .. } => match asc_description(*asc, *ascq) {
            Some(d) => format!("{e}: {d}"),
            None => e.to_string(),
        },
        _ => e.to_string(),
    }
}

/// Sends `cmd` with an `alloc`-byte buffer and returns what the drive transferred.
fn fetch<T: Transport + ?Sized>(
    dev: &mut T,
    cmd: MmcCommand,
    alloc: usize,
) -> Result<Vec<u8>, TransportError> {
    let mut buf = vec![0u8; alloc];
    let out = dev.mmc_in(&cmd, &mut buf)?;
    buf.truncate(out.transferred);
    Ok(buf)
}

/// Runs one step; failures go into `errors` and yield `None`.
fn step<R>(
    errors: &mut Vec<StepError>,
    name: &'static str,
    f: impl FnOnce() -> Result<R, String>,
) -> Option<R> {
    match f() {
        Ok(r) => Some(r),
        Err(error) => {
            errors.push(StepError { step: name, error });
            None
        }
    }
}

/// Fails unless the device says it is an MMC (CD/DVD/BD) device. Returns the
/// INQUIRY data. This runs first, so nothing else is ever sent to a disk.
pub fn inquiry<T: Transport + ?Sized>(dev: &mut T) -> Result<Inquiry, String> {
    let b = fetch(dev, MmcCommand::inquiry(96), 96).map_err(|e| describe(&e))?;
    let inq = parse_inquiry(&b).map_err(|e| e.to_string())?;
    if !inq.is_mmc() {
        return Err(format!(
            "{} {} reports SCSI device type {:02x}h, not 05h (CD/DVD/BD); refusing to send \
             optical commands",
            inq.vendor, inq.product, inq.device_type
        ));
    }
    Ok(inq)
}

/// Collects the drive and disc report. Fails only if INQUIRY fails or the
/// device is not an optical drive.
pub fn probe<T: Transport + ?Sized>(dev: &mut T) -> Result<DriveReport, String> {
    let inq = inquiry(dev)?;
    let mut errors = Vec::new();

    let mut configuration = step(&mut errors, "GET CONFIGURATION", || {
        let b = fetch(
            dev,
            MmcCommand::get_configuration(0, 0, CONFIG_ALLOC),
            usize::from(CONFIG_ALLOC),
        )
        .map_err(|e| describe(&e))?;
        parse_configuration(&b).map_err(|e| e.to_string())
    });
    // A response longer than our buffer: ask once more for all of it.
    if configuration.as_ref().is_some_and(|c| c.truncated) {
        let want = configuration_len(dev).unwrap_or(0).clamp(8, 65_530);
        if want > usize::from(CONFIG_ALLOC) {
            let full = step(&mut errors, "GET CONFIGURATION (full)", || {
                let b = fetch(dev, MmcCommand::get_configuration(0, 0, want as u16), want)
                    .map_err(|e| describe(&e))?;
                parse_configuration(&b).map_err(|e| e.to_string())
            });
            if full.is_some() {
                configuration = full;
            }
        }
    }
    let mut serial = configuration.as_ref().and_then(|c| c.serial_number.clone());
    if serial.is_none() {
        // VPD 80h is optional on MM drives; a failure is not worth reporting.
        serial = fetch(dev, MmcCommand::inquiry_vpd(0x80, 252), 252)
            .ok()
            .and_then(|b| parse_vpd_serial(&b).ok().flatten());
    }

    let mode_page = |dev: &mut T, page: u8, alloc: u16| -> Result<Vec<u8>, String> {
        let b = fetch(
            dev,
            MmcCommand::mode_sense10(PageControl::Current, page, alloc),
            usize::from(alloc),
        )
        .map_err(|e| describe(&e))?;
        let pages = parse_mode_sense10(&b).map_err(|e| e.to_string())?;
        pages
            .into_iter()
            .find(|p| p.code == page)
            .map(|p| p.bytes)
            .ok_or_else(|| format!("page {page:02x}h not returned"))
    };
    let capabilities_page = step(&mut errors, "MODE SENSE page 2Ah", || {
        parse_capabilities_page(&mode_page(dev, 0x2a, 256)?).map_err(|e| e.to_string())
    });
    let error_recovery = step(&mut errors, "MODE SENSE page 01h", || {
        parse_error_recovery_page(&mode_page(dev, 0x01, 64)?).map_err(|e| e.to_string())
    });

    // Medium present? TEST UNIT READY answers with sense when not.
    let (ready, not_ready) = match dev.mmc_in(&MmcCommand::test_unit_ready(), &mut []) {
        Ok(_) => (true, None),
        Err(TransportError::Sense { key, asc, ascq }) => {
            (false, Some(SenseOut::new(key, asc, ascq)))
        }
        Err(e) => {
            errors.push(StepError {
                step: "TEST UNIT READY",
                error: describe(&e),
            });
            (false, None)
        }
    };

    let mut r = DriveReport {
        inquiry: inq,
        serial,
        configuration,
        capabilities_page,
        error_recovery,
        ready,
        not_ready,
        capacity: None,
        disc: None,
        toc: None,
        sessions: None,
        raw_toc_sessions: Vec::new(),
        raw_toc: None,
        tracks: Vec::new(),
        atip: None,
        skipped: Vec::new(),
        summary: Capabilities {
            media: MediaFamily::None,
            c2_pointers: None,
            raw_cd_read: false,
            auto_read_method: ReadMethod::None,
            protection_features: Vec::new(),
            read_continuous: false,
        },
        errors: Vec::new(),
        usb_id: None,
    };
    if ready {
        probe_disc(dev, &mut r, &mut errors);
    }
    r.summary = summarize(&r);
    r.errors = errors;
    Ok(r)
}

/// The Data Length GET CONFIGURATION reports, plus its own 4 bytes.
fn configuration_len<T: Transport + ?Sized>(dev: &mut T) -> Option<usize> {
    let b = fetch(dev, MmcCommand::get_configuration(0, 0, 8), 8).ok()?;
    (b.len() >= 4).then(|| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize + 4)
}

fn probe_disc<T: Transport + ?Sized>(
    dev: &mut T,
    r: &mut DriveReport,
    errors: &mut Vec<StepError>,
) {
    r.disc = step(errors, "READ DISC INFORMATION", || {
        let b = fetch(dev, MmcCommand::read_disc_information(34), 34).map_err(|e| describe(&e))?;
        parse_disc_info(&b).map_err(|e| e.to_string())
    });
    let media = r
        .configuration
        .as_ref()
        .map_or(MediaFamily::Other, |c| c.media);
    // A blank disc has no TOC and no recorded capacity: READ TOC answers
    // INVALID FIELD IN CDB (24h/00h) and READ CAPACITY nothing useful. Its
    // capacity comes from the disc information and, on CD, the ATIP.
    let blank = r.disc.is_some_and(|d| d.disc_status == 0);
    let mut cap_errors = Vec::new();
    r.capacity = step(&mut cap_errors, "READ CAPACITY", || {
        let b = fetch(dev, MmcCommand::read_capacity(), 8).map_err(|e| describe(&e))?;
        parse_capacity(&b).map_err(|e| e.to_string())
    });
    if blank {
        r.skipped.append(&mut cap_errors);
    } else {
        errors.append(&mut cap_errors);
    }
    // ATIP: recordable CDs that are blank or still appendable (a pressed or
    // finalized disc may have none; its failure is not an error).
    if media == MediaFamily::Cd && r.disc.is_some_and(|d| d.disc_status != 2) {
        let mut atip_errors = Vec::new();
        r.atip = step(&mut atip_errors, "READ TOC (format 4, ATIP)", || {
            let b =
                fetch(dev, MmcCommand::read_toc(4, true, 0, 32), 32).map_err(|e| describe(&e))?;
            drivesalvage_core::atip::parse_atip(&b).map_err(|e| e.to_string())
        });
        r.skipped.append(&mut atip_errors);
    }
    if blank {
        for step in [
            "READ TOC (format 0)",
            "READ TOC (format 1)",
            "READ TOC (format 2)",
        ] {
            r.skipped.push(StepError {
                step,
                error: "not sent: a blank disc has no table of contents".into(),
            });
        }
        return;
    }
    r.toc = step(errors, "READ TOC (format 0)", || {
        let b =
            fetch(dev, MmcCommand::read_toc(0, false, 0, 804), 804).map_err(|e| describe(&e))?;
        parse_toc(&b).map_err(|e| e.to_string())
    });
    r.sessions = step(errors, "READ TOC (format 1)", || {
        let b = fetch(dev, MmcCommand::read_toc(1, false, 0, 12), 12).map_err(|e| describe(&e))?;
        parse_session_info(&b).map_err(|e| e.to_string())
    });
    // The raw TOC (format 2) exists only on CD (MMC-6 Table 474).
    if media == MediaFamily::Cd {
        if let Some(raw) = step(errors, "READ TOC (format 2)", || {
            let b = fetch(dev, MmcCommand::read_toc(2, true, 1, 4096), 4096)
                .map_err(|e| describe(&e))?;
            parse_raw_toc(&b).map_err(|e| e.to_string())
        }) {
            r.raw_toc_sessions = raw.sessions();
            r.raw_toc = Some(raw);
        }
    }
    // Track information for each track the TOC lists.
    let tracks: Vec<u8> = match &r.toc {
        Some(t) => t.tracks.iter().map(|t| t.number).collect(),
        None => Vec::new(),
    };
    for n in tracks.into_iter().take(usize::from(MAX_TRACK_QUERIES)) {
        if let Some(t) = step(errors, "READ TRACK INFORMATION", || {
            let b = fetch(
                dev,
                MmcCommand::read_track_information(TrackAddress::Track, u32::from(n), 48),
                48,
            )
            .map_err(|e| describe(&e))?;
            parse_track_info(&b).map_err(|e| e.to_string())
        }) {
            r.tracks.push(t);
        }
    }
}

fn summarize(r: &DriveReport) -> Capabilities {
    let cfg = r.configuration.as_ref();
    let media = if r.ready {
        cfg.map_or(MediaFamily::Other, |c| c.media)
    } else {
        MediaFamily::None
    };
    let c2_feature = cfg.and_then(|c| c.cd_read).map(|f| f.c2_flags);
    let c2_page = r.capabilities_page.map(|p| p.c2_pointers);
    let c2_pointers = match (c2_feature, c2_page) {
        (Some(a), Some(b)) => Some(a || b),
        (a, b) => a.or(b),
    };
    let raw_cd_read = cfg.is_some_and(|c| c.cd_read.is_some());
    let auto_read_method = match media {
        MediaFamily::None => ReadMethod::None,
        MediaFamily::Cd if raw_cd_read => ReadMethod::Raw,
        _ => ReadMethod::Cooked,
    };
    Capabilities {
        media,
        c2_pointers,
        raw_cd_read,
        auto_read_method,
        protection_features: cfg
            .map(|c| {
                c.protection_features()
                    .iter()
                    .map(|f| {
                        format!(
                            "{} ({:04x}h){}",
                            f.name,
                            f.code,
                            if f.current { ", current" } else { "" }
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        read_continuous: r.error_recovery.is_some_and(|p| p.rc),
    }
}
