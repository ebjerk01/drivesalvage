// SPDX-License-Identifier: GPL-3.0-or-later
//! The recordable disc in the virtual recorder: blank media of each kind,
//! their sessions and tracks, what has been written, and the state machine
//! the write, close, blank and format commands drive.
//!
//! Provenance: MMC-3 (T10/1363-D revision 10g) 5.3 BLANK, 5.4 CLOSE
//! TRACK/SESSION (Table 55), 5.5 FORMAT UNIT, 5.18 READ DISC INFORMATION
//! (Tables 162-166), 5.27 READ TRACK INFORMATION, 5.29 SEND CUE SHEET (Tables
//! 280-293), 5.30 RESERVE TRACK, 6.3.5 Write Parameters Page (Tables 347-351,
//! Test Write: "all track and disc information collected during test write
//! mode shall be cleared"); MMC-6 (T10/1836-D revision 2g) profile numbers
//! and the DVD+R / BD-R close functions; the CD lead-in, lead-out and pregap
//! lengths of ECMA-130 and the Multi-session CD specification (lead-out of
//! 6750 blocks after the first session, 2250 after later ones, a 4500-block
//! lead-in). Capacities: 80-minute CD-R (ATIP lead-out 79:59:74), DVD±R
//! 2 295 104 blocks (ECMA-349/359), DVD±R DL 4 173 824, DVD-RAM 2 236 704
//! (ECMA-330), BD-R/RE single layer 12 219 392 (public BD format
//! description). Original code: the model is deliberately simple and only
//! as detailed as a host needs to drive every write path.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::sense::{Sense, ILLEGAL_REQUEST, MEDIUM_ERROR};

/// A blank (or erasable) medium the recorder can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlankMedia {
    CdR,
    CdRw,
    DvdMinusR,
    DvdMinusRDl,
    DvdMinusRw,
    DvdPlusR,
    DvdPlusRDl,
    DvdPlusRw,
    DvdRam,
    BdR,
    BdRe,
}

impl BlankMedia {
    /// Every kind.
    pub const ALL: [BlankMedia; 11] = [
        BlankMedia::CdR,
        BlankMedia::CdRw,
        BlankMedia::DvdMinusR,
        BlankMedia::DvdMinusRDl,
        BlankMedia::DvdMinusRw,
        BlankMedia::DvdPlusR,
        BlankMedia::DvdPlusRDl,
        BlankMedia::DvdPlusRw,
        BlankMedia::DvdRam,
        BlankMedia::BdR,
        BlankMedia::BdRe,
    ];

    /// The MMC profile number (MMC-6 Table 91).
    pub fn profile(self) -> u16 {
        match self {
            BlankMedia::CdR => 0x0009,
            BlankMedia::CdRw => 0x000a,
            BlankMedia::DvdMinusR => 0x0011,
            BlankMedia::DvdRam => 0x0012,
            BlankMedia::DvdMinusRw => 0x0014,
            BlankMedia::DvdMinusRDl => 0x0015,
            BlankMedia::DvdPlusRw => 0x001a,
            BlankMedia::DvdPlusR => 0x001b,
            BlankMedia::DvdPlusRDl => 0x002b,
            BlankMedia::BdR => 0x0041,
            BlankMedia::BdRe => 0x0043,
        }
    }

    /// From a word: `cd-r`, `cd-rw`, `dvd-r`, `dvd-r-dl`, `dvd-rw`, `dvd+r`,
    /// `dvd+r-dl`, `dvd+rw`, `dvd-ram`, `bd-r`, `bd-re`.
    pub fn parse(s: &str) -> Option<BlankMedia> {
        Some(match s.to_ascii_lowercase().as_str() {
            "cd-r" | "cdr" => BlankMedia::CdR,
            "cd-rw" | "cdrw" => BlankMedia::CdRw,
            "dvd-r" => BlankMedia::DvdMinusR,
            "dvd-r-dl" | "dvd-r dl" => BlankMedia::DvdMinusRDl,
            "dvd-rw" => BlankMedia::DvdMinusRw,
            "dvd+r" => BlankMedia::DvdPlusR,
            "dvd+r-dl" | "dvd+r dl" => BlankMedia::DvdPlusRDl,
            "dvd+rw" => BlankMedia::DvdPlusRw,
            "dvd-ram" => BlankMedia::DvdRam,
            "bd-r" => BlankMedia::BdR,
            "bd-re" => BlankMedia::BdRe,
            _ => return None,
        })
    }

    pub fn is_cd(self) -> bool {
        matches!(self, BlankMedia::CdR | BlankMedia::CdRw)
    }

    pub fn is_bd(self) -> bool {
        matches!(self, BlankMedia::BdR | BlankMedia::BdRe)
    }

    /// Can be erased (BLANK) or reformatted.
    pub fn erasable(self) -> bool {
        matches!(
            self,
            BlankMedia::CdRw
                | BlankMedia::DvdMinusRw
                | BlankMedia::DvdPlusRw
                | BlankMedia::DvdRam
                | BlankMedia::BdRe
        )
    }

