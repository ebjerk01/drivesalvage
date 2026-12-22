// SPDX-License-Identifier: GPL-3.0-or-later
//! Running a burn, a blank and a format.
//!
//! Sequence (MMC-3 4.x write model, 5.x commands):
//!
//! - prepare: BLANK (Immed) or FORMAT UNIT (Immed), polled to completion;
//!   the medium is probed and the burn planned again;
//! - write speed (SET CD SPEED on CD, SET STREAMING otherwise) and OPC
//!   (SEND OPC INFORMATION on CD and DVD-R/RW); a drive that does not do
//!   either on request is noted, not an error;
//! - CD track at once: per track, the Write Parameters Page (TAO, track
//!   mode, data block type, multi-session, test write, BUFE), WRITE (10)
//!   from the track's next writable address, SYNCHRONIZE CACHE, CLOSE
//!   TRACK; then CLOSE SESSION unless `--no-close`;
//! - CD session at once: the page (SAO), SEND CUE SHEET, the lead-in R-W
//!   (CD-TEXT), every block from 00:00:00 to the lead-out, SYNCHRONIZE
//!   CACHE (the drive writes the lead-out and closes the session);
//! - DVD-R/RW incremental: the page (write type 0), WRITE, SYNCHRONIZE
//!   CACHE, CLOSE TRACK, CLOSE SESSION; disc at once: RESERVE TRACK, WRITE,
//!   SYNCHRONIZE CACHE;
//! - DVD+R, BD-R: WRITE, SYNCHRONIZE CACHE, CLOSE TRACK, then CLOSE SESSION
//!   (multisession) or the finalize function (05h DVD+R, 06h BD-R; MMC-6);
//! - random-writable media: WRITE from LBA 0, SYNCHRONIZE CACHE.
//!
//! Stopping (the stop flag, checked between WRITE commands) or a write
//! error: SYNCHRONIZE CACHE, then on track-at-once, incremental and
//! sequential media the partial track is closed and the session closed
//! with the disc left appendable; a session- or disc-at-once recording
//! cannot be stopped cleanly and the drive leaves it damaged. Either way
//! the outcome describes the disc as READ DISC INFORMATION reports it
//! afterwards.
//!
//! Audio write offset ([`Plan::write_offset`]): audio blocks are sent
//! shifted by whole samples, zeros past the ends of the stream, the way
//! public burning guides describe write offset correction.
//!
//! Original code.
//!
//! Provenance: MMC-3 (T10/1363-D revision 10g) write model and commands (Write
//! Parameters Page, BLANK, FORMAT UNIT, SET CD SPEED, SEND OPC INFORMATION,
//! WRITE (10), SYNCHRONIZE CACHE, SEND CUE SHEET, RESERVE TRACK, CLOSE
//! TRACK/SESSION, READ DISC INFORMATION) and MMC-6 (T10/1836-D revision 2g) SET
//! STREAMING and the DVD+R/BD-R close functions. No burner or driver source was
//! consulted. Original code.

use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage_core::pcm::Shifter;
use drivesalvage_core::Policy;
use drivesalvage_transport::allow_burn::{self as b, WriteParams, WriteParamsReference};
use drivesalvage_transport::{MmcCommand, Transport, TransportError};
use serde::Serialize;

use crate::cdtext;
use crate::cue::{self, MIN_TRACK};
use crate::media::{Medium, Method};
use crate::plan::{self, CloseMode, Options, Plan, Prepare, Strategy};
use crate::probe::{self, burn_query, wait_ready, Probe};
use crate::program::{Program, ProgramData, TrackKind};
use crate::{Error, ErrorKind};

/// The flag that asks a running burn to stop (set from a signal handler).
pub type StopFlag = AtomicBool;

/// A progress event (one JSON object per line with `--progress jsonl`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// A step starts.
    Phase { phase: &'static str, detail: String },
    /// Blocks (or, for blank/format/close, 1/65536 units) done of a total.
    Progress {
        phase: &'static str,
        done: u64,
        total: u64,
    },
    /// Something the user should know.
    Note { message: String },
}

/// A track as written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WrittenTrack {
    /// Index into the program's tracks.
    pub track: usize,
    pub number: u8,
    pub kind: TrackKind,
    /// LBA of its first block of user data (index 01).
    pub start: i64,
    /// Blocks of user data in the program.
    pub blocks: u64,
    /// Blocks of user data written.
    pub written: u64,
}

/// The disc as the drive reports it after the operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscState {
    pub disc_status: u8,
    pub last_session_state: u8,
    /// READ DISC INFORMATION's count, which includes an open session.
    pub sessions: u16,
    /// Closed sessions.
    pub sessions_closed: u16,
    /// The next (or an incomplete) session is open.
    pub open_session: bool,
    pub appendable: bool,
    pub description: String,
}

