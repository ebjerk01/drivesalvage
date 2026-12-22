// SPDX-License-Identifier: GPL-3.0-or-later
//! A camcorder (AV/C tape unit) on a [`Bus`], with every operation checked
//! against the allow-list in [`crate::allow`] and the [`Policy`].
//!
//! This is the only interface the rest of drivesalvage uses. It never sends
//! RECORD, INPUT SIGNAL MODE control, LOAD MEDIUM or any unlisted command:
//! those are refused before the backend sees them.
//!
//! Provenance: AV/C transaction rules (a response within 100 ms; INTERIM
//! followed by the final response) from the AV/C General Specification 4.2;
//! connection management (overlay on an existing connection, point-to-point
//! establishment, re-establishment within one second of a bus reset) from IEC
//! 61883-1.

use std::time::Duration;

use drivesalvage_core::{Effect, Policy, Refused};
use serde::Serialize;

use crate::allow;
use crate::avc::{
    self, play, response, wind, Frame, MediumInfo, SubunitEntry, TimeCode, TransportState, UnitInfo,
};
use crate::bus::{opcr, Bus, BusError, IsoEvent, NodeInfo, OMPR};
use crate::cmp::{Mpr, Pcr};

/// What went wrong talking to a unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitError {
    /// The allow-list or policy refused the operation; nothing was sent.
    Refused(Refused),
    Bus(BusError),
    /// The unit answered a control command with something other than ACCEPTED.
    Avc {
        command: &'static str,
        response: u8,
    },
    Protocol(String),
}

impl std::fmt::Display for UnitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnitError::Refused(r) => write!(f, "{r} (nothing was sent)"),
            UnitError::Bus(e) => write!(f, "{e}"),
            UnitError::Avc { command, response } => write!(
                f,
                "the camcorder answered {command} with {} ",
                avc::response_name(*response)
            )
            .and_then(|_| match *response {
                response::REJECTED => {
                    write!(f, "(is the camera in VCR/PLAY mode with a tape inserted?)")
                }
                response::NOT_IMPLEMENTED => write!(f, "(this camera does not support it)"),
                _ => Ok(()),
            }),
            UnitError::Protocol(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for UnitError {}

impl From<Refused> for UnitError {
    fn from(r: Refused) -> Self {
        UnitError::Refused(r)
    }
}

impl From<BusError> for UnitError {
    fn from(e: BusError) -> Self {
        UnitError::Bus(e)
    }
}

/// One logged operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogEntry {
    /// Bus time in milliseconds.
    pub t_ms: u64,
    pub command: &'static str,
    pub effect: Effect,
    pub result: String,
}

/// How we receive the camcorder's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionMode {
    /// The unit already broadcasts; we only listen.
    Broadcast,
    /// We added ourselves to an existing point-to-point connection.
    Overlay,
    /// We established a point-to-point connection (channel and bandwidth
    /// reserved at the IRM).
    PointToPoint,
    /// No plug control: listen on a fixed channel (`--channel`), the camera's
    /// default broadcast channel 63 normally.
    Listen,
}

/// An output connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Connection {
    pub plug: u8,
    pub channel: u8,
    pub mode: ConnectionMode,
    /// Bandwidth units reserved by us (0 if none).
    pub bandwidth: u32,
}

/// Number of times a transaction is retried after a bus reset or timeout.
const RETRIES: u32 = 2;
/// How long a unit may take to answer (AV/C: 100 ms, generously more).
const AVC_TIMEOUT: Duration = Duration::from_millis(1000);
/// How long to wait for the final response after INTERIM.
const INTERIM_TIMEOUT: Duration = Duration::from_secs(10);

/// A checked handle to one AV/C unit.
pub struct Camcorder<'b, B: Bus + ?Sized> {
    bus: &'b mut B,
    node: NodeInfo,
    policy: Policy,
    log: Vec<LogEntry>,
}

impl<'b, B: Bus + ?Sized> Camcorder<'b, B> {
    pub fn new(bus: &'b mut B, node: NodeInfo, policy: Policy) -> Self {
        Camcorder {
            bus,
            node,
            policy,
            log: Vec::new(),
        }
    }

