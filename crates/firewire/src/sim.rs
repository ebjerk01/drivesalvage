// SPDX-License-Identifier: GPL-3.0-or-later
//! A simulated DV camcorder on a simulated bus, for tests and demonstrations.
//!
//! [`SimBus`] implements [`Bus`] with a virtual clock: waiting, AV/C
//! transactions and received packets advance simulated time, so an hour of
//! tape "plays" as fast as frames can be generated. The tape content comes
//! from a [`TapeMedia`] (the DV crate provides a synthetic tape with scenes,
//! blank stretches and damage).
//!
//! # Assumptions (to be checked on real camcorders)
//!
//! - The camera answers STATUS commands at once with STABLE and transport
//!   control with ACCEPTED (optionally INTERIM first, [`SimConfig::interim`]).
//! - TRANSPORT STATE: the response opcode is the transport mode (PLAY C3h,
//!   WIND C4h, LOAD MEDIUM C1h without a cassette) and operand 0 the state.
//! - TIME CODE status reports the position under the head, also while
//!   winding; blank tape reports FFh bytes. [`SimConfig::timecode_status`] can
//!   turn it off (NOT IMPLEMENTED), as some cameras do.
//! - MEDIUM INFO: cassette type 31h with a cassette, 60h without (the codes
//!   we expect from the tape subunit specification; real cameras will tell).
//! - Output plug 0: on-line, S100, payload 122 quadlets (PAL) or 122 (NTSC:
//!   the same packet size, fewer packets per frame). A "self-broadcasting"
//!   camera sets the broadcast connection on channel 63 by itself;
//!   otherwise it transmits only once a point-to-point connection exists.
//!   A bus reset clears point-to-point connections (IEC 61883-1).
//! - Starting PLAY from stop takes [`SimConfig::load_delay_s`] before the
//!   first frame (the drum spins up, the tape is threaded). Winding runs at
//!   [`SimConfig::wind_speed`] times play speed after a half-second ramp, and
//!   stops at either end of the tape. PLAY at the end of the tape stops.
//! - DV packets: one 480-byte data block (six DIF blocks) per packet, 300
//!   per PAL frame and 250 per NTSC frame, with empty (header-only) packets
//!   filling the remaining cycles (8000 cycles per second). HDV: two source
//!   packets per isochronous packet.
//!
//! Provenance: original code: a model of a camcorder as the AV/C Tape
//! Recorder/Player Subunit specification and IEC 61883-1 describe it, with the
//! assumptions above still to be checked on real cameras.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::Duration;

use crate::avc::{ctype, opcode, play, response, subunit, to_bcd, wind, Frame, TimeCode};
use crate::bus::{Bus, BusError, IsoEvent, IsoPacket, NodeInfo, CONFIG_ROM, CONFIG_ROM_END, OMPR};
use crate::cip::{Cip, DBS_MPEG2_TS, DBS_SD_DVCR, FMT_DVCR, FMT_MPEG2_TS, SYT_NONE};
use crate::cmp::Pcr;
use crate::rom;

/// What is on the simulated tape.
pub trait TapeMedia {
    /// 625/50 (PAL) or 525/60 (NTSC).
    fn pal(&self) -> bool;
    /// An HDV (MPEG-2 TS) tape instead of DV.
    fn hdv(&self) -> bool {
        false
    }
    /// Length in frames.
    fn len_frames(&self) -> u64;
    /// The frame at `pos` as the camera outputs it on its `read`-th playback
    /// of that frame (0 first): a DIF frame for DV, the transport stream
    /// bytes of one frame period for HDV (a multiple of 188).
    fn frame(&mut self, pos: u64, read: u32) -> Vec<u8>;
    /// The time code at `pos` (None on blank tape).
    fn time_code(&self, pos: u64) -> Option<TimeCode>;
    /// Data packets of this frame lost on the bus on this read.
    fn lost_packets(&mut self, _pos: u64, _read: u32) -> Vec<usize> {
        Vec::new()
    }
}