    /// Written at any LBA once formatted (no tracks or sessions to close).
    pub fn random_writable(self) -> bool {
        matches!(
            self,
            BlankMedia::DvdPlusRw | BlankMedia::DvdRam | BlankMedia::BdRe
        )
    }

    /// Erased with BLANK (sequential rewritable media).
    pub fn blankable(self) -> bool {
        matches!(self, BlankMedia::CdRw | BlankMedia::DvdMinusRw)
    }

    /// The Test Write bit is honoured (MMC-3 6.3.5: CD-R/RW and DVD-R/-RW).
    pub fn test_write(self) -> bool {
        matches!(
            self,
            BlankMedia::CdR
                | BlankMedia::CdRw
                | BlankMedia::DvdMinusR
                | BlankMedia::DvdMinusRDl
                | BlankMedia::DvdMinusRw
        )
    }

    /// The Write Parameters Page applies (CD and DVD-R/-RW sequential).
    pub fn uses_write_params(self) -> bool {
        self.test_write()
    }

    /// Blocks of user data on a blank disc.
    pub fn capacity(self) -> u64 {
        match self {
            BlankMedia::CdR | BlankMedia::CdRw => 359_849,
            BlankMedia::DvdMinusR
            | BlankMedia::DvdMinusRw
            | BlankMedia::DvdPlusR
            | BlankMedia::DvdPlusRw => 2_295_104,
            BlankMedia::DvdMinusRDl | BlankMedia::DvdPlusRDl => 4_173_824,
            BlankMedia::DvdRam => 2_236_704,
            BlankMedia::BdR | BlankMedia::BdRe => 12_219_392,
        }
    }

    /// Whether the medium comes formatted from the factory (DVD-RAM).
    pub fn preformatted(self) -> bool {
        self == BlankMedia::DvdRam
    }

    /// A display name.
    pub fn name(self) -> &'static str {
        match self {
            BlankMedia::CdR => "CD-R",
            BlankMedia::CdRw => "CD-RW",
            BlankMedia::DvdMinusR => "DVD-R",
            BlankMedia::DvdMinusRDl => "DVD-R DL",
            BlankMedia::DvdMinusRw => "DVD-RW",
            BlankMedia::DvdPlusR => "DVD+R",
            BlankMedia::DvdPlusRDl => "DVD+R DL",
            BlankMedia::DvdPlusRw => "DVD+RW",
            BlankMedia::DvdRam => "DVD-RAM",
            BlankMedia::BdR => "BD-R",
            BlankMedia::BdRe => "BD-RE",
        }
    }
}

/// ATIP lead-in start of the virtual CD-R/RW (97:26:66).
pub const CD_LEADIN_START: i64 = -11_634;
/// Blocks of the CD pregap before LBA 0 (and before each TAO track).
pub const CD_PREGAP: i64 = 150;
/// Minimum CD track length (4 seconds).
pub const CD_MIN_TRACK: i64 = 300;
/// Run-out and link blocks after a TAO track.
pub const CD_RUNOUT: i64 = 2;

/// ILLEGAL REQUEST, INVALID ADDRESS FOR WRITE (21h/02h).
pub const INVALID_WRITE_ADDRESS: Sense = Sense::new(ILLEGAL_REQUEST, 0x21, 0x02);
/// ILLEGAL REQUEST, COMMAND SEQUENCE ERROR (2Ch/00h).
pub const SEQUENCE_ERROR: Sense = Sense::new(ILLEGAL_REQUEST, 0x2c, 0x00);
/// ILLEGAL REQUEST, MEDIUM NOT FORMATTED (30h/10h).
pub const NOT_FORMATTED: Sense = Sense::new(ILLEGAL_REQUEST, 0x30, 0x10);
/// ILLEGAL REQUEST, CANNOT WRITE MEDIUM - INCOMPATIBLE FORMAT (30h/05h).
pub const INCOMPATIBLE: Sense = Sense::new(ILLEGAL_REQUEST, 0x30, 0x05);
/// ILLEGAL REQUEST, SESSION FIXATION ERROR - INCOMPLETE TRACK IN SESSION (72h/02h).
pub const INCOMPLETE_TRACK: Sense = Sense::new(ILLEGAL_REQUEST, 0x72, 0x02);
/// ILLEGAL REQUEST, NO MORE TRACK RESERVATIONS ALLOWED (72h/05h).
pub const NO_RESERVATIONS: Sense = Sense::new(ILLEGAL_REQUEST, 0x72, 0x05);
/// ILLEGAL REQUEST, ILLEGAL MODE FOR THIS TRACK (64h/00h).
pub const ILLEGAL_MODE: Sense = Sense::new(ILLEGAL_REQUEST, 0x64, 0x00);
/// MEDIUM ERROR, WRITE ERROR (0Ch/00h).
pub const WRITE_ERROR: Sense = Sense::new(MEDIUM_ERROR, 0x0c, 0x00);
/// MEDIUM ERROR, WRITE ERROR - LOSS OF STREAMING (0Ch/09h): a buffer
/// under-run without BUFE.
pub const LOSS_OF_STREAMING: Sense = Sense::new(MEDIUM_ERROR, 0x0c, 0x09);
/// MEDIUM ERROR, POWER CALIBRATION AREA ERROR (73h/03h).
pub const OPC_ERROR: Sense = Sense::new(MEDIUM_ERROR, 0x73, 0x03);