    pub fn node(&self) -> &NodeInfo {
        &self.node
    }

    pub fn policy(&self) -> Policy {
        self.policy
    }

    /// Every operation so far (the last 5000).
    pub fn log(&self) -> &[LogEntry] {
        &self.log
    }

    /// Take the log (for a work log written as we go).
    pub fn take_log(&mut self) -> Vec<LogEntry> {
        std::mem::take(&mut self.log)
    }

    fn note(&mut self, command: &'static str, effect: Effect, result: String) {
        if self.log.len() >= 5000 {
            self.log.drain(..1000);
        }
        self.log.push(LogEntry {
            t_ms: self.bus.now().as_millis() as u64,
            command,
            effect,
            result,
        });
    }

    /// Send an AV/C command (checked) and return the final response.
    pub fn avc(&mut self, cmd: &Frame) -> Result<Frame, UnitError> {
        let bytes = cmd.encode();
        let (entry, effect) = match allow::check_avc(&bytes, self.policy) {
            Ok(x) => x,
            Err(r) => {
                self.note(r.command, r.effect, "refused".into());
                return Err(r.into());
            }
        };
        let mut last = BusError::Timeout("AV/C command");
        for _ in 0..=RETRIES {
            let path = self.node.path.clone();
            let mut r = match self.bus.fcp_transact(&path, &bytes, AVC_TIMEOUT) {
                Ok(r) => r,
                Err(
                    e @ (BusError::BusReset
                    | BusError::Timeout(_)
                    | BusError::Rcode(0x12)
                    | BusError::Rcode(0x13)),
                ) => {
                    last = e;
                    self.bus.sleep(Duration::from_millis(50));
                    continue;
                }
                Err(e) => {
                    self.note(entry.name, effect, e.to_string());
                    return Err(e.into());
                }
            };
            let mut f = Frame::decode(&r).map_err(|e| UnitError::Protocol(e.to_string()))?;
            if f.code == response::INTERIM {
                r = self.bus.fcp_wait(&path, INTERIM_TIMEOUT)?;
                f = Frame::decode(&r).map_err(|e| UnitError::Protocol(e.to_string()))?;
            }
            if !f.is_response() || f.subunit != cmd.subunit {
                return Err(UnitError::Protocol(format!(
                    "response to {} does not match the command",
                    entry.name
                )));
            }
            self.note(entry.name, effect, avc::response_name(f.code).into());
            return Ok(f);
        }
        self.note(entry.name, effect, last.to_string());
        Err(last.into())
    }

    /// A control command that must be ACCEPTED.
    fn control(&mut self, cmd: Frame, name: &'static str) -> Result<(), UnitError> {
        let r = self.avc(&cmd)?;
        if r.code == response::ACCEPTED {
            Ok(())
        } else {
            Err(UnitError::Avc {
                command: name,
                response: r.code,
            })
        }
    }

    /// A status command; `None` if the unit does not implement it.
    fn status(&mut self, cmd: Frame) -> Result<Option<Frame>, UnitError> {
        let r = self.avc(&cmd)?;
        Ok((r.code == response::STABLE).then_some(r))
    }

    pub fn unit_info(&mut self) -> Result<Option<UnitInfo>, UnitError> {
        Ok(self
            .status(avc::unit_info())?
            .and_then(|r| avc::decode_unit_info(&r)))
    }

    pub fn subunits(&mut self) -> Result<Vec<SubunitEntry>, UnitError> {
        Ok(self
            .status(avc::subunit_info(0))?
            .and_then(|r| avc::decode_subunit_info(&r))
            .unwrap_or_default())
    }

    pub fn transport_state(&mut self) -> Result<Option<TransportState>, UnitError> {
        Ok(self
            .status(avc::transport_state())?
            .and_then(|r| TransportState::decode(&r)))
    }

    pub fn time_code(&mut self) -> Result<Option<TimeCode>, UnitError> {
        Ok(self
            .status(avc::time_code())?
            .and_then(|r| avc::decode_time_code(&r)))
    }

    pub fn medium_info(&mut self) -> Result<Option<MediumInfo>, UnitError> {
        Ok(self
            .status(avc::medium_info())?
            .and_then(|r| MediumInfo::decode(&r)))
    }