/// What a burn did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    /// Every block was written and the disc closed as asked.
    pub completed: bool,
    pub cancelled: bool,
    pub simulated: bool,
    pub plan: Plan,
    pub tracks: Vec<WrittenTrack>,
    pub blocks_written: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc: Option<DiscState>,
    /// One honest sentence about the disc.
    pub state: String,
    /// After a simulation the drive reports a different disc than before
    /// it: many drives show the simulated layout until the disc is
    /// reloaded. `disc` is then not the real state; reload the tray and
    /// probe again.
    pub reload_advised: bool,
    pub notes: Vec<String>,
}

type Emit<'a> = &'a mut dyn FnMut(Event);
type Fill<'a> = &'a mut dyn FnMut(u64, &mut [u8]) -> Result<(), Error>;

fn dev(what: &str, e: TransportError) -> Error {
    Error::device(what, &e)
}

fn write_cmd<T: Transport + ?Sized>(
    t: &mut T,
    pol: Policy,
    what: &str,
    cmd: &MmcCommand,
    data: &[u8],
) -> Result<(), Error> {
    t.mmc_write(pol, cmd, data)
        .map(|_| ())
        .map_err(|e| dev(what, e))
}

fn wait<T: Transport + ?Sized>(
    t: &mut T,
    o: &Options,
    phase: &'static str,
    ev: Emit,
) -> Result<(), Error> {
    wait_ready(t, o.poll, o.max_polls, |p| {
        if let Some(p) = p {
            ev(Event::Progress {
                phase,
                done: u64::from(p),
                total: 65_536,
            });
        }
    })
}

/// The track that takes the next write and its next writable address.
fn open_track<T: Transport + ?Sized>(t: &mut T) -> Result<(u16, i64), Error> {
    let p = probe::probe(t)?;
    match (p.next_track, p.next_writable) {
        (Some(tr), Some(nwa)) => Ok((tr, i64::from(nwa))),
        _ => Err(Error {
            kind: ErrorKind::Device,
            message: format!("the drive reports no writable track ({})", p.describe()),
        }),
    }
}

enum Run {
    Done,
    Stopped(u64),
    Failed(u64, Error),
}

/// Writes `count` blocks of `size` bytes from `lba`, filled by `fill(i)`.
#[allow(clippy::too_many_arguments)]
fn write_run<T: Transport + ?Sized>(
    t: &mut T,
    pol: Policy,
    lba: i64,
    count: u64,
    size: usize,
    fill: Fill,
    o: &Options,
    stop: &StopFlag,
    ev: Emit,
    progress: &mut (u64, u64),
) -> Run {
    let chunk = u64::from(o.chunk_blocks.clamp(1, 1024));
    let mut buf = vec![0u8; chunk as usize * size];
    let mut i = 0u64;
    while i < count {
        if stop.load(Ordering::Relaxed) {
            return Run::Stopped(i);
        }
        let n = chunk.min(count - i);
        let data = &mut buf[..n as usize * size];
        for k in 0..n {
            let k0 = k as usize * size;
            if let Err(e) = fill(i + k, &mut data[k0..k0 + size]) {
                return Run::Failed(i, e);
            }
        }
        let at = lba + i as i64;
        let Ok(at32) = i32::try_from(at) else {
            return Run::Failed(i, Error::refused(format!("LBA {at} is out of range")));
        };
        if let Err(e) = t.mmc_write(pol, &b::write10(at32, n as u16), data) {
            return Run::Failed(i, dev(&format!("WRITE (10) at {at}"), e));
        }
        i += n;
        progress.0 += n;
        ev(Event::Progress {
            phase: "write",
            done: progress.0,
            total: progress.1,
        });
    }
    Run::Done
}

/// The Write Parameters Page bits the drive lets the host change.
struct PageCaps {
    bufe: Option<bool>,
    test: bool,
}

fn page_caps<T: Transport + ?Sized>(t: &mut T) -> Result<PageCaps, Error> {
    let r = WriteParamsReference::read(t).map_err(|e| dev("MODE SENSE (10) page 05h", e))?;
    Ok(PageCaps {
        bufe: if r.changeable(2, 0x40) {
            None
        } else {
            Some(r.page()[2] & 0x40 != 0)
        },
        test: r.changeable(2, 0x10),
    })
}

fn multi_field(close: CloseMode) -> u8 {
    match close {
        CloseMode::Finalize => 0,
        CloseMode::Multisession | CloseMode::NoClose => 3,
    }
}

