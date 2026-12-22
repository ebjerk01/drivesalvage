// SPDX-License-Identifier: GPL-3.0-or-later
//! The drive and the medium: identity, disc status, the next writable
//! address, free space, write speeds and (random-writable media) whether it
//! is formatted and already holds data. Read-only queries only.
//!
//! Provenance: SPC-4 INQUIRY and the Unit Serial Number VPD page; MMC-3
//! 5.7 READ DISC INFORMATION (Table 162: lead-in start time bytes 17-19),
//! 5.27 READ TRACK INFORMATION, 5.24 READ FORMAT CAPACITIES; MMC-6 GET
//! CONFIGURATION (feature 0108h serial number) and GET PERFORMANCE type 03h
//! (write speed descriptors). Original code.

use std::time::Duration;

use drivesalvage_core::mmc;
use drivesalvage_transport::allow_burn as b;
use drivesalvage_transport::mmc::TrackAddress;
use drivesalvage_transport::{MmcCommand, Transport, TransportError};
use serde::Serialize;

use crate::media::{Medium, Method};
use crate::{sense_of, Error};

/// What the drive says about itself and its medium.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Probe {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    pub profile: u16,
    pub medium: Medium,
    /// Disc Status: 0 blank, 1 appendable, 2 complete, 3 random writable.
    pub disc_status: u8,
    /// State of last session: 0 empty, 1 incomplete, 2 damaged, 3 complete.
    pub last_session_state: u8,
    pub erasable: bool,
    /// READ DISC INFORMATION's Number of Sessions. MMC counts the empty or
    /// incomplete session that takes the next write, so an appendable disc
    /// with one closed session reports 2.
    pub sessions: u16,
    /// Sessions that are closed (complete).
    pub sessions_closed: u16,
    /// The last session is open: empty (the next session) or incomplete.
    pub open_session: bool,
    /// The track that takes the next write (invisible or incomplete).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_track: Option<u16>,
    /// Its next writable address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_writable: Option<u32>,
    /// Blocks free from there.
    pub free_blocks: u64,
    /// CD: where the last session's lead-in starts (an LBA below 0 for the
    /// first session), from the disc information.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leadin_start: Option<i64>,
    /// Random-writable media: formatted, and its capacity in blocks.
    pub formatted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<u64>,
    /// Random-writable media: the first blocks hold something other than
    /// zeros (or could not be read).
    pub holds_data: bool,
    /// Write speeds the drive offers for this medium, kB/s, fastest first.
    pub write_speeds: Vec<u32>,
}

impl Probe {
    /// The words a user types to confirm a write to this drive and medium:
    /// the drive's serial number (or VENDOR-PRODUCT when it has none), a
    /// colon, and the medium (`VR0000000001:CD-R`).
    pub fn identity(&self) -> String {
        let drive = match &self.serial {
            Some(s) if !s.is_empty() => s.clone(),
            _ => format!("{}-{}", self.vendor, self.product),
        };
        let drive: String = drive
            .chars()
            .map(|c| if c.is_whitespace() { '_' } else { c })
            .collect();
        format!("{drive}:{}", self.medium.name())
    }

    /// Nothing is recorded on it (blank, or random writable and empty).
    pub fn is_blank(&self) -> bool {
        if self.medium.method() == Method::Random {
            !self.formatted || !self.holds_data
        } else {
            self.disc_status == 0
        }
    }

    /// More sessions can be added.
    pub fn is_appendable(&self) -> bool {
        self.medium.method() != Method::Random
            && self.disc_status == 1
            && self.last_session_state != 2
            && self.next_writable.is_some()
    }

    /// The sessions as xorriso and cdrecord count them: closed sessions,
    /// then whether the next one is open ("1 session, next session open").
    pub fn session_words(&self) -> String {
        let n = self.sessions_closed;
        let closed = format!("{n} session{}", if n == 1 { "" } else { "s" });
        match (self.open_session, self.last_session_state) {
            (false, _) => closed,
            (true, 1) => format!("{closed}, an incomplete session open"),
            (true, _) => format!("{closed}, next session open"),
        }
    }

    /// A one-line description for humans.
    pub fn describe(&self) -> String {
        let state = match (self.medium.method(), self.disc_status) {
            (Method::Random, _) if !self.formatted => "unformatted".to_string(),
            (Method::Random, _) if self.holds_data => "formatted, holds data".to_string(),
            (Method::Random, _) => "formatted, empty".to_string(),
            (_, 0) => "blank".to_string(),
            (_, 1) => format!("appendable ({})", self.session_words()),
            (_, 2) if self.last_session_state == 2 => "damaged (incomplete session)".into(),
            (_, 2) => format!("finalized ({})", self.session_words()),
            _ => "other".to_string(),
        };
        format!(
            "{} {} {} (serial {}): {} {}, {} blocks free",
            self.vendor,
            self.product,
            self.revision,
            self.serial.as_deref().unwrap_or("none"),
            self.medium.name(),
            state,
            self.free_blocks
        )
    }
}

