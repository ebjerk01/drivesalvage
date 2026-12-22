// SPDX-License-Identifier: GPL-3.0-or-later
//! A writable virtual recorder: an MMC target that records, blanks, formats
//! and closes blank CD-R/RW, DVD±R (DL), DVD±RW, DVD-RAM and BD-R/RE media
//! in memory, so every `burn` path runs in process against the same
//! commands and sense data a real recorder uses.
//!
//! It is separate from the read-only [`crate::VirtualDrive`]: its media start
//! blank ([`BlankMedia`]) and hold what the host writes. It answers the
//! identification, configuration, disc/track information, TOC (formats 0, 1
//! and 5 CD-TEXT), capacity, read (READ (10)/(12), READ CD) and mode page
//! queries a burner needs, and the write commands of the burn allow-list:
//! WRITE (10)/(12), SEND CUE SHEET, SEND OPC INFORMATION, RESERVE TRACK,
//! CLOSE TRACK/SESSION, BLANK, FORMAT UNIT, SYNCHRONIZE CACHE, MODE SELECT
//! (10) of the Write Parameters Page, SET CD SPEED / SET STREAMING (write
//! speed), READ BUFFER CAPACITY, READ FORMAT CAPACITIES and GET PERFORMANCE
//! (write speeds). Immediate (Immed) operations report NOT READY with
//! progress for a configurable number of polls. Faults can be injected (a
//! write error at an LBA, a buffer under-run, the tray opening mid-burn, an
//! OPC failure) to test that the host reports what happened honestly.
//!
//! Identity: vendor `DSTEST`, product `VIRTUAL RECORDER` (the vendor string
//! test devices use, so a udev rule keeps them from being automounted when
//! they are attached to the kernel); it does not pretend to be a real drive.
//!
//! Provenance: MMC-3 (T10/1363-D revision 10g) and MMC-6 (T10/1836-D
//! revision 2g) command descriptions as cited in [`disc`] and below; SPC-4
//! for INQUIRY, sense data (sense-key-specific progress indication) and MODE
//! SENSE/SELECT headers. No emulator, driver, burner or firmware source was
//! consulted. Original code.

pub mod disc;
pub mod save;

use crate::medium::{RawSector, SectorKind};
use crate::readcd::Selection;
use crate::sense::{Completion, Sense, Status, NOT_READY};

use disc::{data_block_size, LOSS_OF_STREAMING, OPC_ERROR, WRITE_ERROR};
pub use disc::{BlankMedia, CueEntry, Disc, Session, Track, WriteSetup};

/// INQUIRY vendor identification of the recorder.
pub const VENDOR: &[u8; 8] = b"DSTEST  ";
/// INQUIRY product identification.
pub const PRODUCT: &[u8; 16] = b"VIRTUAL RECORDER";
/// INQUIRY revision.
pub const REVISION: &[u8; 4] = b"VR01";

/// Faults to inject (all off by default).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Faults {
    /// A WRITE covering this LBA fails with MEDIUM ERROR, WRITE ERROR; the
    /// blocks before it are recorded.
    pub fail_write_at: Option<i64>,
    /// The host's data stream runs dry at this LBA: without BUFE the write
    /// fails with LOSS OF STREAMING; with BUFE the drive links losslessly and
    /// counts it.
    pub underrun_at: Option<i64>,
    /// The tray opens (the medium is taken out) after this many WRITE
    /// commands.
    pub eject_after_writes: Option<u64>,
    /// SEND OPC INFORMATION fails (POWER CALIBRATION AREA ERROR).
    pub opc_fails: bool,
    /// After a simulation, READ DISC INFORMATION keeps reporting the
    /// simulated layout (appendable, one closed session and an open one)
    /// until the tray is reloaded, as a real BW-16D1HT did (2026-12-22).
    /// MMC-3 6.3.5 says the information is cleared; some drives do not.
    pub sticky_simulation: bool,
}

/// How the recorder is set up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecorderConfig {
    pub serial: String,
    /// Polls of TEST UNIT READY / REQUEST SENSE an immediate operation stays
    /// busy for.
    pub busy_polls: u32,
    pub faults: Faults,
}

impl Default for RecorderConfig {
    fn default() -> RecorderConfig {
        RecorderConfig {
            serial: "VR0000000001".into(),
            busy_polls: 3,
            faults: Faults::default(),
        }
    }
}

/// Write speeds (kB/s) the recorder offers for a medium: CD 4x-48x, DVD
/// 2.4x-16x, BD 2x-6x.
pub fn write_speeds(m: BlankMedia) -> &'static [u32] {
    if m.is_cd() {
        &[706, 1_411, 2_822, 5_645, 8_467]
    } else if m.is_bd() {
        &[9_000, 18_000, 27_000]
    } else {
        &[3_324, 5_540, 11_080, 22_160]
    }
}

/// The Write Parameters Page at power-on (MMC-3 Table 347): TAO, Mode 1,
/// track mode 4, next session allowed off, audio pause 150, packet size 16.
fn default_page_05() -> Vec<u8> {
    let mut p = vec![0u8; 56];
    p[0] = 0x05;
    p[1] = 0x36;
    p[2] = 0x01;
    p[3] = 0x04;
    p[4] = 0x08;
    p[5] = 0x07;
    p[13] = 16;
    p[15] = 150;
    p
}

/// Bytes of page 05h a MODE SELECT may change (changeable mask FFh): all
/// but the page code and length and the reserved bytes 6 and 9. The Link
/// Size (byte 5) and Host Application Code (byte 7) are changeable as on
/// common recorders; libburn and growisofs send them as 0.
fn page_05_changeable(i: usize) -> bool {
    matches!(i, 2..=5 | 7 | 8 | 10..=51)
}

#[derive(Debug, Clone, Copy)]
struct Busy {
    sense: Sense,
    left: u32,
    total: u32,
}

/// Counters a test can check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub write_commands: u64,
    pub blocks_written: u64,
    pub underruns_recovered: u64,
    pub opc: u64,
    pub sync_cache: u64,
    /// Commands that changed the medium and completed (writes, cue sheets,
    /// reservations, closes, blank, format): a save is due
    /// when this moved since the last one.
    pub changes: u64,
    /// Opcodes in order.
    pub opcodes: Vec<u8>,
}

/// The recorder.
#[derive(Debug)]
pub struct VirtualRecorder {
    cfg: RecorderConfig,
    disc: Option<Disc>,
    tray_open: bool,
    locked: bool,
    unit_attention: Option<Sense>,
    busy: Option<Busy>,
    page05: Vec<u8>,
    write_kbps: Option<u32>,
    stats: Stats,
    /// The disc's simulated block count when the tray last closed
    /// ([`Faults::sticky_simulation`]).
    sim_seen: u64,
}

fn u16_at(c: &[u8], i: usize) -> usize {
    usize::from(u16::from_be_bytes([c[i], c[i + 1]]))
}