fn mcn(program: &Program) -> Option<[u8; 13]> {
    program
        .catalog
        .as_ref()
        .and_then(|c| <[u8; 13]>::try_from(c.as_bytes()).ok())
}

struct Burner<'a, T: ?Sized, D: ?Sized> {
    t: &'a mut T,
    pol: Policy,
    o: &'a Options,
    stop: &'a StopFlag,
    data: &'a mut D,
    program: &'a Program,
    plan: Plan,
    probe: Probe,
    caps: Option<PageCaps>,
    tracks: Vec<WrittenTrack>,
    progress: (u64, u64),
    notes: Vec<String>,
}

/// How a write phase ended.
enum End {
    Done,
    Stopped,
    Failed(Error),
}

impl<T: Transport + ?Sized, D: ProgramData + ?Sized> Burner<'_, T, D> {
    fn params(
        &mut self,
        write_type: u8,
        track_mode: u8,
        dbt: u8,
        close: CloseMode,
    ) -> Result<(), Error> {
        if self.caps.is_none() {
            self.caps = Some(page_caps(self.t)?);
        }
        let caps = self.caps.as_ref().expect("read above");
        if self.plan.simulate && !caps.test {
            return Err(Error::refused(
                "the drive does not let the host set Test Write for this medium; leave out --simulate",
            ));
        }
        let p = WriteParams {
            bufe: caps.bufe.unwrap_or(self.o.bufe),
            test_write: self.plan.simulate,
            write_type,
            multi_session: multi_field(close),
            fixed_packet: false,
            track_mode,
            data_block_type: dbt,
            session_format: 0x00,
            packet_size: 0,
            audio_pause: 150,
            mcn: if write_type == 1 {
                mcn(self.program)
            } else {
                None
            },
        };
        self.t
            .mmc_set_write_parameters(self.pol, &p)
            .map(|_| ())
            .map_err(|e| dev("MODE SELECT (10) page 05h", e))
    }

    fn sync(&mut self) -> Result<(), Error> {
        write_cmd(
            self.t,
            self.pol,
            "SYNCHRONIZE CACHE",
            &b::synchronize_cache(false),
            &[],
        )
    }

    fn close(&mut self, function: u8, track: u16, ev: Emit) -> Result<(), Error> {
        let name = match function {
            b::CLOSE_TRACK => "close track",
            b::CLOSE_SESSION => "close session",
            _ => "finalize",
        };
        ev(Event::Phase {
            phase: "close",
            detail: name.into(),
        });
        write_cmd(
            self.t,
            self.pol,
            "CLOSE TRACK/SESSION",
            &b::close_track_session(true, function, track),
            &[],
        )?;
        wait(self.t, self.o, "close", ev)
    }

    /// Writes track `i` (user data from `rel` 0, padded to `min_blocks`)
    /// at `lba` as `kind`; records it.
    fn write_track(&mut self, i: usize, lba: i64, min_blocks: u64, align: u64, ev: Emit) -> End {
        let tr = &self.program.tracks[i];
        let blocks = tr.blocks;
        let count = blocks.max(min_blocks).div_ceil(align) * align;
        let kind = tr.kind;
        self.tracks.push(WrittenTrack {
            track: i,
            number: tr.number,
            kind,
            start: lba,
            blocks,
            written: 0,
        });
        let data = &mut *self.data;
        // Track at once: the write offset shifts each audio track on its
        // own (the drive puts a gap between tracks).
        let shift = i64::from(self.plan.write_offset);
        let mut shifter = (kind == TrackKind::Audio && shift != 0)
            .then(|| Shifter::new(shift, TrackKind::Audio.block_size()));
        let mut fill = |k: u64, out: &mut [u8]| -> Result<(), Error> {
            let mut get = |j: i64, buf: &mut [u8]| -> Result<bool, Error> {
                if (0..blocks as i64).contains(&j) {
                    data.block(i, j, buf).map(|_| true)
                } else {
                    Ok(false)
                }
            };
            match shifter.as_mut() {
                Some(sh) => sh.fill(k as i64, out, &mut get),
                None => {
                    if !get(k as i64, out)? {
                        out.fill(0);
                    }
                    Ok(())
                }
            }
        };
        let r = write_run(
            self.t,
            self.pol,
            lba,
            count,
            kind.block_size(),
            &mut fill,
            self.o,
            self.stop,
            ev,
            &mut self.progress,
        );
        let last = self.tracks.last_mut().expect("pushed");
        match r {
            Run::Done => {
                last.written = blocks;
                End::Done
            }
            Run::Stopped(n) => {
                last.written = n.min(blocks);
                End::Stopped
            }
            Run::Failed(n, e) => {
                last.written = n.min(blocks);
                End::Failed(e)
            }
        }
    }

    /// After a stop or an error on incremental media: flush, close the
    /// partial track and close the session leaving the disc appendable.
    fn salvage(&mut self, track: u16, ev: Emit) -> Vec<String> {
        let mut notes = Vec::new();
        if let Err(e) = self.sync() {
            notes.push(format!("flushing the drive's buffer failed: {e}"));
        }
        if let Err(e) = self.close(b::CLOSE_TRACK, track, ev) {
            notes.push(format!("closing the partial track failed: {e}"));
            return notes;
        }
        let m = self.plan.medium;
        let r = match m.method() {
            Method::Cd | Method::DvdMinusSequential => {
                let (wt, tm, dbt) = if m.is_cd() { (1, 4, 8) } else { (0, 5, 8) };
                self.params(wt, tm, dbt, CloseMode::Multisession)
                    .and_then(|()| self.close(b::CLOSE_SESSION, 0, ev))
            }
            _ => self.close(b::CLOSE_SESSION, 0, ev),
        };
        if let Err(e) = r {
            notes.push(format!("closing the session failed: {e}"));
        }
        notes
    }

    fn run(&mut self, ev: Emit) -> End {
        match self.plan.strategy {
            Strategy::CdTao => self.cd_tao(ev),
            Strategy::CdSao => self.cd_sao(ev),
            Strategy::DvdIncremental => self.incremental(ev),
            Strategy::DvdDao => self.dvd_dao(ev),
            Strategy::Sequential => self.sequential(ev),
            Strategy::Random => self.random(ev),
        }
    }

    fn cd_tao(&mut self, ev: Emit) -> End {
        let close = self.plan.close;
        let mut sim_nwa: Option<i64> = None;
        for i in 0..self.program.tracks.len() {
            let tr = &self.program.tracks[i];
            let (tm, dbt) = match tr.kind {
                TrackKind::Audio => (tr.control() & 0x0b, 0),
                TrackKind::Data => (0x04 | (tr.control() & 0x02), 8),
            };
            let number = tr.number;
            if let Err(e) = self.params(1, tm, dbt, close) {
                return End::Failed(e);
            }
            let (track_no, nwa) = match open_track(self.t) {
                Ok(x) => x,
                Err(e) => return End::Failed(e),
            };
            // In a simulation nothing is recorded, so the drive's next
            // writable address does not move: continue from the simulated
            // end (run-out and pregap included).
            let nwa = sim_nwa.unwrap_or(nwa);
            ev(Event::Phase {
                phase: "write",
                detail: format!("track {number} at {nwa}"),
            });
            let end = self.write_track(i, nwa, MIN_TRACK, 1, ev);
            if !matches!(end, End::Done) {
                let notes = self.salvage(track_no, ev);
                self.notes.extend(notes);
                return end;
            }
            if let Err(e) = self.sync() {
                return End::Failed(e);
            }
            if let Err(e) = self.close(b::CLOSE_TRACK, track_no, ev) {
                return End::Failed(e);
            }
            if self.plan.simulate {
                sim_nwa = Some(nwa + self.program.tracks[i].blocks.max(MIN_TRACK) as i64 + 152);
            }
        }
        if close != CloseMode::NoClose {
            if let Err(e) = self.close(b::CLOSE_SESSION, 0, ev) {
                return End::Failed(e);
            }
        }
        End::Done
    }

    fn cd_sao(&mut self, ev: Emit) -> End {
        let l = match cue::layout(self.program, self.plan.cdtext) {
            Ok(l) => l,
            Err(e) => return End::Failed(e),
        };
        let first = &self.program.tracks[0];
        let (tm, dbt) = match first.kind {
            TrackKind::Audio => (first.control() & 0x0b, 0),
            TrackKind::Data => (0x04 | (first.control() & 0x02), 8),
        };
        if let Err(e) = self.params(2, tm, dbt, self.plan.close) {
            return End::Failed(e);
        }
        ev(Event::Phase {
            phase: "cue sheet",
            detail: format!("{} entries", l.cue.len() / 8),
        });
        if let Err(e) = write_cmd(
            self.t,
            self.pol,
            "SEND CUE SHEET",
            &b::send_cue_sheet(l.cue.len() as u32),
            &l.cue,
        ) {
            return End::Failed(e);
        }
        if self.plan.cdtext {
            let packs = match cdtext::packs(self.program) {
                Ok(p) => p,
                Err(e) => return End::Failed(e),
            };
            let start = self.probe.leadin_start.unwrap_or(-11_634);
            let n = (-150 - start).max(0) as u64;
            let rw = cdtext::leadin(&packs, n as usize);
            ev(Event::Phase {
                phase: "lead-in",
                detail: format!("CD-TEXT, {} packs, {n} blocks from {start}", packs.len()),
            });
            let mut fill = |k: u64, out: &mut [u8]| -> Result<(), Error> {
                let o = k as usize * 96;
                out.copy_from_slice(&rw[o..o + 96]);
                Ok(())
            };
            match write_run(
                self.t,
                self.pol,
                start,
                n,
                96,
                &mut fill,
                self.o,
                self.stop,
                ev,
                &mut (0, n),
            ) {
                Run::Done => {}
                Run::Stopped(_) => return self.sao_abort(ev, None),
                Run::Failed(_, e) => return self.sao_abort(ev, Some(e)),
            }
        }
        for s in &l.spans {
            let tr = &self.program.tracks[s.track];
            ev(Event::Phase {
                phase: "write",
                detail: format!("track {} at {}", s.number, s.start),
            });
            self.tracks.push(WrittenTrack {
                track: s.track,
                number: s.number,
                kind: s.kind,
                start: s.start,
                blocks: tr.blocks,
                written: 0,
            });
            let data = &mut *self.data;
            let span = *s;
            let spans = &l.spans;
            // The write offset shifts the audio of the session as one
            // stream: the run of adjacent audio tracks this one is in.
            let shift = i64::from(self.plan.write_offset);
            let mut shifter = (span.kind == TrackKind::Audio && shift != 0)
                .then(|| Shifter::new(shift, TrackKind::Audio.block_size()));
            let (lo, hi) = audio_run(spans, span.track);
            let mut fill = |k: u64, out: &mut [u8]| -> Result<(), Error> {
                let lba = span.pregap_lba + k as i64;
                match shifter.as_mut() {
                    None => sao_block(spans, &mut *data, lba, out).map(|_| ()),
                    Some(sh) => sh.fill(lba, out, &mut |i, buf| {
                        if i < lo || i >= hi {
                            return Ok(false);
                        }
                        sao_block(spans, &mut *data, i, buf)
                    }),
                }
            };
            let count = (s.end - s.pregap_lba) as u64;
            let r = write_run(
                self.t,
                self.pol,
                s.pregap_lba,
                count,
                s.kind.block_size(),
                &mut fill,
                self.o,
                self.stop,
                ev,
                &mut self.progress,
            );
            let written =
                |n: u64| ((s.pregap_lba + n as i64) - s.start).clamp(0, tr.blocks as i64) as u64;
            match r {
                Run::Done => self.tracks.last_mut().expect("pushed").written = tr.blocks,
                Run::Stopped(n) => {
                    self.tracks.last_mut().expect("pushed").written = written(n);
                    return self.sao_abort(ev, None);
                }
                Run::Failed(n, e) => {
                    self.tracks.last_mut().expect("pushed").written = written(n);
                    return self.sao_abort(ev, Some(e));
                }
            }
        }
        ev(Event::Phase {
            phase: "close",
            detail: "lead-out".into(),
        });
        if let Err(e) = self.sync() {
            return End::Failed(e);
        }
        if let Err(e) = wait(self.t, self.o, "close", ev) {
            return End::Failed(e);
        }
        End::Done
    }

    /// A session- or disc-at-once recording stopped part way: flush; the
    /// drive ends the recording and the disc is left as it reports.
    fn sao_abort(&mut self, ev: Emit, e: Option<Error>) -> End {
        if let Err(x) = self.sync() {
            self.notes
                .push(format!("flushing the drive's buffer failed: {x}"));
        }
        let _ = wait(self.t, self.o, "close", ev);
        match e {
            Some(e) => End::Failed(e),
            None => End::Stopped,
        }
    }

    fn incremental(&mut self, ev: Emit) -> End {
        if let Err(e) = self.params(0, 5, 8, self.plan.close) {
            return End::Failed(e);
        }
        self.sequential_track(ev, b::CLOSE_SESSION)
    }

    fn sequential(&mut self, ev: Emit) -> End {
        let fin = if self.plan.medium == Medium::BdR {
            b::FINALIZE_BD_R
        } else {
            b::FINALIZE_DVD_PLUS_R
        };
        self.sequential_track(ev, fin)
    }

    /// One track at the next writable address, closed; then the session
    /// closed with `finalize` (or CLOSE SESSION for multisession).
    fn sequential_track(&mut self, ev: Emit, finalize: u8) -> End {
        let (track_no, nwa) = match open_track(self.t) {
            Ok(x) => x,
            Err(e) => return End::Failed(e),
        };
        ev(Event::Phase {
            phase: "write",
            detail: format!("track {track_no} at {nwa}"),
        });
        let align = self.plan.medium.alignment();
        let end = self.write_track(0, nwa, 0, align, ev);
        if !matches!(end, End::Done) {
            let notes = self.salvage(track_no, ev);
            self.notes.extend(notes);
            return end;
        }
        if let Err(e) = self.sync() {
            return End::Failed(e);
        }
        if let Err(e) = self.close(b::CLOSE_TRACK, track_no, ev) {
            return End::Failed(e);
        }
        let f = match self.plan.close {
            CloseMode::NoClose => return End::Done,
            CloseMode::Multisession => b::CLOSE_SESSION,
            CloseMode::Finalize => finalize,
        };
        match self.close(f, 0, ev) {
            Ok(()) => End::Done,
            Err(e) => End::Failed(e),
        }
    }

    fn dvd_dao(&mut self, ev: Emit) -> End {
        if let Err(e) = self.params(2, 5, 8, CloseMode::Finalize) {
            return End::Failed(e);
        }
        let blocks = self.plan.write_blocks;
        ev(Event::Phase {
            phase: "reserve",
            detail: format!("{blocks} blocks"),
        });
        if let Err(e) = write_cmd(
            self.t,
            self.pol,
            "RESERVE TRACK",
            &b::reserve_track(u32::try_from(blocks).unwrap_or(u32::MAX)),
            &[],
        ) {
            return End::Failed(e);
        }
        ev(Event::Phase {
            phase: "write",
            detail: "disc at once from 0".into(),
        });
        let align = self.plan.medium.alignment();
        match self.write_track(0, 0, 0, align, ev) {
            End::Done => {}
            End::Stopped => return self.sao_abort(ev, None),
            End::Failed(e) => return self.sao_abort(ev, Some(e)),
        }
        if let Err(e) = self.sync() {
            return End::Failed(e);
        }
        match wait(self.t, self.o, "close", ev) {
            Ok(()) => End::Done,
            Err(e) => End::Failed(e),
        }
    }

    fn random(&mut self, ev: Emit) -> End {
        ev(Event::Phase {
            phase: "write",
            detail: "from 0".into(),
        });
        let align = self.plan.medium.alignment();
        let end = self.write_track(0, 0, 0, align, ev);
        if let Err(e) = self.sync() {
            self.notes
                .push(format!("flushing the drive's buffer failed: {e}"));
        }
        end
    }
}