/// One track on the disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Track {
    pub number: u16,
    pub session: u16,
    /// First LBA (after the pregap on a CD).
    pub start: i64,
    /// Next writable address: one past the last block written.
    pub nwa: i64,
    /// End of the reservation (RESERVE TRACK, or a cue sheet), if any.
    pub reserved_end: Option<i64>,
    pub closed: bool,
    /// CD-DA.
    pub audio: bool,
    /// Bytes per block the host sends (2048, 2352, ...); 0 until written.
    pub block: usize,
    /// Q control nibble (CD).
    pub control: u8,
}

impl Track {
    /// Blank, unreserved, open: the "invisible" track.
    pub fn is_invisible(&self) -> bool {
        !self.closed && self.reserved_end.is_none() && self.nwa == self.start
    }

    /// One past the last block of the track.
    pub fn end(&self) -> i64 {
        self.reserved_end.unwrap_or(self.nwa)
    }
}

/// One session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Session {
    pub number: u16,
    pub closed: bool,
    /// Where its lead-in starts (CD).
    pub leadin_start: i64,
    /// First LBA of its program area.
    pub start: i64,
}

/// A cue sheet entry with its LBA.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CueEntry {
    pub ctl_adr: u8,
    pub tno: u8,
    pub index: u8,
    pub form: u8,
    pub lba: i64,
}

/// Bytes per block of a cue sheet data form (MMC-3 Tables 288-292).
pub fn data_form_size(form: u8) -> Option<usize> {
    let main = match form & 0x3f {
        0x00 | 0x11 | 0x13 | 0x21 | 0x23 | 0x31 | 0x33 => 2352,
        0x01 | 0x14 | 0x24 | 0x34 => 0,
        0x10 | 0x12 => 2048,
        0x20 | 0x22 | 0x30 | 0x32 => 2336,
        _ => return None,
    };
    Some(
        main + match form >> 6 {
            0 => 0,
            1 | 3 => 96,
            _ => return None,
        },
    )
}

/// The block size of a Data Block Type (MMC-3 Table 350).
pub fn data_block_size(dbt: u8) -> Option<usize> {
    Some(match dbt {
        0 => 2352,
        1 => 2368,
        2 | 3 => 2448,
        8 | 10 => 2048,
        9 => 2336,
        11 => 2056,
        12 => 2324,
        13 => 2332,
        _ => return None,
    })
}

/// A session-at-once recording in progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SaoState {
    pub entries: Vec<CueEntry>,
    /// The next LBA the host must write.
    pub next: i64,
    /// Lead-out start: the recording is complete when `next` reaches it.
    pub leadout: i64,
    /// Lead-in written by the host (DATA FORM 41h).
    pub leadin_from_host: bool,
}

impl SaoState {
    /// The cue entry in force at `lba`.
    fn entry_at(&self, lba: i64) -> Option<&CueEntry> {
        if lba < -CD_PREGAP {
            return self.entries.first();
        }
        self.entries
            .iter()
            .skip(1)
            .filter(|e| e.ctl_adr & 0x0f == 1 && e.tno != 0xaa)
            .take_while(|e| e.lba <= lba)
            .last()
    }
}

/// What the medium holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Disc {
    pub media: BlankMedia,
    pub capacity: u64,
    /// Written blocks as the host sent them (2048 user data, 2352 raw or
    /// audio, ...), by LBA.
    #[serde(skip)]
    pub sectors: BTreeMap<i64, Vec<u8>>,
    /// Lead-in sub-channel the host sent (DATA FORM 41h), 96 bytes per block.
    #[serde(skip)]
    pub leadin_sub: Vec<u8>,
    pub tracks: Vec<Track>,
    pub sessions: Vec<Session>,
    pub finalized: bool,
    /// Random-writable media: formatted.
    pub formatted: bool,
    /// A session-at-once (or DVD-R DAO) recording stopped before its end: the
    /// disc cannot be completed.
    pub damaged: bool,
    pub sao: Option<SaoState>,
    /// Test write in progress: the next writable address, nothing recorded.
    pub test_nwa: Option<i64>,
    /// DVD-R disc-at-once reservation pending.
    pub dao: bool,
    /// Written in test mode (simulation) since insertion.
    pub simulated_blocks: u64,
    /// Catalog (ADR 2) and ISRC (ADR 3) entries of the last cue sheet.
    pub cue_codes: Vec<[u8; 8]>,
    /// Index 02-99 entries of every cue sheet, by track number (TNO).
    pub cue_indexes: Vec<CueEntry>,
}

