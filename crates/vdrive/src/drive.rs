// SPDX-License-Identifier: GPL-3.0-or-later
//! The virtual drive: executes MMC CDBs against the loaded medium.
//!
//! [`VirtualDrive::command`] takes a CDB and a data-in buffer and returns the
//! status, sense data and bytes transferred, as a real drive would over SG_IO.
//! The tray, lock, pending unit attention and media events are modelled; reads
//! come from the [`Medium`].
//!
//! Provenance: MMC-6 (T10/1836-D revision 2g): unit attention reporting (4.1.6.1)
//! and the commands that do and do not report NOT READY (Tables 6 and 7); GET
//! EVENT STATUS NOTIFICATION (6.7, operational change and media event classes);
//! GET PERFORMANCE (6.8, type 00h nominal performance); PREVENT ALLOW MEDIUM
//! REMOVAL (6.15); READ (10)/(12) (6.16, 6.17); READ CAPACITY (6.23); READ CD and
//! READ CD MSF (6.19, 6.20); SEEK (6.37); SET CD SPEED (6.39); SET STREAMING
//! (6.41, Type 0); MODE SELECT (10) (6.11, page 01h); START STOP UNIT (6.42,
//! Table 631); SPC-4 for TEST UNIT READY, REQUEST SENSE, INQUIRY, MODE SENSE,
//! MODE SELECT, SYNCHRONIZE CACHE and the CDB control byte (NACA, LINK). The
//! volatile settings follow [`crate::state`]. Original code.

use std::collections::VecDeque;

use crate::config::{self, ConfigState, DriveConfig, ModeState, EVENT_CLASSES};
use crate::medium::{MediaKind, Medium, SectorKind, BLOCK};
use crate::readcd::Selection;
use crate::sense::{Completion, Sense, NOT_READY};
use crate::state::{self, DriveState};
use crate::toc;

/// GESN media event: the eject button was pressed while removal is prevented.
pub const EVENT_EJECT_REQUEST: u8 = 1;
/// GESN media event: a medium was loaded.
pub const EVENT_NEW_MEDIA: u8 = 2;
/// GESN media event: the medium was removed (the tray opened).
pub const EVENT_MEDIA_REMOVAL: u8 = 3;

/// Opcodes that neither report nor clear a pending unit attention.
const UA_EXEMPT: [u8; 4] = [0x03, 0x12, 0x46, 0x4A];

/// Opcodes that would write, blank or format the medium. The medium is read-only:
/// they fail with DATA PROTECT, WRITE PROTECTED.
const WRITE_OPS: [u8; 12] = [
    0x04, // FORMAT UNIT
    0x0A, // WRITE (6)
    0x2A, // WRITE (10)
    0x2E, // WRITE AND VERIFY (10)
    0x53, // RESERVE TRACK
    0x54, // SEND OPC INFORMATION
    0x58, // REPAIR TRACK
    0x5B, // CLOSE TRACK/SESSION
    0x5D, // SEND CUE SHEET
    0xA1, // BLANK
    0xAA, // WRITE (12)
    0xBF, // SEND DISC STRUCTURE
];

/// CDB length by group code (SPC-4 4.3.2); 0 for groups without a fixed length.
fn cdb_len(op: u8) -> usize {
    match op >> 5 {
        0 => 6,
        1 | 2 => 10,
        4 => 16,
        5 => 12,
        _ => 0,
    }
}

fn u16_at(cdb: &[u8], i: usize) -> usize {
    usize::from(u16::from_be_bytes([cdb[i], cdb[i + 1]]))
}

fn u32_at(cdb: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([cdb[i], cdb[i + 1], cdb[i + 2], cdb[i + 3]])
}