    pub fn output_signal_mode(&mut self) -> Result<Option<u8>, UnitError> {
        Ok(self
            .status(avc::output_signal_mode())?
            .map(|r| r.operand(0)))
    }

    pub fn play(&mut self) -> Result<(), UnitError> {
        self.control(avc::play(play::FORWARD), "PLAY")
    }
    pub fn pause(&mut self) -> Result<(), UnitError> {
        self.control(avc::play(play::FORWARD_PAUSE), "PAUSE")
    }
    pub fn reverse(&mut self) -> Result<(), UnitError> {
        self.control(avc::play(play::REVERSE), "PLAY REVERSE")
    }
    pub fn next_frame(&mut self) -> Result<(), UnitError> {
        self.control(avc::play(play::NEXT_FRAME), "NEXT FRAME")
    }
    pub fn previous_frame(&mut self) -> Result<(), UnitError> {
        self.control(avc::play(play::PREVIOUS_FRAME), "PREVIOUS FRAME")
    }
    pub fn stop(&mut self) -> Result<(), UnitError> {
        self.control(avc::wind(wind::STOP), "STOP")
    }
    pub fn rewind(&mut self) -> Result<(), UnitError> {
        self.control(avc::wind(wind::REWIND), "REWIND")
    }
    pub fn fast_forward(&mut self) -> Result<(), UnitError> {
        self.control(avc::wind(wind::FAST_FORWARD), "FAST FORWARD")
    }