fn u32_at(c: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([c[i], c[i + 1], c[i + 2], c[i + 3]])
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

fn lba_to_msf_bytes(lba: i64) -> [u8; 4] {
    let a = if lba < 0 { lba + 450_150 } else { lba + 150 };
    let a = a.clamp(0, 99 * 4500 + 59 * 75 + 74);
    [0, (a / 4500) as u8, ((a / 75) % 60) as u8, (a % 75) as u8]
}

impl VirtualRecorder {
    /// A recorder with `media` loaded (blank), or empty.
    pub fn new(cfg: RecorderConfig, media: Option<Disc>) -> VirtualRecorder {
        VirtualRecorder {
            cfg,
            disc: media,
            tray_open: false,
            locked: false,
            unit_attention: None,
            busy: None,
            page05: default_page_05(),
            write_kbps: None,
            stats: Stats::default(),
            sim_seen: 0,
        }
    }

    /// A recorder with a blank `media` loaded.
    pub fn with_blank(media: BlankMedia) -> VirtualRecorder {
        VirtualRecorder::new(RecorderConfig::default(), Some(Disc::blank(media, None)))
    }

    pub fn config_mut(&mut self) -> &mut RecorderConfig {
        &mut self.cfg
    }

    /// The disc in the drive (also when the tray is open).
    pub fn disc(&self) -> Option<&Disc> {
        self.disc.as_ref()
    }

    pub fn disc_mut(&mut self) -> Option<&mut Disc> {
        self.disc.as_mut()
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// The current Write Parameters Page.
    pub fn page_05(&self) -> &[u8] {
        &self.page05
    }

    /// The selected write speed, kB/s.
    pub fn write_speed(&self) -> Option<u32> {
        self.write_kbps
    }

    pub fn is_tray_open(&self) -> bool {
        self.tray_open
    }

    /// The operator inserts `disc` and closes the tray (unit attention).
    pub fn insert(&mut self, disc: Disc) -> Option<Disc> {
        let old = self.disc.replace(disc);
        self.tray_open = false;
        self.sim_seen = self.disc.as_ref().map_or(0, |d| d.simulated_blocks);
        self.unit_attention = Some(Sense::MEDIUM_CHANGED);
        old
    }

    /// Whether PREVENT ALLOW MEDIUM REMOVAL has locked the tray.
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// The eject button: opens the tray (the disc stays on it) unless the
    /// host prevents removal. Returns whether it opened.
    pub fn request_eject(&mut self) -> bool {
        if self.locked {
            return false;
        }
        self.tray_open = true;
        true
    }

    /// The tray is pushed in; a disc on it becomes ready (unit attention).
    pub fn close_tray(&mut self) {
        if self.tray_open {
            self.tray_open = false;
            if self.disc.is_some() {
                self.unit_attention = Some(Sense::MEDIUM_CHANGED);
            }
            self.sim_seen = self.disc.as_ref().map_or(0, |d| d.simulated_blocks);
        }
    }

    /// The tray opens and the disc is taken out.
    pub fn take(&mut self) -> Option<Disc> {
        self.tray_open = true;
        self.disc.take()
    }

    fn ready(&self) -> Result<&Disc, Sense> {
        if self.tray_open {
            return Err(Sense::NO_MEDIUM_TRAY_OPEN);
        }
        self.disc.as_ref().ok_or(Sense::NO_MEDIUM_TRAY_CLOSED)
    }

    fn ready_mut(&mut self) -> Result<&mut Disc, Sense> {
        if self.tray_open {
            return Err(Sense::NO_MEDIUM_TRAY_OPEN);
        }
        self.disc.as_mut().ok_or(Sense::NO_MEDIUM_TRAY_CLOSED)
    }

    fn setup(&self) -> WriteSetup {
        let p = &self.page05;
        WriteSetup {
            write_type: p[2] & 0x0f,
            test: p[2] & 0x10 != 0,
            bufe: p[2] & 0x40 != 0,
            block: data_block_size(p[4] & 0x0f).unwrap_or(0),
            audio: p[3] & 0x04 == 0,
            control: p[3] & 0x0f,
        }
    }

    fn multi_session(&self) -> u8 {
        self.page05[3] >> 6
    }

    fn start_busy(&mut self, sense: Sense) {
        if self.cfg.busy_polls > 0 {
            self.busy = Some(Busy {
                sense,
                left: self.cfg.busy_polls,
                total: self.cfg.busy_polls,
            });
        }
    }

    /// Executes a data-in (or no-data) command.
    pub fn command(&mut self, cdb: &[u8], buf: &mut [u8]) -> Completion {
        self.command_out_in(cdb, &[], buf)
    }

    /// Executes a command that sends `data` to the drive.
    pub fn command_out(&mut self, cdb: &[u8], data: &[u8]) -> Completion {
        self.command_out_in(cdb, data, &mut [])
    }

    fn command_out_in(&mut self, cdb: &[u8], data: &[u8], buf: &mut [u8]) -> Completion {
        let c = self.dispatch(cdb, data, buf);
        if c.status == Status::Good
            && matches!(
                cdb.first(),
                Some(0x04 | 0x2a | 0x53 | 0x5b | 0x5d | 0xa1 | 0xaa)
            )
        {
            self.stats.changes += 1;
        }
        c
    }

    fn dispatch(&mut self, cdb: &[u8], data: &[u8], buf: &mut [u8]) -> Completion {
        if cdb.is_empty() {
            return Completion::check(Sense::INVALID_OPCODE, 0);
        }
        let op = cdb[0];
        self.stats.opcodes.push(op);
        let want = match op >> 5 {
            0 => 6,
            1 | 2 => 10,
            5 => 12,
            _ => 0,
        };
        // ATAPI carries every command in a 12-byte packet, so hosts (libcdio,
        // for one) send 10-byte commands padded to 12: the padding must be
        // zero and is ignored.
        if want == 0 || cdb.len() < want || cdb.len() > 16 {
            return Completion::check(Sense::INVALID_OPCODE, 0);
        }
        if cdb[want..].iter().any(|&b| b != 0) {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        let cdb = &cdb[..want];
        if cdb[want - 1] != 0 {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        // INQUIRY, REQUEST SENSE, GET CONFIGURATION and GESN neither report
        // nor clear a unit attention.
        if !matches!(op, 0x03 | 0x12 | 0x46 | 0x4a) {
            if let Some(ua) = self.unit_attention.take() {
                return Completion::check(ua, 0);
            }
        }
        // While an immediate operation runs, only these complete.
        if let Some(b) = self.busy {
            if !matches!(op, 0x03 | 0x12 | 0x46 | 0x4a | 0x5c) {
                if op == 0x00 {
                    self.tick();
                }
                return Completion::check(b.sense, 0);
            }
        }
        match op {
            0x00 => match self.ready() {
                Ok(_) => Completion::good(0),
                Err(s) => Completion::check(s, 0),
            },
            0x03 => self.request_sense(cdb, buf),
            0x12 => respond(self.inquiry(cdb), usize::from(cdb[4]), buf),
            0x1b => self.start_stop(cdb),
            0x1e => {
                self.locked = cdb[4] & 0x01 != 0;
                Completion::good(0)
            }
            0x23 => respond(self.format_capacities(), u16_at(cdb, 7), buf),
            0x25 => respond(
                self.ready().map(|d| {
                    let mut r = (d.last_recorded() as u32).to_be_bytes().to_vec();
                    r.extend_from_slice(&2048u32.to_be_bytes());
                    r
                }),
                8,
                buf,
            ),
            0x28 => self.read_blocks(i64::from(u32_at(cdb, 2) as i32), u16_at(cdb, 7), buf),
            0xa8 => self.read_blocks(
                i64::from(u32_at(cdb, 2) as i32),
                u32_at(cdb, 6) as usize,
                buf,
            ),
            0x2a => self.write(i64::from(u32_at(cdb, 2) as i32), u16_at(cdb, 7), data),
            0xaa => self.write(
                i64::from(u32_at(cdb, 2) as i32),
                u32_at(cdb, 6) as usize,
                data,
            ),
            0x35 => self.sync_cache(cdb),
            0x42 => respond(self.read_subchannel(cdb), u16_at(cdb, 7), buf),
            0x43 => respond(self.read_toc(cdb), u16_at(cdb, 7), buf),
            0x46 => respond(self.configuration(cdb), u16_at(cdb, 7), buf),
            0x4a => respond(Ok(vec![0, 2, 0x04, 0x10]), u16_at(cdb, 7), buf),
            0x51 => respond(self.disc_information(cdb), u16_at(cdb, 7), buf),
            0x52 => respond(self.track_information(cdb), u16_at(cdb, 7), buf),
            0x53 => self.reserve(cdb),
            0x54 => self.send_opc(cdb),
            0x55 => self.mode_select(cdb, data),
            0x5a => respond(self.mode_sense(cdb), u16_at(cdb, 7), buf),
            0x5b => self.close(cdb),
            0x5c => {
                let mut r = vec![0, 10, 0, 0];
                r.extend_from_slice(&(4u32 << 20).to_be_bytes());
                r.extend_from_slice(&(4u32 << 20).to_be_bytes());
                respond(Ok(r), u16_at(cdb, 7), buf)
            }
            0x5d => self.send_cue_sheet(data),
            0x04 => self.format_unit(cdb, data),
            0xa1 => self.blank(cdb),
            0xac => self.performance(cdb, buf),
            0xb6 => self.set_streaming(data),
            0xbb => self.set_cd_speed(cdb),
            0xbe => self.read_cd(cdb, buf),
            _ => Completion::check(Sense::INVALID_OPCODE, 0),
        }
    }

    fn tick(&mut self) {
        if let Some(b) = &mut self.busy {
            b.left = b.left.saturating_sub(1);
            if b.left == 0 {
                self.busy = None;
            }
        }
    }

    fn request_sense(&mut self, cdb: &[u8], buf: &mut [u8]) -> Completion {
        let mut s = vec![0u8; 18];
        s[0] = 0x70;
        s[7] = 10;
        if let Some(b) = self.busy {
            s[2] = b.sense.key;
            s[12] = b.sense.asc;
            s[13] = b.sense.ascq;
            // Sense-key-specific progress indication (SPC-4 4.5.2.4.3).
            let done = (b.total - b.left) * 65_536 / b.total.max(1);
            let p = (done.min(65_535) as u16).to_be_bytes();
            s[15] = 0x80;
            s[16] = p[0];
            s[17] = p[1];
            self.tick();
        } else if let Some(ua) = self.unit_attention.take() {
            s[2] = ua.key;
            s[12] = ua.asc;
            s[13] = ua.ascq;
        }
        respond(Ok(s), usize::from(cdb[4]), buf)
    }

    fn inquiry(&self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        if cdb[1] & 0x01 != 0 {
            let serial = self.cfg.serial.as_bytes();
            return match cdb[2] {
                0x00 => Ok(vec![0x05, 0x00, 0, 2, 0x00, 0x80]),
                0x80 => {
                    let mut v = vec![0x05, 0x80, 0, serial.len() as u8];
                    v.extend_from_slice(serial);
                    Ok(v)
                }
                _ => Err(Sense::INVALID_FIELD),
            };
        }
        let mut d = vec![0u8; 96];
        d[0] = 0x05;
        d[1] = 0x80;
        d[2] = 0x05;
        d[3] = 0x02;
        d[4] = 91;
        d[8..16].copy_from_slice(VENDOR);
        d[16..32].copy_from_slice(PRODUCT);
        d[32..36].copy_from_slice(REVISION);
        Ok(d)
    }

    fn start_stop(&mut self, cdb: &[u8]) -> Completion {
        let (loej, start) = (cdb[4] & 0x02 != 0, cdb[4] & 0x01 != 0);
        if loej && !start {
            if self.locked {
                return Completion::check(Sense::REMOVAL_PREVENTED, 0);
            }
            self.tray_open = true;
        } else if loej && start && self.tray_open {
            self.tray_open = false;
            if self.disc.is_some() {
                self.unit_attention = Some(Sense::MEDIUM_CHANGED);
            }
            self.sim_seen = self.disc.as_ref().map_or(0, |d| d.simulated_blocks);
        }
        Completion::good(0)
    }

    fn format_capacities(&self) -> Result<Vec<u8>, Sense> {
        let mut d = vec![0u8; 4];
        let Ok(disc) = self.ready() else {
            d[3] = 8;
            d.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x03, 0, 0x08, 0]);
            return Ok(d);
        };
        let m = disc.media;
        let (cur_type, cur_blocks) = if m.random_writable() && disc.formatted {
            (0x02u8, disc.capacity)
        } else {
            (0x01u8, m.capacity())
        };
        d.extend_from_slice(&(cur_blocks as u32).to_be_bytes());
        d.extend_from_slice(&[cur_type, 0x00, 0x08, 0x00]);
        let types: &[u8] = match m {
            BlankMedia::DvdPlusRw => &[0x26],
            BlankMedia::BdRe => &[0x30, 0x31],
            BlankMedia::DvdRam => &[0x00],
            _ => &[],
        };
        for &t in types {
            d.extend_from_slice(&(m.capacity() as u32).to_be_bytes());
            d.extend_from_slice(&[t << 2, 0, 0, 0]);
        }
        d[3] = (d.len() - 4) as u8;
        Ok(d)
    }

    fn read_blocks(&mut self, lba: i64, count: usize, buf: &mut [u8]) -> Completion {
        let disc = match self.ready() {
            Ok(d) => d,
            Err(s) => return Completion::check(s, 0),
        };
        let mut n = 0;
        for i in 0..count {
            if buf.len() < n + 2048 {
                break;
            }
            match disc.read_user(lba + i as i64) {
                Ok(b) => {
                    buf[n..n + 2048].copy_from_slice(&b);
                    n += 2048;
                }
                Err(s) => return Completion::check(s, n),
            }
        }
        Completion::good(n)
    }

    fn read_cd(&mut self, cdb: &[u8], buf: &mut [u8]) -> Completion {
        let disc = match self.ready() {
            Ok(d) => d,
            Err(s) => return Completion::check(s, 0),
        };
        if !disc.media.is_cd() {
            return Completion::check(Sense::ILLEGAL_MODE, 0);
        }
        let sel = match Selection::from_cdb(cdb) {
            Ok(s) => s,
            Err(s) => return Completion::check(s, 0),
        };
        let lba = i64::from(u32_at(cdb, 2) as i32);
        let count = (usize::from(cdb[6]) << 16) | (usize::from(cdb[7]) << 8) | usize::from(cdb[8]);
        let mut out = Vec::new();
        for i in 0..count {
            if out.len() >= buf.len() {
                break;
            }
            let at = lba + i as i64;
            let Some(t) = disc.track_at(at).cloned() else {
                return respond_partial(Sense::LBA_OUT_OF_RANGE.at(at), &out, buf);
            };
            let raw: Box<[u8; 2352]> = match disc.sectors.get(&at) {
                Some(b) if b.len() >= 2352 => {
                    let mut r = Box::new([0u8; 2352]);
                    r.copy_from_slice(&b[..2352]);
                    r
                }
                Some(b) if b.len() == 2048 => match synth_mode1(at, b) {
                    Some(r) => r,
                    None => return respond_partial(Sense::LBA_OUT_OF_RANGE.at(at), &out, buf),
                },
                // Unwritten blocks of an open track are not readable.
                None if !t.closed && at >= t.nwa => {
                    return respond_partial(Sense::LBA_OUT_OF_RANGE.at(at), &out, buf)
                }
                None if t.audio => Box::new([0u8; 2352]),
                None => match synth_mode1(at, &[0u8; 2048]) {
                    Some(r) => r,
                    None => return respond_partial(Sense::LBA_OUT_OF_RANGE.at(at), &out, buf),
                },
                Some(_) => return respond_partial(Sense::ILLEGAL_MODE.at(at), &out, buf),
            };
            let kind = if t.audio {
                SectorKind::CdDa
            } else {
                SectorKind::Mode1
            };
            if !sel.accepts(kind) {
                return respond_partial(Sense::ILLEGAL_MODE.at(at), &out, buf);
            }
            let s = RawSector {
                data: raw,
                kind,
                sub: [0u8; 96],
                c2: None,
            };
            if let Err(e) = sel.append(&s, &mut out) {
                return respond_partial(e, &out, buf);
            }
        }
        let n = out.len().min(buf.len());
        buf[..n].copy_from_slice(&out[..n]);
        Completion::good(n)
    }

    fn write(&mut self, lba: i64, blocks: usize, data: &[u8]) -> Completion {
        self.stats.write_commands += 1;
        let setup = self.setup();
        let faults = self.cfg.faults.clone();
        if let Some(n) = faults.eject_after_writes {
            if self.stats.write_commands > n {
                self.tray_open = true;
                return Completion::check(Sense::NO_MEDIUM_TRAY_OPEN, 0);
            }
        }
        if let Err(s) = self.ready() {
            return Completion::check(s, 0);
        }
        let per = data.len().checked_div(blocks).unwrap_or(0);
        let end = lba + blocks as i64;
        // Faults strike at an LBA inside this write: the blocks before it are
        // recorded first.
        let mut fault = None;
        if let Some(f) = faults.fail_write_at.filter(|f| (lba..end).contains(f)) {
            fault = Some((f, WRITE_ERROR.at(f)));
        }
        if let Some(u) = faults.underrun_at.filter(|u| (lba..end).contains(u)) {
            if setup.bufe {
                self.stats.underruns_recovered += 1;
            } else if fault.is_none_or(|(f, _)| u < f) {
                fault = Some((u, LOSS_OF_STREAMING.at(u)));
            }
        }
        let disc = match self.disc.as_mut() {
            Some(d) => d,
            None => return Completion::check(Sense::NO_MEDIUM_TRAY_CLOSED, 0),
        };
        let (n, result) = match fault {
            Some((at, s)) => {
                let k = (at - lba) as usize;
                let r = if k > 0 {
                    disc.write(lba, k, &data[..k * per], &setup)
                } else {
                    Ok(())
                };
                (k, r.and(Err(s)))
            }
            None => (blocks, disc.write(lba, blocks, data, &setup)),
        };
        match result {
            Ok(()) => {
                self.stats.blocks_written += n as u64;
                Completion::good(0)
            }
            Err(s) => {
                self.stats.blocks_written += n as u64;
                Completion::check(s, 0)
            }
        }
    }

    fn sync_cache(&mut self, cdb: &[u8]) -> Completion {
        self.stats.sync_cache += 1;
        let multi = self.multi_session();
        let test = self.setup().test;
        let write_type = self.setup().write_type;
        match self.ready_mut() {
            Ok(d) => {
                if test && d.media.test_write() {
                    // A simulated session at once ends here; a simulated
                    // track at once goes on at its simulated address.
                    if d.sao.take().is_some() {
                        d.test_nwa = None;
                    }
                } else {
                    d.synchronize(multi);
                    // A forced under-run in track at once pads the track and
                    // updates the PMA (MMC-3 5.39, under-run item 2): the
                    // track is complete, so cdrecord's write, SYNCHRONIZE
                    // CACHE, CLOSE SESSION works without a CLOSE TRACK.
                    if write_type == 1 && d.media.is_cd() {
                        let open = d
                            .tracks
                            .iter()
                            .find(|t| !t.closed && t.reserved_end.is_none() && t.nwa > t.start)
                            .map(|t| t.number);
                        if let Some(n) = open {
                            let _ = d.close(1, n, multi, false);
                        }
                    }
                }
            }
            Err(s) => return Completion::check(s, 0),
        }
        if cdb[1] & 0x02 != 0 {
            self.start_busy(Sense::new(NOT_READY, 0x04, 0x08));
        }
        Completion::good(0)
    }

    fn reserve(&mut self, cdb: &[u8]) -> Completion {
        let wt = self.setup().write_type;
        let blocks = u64::from(u32_at(cdb, 5));
        match self.ready_mut().and_then(|d| d.reserve(blocks, wt)) {
            Ok(()) => Completion::good(0),
            Err(s) => Completion::check(s, 0),
        }
    }

    fn send_opc(&mut self, cdb: &[u8]) -> Completion {
        if let Err(s) = self.ready() {
            return Completion::check(s, 0);
        }
        if cdb[1] & 0x01 == 0 {
            return Completion::good(0);
        }
        if self.cfg.faults.opc_fails {
            return Completion::check(OPC_ERROR, 0);
        }
        self.stats.opc += 1;
        Completion::good(0)
    }

    fn send_cue_sheet(&mut self, data: &[u8]) -> Completion {
        let setup = self.setup();
        if setup.write_type != 2 {
            return Completion::check(disc::SEQUENCE_ERROR, 0);
        }
        let test = setup.test;
        match self.ready_mut() {
            Ok(d) => {
                if test && d.media.test_write() {
                    // A simulation: check the sheet on a copy, keep nothing.
                    let mut copy = d.clone();
                    return match copy.send_cue_sheet(data) {
                        Ok(()) => {
                            d.sao = copy.sao;
                            Completion::good(0)
                        }
                        Err(s) => Completion::check(s, 0),
                    };
                }
                match d.send_cue_sheet(data) {
                    Ok(()) => Completion::good(0),
                    Err(s) => Completion::check(s, 0),
                }
            }
            Err(s) => Completion::check(s, 0),
        }
    }

    fn close(&mut self, cdb: &[u8]) -> Completion {
        let multi = self.multi_session();
        let test = self.setup().test;
        let track = u16_at(cdb, 4) as u16;
        let r = self
            .ready_mut()
            .and_then(|d| d.close(cdb[2] & 0x07, track, multi, test));
        if let Err(s) = r {
            return Completion::check(s, 0);
        }
        if cdb[1] & 0x01 != 0 {
            self.start_busy(Sense::new(NOT_READY, 0x04, 0x07));
        }
        Completion::good(0)
    }

    fn blank(&mut self, cdb: &[u8]) -> Completion {
        // Reserved bits and bytes must be zero (MMC-3 5.2, Table 50). Besides
        // being correct, this refuses ATA PASS-THROUGH (12), which shares the
        // opcode A1h and which udev's ATA probing sends to new drives.
        if cdb[1] & 0xe8 != 0 || cdb[6..11].iter().any(|&b| b != 0) {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        let r = self.ready_mut().and_then(|d| d.blank_disc(cdb[1] & 0x07));
        if let Err(s) = r {
            return Completion::check(s, 0);
        }
        if cdb[1] & 0x10 != 0 {
            self.start_busy(Sense::new(NOT_READY, 0x04, 0x07));
        }
        Completion::good(0)
    }

    fn format_unit(&mut self, cdb: &[u8], data: &[u8]) -> Completion {
        if cdb[1] & 0x17 != 0x11 || data.len() < 12 || u16_at(data, 2) != 8 {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        let ty = data[8] >> 2;
        let blocks = u64::from(u32_at(data, 4));
        let immed = data[1] & 0x02 != 0;
        if let Err(s) = self.ready_mut().and_then(|d| d.format(ty, blocks)) {
            return Completion::check(s, 0);
        }
        if immed {
            self.start_busy(Sense::new(NOT_READY, 0x04, 0x04));
        }
        Completion::good(0)
    }

    fn mode_select(&mut self, cdb: &[u8], data: &[u8]) -> Completion {
        if cdb[1] & 0x11 != 0x10 {
            return Completion::check(Sense::INVALID_FIELD, 0);
        }
        if data.len() != u16_at(cdb, 7) || data.len() < 8 {
            return Completion::check(Sense::PARAMETER_LIST_LENGTH, 0);
        }
        // The mode parameter header's block descriptor (SPC-4 7.5.5): only
        // the 2048-byte logical block is accepted (cdrecord sets it after a
        // burn); a parameter list may hold the descriptor alone.
        let bdl = u16_at(data, 6);
        if !(bdl == 0 || bdl == 8) || data.len() < 8 + bdl {
            return Completion::check(Sense::INVALID_FIELD_IN_PARAMETER_LIST, 0);
        }
        if bdl == 8 && !matches!(u32_at(data, 12) & 0x00ff_ffff, 0 | 2048) {
            return Completion::check(Sense::INVALID_FIELD_IN_PARAMETER_LIST, 0);
        }
        let page = &data[8 + bdl..];
        if page.is_empty() {
            return Completion::good(0);
        }
        if page[0] & 0x3f != 0x05 || page.len() != self.page05.len() || page[1] != 0x36 {
            return Completion::check(Sense::INVALID_FIELD_IN_PARAMETER_LIST, 0);
        }
        for (i, (&a, &b)) in page.iter().zip(&self.page05).enumerate().skip(2) {
            if a != b && !page_05_changeable(i) {
                return Completion::check(Sense::INVALID_FIELD_IN_PARAMETER_LIST, 0);
            }
        }
        if data_block_size(page[4] & 0x0f).is_none() || page[2] & 0x0f > 3 {
            return Completion::check(Sense::INVALID_FIELD_IN_PARAMETER_LIST, 0);
        }
        let mut p = page.to_vec();
        p[0] &= 0x3f;
        self.page05 = p;
        Completion::good(0)
    }

    fn mode_sense(&self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        let pc = cdb[2] >> 6;
        let code = cdb[2] & 0x3f;
        if pc == 3 {
            return Err(Sense::SAVING_NOT_SUPPORTED);
        }
        let mut pages = Vec::new();
        if matches!(code, 0x05 | 0x3f) {
            pages.extend(match pc {
                1 => {
                    let mut m = vec![0u8; 56];
                    m[0] = 0x05;
                    m[1] = 0x36;
                    for (i, b) in m.iter_mut().enumerate() {
                        if page_05_changeable(i) {
                            *b = 0xff;
                        }
                    }
                    m
                }
                2 => default_page_05(),
                _ => self.page05.clone(),
            });
        }
        if matches!(code, 0x2a | 0x3f) {
            let mut p = vec![0u8; 32];
            p[0] = 0x2a;
            p[1] = 30;
            p[2] = 0x3b; // CD-R, CD-RW, method 2, DVD-ROM, DVD-R, DVD-RAM read
            p[3] = 0x37; // CD-R, CD-RW, test write, DVD-R, DVD-RAM write
            p[4] = 0x40; // multi-session
            p[5] = 0x01; // CD-DA commands
            p[6] = 0x29; // tray, eject, lock
            p[12..14].copy_from_slice(&4096u16.to_be_bytes());
            let w = self.write_kbps.unwrap_or(0).min(0xffff) as u16;
            p[28..30].copy_from_slice(&w.to_be_bytes());
            pages.extend(p);
        }
        if pages.is_empty() {
            return Err(Sense::INVALID_FIELD);
        }
        let mut d = vec![0u8; 8];
        d.extend(pages);
        let n = (d.len() - 2) as u16;
        d[0..2].copy_from_slice(&n.to_be_bytes());
        Ok(d)
    }

    fn performance(&mut self, cdb: &[u8], buf: &mut [u8]) -> Completion {
        let disc = match self.ready() {
            Ok(d) => d,
            Err(s) => return Completion::check(s, 0),
        };
        let max = u16_at(cdb, 8);
        let mut d = vec![0u8; 8];
        match cdb[10] {
            0x03 => {
                for &w in write_speeds(disc.media).iter().rev().take(max) {
                    let mut e = [0u8; 16];
                    e[4..8]
                        .copy_from_slice(&((disc.capacity as u32).saturating_sub(1)).to_be_bytes());
                    e[8..12].copy_from_slice(&w.to_be_bytes());
                    e[12..16].copy_from_slice(&w.to_be_bytes());
                    d.extend_from_slice(&e);
                }
            }
            0x00 => {
                let top = write_speeds(disc.media).last().copied().unwrap_or(0);
                let mut e = [0u8; 16];
                e[4..8].copy_from_slice(&top.to_be_bytes());
                e[8..12].copy_from_slice(&(disc.last_recorded() as u32).to_be_bytes());
                e[12..16].copy_from_slice(&top.to_be_bytes());
                d.extend_from_slice(&e);
            }
            _ => return Completion::check(Sense::INVALID_FIELD, 0),
        }
        let n = (d.len() - 4) as u32;
        d[0..4].copy_from_slice(&n.to_be_bytes());
        respond(Ok(d), buf.len(), buf)
    }

    fn select_write_speed(&mut self, kbps: u32) -> Result<(), Sense> {
        let m = self.ready()?.media;
        let s = write_speeds(m);
        self.write_kbps = Some(s.iter().copied().rfind(|&v| v <= kbps).unwrap_or(s[0]));
        Ok(())
    }

    fn set_cd_speed(&mut self, cdb: &[u8]) -> Completion {
        let w = u32::try_from(u16_at(cdb, 4)).unwrap_or(0);
        let w = if w == 0xffff { u32::MAX } else { w };
        match self.select_write_speed(w) {
            Ok(()) => Completion::good(0),
            Err(s) => Completion::check(s, 0),
        }
    }

    fn set_streaming(&mut self, data: &[u8]) -> Completion {
        if data.len() != 28 {
            return Completion::check(Sense::PARAMETER_LIST_LENGTH, 0);
        }
        if data[0] & 0x04 != 0 {
            self.write_kbps = None;
            return Completion::good(0);
        }
        let size = u64::from(u32_at(data, 20));
        let time = u64::from(u32_at(data, 24)).max(1);
        let kbps = u32::try_from(size * 1000 / time).unwrap_or(u32::MAX);
        match self.select_write_speed(kbps) {
            Ok(()) => Completion::good(0),
            Err(s) => Completion::check(s, 0),
        }
    }

    fn disc_information(&self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        if cdb[1] & 0x07 != 0 {
            return Err(Sense::INVALID_FIELD);
        }
        let d = self.ready()?;
        let mut r = vec![0u8; 34];
        r[1] = 32;
        r[2] = (u8::from(d.media.erasable()) << 4) | (d.last_session_state() << 2) | d.status();
        r[3] = 1;
        let sessions = d.sessions.len().max(1) as u16;
        let last_s = d.sessions.last().map_or(1, |s| s.number);
        let in_last: Vec<&Track> = d.tracks.iter().filter(|t| t.session == last_s).collect();
        let first = in_last.first().map_or(1, |t| t.number);
        let last = in_last.last().map_or(1, |t| t.number);
        r[4] = sessions as u8;
        r[5] = first as u8;
        r[6] = last as u8;
        r[7] = 0x20; // URU
        if d.media == BlankMedia::DvdPlusRw && d.formatted {
            r[7] |= 0x03;
        }
        r[8] = if d.media.is_cd() { 0x00 } else { 0xff };
        r[9] = (sessions >> 8) as u8;
        r[10] = (first >> 8) as u8;
        r[11] = (last >> 8) as u8;
        if d.media.is_cd() {
            if d.status() == 2 {
                r[16..24].fill(0xff);
            } else {
                let li = d
                    .sessions
                    .last()
                    .map_or(disc::CD_LEADIN_START, |s| s.leadin_start);
                r[16..20].copy_from_slice(&lba_to_msf_bytes(li));
                r[20..24].copy_from_slice(&lba_to_msf_bytes(d.capacity as i64));
            }
        }
        if self.cfg.faults.sticky_simulation
            && d.simulated_blocks > self.sim_seen
            && d.status() == 0
        {
            // Appendable, last session empty, two sessions (one closed by
            // the simulation, the open next one).
            r[2] = (r[2] & 0xf0) | 0x01;
            r[4] = 2;
            r[9] = 0;
        }
        Ok(r)
    }

    fn track_information(&self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        let d = self.ready()?;
        let value = u32_at(cdb, 2);
        let t: Track = if d.media.random_writable() {
            if value > 1 && value != 0xff && cdb[1] & 0x03 == 1 {
                return Err(Sense::INVALID_FIELD);
            }
            Track {
                number: 1,
                session: 1,
                start: 0,
                nwa: 0,
                reserved_end: Some(d.capacity as i64),
                closed: true,
                audio: false,
                block: 2048,
                control: 4,
            }
        } else {
            match cdb[1] & 0x03 {
                0 => d
                    .track_at(i64::from(value as i32))
                    .cloned()
                    .ok_or(Sense::LBA_OUT_OF_RANGE)?,
                1 if value == 0 && d.media.is_cd() => {
                    // Track 0: the lead-in of the open session.
                    let li = d
                        .sessions
                        .last()
                        .map_or(disc::CD_LEADIN_START, |s| s.leadin_start);
                    Track {
                        number: 0,
                        session: d.sessions.len() as u16,
                        start: li,
                        nwa: li,
                        reserved_end: Some(-disc::CD_PREGAP),
                        closed: false,
                        audio: false,
                        block: 0,
                        control: 4,
                    }
                }
                // FFh: the invisible or incomplete track (MMC-3 Table 247).
                1 if value == 0xff => d
                    .tracks
                    .iter()
                    .rev()
                    .find(|t| !t.closed)
                    .cloned()
                    .ok_or(Sense::INVALID_FIELD)?,
                1 => d
                    .tracks
                    .iter()
                    .find(|t| u32::from(t.number) == value)
                    .cloned()
                    .ok_or(Sense::INVALID_FIELD)?,
                2 => d
                    .tracks
                    .iter()
                    .find(|t| u32::from(t.session) == value)
                    .cloned()
                    .ok_or(Sense::INVALID_FIELD)?,
                _ => return Err(Sense::INVALID_FIELD),
            }
        };
        let mut r = vec![0u8; 48];
        r[1] = 46;
        r[2] = t.number as u8;
        r[3] = t.session as u8;
        r[5] = if t.audio { 0x00 } else { 0x04 } | if !t.closed && !t.audio { 0x01 } else { 0 };
        let invisible = t.is_invisible();
        let blank = invisible;
        let reserved = t.reserved_end.is_some() && !d.media.random_writable();
        r[6] = (u8::from(reserved) << 7)
            | (u8::from(blank) << 6)
            | if t.audio || blank { 0x0f } else { 0x01 };
        let writable = !t.closed && !d.finalized && !d.damaged && d.status() != 3;
        let capacity = d.capacity as i64;
        let size = if invisible {
            capacity - t.start
        } else {
            t.end() - t.start
        };
        r[7] = u8::from(writable) | if t.nwa > t.start { 0x02 } else { 0 };
        r[8..12].copy_from_slice(&(t.start as i32).to_be_bytes());
        if writable {
            r[12..16].copy_from_slice(&(t.nwa as i32).to_be_bytes());
            let free = t.reserved_end.unwrap_or(capacity) - t.nwa;
            r[16..20].copy_from_slice(&(free.max(0) as u32).to_be_bytes());
        }
        r[20..24].copy_from_slice(&16u32.to_be_bytes());
        r[24..28].copy_from_slice(&(size.max(0) as u32).to_be_bytes());
        if t.nwa > t.start {
            r[28..32].copy_from_slice(&((t.nwa - 1) as i32).to_be_bytes());
        }
        r[32] = (t.number >> 8) as u8;
        r[33] = (t.session >> 8) as u8;
        Ok(r)
    }

    /// READ SUB-CHANNEL (MMC-3 5.22): the catalog number (format 02h) and
    /// a track's ISRC (03h) the cue sheet recorded, and a current position
    /// (01h) at the start of the disc (nothing is playing).
    fn read_subchannel(&self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        let d = self.ready()?;
        if !d.media.is_cd() || cdb[1] & 0xfd != 0 {
            return Err(Sense::INVALID_FIELD);
        }
        // Header: audio status 15h, no current audio status to return.
        let mut r = vec![0, 0x15, 0, 0];
        if cdb[2] & 0x40 == 0 {
            return Ok(r);
        }
        match cdb[3] {
            0x01 => {
                let t = d.tracks.first().ok_or(Sense::INVALID_FIELD)?;
                let ctl = if t.audio { 0 } else { 4 } | (t.control & 0x0b);
                r.extend_from_slice(&[0x01, 0x10 | ctl, t.number as u8, 1]);
                let a = if cdb[1] & 0x02 != 0 {
                    lba_to_msf_bytes(t.start)
                } else {
                    (t.start as i32).to_be_bytes()
                };
                r.extend_from_slice(&a);
                r.extend_from_slice(&[0, 0, 0, 0]);
            }
            0x02 => {
                r.extend_from_slice(&[0x02, 0, 0, 0]);
                let mut m = [0u8; 16];
                if let Some(c) = save::catalog(d) {
                    m[0] = 0x80;
                    m[1..14].copy_from_slice(c.as_bytes());
                }
                r.extend_from_slice(&m);
            }
            0x03 => {
                let t = d
                    .tracks
                    .iter()
                    .find(|t| t.number == u16::from(cdb[6]) && t.end() > t.start)
                    .ok_or(Sense::INVALID_FIELD)?;
                let ctl = if t.audio { 0 } else { 4 } | (t.control & 0x0b);
                r.extend_from_slice(&[0x03, 0x30 | ctl, cdb[6], 0]);
                let mut m = [0u8; 16];
                if let Some((_, code)) = save::isrc(d).into_iter().find(|(n, _)| *n == cdb[6]) {
                    m[0] = 0x80;
                    m[1..13].copy_from_slice(code.as_bytes());
                }
                r.extend_from_slice(&m);
            }
            _ => return Err(Sense::INVALID_FIELD),
        }
        let n = (r.len() - 4) as u16;
        r[2..4].copy_from_slice(&n.to_be_bytes());
        Ok(r)
    }

    fn read_toc(&self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        let d = self.ready()?;
        let msf = cdb[1] & 0x02 != 0;
        let addr = |lba: i64| -> [u8; 4] {
            if msf {
                lba_to_msf_bytes(lba)
            } else {
                (lba as i32).to_be_bytes()
            }
        };
        let closed: Vec<&Track> = if d.media.random_writable() {
            Vec::new()
        } else {
            d.tracks.iter().filter(|t| t.closed).collect()
        };
        match cdb[2] & 0x0f {
            0 => {
                let mut r = vec![0u8; 4];
                let (first, last, leadout) = if d.media.random_writable() {
                    (1, 1, d.capacity as i64)
                } else {
                    if closed.is_empty() {
                        return Err(Sense::INVALID_FIELD);
                    }
                    (
                        closed[0].number,
                        closed[closed.len() - 1].number,
                        closed[closed.len() - 1].end(),
                    )
                };
                r[2] = first as u8;
                r[3] = last as u8;
                // The Track/Session Number field: descriptors from that track
                // on; AAh asks for the lead-out alone (MMC-6 6.26.2.5).
                let from = u16::from(cdb[6]);
                if from != 0xaa && from > last {
                    return Err(Sense::INVALID_FIELD);
                }
                if d.media.random_writable() {
                    if from <= 1 {
                        r.extend_from_slice(&[0, 0x14, 1, 0]);
                        r.extend_from_slice(&addr(0));
                    }
                } else {
                    for t in closed.iter().filter(|t| from != 0xaa && t.number >= from) {
                        let ctl = if t.audio { 0x00 } else { 0x04 } | (t.control & 0x0b);
                        r.extend_from_slice(&[0, 0x10 | ctl, t.number as u8, 0]);
                        r.extend_from_slice(&addr(t.start));
                    }
                }
                r.extend_from_slice(&[0, 0x14, 0xaa, 0]);
                r.extend_from_slice(&addr(leadout));
                let n = (r.len() - 2) as u16;
                r[0..2].copy_from_slice(&n.to_be_bytes());
                Ok(r)
            }
            1 => {
                let closed_sessions: Vec<&Session> =
                    d.sessions.iter().filter(|s| s.closed).collect();
                let last = closed_sessions.last().ok_or(Sense::INVALID_FIELD)?;
                let t = closed
                    .iter()
                    .find(|t| t.session == last.number)
                    .ok_or(Sense::INVALID_FIELD)?;
                let mut r = vec![0, 10, 1, last.number as u8, 0, 0x14, t.number as u8, 0];
                r.extend_from_slice(&addr(t.start));
                Ok(r)
            }
            // ATIP (MMC-3 Table 239): CD-R/RW only; lead-in start and the
            // last possible lead-out start in MSF.
            4 if d.media.is_cd() => {
                let mut r = vec![0, 26, 0, 0];
                let mut desc = [0u8; 24];
                desc[0] = 0x80 | (4 << 4);
                desc[1] = 0x40;
                desc[2] = if d.media.erasable() { 0x40 } else { 0 };
                desc[4..7].copy_from_slice(&lba_to_msf_bytes(disc::CD_LEADIN_START)[1..]);
                desc[8..11].copy_from_slice(&lba_to_msf_bytes(d.capacity as i64)[1..]);
                r.extend_from_slice(&desc);
                Ok(r)
            }
            5 => {
                let packs = d.cd_text_packs();
                if packs.is_empty() {
                    return Err(Sense::INVALID_FIELD);
                }
                let mut r = vec![0u8; 4];
                for p in packs {
                    r.extend_from_slice(&p);
                }
                let n = (r.len() - 2) as u16;
                r[0..2].copy_from_slice(&n.to_be_bytes());
                Ok(r)
            }
            _ => Err(Sense::INVALID_FIELD),
        }
    }

    fn configuration(&self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        let rt = cdb[1] & 0x03;
        let start = u16_at(cdb, 2) as u16;
        let disc = if self.tray_open {
            None
        } else {
            self.disc.as_ref()
        };
        let cur = disc.map(|d| d.media);
        let feats = features(cur, disc, &self.cfg.serial);
        let mut d = vec![0u8; 8];
        let profile = cur.map_or(0, BlankMedia::profile);
        d[6..8].copy_from_slice(&profile.to_be_bytes());
        for (code, current, body) in feats {
            let keep = match rt {
                0 => code >= start,
                1 => code >= start && current,
                2 => code == start,
                _ => return Err(Sense::INVALID_FIELD),
            };
            if keep {
                d.extend_from_slice(&code.to_be_bytes());
                d.push(0x02 | u8::from(current));
                d.push(body.len() as u8);
                d.extend_from_slice(&body);
            }
        }
        let n = (d.len() - 4) as u32;
        d[0..4].copy_from_slice(&n.to_be_bytes());
        Ok(d)
    }
}

fn respond_partial(s: Sense, out: &[u8], buf: &mut [u8]) -> Completion {
    let n = out.len().min(buf.len());
    buf[..n].copy_from_slice(&out[..n]);
    Completion::check(s, n)
}

fn synth_mode1(lba: i64, user: &[u8]) -> Option<Box<[u8; 2352]>> {
    let msf = drivesalvage_cdsector::Msf::from_lba(i32::try_from(lba).ok()?)?;
    drivesalvage_cdsector::build_sector(drivesalvage_cdsector::Mode::Mode1, msf, user)
        .ok()
        .map(Box::new)
}

/// The feature list (MMC-6 5.3): code, current, additional data.
fn features(
    cur: Option<BlankMedia>,
    disc: Option<&Disc>,
    serial: &str,
) -> Vec<(u16, bool, Vec<u8>)> {
    let is = |f: &dyn Fn(BlankMedia) -> bool| cur.is_some_and(f);
    let mut profiles: Vec<u16> = BlankMedia::ALL.iter().map(|m| m.profile()).collect();
    profiles.extend([0x0040, 0x0010, 0x0008]);
    profiles.sort_unstable_by(|a, b| b.cmp(a));
    let mut list = Vec::new();
    for p in profiles {
        list.extend_from_slice(&p.to_be_bytes());
        list.push(u8::from(cur.is_some_and(|m| m.profile() == p)));
        list.push(0);
    }
    let formatted_rw = disc.is_some_and(|d| d.media.random_writable() && d.formatted);
    let mut v = vec![
        (0x0000, true, list),
        (0x0001, true, vec![0, 0, 0, 2, 0, 0, 0, 0]),
        (0x0003, true, vec![0x29, 0, 0, 0]),
        (0x0010, cur.is_some(), {
            let mut b = 2048u32.to_be_bytes().to_vec();
            b.extend_from_slice(&[0, 16, 0, 0]);
            b
        }),
        (0x001d, is(&|m| m.is_cd()), vec![]),
        (0x001e, is(&|m| m.is_cd()), vec![0x01, 0, 0, 0]),
        (0x001f, is(&|m| !m.is_cd() && !m.is_bd()), vec![0, 0, 0, 0]),
        (0x0020, formatted_rw, {
            let last = disc.map_or(0, |d| d.capacity.saturating_sub(1) as u32);
            let mut b = last.to_be_bytes().to_vec();
            b.extend_from_slice(&2048u32.to_be_bytes());
            b.extend_from_slice(&[0, 16, 0, 0]);
            b
        }),
        (
            0x0021,
            is(&|m| !m.random_writable()),
            vec![0x01, 0x01, 0x40, 1, 7, 0, 0, 0],
        ),
        (0x0023, is(&BlankMedia::random_writable), vec![0, 0, 0, 0]),
        (
            0x0024,
            is(&|m| matches!(m, BlankMedia::DvdRam | BlankMedia::BdRe)),
            vec![0x80, 0, 0, 0],
        ),
        (
            0x002a,
            is(&|m| m == BlankMedia::DvdPlusRw),
            vec![0x01, 0, 0, 0],
        ),
        (
            0x002b,
            is(&|m| matches!(m, BlankMedia::DvdPlusR | BlankMedia::DvdPlusRDl)),
            vec![0x01, 0, 0, 0],
        ),
        (0x002d, is(&BlankMedia::is_cd), vec![0x46, 0, 0x01, 0x01]),
        (0x002e, is(&BlankMedia::is_cd), vec![0x67, 0x00, 0x20, 0x00]),
        (
            0x002f,
            is(&|m| {
                matches!(
                    m,
                    BlankMedia::DvdMinusR | BlankMedia::DvdMinusRDl | BlankMedia::DvdMinusRw
                )
            }),
            vec![0x4e, 0, 0, 0],
        ),
        (
            0x003b,
            is(&|m| m == BlankMedia::DvdPlusRDl),
            vec![0x01, 0, 0, 0],
        ),
        (0x0040, is(&BlankMedia::is_bd), vec![0; 4]),
        (0x0041, is(&BlankMedia::is_bd), vec![0; 4]),
        (0x0107, true, vec![0x1b, 0, 0, 0]),
    ];
    let mut s = serial.as_bytes().to_vec();
    while !s.len().is_multiple_of(4) {
        s.push(b' ');
    }
    v.push((0x0108, true, s));
    v
}

/// A recorder shared between a transport and the test that inspects it.
#[derive(Debug, Clone)]
pub struct SharedRecorder(std::rc::Rc<std::cell::RefCell<VirtualRecorder>>);

impl SharedRecorder {
    pub fn new(r: VirtualRecorder) -> SharedRecorder {
        SharedRecorder(std::rc::Rc::new(std::cell::RefCell::new(r)))
    }

    pub fn get(&self) -> std::cell::Ref<'_, VirtualRecorder> {
        self.0.borrow()
    }

    pub fn get_mut(&self) -> std::cell::RefMut<'_, VirtualRecorder> {
        self.0.borrow_mut()
    }

    /// A transport whose MMC commands this recorder executes (they still
    /// pass the allow-lists and policies on the way in).
    pub fn transport(&self) -> drivesalvage_transport::mock::MockTransport {
        drivesalvage_transport::mock::MockTransport::new().with_mmc(self.clone())
    }
}

impl drivesalvage_transport::mock::MmcDevice for SharedRecorder {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> drivesalvage_transport::mock::MmcReply {
        self.0.borrow_mut().command(cdb, buf).into()
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> drivesalvage_transport::mock::MmcReply {
        self.0.borrow_mut().command_out(cdb, data).into()
    }
}

impl drivesalvage_transport::mock::MmcDevice for VirtualRecorder {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> drivesalvage_transport::mock::MmcReply {
        self.command(cdb, buf).into()
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> drivesalvage_transport::mock::MmcReply {
        self.command_out(cdb, data).into()
    }
}