pub(crate) fn query<T: Transport + ?Sized>(
    t: &mut T,
    what: &str,
    cmd: &MmcCommand,
    len: usize,
) -> Result<Vec<u8>, Error> {
    let mut buf = vec![0u8; len];
    let o = t
        .mmc_in(cmd, &mut buf)
        .map_err(|e| Error::device(what, &e))?;
    buf.truncate(o.transferred);
    Ok(buf)
}

pub(crate) fn burn_query<T: Transport + ?Sized>(
    t: &mut T,
    what: &str,
    cmd: &MmcCommand,
    len: usize,
) -> Result<Vec<u8>, Error> {
    let mut buf = vec![0u8; len];
    let o = t
        .mmc_burn_query(cmd, &mut buf)
        .map_err(|e| Error::device(what, &e))?;
    buf.truncate(o.transferred);
    Ok(buf)
}

/// Waits until TEST UNIT READY succeeds, for a drive that is becoming ready
/// or finishing an immediate operation. `progress` gets the sense-key
/// specific progress (0-65535) when the drive reports it.
pub fn wait_ready<T: Transport + ?Sized>(
    t: &mut T,
    poll: Duration,
    max_polls: u64,
    mut progress: impl FnMut(Option<u16>),
) -> Result<(), Error> {
    for _ in 0..max_polls {
        let mut none = [0u8; 0];
        match t.mmc_in(&MmcCommand::test_unit_ready(), &mut none) {
            Ok(_) => return Ok(()),
            Err(e) => match sense_of(&e) {
                // Becoming ready / operation in progress / long write in
                // progress / format or blank in progress.
                Some((2, 0x04, _)) => {
                    let mut s = [0u8; 18];
                    let p = t
                        .mmc_in(&MmcCommand::request_sense(18, false), &mut s)
                        .ok()
                        .and_then(|_| {
                            (s[15] & 0x80 != 0).then(|| u16::from_be_bytes([s[16], s[17]]))
                        });
                    progress(p);
                }
                // A unit attention is reported once; ask again.
                Some((6, _, _)) => {}
                _ => return Err(Error::device("TEST UNIT READY", &e)),
            },
        }
        if !poll.is_zero() {
            std::thread::sleep(poll);
        }
    }
    Err(Error {
        kind: crate::ErrorKind::Device,
        message: "the drive did not become ready; check it and run `burn DEVICE --info`".into(),
    })
}