/// How the simulated camera behaves.
#[derive(Debug, Clone)]
pub struct SimConfig {
    pub vendor: String,
    pub model: String,
    pub vendor_id: u32,
    pub guid: u64,
    /// The camera broadcasts on channel 63 by itself.
    pub self_broadcast: bool,
    /// Control commands are answered INTERIM, then ACCEPTED.
    pub interim: bool,
    /// TIME CODE status is implemented.
    pub timecode_status: bool,
    /// A cassette is inserted.
    pub tape_loaded: bool,
    /// Seconds from PLAY (from stop) to the first frame.
    pub load_delay_s: f64,
    /// Wind speed in multiples of play speed.
    pub wind_speed: f64,
    /// Bus resets at these bus times (seconds).
    pub bus_resets_at: Vec<f64>,
    /// Start position on the tape (frames).
    pub start_pos: u64,
    /// Session seed: mixed into the read count so separate processes do not
    /// replay identical damage.
    pub session: u32,
}

impl Default for SimConfig {
    fn default() -> Self {
        SimConfig {
            vendor: "DSTEST".into(),
            model: "SIMULATED DV CAMCORDER".into(),
            vendor_id: 0x00_D5_7E,
            guid: 0x00D5_7E00_0000_0001,
            self_broadcast: true,
            interim: false,
            timecode_status: true,
            tape_loaded: true,
            load_delay_s: 1.2,
            wind_speed: 25.0,
            bus_resets_at: Vec::new(),
            start_pos: 0,
            session: 0,
        }
    }
}

/// Counters for tests.
#[derive(Debug, Clone, Default)]
pub struct SimStats {
    /// Every AV/C command received, as (ctype, subunit, opcode, operand 0).
    pub commands: Vec<(u8, u8, u8, u8)>,
    /// Commands that would change the tape or the camera (RECORD, INPUT
    /// SIGNAL MODE control, LOAD MEDIUM, POWER, vendor-dependent): must stay 0.
    pub forbidden: usize,
    /// oPCR locks applied.
    pub pcr_locks: usize,
    /// Frames emitted, per position.
    pub frames_emitted: u64,
    /// Bus resets delivered.
    pub bus_resets: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mech {
    Stopped,
    /// Playing forward; frames flow from `ready_at` (bus seconds).
    Play {
        ready_at: f64,
    },
    Pause,
    Reverse,
    /// Winding; `dir` +1 forward, -1 back.
    Wind {
        dir: i8,
        since: f64,
    },
}

const LOCAL: &str = "sim:0";
const CAMERA: &str = "sim:1";
/// Cycles per second on the bus.
const CYCLES: f64 = 8000.0;
const BANDWIDTH_TOTAL: u32 = 4915;

/// The simulated bus with one camcorder.
pub struct SimBus {
    cfg: SimConfig,
    tape: Box<dyn TapeMedia>,
    now: f64,
    mech: Mech,
    /// Position in frames (fractional while winding).
    pos: f64,
    opcr: Pcr,
    generation: u32,
    pending: VecDeque<Vec<u8>>,
    reads: HashMap<u64, u32>,
    iso_channel: Option<u8>,
    dbc: u8,
    used_channels: BTreeSet<u8>,
    bandwidth_left: u32,
    resets: VecDeque<f64>,
    pub stats: SimStats,
}

impl SimBus {
    pub fn new(cfg: SimConfig, tape: Box<dyn TapeMedia>) -> SimBus {
        let payload = if tape.hdv() { 2 * 48 + 2 } else { 122 };
        let opcr = Pcr::new(true, cfg.self_broadcast, 0, 63, 0, 0, payload);
        let pos = cfg.start_pos.min(tape.len_frames()) as f64;
        let resets = cfg.bus_resets_at.iter().copied().collect();
        SimBus {
            cfg,
            tape,
            now: 0.0,
            mech: Mech::Stopped,
            pos,
            opcr,
            generation: 1,
            pending: VecDeque::new(),
            reads: HashMap::new(),
            iso_channel: None,
            dbc: 0,
            used_channels: BTreeSet::new(),
            bandwidth_left: BANDWIDTH_TOTAL,
            resets,
            stats: SimStats::default(),
        }
    }

    fn fps(&self) -> f64 {
        if self.tape.pal() {
            25.0
        } else {
            30000.0 / 1001.0
        }
    }

    /// Current tape position in frames.
    pub fn position(&self) -> u64 {
        self.pos.max(0.0) as u64
    }

    /// Whether the transport is playing forward.
    pub fn is_playing(&self) -> bool {
        matches!(self.mech, Mech::Play { .. })
    }

    fn end(&self) -> f64 {
        self.tape.len_frames() as f64
    }