/// Copies up to `alloc` bytes of `data` into `buf`.
/// READ DISC STRUCTURE (MMC-6 6.22), Media Type 0h (DVD), Format Code 01h
/// only: the DVD copyright information (a 4-byte header, then CPST, Region
/// Management Information and two reserved bytes). Other media answer
/// CANNOT READ MEDIUM - INCOMPATIBLE FORMAT; other formats INVALID FIELD.
fn disc_structure(cdb: &[u8], m: &Medium) -> Result<Vec<u8>, Sense> {
    if m.kind() != crate::MediaKind::DvdRom {
        return Err(Sense::new(crate::sense::ILLEGAL_REQUEST, 0x30, 0x02));
    }
    if cdb[1] & 0x0f != 0 || cdb[7] != 0x01 {
        return Err(Sense::INVALID_FIELD);
    }
    let (cpst, rmi) = m.dvd_copyright();
    Ok(vec![0x00, 0x06, 0, 0, cpst, rmi, 0, 0])
}

fn respond(data: Result<Vec<u8>, Sense>, alloc: usize, buf: &mut [u8]) -> Completion {
    match data {
        Ok(d) => {
            let n = d.len().min(alloc).min(buf.len());
            buf[..n].copy_from_slice(&d[..n]);
            Completion::good(n)
        }
        Err(s) => Completion::check(s, 0),
    }
}

/// A CD/DVD/BD drive with a tray, executing commands in process.
#[derive(Debug)]
pub struct VirtualDrive {
    cfg: DriveConfig,
    medium: Option<Medium>,
    tray_open: bool,
    prevent: bool,
    persistent_prevent: bool,
    unit_attention: Option<Sense>,
    media_events: VecDeque<u8>,
    position: i64,
    state: DriveState,
    /// Test-only: time per try of a read that fails on a conditional sector.
    failure_delay: std::time::Duration,
}

impl VirtualDrive {
    /// An empty drive with its tray closed.
    pub fn new(cfg: DriveConfig) -> VirtualDrive {
        VirtualDrive {
            unit_attention: cfg.power_on_reset.then_some(Sense::POWER_ON_RESET),
            state: DriveState::power_on(&cfg.drive_state),
            cfg,
            medium: None,
            tray_open: false,
            prevent: false,
            persistent_prevent: false,
            media_events: VecDeque::new(),
            position: 0,
            failure_delay: std::time::Duration::ZERO,
        }
    }

    /// Test-only: a read that fails on a conditional sector
    /// ([`crate::ConditionalSector`]) takes `per_try` for each try, one more
    /// than the Read Retry Count, before it reports the error, as a drive's
    /// internal retries do (a real drive spends seconds per uncorrectable
    /// sector). Zero by default.
    pub fn set_failure_delay(&mut self, per_try: std::time::Duration) {
        self.failure_delay = per_try;
    }

    fn fail_slowly(&self, retries: u8) {
        if !self.failure_delay.is_zero() {
            std::thread::sleep(self.failure_delay * (u32::from(retries) + 1));
        }
    }

    /// A drive powered on with `medium` already loaded (no media change pending).
    pub fn with_medium(cfg: DriveConfig, medium: Medium) -> VirtualDrive {
        let mut d = VirtualDrive::new(cfg);
        d.medium = Some(medium);
        d
    }

    pub fn config(&self) -> &DriveConfig {
        &self.cfg
    }

    /// The medium, loaded or lying on the open tray.
    pub fn medium(&self) -> Option<&Medium> {
        self.medium.as_ref()
    }

    pub fn medium_mut(&mut self) -> Option<&mut Medium> {
        self.medium.as_mut()
    }

    /// Whether a medium is loaded and the tray closed.
    pub fn is_ready(&self) -> bool {
        !self.tray_open && self.medium.is_some()
    }

    pub fn is_tray_open(&self) -> bool {
        self.tray_open
    }

    /// Whether PREVENT ALLOW MEDIUM REMOVAL has locked the tray.
    pub fn is_locked(&self) -> bool {
        self.prevent
    }