/// Block `lba` of a session-at-once program as written without an offset:
/// the source's pregap and user data, zeros elsewhere. False when no track
/// covers `lba`.
fn sao_block<D: ProgramData + ?Sized>(
    spans: &[cue::Span],
    data: &mut D,
    lba: i64,
    out: &mut [u8],
) -> Result<bool, Error> {
    let Some(span) = spans.iter().find(|s| s.pregap_lba <= lba && lba < s.end) else {
        out.fill(0);
        return Ok(false);
    };
    let rel = lba - span.start;
    if (rel < 0 && rel >= -i64::from(span.source_pregap)) || (rel >= 0 && lba < span.data_end) {
        data.block(span.track, rel, out)?;
    } else {
        out.fill(0);
    }
    Ok(true)
}

/// `[first, end)` LBAs of the run of adjacent audio tracks holding program
/// track `track` (pregaps included).
fn audio_run(spans: &[cue::Span], track: usize) -> (i64, i64) {
    let Some(i) = spans.iter().position(|s| s.track == track) else {
        return (0, 0);
    };
    let audio = |k: usize| spans[k].kind == TrackKind::Audio;
    let mut a = i;
    while a > 0 && audio(a - 1) && spans[a - 1].end == spans[a].pregap_lba {
        a -= 1;
    }
    let mut b = i;
    while b + 1 < spans.len() && audio(b + 1) && spans[b].end == spans[b + 1].pregap_lba {
        b += 1;
    }
    (spans[a].pregap_lba, spans[b].end)
}