    /// Advance the mechanism by `dt` seconds.
    fn advance(&mut self, dt: f64) {
        let t0 = self.now;
        self.now += dt;
        let fps = self.fps();
        match self.mech {
            Mech::Play { ready_at } => {
                let moving = (self.now - t0.max(ready_at)).max(0.0);
                self.pos += moving * fps;
                if self.pos >= self.end() {
                    self.pos = self.end();
                    self.mech = Mech::Stopped;
                }
            }
            Mech::Reverse => {
                self.pos -= dt * fps;
                if self.pos <= 0.0 {
                    self.pos = 0.0;
                    self.mech = Mech::Stopped;
                }
            }
            Mech::Wind { dir, since } => {
                // Half speed for the first half second.
                let ramp_end = since + 0.5;
                let slow = (ramp_end.min(self.now) - t0.max(since)).max(0.0);
                let fast = (self.now - t0.max(ramp_end)).max(0.0);
                let frames = (slow * 0.5 + fast) * self.cfg.wind_speed * fps;
                self.pos += f64::from(dir) * frames;
                if self.pos <= 0.0 {
                    self.pos = 0.0;
                    self.mech = Mech::Stopped;
                } else if self.pos >= self.end() {
                    self.pos = self.end();
                    self.mech = Mech::Stopped;
                }
            }
            Mech::Stopped | Mech::Pause => {}
        }
    }

    fn transmitting_channel(&self) -> Option<u8> {
        let ready = matches!(self.mech, Mech::Play { ready_at } if self.now >= ready_at);
        (ready && self.opcr.connected()).then(|| self.opcr.channel())
    }

    fn forbidden(op: u8, code: u8) -> bool {
        code == ctype::CONTROL
            && matches!(
                op,
                opcode::RECORD
                    | opcode::INPUT_SIGNAL_MODE
                    | opcode::LOAD_MEDIUM
                    | opcode::POWER
                    | opcode::VENDOR_DEPENDENT
            )
    }