    /// Whether the last PREVENT ALLOW MEDIUM REMOVAL set the persistent bit.
    pub fn is_persistent_prevent(&self) -> bool {
        self.persistent_prevent
    }

    /// The unit attention the next command will report, if any.
    pub fn pending_unit_attention(&self) -> Option<Sense> {
        self.unit_attention
    }

    /// The LBA last read or sought (READ SUB-CHANNEL's current position).
    pub fn position(&self) -> i64 {
        self.position
    }

    /// The read speed selected with SET CD SPEED or SET STREAMING, in kB/s;
    /// `None` when the drive runs at its default (fastest) speed.
    pub fn selected_read_speed(&self) -> Option<u32> {
        self.state.speed
    }

    /// The current read speed in kB/s: the selected one, or the fastest for the
    /// loaded medium (CD when there is none).
    pub fn read_speed(&self) -> u32 {
        self.state
            .speed
            .unwrap_or_else(|| state::max_speed(self.speed_kind()))
    }

    /// The current Read Retry Count of mode page 01h.
    pub fn read_retry_count(&self) -> u8 {
        self.state.retry_count
    }

    /// Power off and on: the volatile settings (read speed, Read Retry Count)
    /// and the medium lock return to their defaults and the next command
    /// reports POWER ON, RESET (06h/29h/00h). The medium stays in the drive.
    pub fn power_cycle(&mut self) {
        self.state = DriveState::power_on(&self.cfg.drive_state);
        self.prevent = false;
        self.persistent_prevent = false;
        self.unit_attention = Some(Sense::POWER_ON_RESET);
        self.position = 0;
    }

    fn speed_kind(&self) -> MediaKind {
        self.ready_medium().map_or(MediaKind::CdRom, |m| m.kind())
    }

    fn media_changed(&mut self) {
        self.unit_attention = Some(Sense::MEDIUM_CHANGED);
        self.media_events.push_back(EVENT_NEW_MEDIA);
        self.position = 0;
        self.state.speed = None;
    }

    fn opened(&mut self) {
        self.state.speed = None;
        if !self.tray_open {
            self.tray_open = true;
            if self.medium.is_some() {
                self.media_events.push_back(EVENT_MEDIA_REMOVAL);
            }
        }
    }

    /// The operator puts `medium` in and the tray closes: the next command reports
    /// a unit attention (medium may have changed) and a new-media event is queued.
    /// Returns the medium that was in the drive.
    pub fn insert(&mut self, medium: Medium) -> Option<Medium> {
        let old = self.medium.replace(medium);
        self.tray_open = false;
        self.media_changed();
        old
    }

    /// The operator takes the medium out (the tray is left open).
    pub fn take_medium(&mut self) -> Option<Medium> {
        self.opened();
        self.medium.take()
    }

    /// The eject button: opens the tray unless removal is prevented, in which case
    /// an eject-request event is queued for the host. Returns whether it opened.
    pub fn request_eject(&mut self) -> bool {
        if self.prevent {
            self.media_events.push_back(EVENT_EJECT_REQUEST);
            return false;
        }
        self.opened();
        true
    }

    /// The tray is pushed in. A medium on it becomes ready (unit attention and a
    /// new-media event).
    pub fn close_tray(&mut self) {
        if self.tray_open {
            self.tray_open = false;
            if self.medium.is_some() {
                self.media_changed();
            }
        }
    }

    fn not_ready(&self) -> Option<Sense> {
        if self.tray_open {
            Some(Sense::NO_MEDIUM_TRAY_OPEN)
        } else if self.medium.is_none() {
            Some(Sense::NO_MEDIUM_TRAY_CLOSED)
        } else {
            None
        }
    }

    fn ready_medium(&self) -> Option<&Medium> {
        if self.tray_open {
            None
        } else {
            self.medium.as_ref()
        }
    }