fn disc_state<T: Transport + ?Sized>(t: &mut T) -> Option<DiscState> {
    let p = probe::probe(t).ok()?;
    if p.medium == Medium::None {
        return Some(DiscState {
            disc_status: 0,
            last_session_state: 0,
            sessions: 0,
            sessions_closed: 0,
            open_session: false,
            appendable: false,
            description: "no disc in the drive (was the tray opened?): its state is unknown".into(),
        });
    }
    Some(DiscState {
        disc_status: p.disc_status,
        last_session_state: p.last_session_state,
        sessions: p.sessions,
        sessions_closed: p.sessions_closed,
        open_session: p.open_session,
        appendable: p.is_appendable(),
        description: p.describe(),
    })
}

fn summary(plan: &Plan, end: &End, tracks: &[WrittenTrack], disc: Option<&DiscState>) -> String {
    let written: u64 = tracks.iter().map(|t| t.written).sum();
    let total: u64 = tracks.iter().map(|t| t.blocks).sum();
    let state = disc.map_or(
        "the drive did not report the disc's state".to_string(),
        |d| d.description.clone(),
    );
    if plan.simulate {
        let how = if matches!(end, End::Done) {
            "completed"
        } else {
            "stopped"
        };
        return match disc {
            Some(d) if d.description.starts_with(SIMULATED) => format!(
                "simulation {how}: nothing was recorded; the drive shows the simulated layout \
                 until the disc is reloaded (reload the tray: --reload, or eject and close it, \
                 then `burn DEVICE --info`)"
            ),
            _ => format!("simulation {how}: nothing was recorded ({state})"),
        };
    }
    match end {
        End::Done => format!("burn completed: {written} blocks written; {state}"),
        _ => {
            let how = if matches!(end, End::Stopped) {
                "stopped"
            } else {
                "failed"
            };
            let damaged = disc.is_some_and(|d| d.last_session_state == 2);
            let what = match plan.strategy {
                Strategy::CdSao | Strategy::DvdDao if damaged || written > 0 => {
                    "a session/disc-at-once recording cannot be stopped cleanly: the disc is not \
                     usable"
                        .to_string()
                        + if plan.medium.blankable() { " (--blank makes it blank again)" } else { "" }
                }
                Strategy::CdSao | Strategy::DvdDao => "nothing was recorded".to_string(),
                Strategy::Random => {
                    "the disc holds a partial image: the first blocks are new, the rest is what was \
                     there before"
                        .to_string()
                }
                _ => "the partial track was closed; its files are incomplete".to_string(),
            };
            format!("burn {how} after {written} of {total} blocks: {what}; {state}")
        }
    }
}