    fn respond(&mut self, f: &Frame) -> Vec<Frame> {
        let ok = |code: u8, ops: &[u8]| Frame::new(code, f.subunit, f.opcode, ops);
        let not_impl = vec![ok(response::NOT_IMPLEMENTED, &f.operands)];
        if f.code == ctype::SPECIFIC_INQUIRY || f.code == ctype::GENERAL_INQUIRY {
            let known =
                matches!(f.opcode, opcode::PLAY | opcode::WIND) && f.subunit == subunit::TAPE;
            return vec![ok(
                if known {
                    response::STABLE
                } else {
                    response::NOT_IMPLEMENTED
                },
                &f.operands,
            )];
        }
        match (f.code, f.subunit, f.opcode) {
            (ctype::STATUS, subunit::UNIT, opcode::UNIT_INFO) => {
                let c = self.cfg.vendor_id;
                vec![ok(
                    response::STABLE,
                    &[
                        0x07,
                        subunit::TAPE,
                        (c >> 16) as u8,
                        (c >> 8) as u8,
                        c as u8,
                    ],
                )]
            }
            (ctype::STATUS, subunit::UNIT, opcode::SUBUNIT_INFO) => {
                vec![ok(
                    response::STABLE,
                    &[0x07, subunit::TAPE, subunit::CAMERA, 0xFF, 0xFF],
                )]
            }
            (ctype::STATUS, subunit::UNIT, opcode::PLUG_INFO) => {
                vec![ok(response::STABLE, &[0, 1, 1, 0, 0])]
            }
            (ctype::STATUS, subunit::TAPE, opcode::TRANSPORT_STATE) => {
                let (op, st) = if !self.cfg.tape_loaded {
                    (opcode::LOAD_MEDIUM, 0x60)
                } else {
                    match self.mech {
                        Mech::Stopped => (opcode::WIND, wind::STOP),
                        Mech::Play { .. } => (opcode::PLAY, play::FORWARD),
                        Mech::Pause => (opcode::PLAY, play::FORWARD_PAUSE),
                        Mech::Reverse => (opcode::PLAY, play::REVERSE),
                        Mech::Wind { dir: 1, .. } => (opcode::WIND, wind::FAST_FORWARD),
                        Mech::Wind { .. } => (opcode::WIND, wind::REWIND),
                    }
                };
                vec![Frame::new(response::STABLE, f.subunit, op, &[st])]
            }
            (ctype::STATUS, subunit::TAPE, opcode::TIME_CODE) if self.cfg.timecode_status => {
                let tc = if self.cfg.tape_loaded {
                    self.tape.time_code(
                        self.position()
                            .min(self.tape.len_frames().saturating_sub(1)),
                    )
                } else {
                    None
                };
                let b = match tc {
                    Some(t) => [0x71, to_bcd(t.h), to_bcd(t.m), to_bcd(t.s), to_bcd(t.f)],
                    None => [0x71, 0xFF, 0xFF, 0xFF, 0xFF],
                };
                vec![ok(response::STABLE, &b)]
            }
            (ctype::STATUS, subunit::TAPE, opcode::MEDIUM_INFO) => {
                let b = if self.cfg.tape_loaded {
                    [0x31, 0x30]
                } else {
                    [0x60, 0x7F]
                };
                vec![ok(response::STABLE, &b)]
            }
            (ctype::STATUS, subunit::TAPE, opcode::OUTPUT_SIGNAL_MODE) => {
                let m = match (self.tape.hdv(), self.tape.pal()) {
                    (false, true) => 0x80,
                    (false, false) => 0x00,
                    (true, true) => 0x90,
                    (true, false) => 0x10,
                };
                vec![ok(response::STABLE, &[m])]
            }
            (ctype::CONTROL, subunit::TAPE, opcode::PLAY | opcode::WIND) => {
                if !self.cfg.tape_loaded {
                    return vec![ok(response::REJECTED, &f.operands)];
                }
                let m = f.operand(0);
                let new = match (f.opcode, m) {
                    (opcode::PLAY, play::FORWARD | play::X1_FORWARD) => match self.mech {
                        Mech::Play { .. } => self.mech,
                        Mech::Pause => Mech::Play {
                            ready_at: self.now + 0.1,
                        },
                        _ => Mech::Play {
                            ready_at: self.now + self.cfg.load_delay_s,
                        },
                    },
                    (opcode::PLAY, play::FORWARD_PAUSE | play::REVERSE_PAUSE) => Mech::Pause,
                    (opcode::PLAY, play::REVERSE | play::X1_REVERSE) => Mech::Reverse,
                    (opcode::PLAY, play::NEXT_FRAME) => {
                        self.pos = (self.pos.floor() + 1.0).min(self.end());
                        Mech::Pause
                    }
                    (opcode::PLAY, play::PREVIOUS_FRAME) => {
                        self.pos = (self.pos.floor() - 1.0).max(0.0);
                        Mech::Pause
                    }
                    (opcode::PLAY, play::FASTEST_FORWARD) | (opcode::WIND, wind::FAST_FORWARD) => {
                        Mech::Wind {
                            dir: 1,
                            since: self.now,
                        }
                    }
                    (opcode::PLAY, play::FASTEST_REVERSE)
                    | (opcode::WIND, wind::REWIND | wind::HIGH_SPEED_REWIND) => Mech::Wind {
                        dir: -1,
                        since: self.now,
                    },
                    (opcode::WIND, wind::STOP) => Mech::Stopped,
                    _ => return not_impl,
                };
                // At an end, winding further does nothing.
                self.mech = match new {
                    Mech::Wind { dir: -1, .. } if self.pos <= 0.0 => Mech::Stopped,
                    Mech::Wind { dir: 1, .. } if self.pos >= self.end() => Mech::Stopped,
                    other => other,
                };
                let fin = ok(response::ACCEPTED, &f.operands);
                if self.cfg.interim {
                    vec![ok(response::INTERIM, &f.operands), fin]
                } else {
                    vec![fin]
                }
            }
            _ => not_impl,
        }
    }

    fn check_reset(&mut self) -> Option<u32> {
        if self.resets.front().is_some_and(|&t| self.now >= t) {
            self.resets.pop_front();
            self.generation += 1;
            self.opcr = self.opcr.with_p2p(0);
            self.stats.bus_resets += 1;
            return Some(self.generation);
        }
        None
    }