impl Disc {
    /// A blank disc of `media` with `capacity` blocks (the media's own when
    /// `None`).
    pub fn blank(media: BlankMedia, capacity: Option<u64>) -> Disc {
        let mut d = Disc {
            media,
            capacity: capacity.unwrap_or_else(|| media.capacity()),
            sectors: BTreeMap::new(),
            leadin_sub: Vec::new(),
            tracks: Vec::new(),
            sessions: Vec::new(),
            finalized: false,
            formatted: media.preformatted(),
            damaged: false,
            sao: None,
            test_nwa: None,
            dao: false,
            simulated_blocks: 0,
            cue_codes: Vec::new(),
            cue_indexes: Vec::new(),
        };
        d.reset_blank();
        d
    }

    fn reset_blank(&mut self) {
        self.sectors.clear();
        self.cue_indexes.clear();
        self.leadin_sub.clear();
        self.tracks.clear();
        self.sessions.clear();
        self.finalized = false;
        self.damaged = false;
        self.sao = None;
        self.test_nwa = None;
        self.dao = false;
        if !self.media.random_writable() {
            self.sessions.push(Session {
                number: 1,
                closed: false,
                leadin_start: CD_LEADIN_START,
                start: 0,
            });
            self.tracks.push(Track {
                number: 1,
                session: 1,
                start: 0,
                nwa: 0,
                reserved_end: None,
                closed: false,
                audio: false,
                block: 0,
                control: 4,
            });
        }
    }

    /// Erases the disc (BLANK, or FORMAT of rewritable media).
    pub fn erase(&mut self) {
        self.reset_blank();
    }

    /// Nothing recorded at all.
    pub fn is_blank(&self) -> bool {
        if self.media.random_writable() {
            return !self.formatted || self.sectors.is_empty();
        }
        self.sessions.len() == 1 && self.tracks.len() == 1 && self.tracks[0].is_invisible()
    }

    /// The last session, if any.
    pub fn last_session(&self) -> Option<&Session> {
        self.sessions.last()
    }

    /// The open track that takes writes (incomplete or invisible), if any.
    pub fn open_track_mut(&mut self) -> Option<&mut Track> {
        self.tracks.iter_mut().rev().find(|t| !t.closed)
    }

    /// Disc Status (MMC-3 Table 163): 0 empty, 1 appendable, 2 complete, 3
    /// random writable.
    pub fn status(&self) -> u8 {
        if self.media.random_writable() {
            return if self.formatted { 3 } else { 0 };
        }
        if self.finalized || self.damaged {
            2
        } else if self.is_blank() {
            0
        } else {
            1
        }
    }

    /// State of Last Session (Table 164): 0 empty, 1 incomplete, 2 damaged,
    /// 3 complete.
    pub fn last_session_state(&self) -> u8 {
        if self.media.random_writable() {
            return 3;
        }
        if self.damaged {
            return 2;
        }
        if self.finalized {
            return 3;
        }
        let s = self.sessions.last().map_or(1, |s| s.number);
        let any = self
            .tracks
            .iter()
            .any(|t| t.session == s && !t.is_invisible());
        u8::from(any)
    }

    fn cd_next_session_start(&self) -> i64 {
        let end = self.tracks.iter().map(Track::end).max().unwrap_or(0);
        let leadout = if self.sessions.len() <= 1 { 6750 } else { 2250 };
        end + leadout + 4500 + CD_PREGAP
    }

    fn next_track_start(&self, after: i64) -> i64 {
        if self.media.is_cd() {
            after + CD_RUNOUT + CD_PREGAP
        } else {
            // ECC block alignment: 16 blocks on DVD, 32 on BD.
            let a = if self.media.is_bd() { 32 } else { 16 };
            (after + a - 1) / a * a
        }
    }

    /// Appends the next invisible track after the last one.
    fn add_invisible_track(&mut self) {
        let Some(last) = self.tracks.last() else {
            return;
        };
        let session = self.sessions.last().map_or(1, |s| s.number);
        let start = if last.session == session {
            self.next_track_start(last.end())
        } else {
            self.sessions.last().map_or(0, |s| s.start)
        };
        if start >= self.capacity as i64 {
            return;
        }
        self.tracks.push(Track {
            number: last.number + 1,
            session,
            start,
            nwa: start,
            reserved_end: None,
            closed: false,
            audio: false,
            block: 0,
            control: 4,
        });
    }

    /// Free blocks after the next writable address.
    pub fn free_blocks(&self) -> u64 {
        if self.media.random_writable() {
            return if self.formatted { self.capacity } else { 0 };
        }
        if self.finalized || self.damaged {
            return 0;
        }
        match self.tracks.iter().rev().find(|t| !t.closed) {
            Some(t) => (self.capacity as i64 - t.nwa).max(0) as u64,
            None => 0,
        }
    }

    /// The last LBA holding data (READ CAPACITY), 0 on a blank disc.
    pub fn last_recorded(&self) -> i64 {
        if self.media.random_writable() && self.formatted {
            return self.capacity as i64 - 1;
        }
        self.sectors.keys().next_back().copied().unwrap_or(0).max(0)
    }