/// How the disc description begins when the drive reports something else
/// after a simulation than before it.
pub const SIMULATED: &str = "as reported after the simulation, not the real state";

fn prepare<T: Transport + ?Sized>(
    t: &mut T,
    pol: Policy,
    o: &Options,
    what: Prepare,
    ev: Emit,
) -> Result<(), Error> {
    match what {
        Prepare::None => Ok(()),
        Prepare::Blank { full } => blank(t, pol, full, o, ev),
        Prepare::Format { format_type } => format(t, pol, format_type, o, ev),
    }
}

/// Burns `program` (its blocks from `data`) to the medium in the drive
/// under `pol` (which must be [`Policy::WriteMedium`]). `stop` is checked
/// between WRITE commands. A plan that is refused, and errors before the
/// first write, return `Err`; once writing has begun the result is an
/// [`Outcome`] that says how far it got and what state the disc is in.
pub fn burn<T: Transport + ?Sized, D: ProgramData + ?Sized>(
    t: &mut T,
    pol: Policy,
    program: &Program,
    data: &mut D,
    o: &Options,
    stop: &StopFlag,
    ev: Emit,
) -> Result<Outcome, Error> {
    if pol != Policy::WriteMedium {
        return Err(Error::refused(
            "burning needs the write-medium policy (the --write flag and a confirmation)",
        ));
    }
    let mut p = probe::probe(t)?;
    let mut pl = plan::plan(&p, program, o)?;
    let mut notes = pl.notes.clone();
    if pl.prepare != Prepare::None {
        prepare(t, pol, o, pl.prepare, ev)?;
        p = probe::probe(t)?;
        let again = Options {
            erase: false,
            ..o.clone()
        };
        pl = plan::plan(&p, program, &again)?;
        if pl.prepare != Prepare::None {
            return Err(Error {
                kind: ErrorKind::Device,
                message: format!(
                    "the medium is still not ready to write after preparing it ({})",
                    p.describe()
                ),
            });
        }
    }
    if stop.load(Ordering::Relaxed) {
        return Err(Error {
            kind: ErrorKind::Cancelled,
            message: "stopped before writing; the disc is unchanged".into(),
        });
    }
    for n in &pl.notes {
        ev(Event::Note { message: n.clone() });
    }
    if let Some(kbps) = pl.speed_kbps {
        let r = if p.medium.is_cd() {
            let k = u16::try_from(kbps).unwrap_or(u16::MAX);
            t.mmc_write(pol, &b::set_write_speed(0xffff, k), &[])
        } else {
            let end = u32::try_from(p.free_blocks.max(1) - 1).unwrap_or(u32::MAX);
            let d = b::write_streaming_descriptor(0, end, kbps);
            t.mmc_write(pol, &b::set_write_streaming(), &d)
        };
        if let Err(e) = r {
            notes.push(format!(
                "the drive did not take the write speed ({e}); it chooses"
            ));
        }
    }
    if o.opc && matches!(p.medium.method(), Method::Cd | Method::DvdMinusSequential) {
        ev(Event::Phase {
            phase: "calibrate",
            detail: "optimum power calibration".into(),
        });
        if let Err(e) = t.mmc_write(pol, &b::send_opc(), &[]) {
            if probe::is_sense(&e, 5, 0x20) || probe::is_sense(&e, 5, 0x24) {
                notes.push("the drive does no power calibration on request".into());
            } else {
                return Err(Error {
                    kind: ErrorKind::Device,
                    message: format!(
                        "power calibration failed ({e}); nothing was written; try another disc or \
                         a lower --speed"
                    ),
                });
            }
        }
    }
    let total = pl.write_blocks;
    let before = (p.disc_status, p.sessions, p.free_blocks, p.next_writable);
    let mut bu = Burner {
        t,
        pol,
        o,
        stop,
        data,
        program,
        plan: pl.clone(),
        probe: p,
        caps: None,
        tracks: Vec::new(),
        progress: (0, total),
        notes: Vec::new(),
    };
    let end = bu.run(ev);
    notes.append(&mut bu.notes);
    let tracks = std::mem::take(&mut bu.tracks);
    let mut disc = disc_state(bu.t);
    let mut reload_advised = false;
    if pl.simulate {
        // Nothing was recorded, so a disc that now reads differently shows
        // the drive's simulated state, not the medium.
        if let (Some(d), Ok(after)) = (disc.as_mut(), probe::probe(bu.t)) {
            if (
                after.disc_status,
                after.sessions,
                after.free_blocks,
                after.next_writable,
            ) != before
            {
                reload_advised = true;
                d.description = format!("{SIMULATED}: {}", d.description);
                notes.push(
                    "the drive reports the simulated layout until the disc is reloaded; nothing \
                     was recorded"
                        .into(),
                );
            }
        }
    }
    let state = summary(&pl, &end, &tracks, disc.as_ref());
    Ok(Outcome {
        completed: matches!(end, End::Done),
        cancelled: matches!(end, End::Stopped),
        simulated: pl.simulate,
        blocks_written: tracks.iter().map(|t| t.written).sum(),
        tracks,
        error: match end {
            End::Failed(e) => Some(e.message),
            _ => None,
        },
        disc,
        state,
        reload_advised,
        notes,
        plan: pl,
    })
}