    fn packetize(&mut self, pos: u64, channel: u8) -> Vec<IsoPacket> {
        let read = {
            let r = self.reads.entry(pos).or_insert(0);
            *r += 1;
            (*r - 1).wrapping_add(self.cfg.session.wrapping_mul(1000))
        };
        let data = self.tape.frame(pos, read);
        let lost: BTreeSet<usize> = self.tape.lost_packets(pos, read).into_iter().collect();
        self.stats.frames_emitted += 1;
        let pal = self.tape.pal();
        let hdv = self.tape.hdv();
        let cycles = (CYCLES / self.fps()).round() as usize;
        let mut out = Vec::with_capacity(cycles);
        let mut cycle = 0u16;
        let mut push = |payload: Vec<u8>, out: &mut Vec<IsoPacket>| {
            out.push(IsoPacket {
                cycle,
                channel,
                tag: 1,
                sy: 0,
                payload,
            });
            cycle = (cycle + 1) % 8000;
        };
        if hdv {
            let sps: Vec<&[u8]> = data.chunks(188).filter(|c| c.len() == 188).collect();
            let packets = sps.chunks(2).collect::<Vec<_>>();
            let empties = cycles.saturating_sub(packets.len());
            let np = packets.len().max(1);
            for (i, group) in packets.iter().enumerate() {
                let cip = Cip {
                    sid: 1,
                    dbs: DBS_MPEG2_TS,
                    fn_: 3,
                    qpc: 0,
                    sph: true,
                    dbc: self.dbc,
                    fmt: FMT_MPEG2_TS,
                    fdf: 0,
                    syt: 0,
                };
                self.dbc = self.dbc.wrapping_add(8 * group.len() as u8);
                if lost.contains(&i) {
                    continue;
                }
                let mut p = cip.encode().to_vec();
                for sp in group.iter() {
                    p.extend_from_slice(&((out.len() as u32 % 8000) << 12).to_be_bytes());
                    p.extend_from_slice(sp);
                }
                push(p, &mut out);
                if (i + 1) * empties / np > i * empties / np {
                    let mut e = cip.encode();
                    e[3] = self.dbc;
                    push(e.to_vec(), &mut out);
                }
            }
            return out;
        }
        let blocks: Vec<&[u8]> = data.chunks(480).collect();
        let empties = cycles.saturating_sub(blocks.len());
        let nb = blocks.len().max(1);
        for (i, b) in blocks.iter().enumerate() {
            let cip = Cip {
                sid: 1,
                dbs: DBS_SD_DVCR,
                fn_: 0,
                qpc: 0,
                sph: false,
                dbc: self.dbc,
                fmt: FMT_DVCR,
                fdf: if pal { 0x80 } else { 0x00 },
                syt: if i == 0 { 0x1000 } else { SYT_NONE },
            };
            self.dbc = self.dbc.wrapping_add(1);
            if !lost.contains(&i) {
                let mut p = cip.encode().to_vec();
                p.extend_from_slice(b);
                push(p, &mut out);
            }
            if (i + 1) * empties / nb > i * empties / nb {
                let mut e = Cip {
                    dbc: self.dbc,
                    syt: SYT_NONE,
                    ..cip
                }
                .encode()
                .to_vec();
                e.truncate(8);
                push(e, &mut out);
            }
        }
        out
    }

    fn camera_node(&self) -> NodeInfo {
        NodeInfo {
            path: CAMERA.into(),
            node_id: 0xFFC1,
            local: false,
            generation: self.generation,
            card: 0,
            rom: rom::build(
                self.cfg.guid,
                self.cfg.vendor_id,
                &self.cfg.vendor,
                0x1,
                &self.cfg.model,
            ),
        }
    }

    fn want_camera(&self, node: &str) -> Result<(), BusError> {
        if node == CAMERA {
            Ok(())
        } else {
            Err(BusError::NoDevice(node.into()))
        }
    }
}

impl Bus for SimBus {
    fn nodes(&mut self) -> Result<Vec<NodeInfo>, BusError> {
        Ok(vec![
            NodeInfo {
                path: LOCAL.into(),
                node_id: 0xFFC0,
                local: true,
                generation: self.generation,
                card: 0,
                rom: rom::build(0x0011_0600_0000_0001, 0x001106, "DSTEST HOST", 0, "OHCI")
                    .into_iter()
                    .take(20)
                    .collect(),
            },
            self.camera_node(),
        ])
    }