    fn read(&mut self, addr: u64, name: &'static str) -> Result<u32, UnitError> {
        allow::check_read(addr, self.policy)?;
        let path = self.node.path.clone();
        let mut last = BusError::Timeout("quadlet read");
        for _ in 0..=RETRIES {
            match self.bus.read_quadlet(&path, addr) {
                Ok(v) => {
                    self.note(name, Effect::Read, format!("{v:08x}"));
                    return Ok(v);
                }
                Err(
                    e @ (BusError::BusReset | BusError::Timeout(_) | BusError::Rcode(0x12 | 0x13)),
                ) => {
                    last = e;
                    self.bus.sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(last.into())
    }

    pub fn read_ompr(&mut self) -> Result<Mpr, UnitError> {
        self.read(OMPR, "read oMPR").map(Mpr)
    }

    pub fn read_opcr(&mut self, plug: u8) -> Result<Pcr, UnitError> {
        self.read(opcr(plug), "read oPCR").map(Pcr)
    }

    fn lock_pcr(&mut self, plug: u8, old: Pcr, new: Pcr) -> Result<bool, UnitError> {
        let addr = opcr(plug);
        allow::check_pcr_lock(addr, old.0, new.0, self.policy)?;
        let path = self.node.path.clone();
        let got = self.bus.lock_compare_swap(&path, addr, old.0, new.0)?;
        let ok = got == old.0;
        self.note(
            "oPCR compare-swap",
            Effect::TapeMotion,
            format!(
                "{:08x} -> {:08x}: {}",
                old.0,
                new.0,
                if ok { "done" } else { "changed meanwhile" }
            ),
        );
        Ok(ok)
    }

    /// Connect the unit's output plug 0 to us (IEC 61883-1): listen to a
    /// broadcast, overlay an existing point-to-point connection, or establish
    /// one with a channel and bandwidth from the IRM.
    pub fn connect(&mut self) -> Result<Connection, UnitError> {
        for _ in 0..4 {
            let p = self.read_opcr(0)?;
            if !p.online() {
                return Err(UnitError::Protocol(
                    "the camcorder's output plug is off-line (is it in VCR/PLAY mode?)".into(),
                ));
            }
            if p.broadcast() {
                return Ok(Connection {
                    plug: 0,
                    channel: p.channel(),
                    mode: ConnectionMode::Broadcast,
                    bandwidth: 0,
                });
            }
            if p.p2p() > 0 {
                if p.p2p() == 0x3F {
                    return Err(UnitError::Protocol(
                        "the output plug has no free connection".into(),
                    ));
                }
                if self.lock_pcr(0, p, p.with_p2p(p.p2p() + 1))? {
                    return Ok(Connection {
                        plug: 0,
                        channel: p.channel(),
                        mode: ConnectionMode::Overlay,
                        bandwidth: 0,
                    });
                }
                continue;
            }
            allow::check_iso_resource(self.policy)?;
            let bw = p.bandwidth_units();
            let path = self.node.path.clone();
            // Any channel except 63 (the default broadcast channel).
            let ch = self.bus.allocate_iso(&path, (1u64 << 63) - 1, bw)?;
            self.note(
                "IRM channel/bandwidth allocation",
                Effect::TapeMotion,
                format!("channel {ch}, {bw} units"),
            );
            match self.lock_pcr(0, p, p.with_p2p(1).with_channel(ch)) {
                Ok(true) => {
                    return Ok(Connection {
                        plug: 0,
                        channel: ch,
                        mode: ConnectionMode::PointToPoint,
                        bandwidth: bw,
                    })
                }
                Ok(false) => {
                    self.bus.deallocate_iso(&path, ch, bw)?;
                }
                Err(e) => {
                    let _ = self.bus.deallocate_iso(&path, ch, bw);
                    return Err(e);
                }
            }
        }
        Err(UnitError::Protocol(
            "the output plug kept changing; try again".into(),
        ))
    }

    /// After a bus reset: the unit has cleared point-to-point connections; put
    /// ours back (IEC 61883-1 allows one second).
    pub fn restore(&mut self, c: &Connection) -> Result<(), UnitError> {
        if !matches!(
            c.mode,
            ConnectionMode::PointToPoint | ConnectionMode::Overlay
        ) {
            return Ok(());
        }
        let p = self.read_opcr(c.plug)?;
        if p.p2p() > 0 && p.channel() == c.channel || p.broadcast() {
            return Ok(());
        }
        // The channel and bandwidth reservation survives the reset (the
        // backend re-allocates it, see `Bus::allocate_iso`).
        if !self.lock_pcr(c.plug, p, p.with_p2p(p.p2p() + 1).with_channel(c.channel))? {
            return Err(UnitError::Protocol(
                "could not restore the connection after a bus reset".into(),
            ));
        }
        Ok(())
    }

    /// Break our connection (the counterpart of [`Camcorder::connect`]).
    pub fn disconnect(&mut self, c: &Connection) -> Result<(), UnitError> {
        if !matches!(
            c.mode,
            ConnectionMode::PointToPoint | ConnectionMode::Overlay
        ) {
            return Ok(());
        }
        for _ in 0..4 {
            let p = self.read_opcr(c.plug)?;
            if p.p2p() == 0 {
                break;
            }
            if self.lock_pcr(c.plug, p, p.with_p2p(p.p2p() - 1))? {
                break;
            }
        }
        if c.mode == ConnectionMode::PointToPoint && c.bandwidth > 0 {
            allow::check_iso_resource(self.policy)?;
            let path = self.node.path.clone();
            self.bus.deallocate_iso(&path, c.channel, c.bandwidth)?;
            self.note(
                "IRM channel/bandwidth release",
                Effect::TapeMotion,
                format!("channel {}", c.channel),
            );
        }
        Ok(())
    }

    /// Start receiving the connection's channel.
    pub fn iso_start(&mut self, c: &Connection, max_payload: usize) -> Result<(), UnitError> {
        allow::check_iso_receive(self.policy)?;
        let path = self.node.path.clone();
        self.bus.iso_start(&path, c.channel, max_payload)?;
        self.note(
            "isochronous receive",
            Effect::Read,
            format!("channel {}", c.channel),
        );
        Ok(())
    }

    pub fn iso_read(&mut self, timeout: Duration) -> Result<IsoEvent, UnitError> {
        Ok(self.bus.iso_read(timeout)?)
    }

    pub fn iso_stop(&mut self) -> Result<(), UnitError> {
        Ok(self.bus.iso_stop()?)
    }

    pub fn sleep(&mut self, d: Duration) {
        self.bus.sleep(d)
    }

    pub fn now(&self) -> Duration {
        self.bus.now()
    }
}