/// Blanks a CD-RW or DVD-RW (minimal, or `full`).
pub fn blank<T: Transport + ?Sized>(
    t: &mut T,
    pol: Policy,
    full: bool,
    o: &Options,
    ev: Emit,
) -> Result<(), Error> {
    ev(Event::Phase {
        phase: "blank",
        detail: if full {
            "full".into()
        } else {
            "minimal".into()
        },
    });
    let ty = if full {
        b::BLANK_FULL
    } else {
        b::BLANK_MINIMAL
    };
    write_cmd(t, pol, "BLANK", &b::blank(true, ty, 0), &[])?;
    wait(t, o, "blank", ev)
}

/// The formattable capacity for `format_type`: (blocks, type parameter).
fn format_descriptor<T: Transport + ?Sized>(t: &mut T, format_type: u8) -> Option<(u32, u32)> {
    let d = burn_query(
        t,
        "READ FORMAT CAPACITIES",
        &b::read_format_capacities(252),
        252,
    )
    .ok()?;
    let len = usize::from(*d.get(3)?);
    let end = (4 + len).min(d.len());
    d.get(12..end)?.as_chunks::<8>().0.iter().find_map(|x| {
        (x[4] >> 2 == format_type).then(|| {
            (
                u32::from_be_bytes([x[0], x[1], x[2], x[3]]),
                u32::from_be_bytes([0, x[5], x[6], x[7]]),
            )
        })
    })
}

/// Formats a DVD+RW, DVD-RAM, BD-RE or DVD-RW (restricted overwrite) with
/// `format_type`, at the capacity the drive offers for it.
pub fn format<T: Transport + ?Sized>(
    t: &mut T,
    pol: Policy,
    format_type: u8,
    o: &Options,
    ev: Emit,
) -> Result<(), Error> {
    let (blocks, param) = format_descriptor(t, format_type).ok_or_else(|| {
        Error::refused(format!(
            "the drive offers no format type {format_type:02x}h for this medium"
        ))
    })?;
    ev(Event::Phase {
        phase: "format",
        detail: format!("type {format_type:02x}h, {blocks} blocks"),
    });
    let list = b::format_list(true, blocks, format_type, param);
    write_cmd(t, pol, "FORMAT UNIT", &b::format_unit(), &list)?;
    wait(t, o, "format", ev)
}