    /// Writes `blocks` blocks of `data` at `lba` (WRITE (10)/(12)).
    /// `bufe`, `test` and the expected block size come from the Write
    /// Parameters Page; `write_type` too (CD and DVD-R only).
    pub fn write(
        &mut self,
        lba: i64,
        blocks: usize,
        data: &[u8],
        p: &WriteSetup,
    ) -> Result<(), Sense> {
        if blocks == 0 {
            return Ok(());
        }
        if data.is_empty() || !data.len().is_multiple_of(blocks) {
            return Err(Sense::INVALID_FIELD);
        }
        let per = data.len() / blocks;
        if self.finalized || self.damaged {
            return Err(INVALID_WRITE_ADDRESS.at(lba));
        }
        if self.media.random_writable() {
            if !self.formatted {
                return Err(NOT_FORMATTED);
            }
            if per != 2048 {
                return Err(ILLEGAL_MODE);
            }
            if lba < 0 || lba + blocks as i64 > self.capacity as i64 {
                return Err(Sense::LBA_OUT_OF_RANGE.at(lba));
            }
            for (i, b) in data.chunks(per).enumerate() {
                self.sectors.insert(lba + i as i64, b.to_vec());
            }
            return Ok(());
        }
        if self.sao.is_some() {
            // A simulated session at once checks every address but keeps
            // nothing.
            let store = !(p.test && self.media.test_write());
            if !store {
                self.simulated_blocks += blocks as u64;
            }
            return self.write_sao(lba, blocks, data, per, store);
        }
        if self.media.is_cd() && p.write_type == 2 {
            // Session at once without a cue sheet.
            return Err(SEQUENCE_ERROR);
        }
        if self.media.is_cd() && !matches!(p.write_type, 1) {
            return Err(ILLEGAL_MODE);
        }
        if self.dao && p.write_type != 2 {
            return Err(ILLEGAL_MODE);
        }
        let want = if self.media.is_cd() { p.block } else { 2048 };
        if per != want {
            return Err(ILLEGAL_MODE);
        }
        if p.test && self.media.test_write() {
            let t = self
                .tracks
                .iter()
                .rev()
                .find(|t| !t.closed)
                .ok_or(INVALID_WRITE_ADDRESS)?;
            let nwa = self.test_nwa.unwrap_or(t.nwa);
            if lba != nwa {
                return Err(INVALID_WRITE_ADDRESS.at(lba));
            }
            if nwa + blocks as i64 > t.reserved_end.unwrap_or(self.capacity as i64) {
                return Err(INVALID_WRITE_ADDRESS.at(lba));
            }
            self.test_nwa = Some(nwa + blocks as i64);
            self.simulated_blocks += blocks as u64;
            return Ok(());
        }
        let capacity = self.capacity as i64;
        let audio = p.audio;
        let control = p.control;
        // Any open track takes writes at its next writable address: a track
        // reserved with RESERVE TRACK is written while the invisible track
        // after it waits (libburn reserves, then writes DVD+R and BD-R).
        let t = self
            .tracks
            .iter_mut()
            .filter(|t| !t.closed)
            .find(|t| t.nwa == lba)
            .ok_or(INVALID_WRITE_ADDRESS.at(lba))?;
        if t.nwa + blocks as i64 > t.reserved_end.unwrap_or(capacity) {
            return Err(INVALID_WRITE_ADDRESS.at(lba));
        }
        if t.block == 0 {
            t.block = per;
            t.audio = audio;
            t.control = control;
        } else if t.block != per {
            return Err(ILLEGAL_MODE);
        }
        t.nwa += blocks as i64;
        for (i, b) in data.chunks(per).enumerate() {
            self.sectors.insert(lba + i as i64, b.to_vec());
        }
        Ok(())
    }

    fn write_sao(
        &mut self,
        lba: i64,
        blocks: usize,
        data: &[u8],
        per: usize,
        store: bool,
    ) -> Result<(), Sense> {
        let sao = self.sao.as_mut().ok_or(SEQUENCE_ERROR)?;
        for i in 0..blocks {
            let at = lba + i as i64;
            // Skip blocks the drive generates itself (0-byte data forms).
            while sao.next < sao.leadout {
                let e = sao.entry_at(sao.next).copied().ok_or(SEQUENCE_ERROR)?;
                if sao.next < -CD_PREGAP && !sao.leadin_from_host {
                    sao.next = -CD_PREGAP;
                    continue;
                }
                if sao.next >= -CD_PREGAP && data_form_size(e.form) == Some(0) {
                    sao.next += 1;
                    continue;
                }
                break;
            }
            if at != sao.next || at >= sao.leadout {
                return Err(INVALID_WRITE_ADDRESS.at(at));
            }
            let e = sao.entry_at(at).copied().ok_or(SEQUENCE_ERROR)?;
            let size = if at < -CD_PREGAP {
                96
            } else {
                data_form_size(e.form).ok_or(ILLEGAL_MODE)?
            };
            if size != per {
                return Err(ILLEGAL_MODE.at(at));
            }
            let b = &data[i * per..(i + 1) * per];
            if store && at < -CD_PREGAP {
                self.leadin_sub.extend_from_slice(b);
            } else if store {
                self.sectors.insert(at, b.to_vec());
            }
            sao.next += 1;
        }
        Ok(())
    }