    /// Runs `f` on the ready medium, or reports NOT READY.
    fn with_ready<T>(&self, f: impl FnOnce(&Medium) -> Result<T, Sense>) -> Result<T, Sense> {
        match self.ready_medium() {
            Some(m) => f(m),
            None => Err(self.not_ready().unwrap_or(Sense::NO_MEDIUM_TRAY_CLOSED)),
        }
    }

    fn config_state(&self) -> ConfigState {
        let m = self.ready_medium();
        ConfigState {
            current: m.map(|m| m.kind()),
            c2: m.is_some_and(|m| m.c2_supported()),
        }
    }

    fn mode_state(&self) -> ModeState {
        ModeState {
            c2: self.config_state().c2,
            locked: self.prevent,
            read_retry_count: self.state.retry_count,
            retry_changeable: self.cfg.drive_state.retry_count_changeable,
            max_read_kbps: state::max_speed(self.speed_kind()),
            read_kbps: self.read_speed(),
        }
    }

    /// Checks the CDB length and control byte and reports a pending unit
    /// attention; returns the opcode or the completion to return.
    fn preamble(&mut self, cdb: &[u8]) -> Result<u8, Completion> {
        let Some(&op) = cdb.first() else {
            return Err(Completion::check(Sense::INVALID_OPCODE, 0));
        };
        let need = cdb_len(op);
        if need == 0 {
            return Err(Completion::check(Sense::INVALID_OPCODE, 0));
        }
        if cdb.len() < need || cdb[need - 1] & 0x05 != 0 {
            // Short CDB, or NACA / LINK in the control byte.
            return Err(Completion::check(Sense::INVALID_FIELD, 0));
        }
        if !UA_EXEMPT.contains(&op) {
            if let Some(ua) = self.unit_attention.take() {
                return Err(Completion::check(ua, 0));
            }
        }
        Ok(op)
    }

    /// Executes one command that transfers `data` to the drive (a parameter
    /// list; empty for none): MODE SELECT (10), SET STREAMING and SET CD SPEED.
    /// Other opcodes with data are INVALID FIELD IN CDB; without data they run
    /// as [`VirtualDrive::command`] with an empty buffer.
    pub fn command_out(&mut self, cdb: &[u8], data: &[u8]) -> Completion {
        let op = match self.preamble(cdb) {
            Ok(op) => op,
            Err(c) => return c,
        };
        match op {
            0x55 => self.mode_select(cdb, data),
            0xB6 => self.set_streaming(cdb, data),
            0xBB if data.is_empty() => self.set_cd_speed(cdb),
            _ if data.is_empty() => self.dispatch(op, cdb, &mut []),
            _ => Completion::check(Sense::INVALID_FIELD, 0),
        }
    }

    /// Executes one command. `buf` is the data-in buffer (empty for commands
    /// without data); the completion says how much of it was filled.
    pub fn command(&mut self, cdb: &[u8], buf: &mut [u8]) -> Completion {
        match self.preamble(cdb) {
            Ok(op) => self.dispatch(op, cdb, buf),
            Err(c) => c,
        }
    }