    fn read_quadlet(&mut self, node: &str, addr: u64) -> Result<u32, BusError> {
        self.want_camera(node)?;
        self.advance(0.0005);
        if (CONFIG_ROM..CONFIG_ROM_END).contains(&addr) {
            let r = self.camera_node().rom;
            let i = (addr - CONFIG_ROM) as usize;
            return Ok(r
                .get(i..i + 4)
                .map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])));
        }
        match addr {
            OMPR => Ok(63 << 24 | 1),
            a if a == crate::bus::opcr(0) => Ok(self.opcr.0),
            _ => Err(BusError::Rcode(0x7)),
        }
    }

    fn lock_compare_swap(
        &mut self,
        node: &str,
        addr: u64,
        expect: u32,
        new: u32,
    ) -> Result<u32, BusError> {
        self.want_camera(node)?;
        self.advance(0.0005);
        if addr != crate::bus::opcr(0) {
            return Err(BusError::Rcode(0x7));
        }
        let old = self.opcr.0;
        if old == expect {
            self.opcr = Pcr(new);
            self.stats.pcr_locks += 1;
        }
        Ok(old)
    }

    fn fcp_transact(
        &mut self,
        node: &str,
        frame: &[u8],
        _timeout: Duration,
    ) -> Result<Vec<u8>, BusError> {
        self.want_camera(node)?;
        self.advance(0.002);
        let f = Frame::decode(frame).map_err(|e| BusError::Protocol(e.to_string()))?;
        self.stats
            .commands
            .push((f.code, f.subunit, f.opcode, f.operand(0)));
        if Self::forbidden(f.opcode, f.code) {
            self.stats.forbidden += 1;
        }
        let mut rs: VecDeque<Vec<u8>> = self.respond(&f).iter().map(Frame::encode).collect();
        let first = rs.pop_front().ok_or(BusError::Timeout("AV/C response"))?;
        self.pending = rs;
        Ok(first)
    }

    fn fcp_wait(&mut self, node: &str, _timeout: Duration) -> Result<Vec<u8>, BusError> {
        self.want_camera(node)?;
        self.advance(0.05);
        self.pending
            .pop_front()
            .ok_or(BusError::Timeout("AV/C final response"))
    }

    fn allocate_iso(&mut self, _node: &str, channels: u64, bandwidth: u32) -> Result<u8, BusError> {
        if bandwidth > self.bandwidth_left {
            return Err(BusError::Io("not enough isochronous bandwidth".into()));
        }
        let ch = (0..64u8)
            .find(|&c| channels >> c & 1 == 1 && !self.used_channels.contains(&c))
            .ok_or(BusError::Io("no free isochronous channel".into()))?;
        self.used_channels.insert(ch);
        self.bandwidth_left -= bandwidth;
        Ok(ch)
    }

    fn deallocate_iso(&mut self, _node: &str, channel: u8, bandwidth: u32) -> Result<(), BusError> {
        if self.used_channels.remove(&channel) {
            self.bandwidth_left = (self.bandwidth_left + bandwidth).min(BANDWIDTH_TOTAL);
        }
        Ok(())
    }

    fn iso_start(&mut self, node: &str, channel: u8, _max_payload: usize) -> Result<(), BusError> {
        self.want_camera(node)?;
        self.iso_channel = Some(channel);
        Ok(())
    }

    fn iso_read(&mut self, timeout: Duration) -> Result<IsoEvent, BusError> {
        let Some(listen) = self.iso_channel else {
            return Err(BusError::Io("isochronous reception not started".into()));
        };
        if let Some(g) = self.check_reset() {
            return Ok(IsoEvent::BusReset { generation: g });
        }
        let frame_s = 1.0 / self.fps();
        match self.transmitting_channel() {
            Some(ch) if ch == listen && self.pos < self.end() => {
                let pos = self.position();
                let pk = self.packetize(pos, ch);
                // The frame under the head was emitted: the tape moves on by
                // exactly one frame (no floating-point drift) and time by one
                // frame period. Only PLAY transmits, so no other mechanism
                // state needs advancing here.
                self.now += frame_s;
                self.pos = (pos + 1) as f64;
                if self.pos >= self.end() {
                    self.pos = self.end();
                    self.mech = Mech::Stopped;
                }
                Ok(IsoEvent::Packets(pk))
            }
            _ => {
                let t = timeout.as_secs_f64();
                // Wake up in time for a pending load or reset.
                let mut dt = t;
                if let Mech::Play { ready_at } = self.mech {
                    if ready_at > self.now {
                        dt = dt.min(ready_at - self.now + 1e-6);
                    }
                }
                if let Some(&r) = self.resets.front() {
                    if r > self.now {
                        dt = dt.min(r - self.now + 1e-6);
                    }
                }
                self.advance(dt.max(1e-6));
                Ok(IsoEvent::Idle)
            }
        }
    }

    fn iso_stop(&mut self) -> Result<(), BusError> {
        self.iso_channel = None;
        Ok(())
    }

    fn sleep(&mut self, d: Duration) {
        self.advance(d.as_secs_f64());
    }

    fn now(&self) -> Duration {
        Duration::from_secs_f64(self.now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unit::{Camcorder, ConnectionMode};
    use drivesalvage_core::Policy;

    struct Flat {
        n: u64,
    }

    impl TapeMedia for Flat {
        fn pal(&self) -> bool {
            true
        }
        fn len_frames(&self) -> u64 {
            self.n
        }
        fn frame(&mut self, pos: u64, _read: u32) -> Vec<u8> {
            vec![pos as u8; 144_000]
        }
        fn time_code(&self, pos: u64) -> Option<TimeCode> {
            Some(TimeCode::from_frames(pos as u32, 25))
        }
    }

    fn cam(bus: &mut SimBus, policy: Policy) -> Camcorder<'_, SimBus> {
        let node = bus.nodes().unwrap().into_iter().find(|n| !n.local).unwrap();
        Camcorder::new(bus, node, policy)
    }

    #[test]
    fn plays_rewinds_and_streams() {
        let mut bus = SimBus::new(
            SimConfig {
                self_broadcast: false,
                interim: true,
                start_pos: 500,
                ..SimConfig::default()
            },
            Box::new(Flat { n: 1000 }),
        );
        let mut c = cam(&mut bus, Policy::ReadOnlyWithTapeMotion);
        assert_eq!(c.unit_info().unwrap().unwrap().unit_type, 4);
        assert!(c.transport_state().unwrap().unwrap().is_stopped());
        assert_eq!(c.time_code().unwrap().unwrap().to_string(), "00:00:20:00");
        c.rewind().unwrap();
        for _ in 0..100 {
            c.sleep(Duration::from_millis(100));
            if c.transport_state().unwrap().unwrap().is_stopped() {
                break;
            }
        }
        assert_eq!(c.time_code().unwrap().unwrap().to_string(), "00:00:00:00");
        let conn = c.connect().unwrap();
        assert_eq!(conn.mode, ConnectionMode::PointToPoint);
        c.iso_start(&conn, 1024).unwrap();
        c.play().unwrap();
        let mut frames = 0;
        for _ in 0..200 {
            if let IsoEvent::Packets(p) = c.iso_read(Duration::from_millis(100)).unwrap() {
                assert_eq!(p.len(), 320);
                assert_eq!(p.iter().filter(|x| x.payload.len() == 488).count(), 300);
                frames += 1;
                if frames == 3 {
                    break;
                }
            }
        }
        assert_eq!(frames, 3);
        c.stop().unwrap();
        c.disconnect(&conn).unwrap();
        drop(c);
        assert_eq!(bus.opcr.p2p(), 0);
        assert_eq!(bus.stats.forbidden, 0);
        assert!(bus.used_channels.is_empty());
    }

    #[test]
    fn read_only_policy_sends_no_motion() {
        let mut bus = SimBus::new(SimConfig::default(), Box::new(Flat { n: 10 }));
        let mut c = cam(&mut bus, Policy::ReadOnly);
        assert!(c.play().is_err());
        assert!(c.connect().is_ok(), "broadcast: listening needs no lock");
        drop(c);
        assert!(bus.stats.commands.is_empty());
        assert_eq!(bus.stats.pcr_locks, 0);
    }

    #[test]
    fn no_tape_is_rejected() {
        let mut bus = SimBus::new(
            SimConfig {
                tape_loaded: false,
                ..SimConfig::default()
            },
            Box::new(Flat { n: 10 }),
        );
        let mut c = cam(&mut bus, Policy::ReadOnlyWithTapeMotion);
        let e = c.play().unwrap_err();
        assert!(e.to_string().contains("VCR/PLAY mode"), "{e}");
        assert_eq!(
            c.medium_info().unwrap().unwrap().tape_present(),
            Some(false)
        );
    }
}