    /// SEND CUE SHEET: starts a session-at-once recording of the cue's
    /// layout in the open session. `test`: a simulation.
    pub fn send_cue_sheet(&mut self, cue: &[u8]) -> Result<(), Sense> {
        if !self.media.is_cd() || self.finalized || self.damaged {
            return Err(INCOMPATIBLE);
        }
        let session = self.sessions.last().cloned().ok_or(SEQUENCE_ERROR)?;
        let open: Vec<&Track> = self
            .tracks
            .iter()
            .filter(|t| t.session == session.number)
            .collect();
        if open.len() != 1 || !open[0].is_invisible() {
            return Err(SEQUENCE_ERROR);
        }
        if cue.len() < 24 || !cue.len().is_multiple_of(8) {
            return Err(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
        }
        // Catalog (ADR 2) and ISRC (ADR 3) entries carry text, not times;
        // the recorder keeps only the position (ADR 1) entries.
        self.cue_codes = cue
            .chunks(8)
            .filter(|e| matches!(e[0] & 0x0f, 2 | 3))
            .map(|e| <[u8; 8]>::try_from(e).unwrap_or([0; 8]))
            .collect();
        let cue: Vec<u8> = cue
            .chunks(8)
            .filter(|e| e[0] & 0x0f == 1)
            .flatten()
            .copied()
            .collect();
        if cue.len() < 24 {
            return Err(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
        }
        let offset = session.start;
        let mut entries = Vec::new();
        for (i, e) in cue.chunks(8).enumerate() {
            if e[6] > 59 || e[7] > 74 {
                return Err(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
            }
            let msf = (i64::from(e[5]) * 60 + i64::from(e[6])) * 75 + i64::from(e[7]);
            // Cue sheet times are absolute disc time: 00:02:00 is LBA 0.
            let lba = if i == 0 {
                session.leadin_start
            } else {
                msf - CD_PREGAP
            };
            if i > 0 && lba < offset - CD_PREGAP {
                return Err(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
            }
            if i > 0 && e[0] & 0x0f == 1 && data_form_size(e[3]).is_none() {
                return Err(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
            }
            entries.push(CueEntry {
                ctl_adr: e[0],
                tno: e[1],
                index: e[2],
                form: e[3],
                lba,
            });
        }
        let last = entries[entries.len() - 1];
        if last.tno != 0xaa || entries[0].tno != 0 {
            return Err(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
        }
        let leadout = last.lba;
        if leadout > self.capacity as i64 {
            return Err(INVALID_WRITE_ADDRESS);
        }
        let leadin_from_host = entries[0].form == 0x41;
        // Indexes 02 and up, kept for the saved cue sheet; a new cue sheet
        // replaces those of its own tracks.
        let tnos_here: Vec<u8> = entries.iter().map(|e| e.tno).collect();
        self.cue_indexes.retain(|e| !tnos_here.contains(&e.tno));
        self.cue_indexes.extend(
            entries[1..]
                .iter()
                .filter(|e| e.tno != 0xaa && e.index >= 2)
                .copied(),
        );
        // Tracks from the INDEX 01 entries; a track ends where the next
        // track's first entry (its pregap) begins.
        let first_no = self
            .tracks
            .iter()
            .find(|t| t.session == session.number)
            .map_or(1, |t| t.number);
        self.tracks.retain(|t| t.session != session.number);
        let prog: Vec<CueEntry> = entries[1..]
            .iter()
            .copied()
            .filter(|e| e.ctl_adr & 0x0f == 1)
            .collect();
        let mut tnos: Vec<u8> = prog.iter().map(|e| e.tno).filter(|&t| t != 0xaa).collect();
        tnos.dedup();
        for (k, tno) in tnos.iter().enumerate() {
            let start = prog
                .iter()
                .find(|e| e.tno == *tno && e.index == 1)
                .or_else(|| prog.iter().find(|e| e.tno == *tno))
                .map_or(0, |e| e.lba);
            let end = tnos
                .get(k + 1)
                .and_then(|n| prog.iter().find(|e| e.tno == *n))
                .map_or(leadout, |e| e.lba);
            let e1 = prog
                .iter()
                .find(|e| e.tno == *tno && e.index == 1)
                .copied()
                .unwrap_or(prog[0]);
            self.tracks.push(Track {
                number: first_no + k as u16,
                session: session.number,
                start,
                nwa: start,
                reserved_end: Some(end),
                closed: false,
                audio: e1.ctl_adr & 0x40 == 0,
                block: data_form_size(e1.form).unwrap_or(0),
                control: e1.ctl_adr >> 4,
            });
        }
        let next = if leadin_from_host {
            session.leadin_start
        } else {
            entries
                .get(1)
                .map_or(offset - CD_PREGAP, |e| e.lba.min(offset - CD_PREGAP))
        };
        self.sao = Some(SaoState {
            entries,
            next,
            leadout,
            leadin_from_host,
        });
        Ok(())
    }

    /// SYNCHRONIZE CACHE: completes a session-at-once or disc-at-once
    /// recording once every block has been written; marks it damaged if the
    /// host stopped before. `multi`: the Multi-session field.
    pub fn synchronize(&mut self, multi: u8) {
        if let Some(sao) = &self.sao {
            let done = sao.next >= sao.leadout;
            if !done && sao.next > sao.entries.get(1).map_or(0, |e| e.lba) {
                self.damaged = true;
                self.sao = None;
                return;
            }
            if !done {
                return; // nothing written yet
            }
            let leadout = sao.leadout;
            self.sao = None;
            let s = self.sessions.last().map_or(1, |s| s.number);
            for t in self.tracks.iter_mut().filter(|t| t.session == s) {
                t.nwa = t.reserved_end.unwrap_or(t.nwa).min(leadout);
                t.closed = true;
            }
            self.close_session_cd(multi);
            return;
        }
        if self.dao {
            if let Some(t) = self.tracks.iter().rev().find(|t| !t.closed) {
                if t.reserved_end == Some(t.nwa) {
                    self.dao = false;
                    for t in self.tracks.iter_mut() {
                        t.closed = true;
                    }
                    self.finalized = true;
                } else if t.nwa > t.start {
                    self.damaged = true;
                }
            }
        }
    }

    fn close_session_cd(&mut self, multi: u8) {
        // Drop the trailing invisible track; the session is closed.
        if self.tracks.last().is_some_and(Track::is_invisible) {
            self.tracks.pop();
        }
        if let Some(s) = self.sessions.last_mut() {
            s.closed = true;
        }
        if multi == 3 {
            self.open_next_session();
        } else {
            self.finalized = true;
        }
    }

    fn open_next_session(&mut self) {
        let start = if self.media.is_cd() {
            self.cd_next_session_start()
        } else {
            let end = self.tracks.iter().map(Track::end).max().unwrap_or(0);
            self.next_track_start(end + 2048)
        };
        if start + 300 >= self.capacity as i64 {
            self.finalized = true;
            return;
        }
        let number = self.sessions.len() as u16 + 1;
        self.sessions.push(Session {
            number,
            closed: false,
            leadin_start: start - CD_PREGAP - 4500,
            start,
        });
        let tno = self.tracks.last().map_or(1, |t| t.number + 1);
        self.tracks.push(Track {
            number: tno,
            session: number,
            start,
            nwa: start,
            reserved_end: None,
            closed: false,
            audio: false,
            block: 0,
            control: 4,
        });
    }

    /// RESERVE TRACK of `blocks` blocks on the invisible track.
    pub fn reserve(&mut self, blocks: u64, write_type: u8) -> Result<(), Sense> {
        if self.media.random_writable() || self.finalized || self.damaged {
            return Err(INCOMPATIBLE);
        }
        let capacity = self.capacity as i64;
        let dvd_r = !self.media.is_cd() && self.media.uses_write_params();
        let t = self.open_track_mut().ok_or(NO_RESERVATIONS)?;
        if !t.is_invisible() {
            return Err(NO_RESERVATIONS);
        }
        let end = t.start + blocks as i64;
        if end > capacity {
            return Err(Sense::LBA_OUT_OF_RANGE);
        }
        t.reserved_end = Some(end);
        if dvd_r && write_type == 2 {
            self.dao = true;
        } else {
            self.add_invisible_track();
        }
        Ok(())
    }

    /// CLOSE TRACK/SESSION with Close Function `function`.
    pub fn close(&mut self, function: u8, track: u16, multi: u8, test: bool) -> Result<(), Sense> {
        if self.media.random_writable() {
            // Nothing to close on random-writable media (DVD+RW: stop a
            // background format, which the virtual drive does not run).
            return if function <= 2 {
                Ok(())
            } else {
                Err(Sense::INVALID_FIELD)
            };
        }
        if self.finalized || self.damaged {
            return Err(INCOMPATIBLE);
        }
        if test && self.media.test_write() {
            // Test write: nothing was recorded. Closing a track moves the
            // simulated address past the run-out and the next pregap (CD)
            // or to the next ECC block; closing the session clears it.
            if function == 1 {
                let cd = self.media.is_cd();
                self.test_nwa = self.test_nwa.map(|n| {
                    if cd {
                        n + CD_RUNOUT + CD_PREGAP
                    } else {
                        (n + 15) / 16 * 16
                    }
                });
            } else {
                self.test_nwa = None;
            }
            return Ok(());
        }
        let cd = self.media.is_cd();
        match function {
            1 => {
                let idx = self
                    .tracks
                    .iter()
                    .position(|t| t.number == track)
                    .ok_or(Sense::INVALID_FIELD)?;
                let t = &mut self.tracks[idx];
                if t.closed || t.is_invisible() {
                    return Ok(());
                }
                if let Some(end) = t.reserved_end {
                    // Pad a partially written reserved track.
                    t.nwa = end;
                } else if cd && t.nwa - t.start < CD_MIN_TRACK {
                    t.nwa = t.start + CD_MIN_TRACK;
                }
                t.closed = true;
                if self.tracks.iter().all(|t| t.closed) {
                    self.add_invisible_track();
                }
                Ok(())
            }
            2 | 3 | 5 | 6 => {
                let s = self.sessions.last().map_or(1, |s| s.number);
                let in_session: Vec<&Track> =
                    self.tracks.iter().filter(|t| t.session == s).collect();
                if in_session.iter().all(|t| t.is_invisible()) {
                    // An empty session: nothing is written.
                    if function >= 5 && self.sessions.len() > 1 {
                        self.tracks.retain(|t| t.session != s);
                        self.sessions.pop();
                        self.finalized = true;
                    }
                    return Ok(());
                }
                if in_session.iter().any(|t| !t.closed && !t.is_invisible()) {
                    return Err(INCOMPLETE_TRACK);
                }
                let finalize = match self.media {
                    BlankMedia::DvdPlusR | BlankMedia::DvdPlusRDl | BlankMedia::BdR => {
                        if function >= 5 {
                            0
                        } else {
                            3
                        }
                    }
                    _ => multi,
                };
                self.close_session_cd(finalize);
                Ok(())
            }
            _ => Err(Sense::INVALID_FIELD),
        }
    }

    /// FORMAT UNIT of `format_type` with `blocks` (0: the default).
    pub fn format(&mut self, format_type: u8, blocks: u64) -> Result<(), Sense> {
        let ok = match self.media {
            BlankMedia::DvdPlusRw => format_type == 0x26,
            BlankMedia::BdRe => matches!(format_type, 0x30 | 0x31),
            BlankMedia::DvdRam => format_type == 0x00,
            _ => false,
        };
        if !ok {
            return Err(INCOMPATIBLE);
        }
        if blocks > 0 && blocks <= self.media.capacity() {
            self.capacity = blocks;
        }
        self.erase();
        self.formatted = true;
        Ok(())
    }

    /// BLANK of type `ty` (0 full, 1 minimal).
    pub fn blank_disc(&mut self, ty: u8) -> Result<(), Sense> {
        if !self.media.blankable() {
            return Err(INCOMPATIBLE);
        }
        match ty {
            0 | 1 => {
                self.erase();
                Ok(())
            }
            _ => Err(Sense::INVALID_FIELD),
        }
    }

    /// The 2048 bytes of user data at `lba` (READ (10)/(12)).
    pub fn read_user(&self, lba: i64) -> Result<Vec<u8>, Sense> {
        match self.sectors.get(&lba) {
            Some(b) => {
                let t = self.track_at(lba);
                match b.len() {
                    2048 => Ok(b.clone()),
                    2056 => Ok(b[8..].to_vec()),
                    2352 | 2448 if t.is_some_and(|t| t.audio) => Err(ILLEGAL_MODE.at(lba)),
                    2352 | 2448 => Ok(b[16..2064].to_vec()),
                    _ => Err(ILLEGAL_MODE.at(lba)),
                }
            }
            None => {
                if self.media.random_writable()
                    && self.formatted
                    && lba >= 0
                    && lba < self.capacity as i64
                {
                    return Ok(vec![0u8; 2048]);
                }
                match self.track_at(lba) {
                    // Padded or generated blocks inside a track read as zeros.
                    Some(t) if !t.audio && lba < t.end() && (t.closed || lba < t.nwa) => {
                        Ok(vec![0u8; 2048])
                    }
                    Some(t) if t.audio => Err(ILLEGAL_MODE.at(lba)),
                    _ => Err(Sense::LBA_OUT_OF_RANGE.at(lba)),
                }
            }
        }
    }

    /// The track containing `lba` (its pregap included on a CD).
    pub fn track_at(&self, lba: i64) -> Option<&Track> {
        self.tracks.iter().find(|t| {
            lba >= t.start - if self.media.is_cd() { CD_PREGAP } else { 0 }
                && lba < t.end().max(t.start + 1)
        })
    }

    /// CD-TEXT packs decoded from the lead-in the host wrote: each 96-byte
    /// block holds four packs of 24 six-bit symbols (one per byte, low six
    /// bits), 18 bytes each. One cycle of distinct packs, in order.
    pub fn cd_text_packs(&self) -> Vec<[u8; 18]> {
        let mut out: Vec<[u8; 18]> = Vec::new();
        for sym in self.leadin_sub.as_chunks::<24>().0 {
            let mut p = [0u8; 18];
            let mut acc: u32 = 0;
            let mut bits = 0;
            let mut k = 0;
            for &s in sym {
                acc = (acc << 6) | u32::from(s & 0x3f);
                bits += 6;
                while bits >= 8 {
                    bits -= 8;
                    p[k] = (acc >> bits) as u8;
                    k += 1;
                }
            }
            if out.first() == Some(&p) {
                break;
            }
            out.push(p);
        }
        out
    }
}

/// What the Write Parameters Page says for a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteSetup {
    pub write_type: u8,
    pub test: bool,
    pub bufe: bool,
    /// Block size of the Data Block Type.
    pub block: usize,
    /// Track Mode says audio (control nibble bit 2 clear).
    pub audio: bool,
    pub control: u8,
}