    fn dispatch(&mut self, op: u8, cdb: &[u8], buf: &mut [u8]) -> Completion {
        match op {
            0x00 => match self.not_ready() {
                Some(s) => Completion::check(s, 0),
                None => Completion::good(0),
            },
            0x03 => self.request_sense(cdb, buf),
            0x12 => respond(config::inquiry(cdb, &self.cfg), u16_at(cdb, 3), buf),
            0x1A => {
                let r = config::mode_sense(cdb, false, &self.mode_state());
                respond(r, usize::from(cdb[4]), buf)
            }
            0x5A => {
                let r = config::mode_sense(cdb, true, &self.mode_state());
                respond(r, u16_at(cdb, 7), buf)
            }
            // MODE SELECT (10) without a parameter list: nothing to change.
            0x55 => self.mode_select(cdb, &[]),
            0xB6 => self.set_streaming(cdb, &[]),
            0x1B => self.start_stop(cdb),
            0x1E => {
                self.prevent = cdb[4] & 0x01 != 0;
                self.persistent_prevent = cdb[4] & 0x02 != 0;
                Completion::good(0)
            }
            0x25 => {
                let r = self.with_ready(|m| {
                    let mut d = ((m.capacity() - 1).max(0) as u32).to_be_bytes().to_vec();
                    d.extend_from_slice(&(BLOCK as u32).to_be_bytes());
                    Ok(d)
                });
                respond(r, 8, buf)
            }
            0x28 => self.read_blocks(cdb, buf, u64::from(u32_at(cdb, 2)), u16_at(cdb, 7) as u64),
            0xA8 => self.read_blocks(
                cdb,
                buf,
                u64::from(u32_at(cdb, 2)),
                u64::from(u32_at(cdb, 6)),
            ),
            0x2B => {
                let lba = i64::from(u32_at(cdb, 2));
                let r = self.with_ready(|m| {
                    if lba >= m.capacity() {
                        Err(Sense::LBA_OUT_OF_RANGE)
                    } else {
                        Ok(())
                    }
                });
                match r {
                    Ok(()) => {
                        self.position = lba;
                        Completion::good(0)
                    }
                    Err(s) => Completion::check(s, 0),
                }
            }
            0x35 => Completion::good(0), // SYNCHRONIZE CACHE
            0xBB => self.set_cd_speed(cdb),
            0x42 => {
                let pos = self.position;
                let r = self.with_ready(|m| toc::read_subchannel(cdb, m, pos));
                respond(r, u16_at(cdb, 7), buf)
            }
            0x43 => respond(
                self.with_ready(|m| toc::read_toc(cdb, m)),
                u16_at(cdb, 7),
                buf,
            ),
            0x46 => {
                let r = config::configuration(cdb, self.config_state(), &self.cfg);
                respond(r, u16_at(cdb, 7), buf)
            }
            0x4A => self.event_status(cdb, buf),
            0x51 => respond(
                self.with_ready(|m| toc::disc_information(cdb, m)),
                u16_at(cdb, 7),
                buf,
            ),
            0x52 => respond(
                self.with_ready(|m| toc::track_information(cdb, m)),
                u16_at(cdb, 7),
                buf,
            ),
            0xAC => self.performance(cdb, buf),
            0xAD => {
                let r = self.with_ready(|m| disc_structure(cdb, m));
                respond(r, u16_at(cdb, 8), buf)
            }
            0xBE => self.read_cd(cdb, buf, false),
            0xB9 => self.read_cd(cdb, buf, true),
            op if WRITE_OPS.contains(&op) => match self.not_ready() {
                Some(s) => Completion::check(s, 0),
                None => Completion::check(Sense::WRITE_PROTECTED, 0),
            },
            _ => Completion::check(Sense::INVALID_OPCODE, 0),
        }
    }

    fn request_sense(&mut self, cdb: &[u8], buf: &mut [u8]) -> Completion {
        let sense = self
            .unit_attention
            .take()
            .or_else(|| self.not_ready())
            .unwrap_or(Sense::NONE);
        let data = if cdb[1] & 0x01 != 0 {
            sense.descriptor()
        } else {
            sense.fixed()
        };
        respond(Ok(data), usize::from(cdb[4]), buf)
    }