fn serial<T: Transport + ?Sized>(t: &mut T) -> Option<String> {
    if let Ok(v) = query(
        t,
        "INQUIRY serial number",
        &MmcCommand::inquiry_vpd(0x80, 252),
        252,
    ) {
        if v.len() > 4 && v[1] == 0x80 {
            let n = usize::from(v[3]).min(v.len() - 4);
            let s = String::from_utf8_lossy(&v[4..4 + n]).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    let f = query(
        t,
        "GET CONFIGURATION 0108h",
        &MmcCommand::get_configuration(2, 0x0108, 128),
        128,
    )
    .ok()?;
    if f.len() > 12 && u16::from_be_bytes([f[8], f[9]]) == 0x0108 {
        let n = usize::from(f[11]).min(f.len() - 12);
        let s = String::from_utf8_lossy(&f[12..12 + n]).trim().to_string();
        return (!s.is_empty()).then_some(s);
    }
    None
}

/// Write speeds (kB/s) from GET PERFORMANCE type 03h, fastest first.
pub fn write_speeds<T: Transport + ?Sized>(t: &mut T) -> Vec<u32> {
    let Ok(p) = burn_query(t, "GET PERFORMANCE", &b::get_write_speeds(16), 8 + 16 * 16) else {
        return Vec::new();
    };
    let mut v: Vec<u32> = p
        .get(8..)
        .unwrap_or(&[])
        .as_chunks::<16>()
        .0
        .iter()
        .map(|d| u32::from_be_bytes([d[12], d[13], d[14], d[15]]))
        .filter(|&s| s > 0)
        .collect();
    v.sort_unstable_by(|a, b| b.cmp(a));
    v.dedup();
    v
}

fn msf_lba(m: u8, s: u8, f: u8) -> i64 {
    let a = (i64::from(m) * 60 + i64::from(s)) * 75 + i64::from(f);
    if m >= 90 {
        a - 450_150
    } else {
        a - 150
    }
}

/// READ FORMAT CAPACITIES: (formatted, current capacity in blocks).
fn format_capacity<T: Transport + ?Sized>(t: &mut T) -> Option<(bool, u64)> {
    let d = burn_query(
        t,
        "READ FORMAT CAPACITIES",
        &b::read_format_capacities(252),
        252,
    )
    .ok()?;
    if d.len() < 12 {
        return None;
    }
    let blocks = u64::from(u32::from_be_bytes([d[4], d[5], d[6], d[7]]));
    Some((d[8] & 0x03 == 0x02, blocks))
}

/// Queries the drive and its medium.
pub fn probe<T: Transport + ?Sized>(t: &mut T) -> Result<Probe, Error> {
    let inq = query(t, "INQUIRY", &MmcCommand::inquiry(96), 96)?;
    let inq = mmc::parse_inquiry(&inq).map_err(|e| Error::source(format!("INQUIRY: {e}")))?;
    let serial = serial(t);
    let cfg = query(
        t,
        "GET CONFIGURATION",
        &MmcCommand::get_configuration(1, 0, 8),
        8,
    )?;
    let profile = if cfg.len() >= 8 {
        u16::from_be_bytes([cfg[6], cfg[7]])
    } else {
        0
    };
    let medium = Medium::from_profile(profile);
    let mut p = Probe {
        vendor: inq.vendor,
        product: inq.product,
        revision: inq.revision,
        serial,
        profile,
        medium,
        disc_status: 0,
        last_session_state: 0,
        erasable: false,
        sessions: 0,
        sessions_closed: 0,
        open_session: false,
        next_track: None,
        next_writable: None,
        free_blocks: 0,
        leadin_start: None,
        formatted: false,
        capacity: None,
        holds_data: false,
        write_speeds: Vec::new(),
    };
    if medium == Medium::None {
        return Ok(p);
    }
    let raw = query(
        t,
        "READ DISC INFORMATION",
        &MmcCommand::read_disc_information(34),
        34,
    )?;
    let di = mmc::parse_disc_info(&raw)
        .map_err(|e| Error::source(format!("READ DISC INFORMATION: {e}")))?;
    p.disc_status = di.disc_status;
    p.last_session_state = di.last_session_state;
    p.erasable = di.erasable;
    p.sessions = di.sessions;
    (p.sessions_closed, p.open_session) =
        session_counts(di.disc_status, di.last_session_state, di.sessions);
    if medium.is_cd() && raw.len() >= 20 && raw[17] != 0xff {
        p.leadin_start = Some(msf_lba(raw[17], raw[18], raw[19]));
    }
    match medium.method() {
        Method::Random => {
            let (formatted, blocks) = format_capacity(t).unwrap_or((false, 0));
            p.formatted = formatted || di.disc_status == 3;
            if p.formatted {
                let cap = query(t, "READ CAPACITY", &MmcCommand::read_capacity(), 8)?;
                let c = mmc::parse_capacity(&cap)
                    .map_err(|e| Error::source(format!("READ CAPACITY: {e}")))?;
                p.capacity = Some(u64::from(c.last_lba) + 1);
                p.free_blocks = u64::from(c.last_lba) + 1;
                p.holds_data = holds_data(t);
            } else {
                p.capacity = Some(blocks);
                p.free_blocks = blocks;
            }
        }
        Method::None => {}
        _ => {
            let last = di.last_track_last_session;
            if let Ok(ti) = query(
                t,
                "READ TRACK INFORMATION",
                &MmcCommand::read_track_information(TrackAddress::Track, u32::from(last), 48),
                48,
            ) {
                if let Ok(ti) = mmc::parse_track_info(&ti) {
                    if ti.next_writable.is_some() && di.disc_status != 2 {
                        p.next_track = Some(ti.track);
                        p.next_writable = ti.next_writable;
                        p.free_blocks = u64::from(ti.free_blocks);
                    }
                }
            }
        }
    }
    p.write_speeds = write_speeds(t);
    Ok(p)
}

/// (closed sessions, last session open) from READ DISC INFORMATION's Disc
/// Status, State of Last Session and Number of Sessions (MMC-3 5.18,
/// Table 163: the count includes an empty or incomplete last session).
pub fn session_counts(disc_status: u8, last_session_state: u8, sessions: u16) -> (u16, bool) {
    match (disc_status, last_session_state) {
        // Blank: one empty session, none closed.
        (0, _) => (0, true),
        // Appendable: the last session is empty or incomplete.
        (1, 0 | 1) => (sessions.saturating_sub(1), true),
        _ => (sessions, false),
    }
}

/// Whether the first blocks of a formatted random-writable medium hold
/// anything but zeros. A read error counts as data (the safe answer).
fn holds_data<T: Transport + ?Sized>(t: &mut T) -> bool {
    for lba in [0u32, 16, 32, 256] {
        match query(t, "READ (10)", &MmcCommand::read10(lba, 16), 16 * 2048) {
            Ok(d) if d.iter().all(|&x| x == 0) => {}
            _ => return true,
        }
    }
    false
}

/// Whether a transport error is a CHECK CONDITION with this key/ASC.
pub(crate) fn is_sense(e: &TransportError, key: u8, asc: u8) -> bool {
    matches!(sense_of(e), Some((k, a, _)) if k == key && a == asc)
}