    fn start_stop(&mut self, cdb: &[u8]) -> Completion {
        if cdb[4] >> 4 != 0 {
            // A power condition: LoEj and Start are ignored.
            return Completion::good(0);
        }
        if cdb[4] & 0x04 != 0 || cdb[3] != 0 {
            // FL / format layer: there are no format layers.
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        let loej = cdb[4] & 0x02 != 0;
        let start = cdb[4] & 0x01 != 0;
        match (loej, start) {
            (false, false) => Completion::good(0),
            (false, true) => match self.not_ready() {
                Some(s) => Completion::check(s, 0),
                None => Completion::good(0),
            },
            (true, false) => {
                if self.prevent {
                    let s = if self.is_ready() {
                        Sense::REMOVAL_PREVENTED
                    } else {
                        Sense::new(NOT_READY, 0x53, 0x02)
                    };
                    return Completion::check(s, 0);
                }
                self.opened();
                Completion::good(0)
            }
            (true, true) => {
                self.close_tray();
                Completion::good(0)
            }
        }
    }

    fn event_status(&mut self, cdb: &[u8], buf: &mut [u8]) -> Completion {
        if cdb[1] & 0x01 == 0 {
            // Asynchronous notification is not supported.
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        let alloc = u16_at(cdb, 7);
        let requested = cdb[4] & EVENT_CLASSES;
        let mut d = vec![0, 0, 0, EVENT_CLASSES];
        if requested == 0 {
            d[1] = 2;
            d[2] = 0x80; // NEA: no requested class is supported
            return respond(Ok(d), alloc, buf);
        }
        let media_pending = !self.media_events.is_empty();
        let media = requested & 0x10 != 0 && (media_pending || requested & 0x02 == 0);
        let consume = alloc > 4;
        if media {
            let code = if consume {
                self.media_events.pop_front()
            } else {
                self.media_events.front().copied()
            }
            .unwrap_or(0);
            let status = (u8::from(self.is_ready()) << 1) | u8::from(self.tray_open);
            d[2] = 0x04;
            d.extend_from_slice(&[code, status, 0, 0]);
        } else {
            // Operational change: nothing ever changes.
            d[2] = 0x01;
            d.extend_from_slice(&[0, 0, 0, 0]);
        }
        d[1] = 6;
        respond(Ok(d), alloc, buf)
    }

    fn performance(&mut self, cdb: &[u8], buf: &mut [u8]) -> Completion {
        if cdb[10] != 0 {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        let write = cdb[1] & 0x04 != 0;
        let except = cdb[1] & 0x03;
        if except == 3 {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        let max = u16_at(cdb, 8);
        let mut d = vec![0u8; 8];
        d[4] = (u8::from(write) << 1) | u8::from(except != 0);
        if let (false, 0, true, Some(m)) = (write, except, max > 0, self.ready_medium()) {
            let speed = self.read_speed();
            let last = (m.capacity() - 1).max(0) as u32;
            for v in [0, speed, last, speed] {
                d.extend_from_slice(&v.to_be_bytes());
            }
        }
        let n = (d.len() - 4) as u32;
        d[0..4].copy_from_slice(&n.to_be_bytes());
        respond(Ok(d), buf.len(), buf)
    }

    /// The medium kind speeds are selected for, or NOT READY.
    fn speed_medium(&self) -> Result<MediaKind, Completion> {
        match (self.ready_medium(), self.not_ready()) {
            (Some(m), _) => Ok(m.kind()),
            (None, s) => Err(Completion::check(
                s.unwrap_or(Sense::NO_MEDIUM_TRAY_CLOSED),
                0,
            )),
        }
    }

    /// SET CD SPEED (MMC-6 6.39): the read speed is selected for the loaded
    /// medium; the write speed is ignored (the medium is read-only).
    fn set_cd_speed(&mut self, cdb: &[u8]) -> Completion {
        if cdb[1] & 0xFC != 0 || cdb[1] & 0x03 > 1 {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        let kind = match self.speed_medium() {
            Ok(k) => k,
            Err(c) => return c,
        };
        let read = u16_at(cdb, 2) as u32;
        self.state.speed = (read != 0xFFFF).then(|| state::select_speed(kind, read));
        Completion::good(0)
    }

    /// SET STREAMING (MMC-6 6.41) with a Type 0 Performance Descriptor (Table
    /// 625). One extent for the whole disc: Start and End LBA are checked, not
    /// used.
    fn set_streaming(&mut self, cdb: &[u8], data: &[u8]) -> Completion {
        if cdb[8] != 0 {
            // No DBI cache zone support (Type 5).
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        let len = u16_at(cdb, 9);
        if len == 0 {
            return Completion::good(0);
        }
        if len < 28 || data.len() < 28 {
            return Completion::check(Sense::PARAMETER_LIST_LENGTH, 0);
        }
        let kind = match self.speed_medium() {
            Ok(k) => k,
            Err(c) => return c,
        };
        let d = &data[..28];
        if d[0] & 0x04 != 0 {
            // RDD: restore the defaults; the other fields are ignored.
            self.state.speed = None;
            return Completion::good(0);
        }
        let be = |i: usize| u32_at(d, i);
        let wrc = (d[0] >> 3) & 0x03;
        let (start, end, size, time) = (be(4), be(8), be(12), be(16));
        if wrc != 0 || start > end || time == 0 {
            return Completion::check(Sense::INVALID_FIELD_IN_PARAMETER_LIST, 0);
        }
        let want = (u64::from(size) * 1000 / u64::from(time)).min(u64::from(u32::MAX)) as u32;
        let got = state::select_speed(kind, want);
        if d[0] & 0x02 != 0 && got != want {
            // Exact: the drive cannot deliver exactly this.
            return Completion::check(Sense::INVALID_FIELD_IN_PARAMETER_LIST, 0);
        }
        self.state.speed = Some(got);
        Completion::good(0)
    }

    /// MODE SELECT (10) (MMC-6 6.11, SPC-4): PF must be 1 and SP 0 (no saved
    /// pages); every page must be page 01h of its full length, PS = 0, and may
    /// change only fields the changeable mask allows (the Read Retry Count).
    /// Nothing is applied unless the whole list is valid.
    fn mode_select(&mut self, cdb: &[u8], data: &[u8]) -> Completion {
        if cdb[1] & 0x01 != 0 || cdb[1] & 0x10 == 0 || cdb[1] & 0xEE != 0 {
            // SP = 1 (saving not supported), PF = 0 or reserved bits.
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        let len = u16_at(cdb, 7);
        if len == 0 {
            return Completion::good(0);
        }
        if len < 8 || data.len() < len {
            return Completion::check(Sense::PARAMETER_LIST_LENGTH, 0);
        }
        let list = &data[..len];
        if u16_at(list, 6) != 0 {
            // MM drives have no block descriptors (MMC-6 7.2.1).
            return Completion::check(Sense::INVALID_FIELD_IN_PARAMETER_LIST, 0);
        }
        let st = self.mode_state();
        let current = config::page_01(false, &st);
        let mask = config::page_01(true, &st);
        let mut new_count = self.state.retry_count;
        let mut i = 8;
        while i < list.len() {
            if i + 2 > list.len() {
                return Completion::check(Sense::PARAMETER_LIST_LENGTH, 0);
            }
            let (code, plen) = (list[i], usize::from(list[i + 1]));
            if code != 0x01 || plen + 2 != current.len() {
                return Completion::check(Sense::INVALID_FIELD_IN_PARAMETER_LIST, 0);
            }
            if i + 2 + plen > list.len() {
                return Completion::check(Sense::PARAMETER_LIST_LENGTH, 0);
            }
            let page = &list[i..i + 2 + plen];
            for k in 2..page.len() {
                if (page[k] ^ current[k]) & !mask[k] != 0 {
                    return Completion::check(Sense::INVALID_FIELD_IN_PARAMETER_LIST, 0);
                }
            }
            new_count = page[3];
            i += 2 + plen;
        }
        self.state.retry_count = new_count;
        Completion::good(0)
    }

    fn read_blocks(&mut self, cdb: &[u8], buf: &mut [u8], lba: u64, count: u64) -> Completion {
        if cdb[1] >> 5 != 0 {
            // RDPROTECT: no protection information.
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        if let Some(s) = self.not_ready() {
            return Completion::check(s, 0);
        }
        let Some(m) = self.medium.as_mut() else {
            return Completion::check(Sense::NO_MEDIUM_TRAY_CLOSED, 0);
        };
        if count == 0 {
            return Completion::good(0);
        }
        if lba + count > m.capacity().max(0) as u64 {
            return Completion::check(Sense::LBA_OUT_OF_RANGE, 0);
        }
        let (speed, retries) = (
            self.state
                .speed
                .unwrap_or_else(|| state::max_speed(m.kind())),
            self.state.retry_count,
        );
        let model = &self.cfg.drive_state;
        let mut off = 0;
        for l in lba..lba + count {
            if off + BLOCK > buf.len() {
                break;
            }
            if model.read_fails(l as i64, speed, retries) {
                self.fail_slowly(retries);
                return Completion::check(Sense::UNRECOVERED_READ.at(l as i64), off);
            }
            match m.read_user(l as i64) {
                Ok(d) => {
                    buf[off..off + BLOCK].copy_from_slice(&d[..BLOCK.min(d.len())]);
                    off += BLOCK;
                    self.position = l as i64;
                }
                Err(s) => return Completion::check(s, off),
            }
        }
        Completion::good(off)
    }

    fn read_cd(&mut self, cdb: &[u8], buf: &mut [u8], msf: bool) -> Completion {
        let sel = match Selection::from_cdb(cdb) {
            Ok(s) => s,
            Err(s) => return Completion::check(s, 0),
        };
        let (lba, count) = if msf {
            let at = |i: usize| {
                (i64::from(cdb[i]) * 60 + i64::from(cdb[i + 1])) * 75 + i64::from(cdb[i + 2]) - 150
            };
            let (start, end) = (at(3), at(6));
            if start > end {
                return Completion::check(Sense::INVALID_FIELD, 0);
            }
            (start, end - start)
        } else {
            let lba = i64::from(u32_at(cdb, 2) as i32);
            let count = (i64::from(cdb[6]) << 16) | (i64::from(cdb[7]) << 8) | i64::from(cdb[8]);
            (lba, count)
        };
        if let Some(s) = self.not_ready() {
            return Completion::check(s, 0);
        }
        let Some(m) = self.medium.as_mut() else {
            return Completion::check(Sense::NO_MEDIUM_TRAY_CLOSED, 0);
        };
        if !m.kind().is_cd() {
            return Completion::check(Sense::ILLEGAL_MODE, 0);
        }
        if sel.c2 != 0 && !m.c2_supported() {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        if count == 0 {
            return Completion::good(0);
        }
        if lba < m.first_lba() || lba + count > m.capacity() {
            return Completion::check(Sense::LBA_OUT_OF_RANGE, 0);
        }
        let (speed, retries) = (
            self.state
                .speed
                .unwrap_or_else(|| state::max_speed(m.kind())),
            self.state.retry_count,
        );
        let model = &self.cfg.drive_state;
        let mut off = 0;
        let mut audio: Option<bool> = None;
        let mut out = Vec::with_capacity(2352 + 296 + 96);
        for l in lba..lba + count {
            if model.read_fails(l, speed, retries) {
                self.fail_slowly(retries);
                return Completion::check(Sense::UNRECOVERED_READ.at(l), off);
            }
            let s = match m.read_raw(l) {
                Ok(s) => s,
                Err(e) => return Completion::check(e, off),
            };
            let is_audio = s.kind == SectorKind::CdDa;
            if !sel.accepts(s.kind) || *audio.get_or_insert(is_audio) != is_audio {
                return Completion::check(Sense::ILLEGAL_MODE.at(l), off);
            }
            out.clear();
            if let Err(e) = sel.append(&s, &mut out) {
                return Completion::check(e, off);
            }
            if off + out.len() > buf.len() {
                break;
            }
            buf[off..off + out.len()].copy_from_slice(&out);
            off += out.len();
            self.position = l;
        }
        Completion::good(off)
    }
}
