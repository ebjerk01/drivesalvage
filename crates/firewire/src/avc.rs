// SPDX-License-Identifier: GPL-3.0-or-later
//! AV/C frames: encoding, decoding and the tape recorder/player commands.
//!
//! Provenance: 1394 Trade Association, AV/C Digital Interface Command Set
//! General Specification 4.2 (frame: ctype/response, subunit type and ID,
//! opcode, operands; UNIT INFO 30h, SUBUNIT INFO 31h, PLUG INFO 02h) and AV/C
//! Tape Recorder/Player Subunit Specification 2.1 (subunit type 04h; LOAD
//! MEDIUM C1h, RECORD C2h, PLAY C3h, WIND C4h, TRANSPORT STATE D0h, TIME CODE
//! 51h, MEDIUM INFO DAh, OUTPUT SIGNAL MODE 78h, INPUT SIGNAL MODE 79h, and
//! their operands). Camera subunit type 07h from the general specification's
//! subunit type table.

use serde::{Deserialize, Serialize};

/// Command types (the low four bits of the first byte; CTS = 0000b).
pub mod ctype {
    pub const CONTROL: u8 = 0x0;
    pub const STATUS: u8 = 0x1;
    pub const SPECIFIC_INQUIRY: u8 = 0x2;
    pub const NOTIFY: u8 = 0x3;
    pub const GENERAL_INQUIRY: u8 = 0x4;
}

/// Response codes.
pub mod response {
    pub const NOT_IMPLEMENTED: u8 = 0x8;
    pub const ACCEPTED: u8 = 0x9;
    pub const REJECTED: u8 = 0xA;
    pub const IN_TRANSITION: u8 = 0xB;
    /// IMPLEMENTED (to an inquiry) or STABLE (to a status).
    pub const STABLE: u8 = 0xC;
    pub const CHANGED: u8 = 0xD;
    pub const INTERIM: u8 = 0xF;
}

/// Subunit address bytes (subunit_type << 3 | subunit_ID).
pub mod subunit {
    /// The unit itself (type 1Fh, ID 7).
    pub const UNIT: u8 = 0xFF;
    /// Tape recorder/player subunit 0.
    pub const TAPE: u8 = 0x04 << 3;
    /// Camera subunit 0.
    pub const CAMERA: u8 = 0x07 << 3;
    /// The subunit type of an address byte.
    pub const fn type_of(b: u8) -> u8 {
        b >> 3
    }
}

/// Opcodes used here.
pub mod opcode {
    pub const PLUG_INFO: u8 = 0x02;
    pub const UNIT_INFO: u8 = 0x30;
    pub const SUBUNIT_INFO: u8 = 0x31;
    pub const POWER: u8 = 0xB2;
    pub const VENDOR_DEPENDENT: u8 = 0x00;
    // Tape recorder/player subunit.
    pub const TIME_CODE: u8 = 0x51;
    pub const OUTPUT_SIGNAL_MODE: u8 = 0x78;
    pub const INPUT_SIGNAL_MODE: u8 = 0x79;
    pub const LOAD_MEDIUM: u8 = 0xC1;
    pub const RECORD: u8 = 0xC2;
    pub const PLAY: u8 = 0xC3;
    pub const WIND: u8 = 0xC4;
    pub const TRANSPORT_STATE: u8 = 0xD0;
    pub const MEDIUM_INFO: u8 = 0xDA;
}

/// PLAY operands (play modes).
pub mod play {
    pub const NEXT_FRAME: u8 = 0x30;
    pub const SLOWEST_FORWARD: u8 = 0x31;
    pub const X1_FORWARD: u8 = 0x38;
    pub const FASTEST_FORWARD: u8 = 0x3F;
    pub const PREVIOUS_FRAME: u8 = 0x40;
    pub const SLOWEST_REVERSE: u8 = 0x41;
    pub const X1_REVERSE: u8 = 0x48;
    pub const FASTEST_REVERSE: u8 = 0x4F;
    pub const REVERSE: u8 = 0x65;
    pub const REVERSE_PAUSE: u8 = 0x6D;
    pub const FORWARD: u8 = 0x75;
    pub const FORWARD_PAUSE: u8 = 0x7D;
}

/// WIND operands.
pub mod wind {
    pub const HIGH_SPEED_REWIND: u8 = 0x45;
    pub const STOP: u8 = 0x60;
    pub const REWIND: u8 = 0x65;
    pub const FAST_FORWARD: u8 = 0x75;
}

/// An AV/C frame (command or response).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// ctype (command) or response code.
    pub code: u8,
    /// Subunit address byte.
    pub subunit: u8,
    pub opcode: u8,
    pub operands: Vec<u8>,
}

/// A frame that cannot be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameError(pub String);

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bad AV/C frame: {}", self.0)
    }
}

impl std::error::Error for FrameError {}

/// Largest FCP frame (the FCP register is 512 bytes).
pub const MAX_FRAME: usize = 512;

impl Frame {
    pub fn new(code: u8, subunit: u8, opcode: u8, operands: &[u8]) -> Frame {
        Frame {
            code,
            subunit,
            opcode,
            operands: operands.to_vec(),
        }
    }

    /// Bytes for the FCP register, padded with zeros to a quadlet multiple.
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(3 + self.operands.len() + 3);
        v.push(self.code & 0x0F);
        v.push(self.subunit);
        v.push(self.opcode);
        v.extend_from_slice(&self.operands);
        while v.len() % 4 != 0 {
            v.push(0);
        }
        v
    }

    /// Decode an FCP frame (padding is kept as operands).
    pub fn decode(b: &[u8]) -> Result<Frame, FrameError> {
        if b.len() < 3 {
            return Err(FrameError(format!("{} bytes, need at least 3", b.len())));
        }
        if b.len() > MAX_FRAME {
            return Err(FrameError(format!("{} bytes, more than 512", b.len())));
        }
        if b[0] >> 4 != 0 {
            return Err(FrameError(format!("CTS {:#x} is not AV/C", b[0] >> 4)));
        }
        Ok(Frame {
            code: b[0] & 0x0F,
            subunit: b[1],
            opcode: b[2],
            operands: b[3..].to_vec(),
        })
    }

    /// Operand `i`, or 0xFF beyond the end.
    pub fn operand(&self, i: usize) -> u8 {
        self.operands.get(i).copied().unwrap_or(0xFF)
    }

    /// Whether this is a response (code 8h..Fh).
    pub fn is_response(&self) -> bool {
        self.code >= 0x8
    }
}

/// Name of a response code.
pub fn response_name(code: u8) -> &'static str {
    match code {
        response::NOT_IMPLEMENTED => "NOT IMPLEMENTED",
        response::ACCEPTED => "ACCEPTED",
        response::REJECTED => "REJECTED",
        response::IN_TRANSITION => "IN TRANSITION",
        response::STABLE => "STABLE",
        response::CHANGED => "CHANGED",
        response::INTERIM => "INTERIM",
        _ => "reserved response",
    }
}

// ------------------------------------------------------------------ commands

/// UNIT INFO (status).
pub fn unit_info() -> Frame {
    Frame::new(ctype::STATUS, subunit::UNIT, opcode::UNIT_INFO, &[0xFF; 5])
}

/// SUBUNIT INFO (status), page 0..=7.
pub fn subunit_info(page: u8) -> Frame {
    Frame::new(
        ctype::STATUS,
        subunit::UNIT,
        opcode::SUBUNIT_INFO,
        &[(page & 7) << 4 | 0x07, 0xFF, 0xFF, 0xFF, 0xFF],
    )
}

/// PLUG INFO (status), subfunction 0 (serial bus isochronous and external plugs).
pub fn plug_info() -> Frame {
    Frame::new(
        ctype::STATUS,
        subunit::UNIT,
        opcode::PLUG_INFO,
        &[0x00, 0xFF, 0xFF, 0xFF, 0xFF],
    )
}

/// TRANSPORT STATE (status) of the tape subunit.
pub fn transport_state() -> Frame {
    Frame::new(
        ctype::STATUS,
        subunit::TAPE,
        opcode::TRANSPORT_STATE,
        &[0x7F],
    )
}

/// TIME CODE (status): the current position as a time code.
pub fn time_code() -> Frame {
    Frame::new(
        ctype::STATUS,
        subunit::TAPE,
        opcode::TIME_CODE,
        &[0x71, 0xFF, 0xFF, 0xFF, 0xFF],
    )
}

/// MEDIUM INFO (status).
pub fn medium_info() -> Frame {
    Frame::new(
        ctype::STATUS,
        subunit::TAPE,
        opcode::MEDIUM_INFO,
        &[0x7F, 0x7F],
    )
}

/// OUTPUT SIGNAL MODE (status).
pub fn output_signal_mode() -> Frame {
    Frame::new(
        ctype::STATUS,
        subunit::TAPE,
        opcode::OUTPUT_SIGNAL_MODE,
        &[0xFF],
    )
}

/// PLAY (control) with a play mode from [`play`].
pub fn play(mode: u8) -> Frame {
    Frame::new(ctype::CONTROL, subunit::TAPE, opcode::PLAY, &[mode])
}

/// WIND (control) with a mode from [`wind`].
pub fn wind(mode: u8) -> Frame {
    Frame::new(ctype::CONTROL, subunit::TAPE, opcode::WIND, &[mode])
}

/// Turn a command into its SPECIFIC INQUIRY form ("would you accept this?").
pub fn specific_inquiry(cmd: &Frame) -> Frame {
    Frame {
        code: ctype::SPECIFIC_INQUIRY,
        ..cmd.clone()
    }
}

// ----------------------------------------------------------------- responses

/// UNIT INFO response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnitInfo {
    pub unit_type: u8,
    pub unit_id: u8,
    /// IEEE company ID (OUI) of the unit's vendor.
    pub company_id: u32,
}

pub fn decode_unit_info(r: &Frame) -> Option<UnitInfo> {
    if r.code != response::STABLE || r.operands.len() < 5 {
        return None;
    }
    let o = &r.operands;
    Some(UnitInfo {
        unit_type: o[1] >> 3,
        unit_id: o[1] & 7,
        company_id: u32::from(o[2]) << 16 | u32::from(o[3]) << 8 | u32::from(o[4]),
    })
}

/// One entry of the subunit table: type and highest ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubunitEntry {
    pub subunit_type: u8,
    pub max_id: u8,
    pub name: &'static str,
}

/// Name of a subunit type (AV/C general specification table).
pub fn subunit_type_name(t: u8) -> &'static str {
    match t {
        0x00 => "monitor",
        0x01 => "audio",
        0x02 => "printer",
        0x03 => "disc recorder/player",
        0x04 => "tape recorder/player",
        0x05 => "tuner",
        0x06 => "CA",
        0x07 => "camera",
        0x09 => "panel",
        0x0A => "bulletin board",
        0x0B => "camera storage",
        0x0C => "music",
        0x1C => "vendor unique",
        0x1E => "extended",
        0x1F => "unit",
        _ => "reserved",
    }
}

pub fn decode_subunit_info(r: &Frame) -> Option<Vec<SubunitEntry>> {
    if r.code != response::STABLE || r.operands.len() < 5 {
        return None;
    }
    Some(
        r.operands[1..5]
            .iter()
            .filter(|&&b| b != 0xFF)
            .map(|&b| SubunitEntry {
                subunit_type: b >> 3,
                max_id: b & 7,
                name: subunit_type_name(b >> 3),
            })
            .collect(),
    )
}

/// The tape transport state (TRANSPORT STATE response: the response opcode is
/// the transport mode, operand 0 the state within it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum TransportState {
    Play { state: u8 },
    Wind { state: u8 },
    Record { state: u8 },
    LoadMedium { state: u8 },
    Other { opcode: u8, state: u8 },
}

impl TransportState {
    pub fn decode(r: &Frame) -> Option<TransportState> {
        if r.code != response::STABLE {
            return None;
        }
        let state = r.operand(0);
        Some(match r.opcode {
            opcode::PLAY => TransportState::Play { state },
            opcode::WIND => TransportState::Wind { state },
            opcode::RECORD => TransportState::Record { state },
            opcode::LOAD_MEDIUM => TransportState::LoadMedium { state },
            o => TransportState::Other { opcode: o, state },
        })
    }

    /// Playing forward at normal speed (not paused).
    pub fn is_playing(&self) -> bool {
        matches!(self, TransportState::Play { state } if *state == play::FORWARD || *state == play::X1_FORWARD)
    }

    /// Stopped (WIND STOP, or a LOAD MEDIUM state).
    pub fn is_stopped(&self) -> bool {
        matches!(self, TransportState::Wind { state } if *state == wind::STOP)
            || matches!(self, TransportState::LoadMedium { .. })
    }

    /// Winding (rewind or fast forward).
    pub fn is_winding(&self) -> bool {
        matches!(self, TransportState::Wind { state } if *state != wind::STOP)
    }

    /// Human-readable.
    pub fn describe(&self) -> String {
        match *self {
            TransportState::Play { state } => match state {
                play::FORWARD | play::X1_FORWARD => "playing".into(),
                play::FORWARD_PAUSE => "paused".into(),
                play::REVERSE | play::X1_REVERSE => "playing in reverse".into(),
                play::REVERSE_PAUSE => "paused (reverse)".into(),
                play::NEXT_FRAME | play::PREVIOUS_FRAME => "stepping frames".into(),
                0x31..=0x37 => "slow forward".into(),
                0x39..=0x3F => "fast forward play (search)".into(),
                0x41..=0x47 => "slow reverse".into(),
                0x49..=0x4F => "fast reverse play (search)".into(),
                s => format!("play mode {s:#04x}"),
            },
            TransportState::Wind { state } => match state {
                wind::STOP => "stopped".into(),
                wind::REWIND | wind::HIGH_SPEED_REWIND => "rewinding".into(),
                wind::FAST_FORWARD => "fast forwarding".into(),
                s => format!("wind mode {s:#04x}"),
            },
            TransportState::Record { state } => format!("recording (mode {state:#04x})"),
            TransportState::LoadMedium { state } => match state {
                0x60 => "ejected / no cassette".into(),
                s => format!("load medium state {s:#04x}"),
            },
            TransportState::Other { opcode, state } => {
                format!("transport mode {opcode:#04x} state {state:#04x}")
            }
        }
    }
}

/// SMPTE-style time code (hours, minutes, seconds, frames).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TimeCode {
    pub h: u8,
    pub m: u8,
    pub s: u8,
    pub f: u8,
}

impl TimeCode {
    /// Frames since 00:00:00:00 at `fps` (25 or 30; drop-frame ignored).
    pub fn to_frames(self, fps: u32) -> u32 {
        ((u32::from(self.h) * 60 + u32::from(self.m)) * 60 + u32::from(self.s)) * fps
            + u32::from(self.f)
    }

    pub fn from_frames(n: u32, fps: u32) -> TimeCode {
        let f = n % fps;
        let s = n / fps;
        TimeCode {
            h: (s / 3600 % 24) as u8,
            m: (s / 60 % 60) as u8,
            s: (s % 60) as u8,
            f: f as u8,
        }
    }
}

impl std::fmt::Display for TimeCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:02}:{:02}:{:02}:{:02}", self.h, self.m, self.s, self.f)
    }
}

fn bcd(b: u8, mask: u8, max: u8) -> Option<u8> {
    let b = b & mask;
    let (t, u) = (b >> 4, b & 0x0F);
    if u > 9 {
        return None;
    }
    let v = t * 10 + u;
    (v <= max).then_some(v)
}

/// Decode four BCD bytes (frames, seconds, minutes, hours order as in the
/// TIME CODE response is hours first; this takes h, m, s, f).
pub fn bcd_time_code(h: u8, m: u8, s: u8, f: u8) -> Option<TimeCode> {
    if [h, m, s, f].iter().all(|&b| b == 0xFF) {
        return None;
    }
    Some(TimeCode {
        h: bcd(h, 0x3F, 23)?,
        m: bcd(m, 0x7F, 59)?,
        s: bcd(s, 0x7F, 59)?,
        f: bcd(f, 0x3F, 29)?,
    })
}

/// BCD byte of a value 0..=99.
pub fn to_bcd(v: u8) -> u8 {
    (v / 10) << 4 | (v % 10)
}

/// TIME CODE status response: operands 71h, HH, MM, SS, FF (BCD).
pub fn decode_time_code(r: &Frame) -> Option<TimeCode> {
    if r.code != response::STABLE || r.operands.len() < 5 || r.operands[0] != 0x71 {
        return None;
    }
    let o = &r.operands;
    bcd_time_code(o[1], o[2], o[3], o[4])
}

/// MEDIUM INFO response, as reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MediumInfo {
    /// Cassette type code (60h: no cassette).
    pub cassette_type: u8,
    /// Tape grade and write-protect byte, as reported.
    pub tape_grade: u8,
}

impl MediumInfo {
    pub fn decode(r: &Frame) -> Option<MediumInfo> {
        (r.code == response::STABLE && r.operands.len() >= 2).then(|| MediumInfo {
            cassette_type: r.operands[0],
            tape_grade: r.operands[1],
        })
    }

    /// `Some(false)` only for the documented "no cassette" code.
    pub fn tape_present(&self) -> Option<bool> {
        match self.cassette_type {
            0x60 => Some(false),
            0x7F => None,
            _ => Some(true),
        }
    }
}

/// OUTPUT SIGNAL MODE codes (AV/C tape subunit specification; IEC 61883-2/-4
/// stream types).
pub fn signal_mode_name(m: u8) -> &'static str {
    match m {
        0x00 => "SD 525-60 (DV, NTSC)",
        0x04 => "SDL 525-60",
        0x08 => "HD 1125-60",
        0x80 => "SD 625-50 (DV, PAL)",
        0x84 => "SDL 625-50",
        0x88 => "HD 1250-50",
        0x10 => "MPEG 25 Mbps 60 (HDV)",
        0x90 => "MPEG 25 Mbps 50 (HDV)",
        0x14 => "MPEG 12.5 Mbps 60",
        0x94 => "MPEG 12.5 Mbps 50",
        0x18 => "MPEG 6.25 Mbps 60",
        0x98 => "MPEG 6.25 Mbps 50",
        0x1A | 0x9A => "DVCPRO 25",
        _ => "unknown signal mode",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_known_frames() {
        assert_eq!(
            unit_info().encode(),
            [0x01, 0xFF, 0x30, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
        );
        assert_eq!(play(play::FORWARD).encode(), [0x00, 0x20, 0xC3, 0x75]);
        assert_eq!(wind(wind::REWIND).encode(), [0x00, 0x20, 0xC4, 0x65]);
        assert_eq!(transport_state().encode(), [0x01, 0x20, 0xD0, 0x7F]);
        assert_eq!(
            medium_info().encode(),
            [0x01, 0x20, 0xDA, 0x7F, 0x7F, 0, 0, 0]
        );
    }

    #[test]
    fn decodes_responses() {
        let r = Frame::decode(&[0x0C, 0xFF, 0x30, 0x07, 0x20, 0x00, 0x80, 0x45]).unwrap();
        let u = decode_unit_info(&r).unwrap();
        assert_eq!(u.unit_type, 4);
        assert_eq!(u.company_id, 0x008045);
        let r = Frame::decode(&[0x0C, 0x20, 0xC3, 0x75]).unwrap();
        let t = TransportState::decode(&r).unwrap();
        assert!(t.is_playing());
        assert_eq!(t.describe(), "playing");
        let r = Frame::decode(&[0x0C, 0x20, 0x51, 0x71, 0x01, 0x02, 0x03, 0x24]).unwrap();
        assert_eq!(decode_time_code(&r).unwrap().to_string(), "01:02:03:24");
        let r = Frame::decode(&[0x0C, 0x20, 0x51, 0x71, 0xFF, 0xFF, 0xFF, 0xFF]).unwrap();
        assert!(decode_time_code(&r).is_none());
        let r = Frame::decode(&[0x0C, 0xFF, 0x31, 0x07, 0x20, 0x38, 0xFF, 0xFF]).unwrap();
        let s = decode_subunit_info(&r).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].name, "tape recorder/player");
        assert_eq!(s[1].name, "camera");
    }

    #[test]
    fn timecode_frames_roundtrip() {
        for n in [0u32, 1, 24, 25, 1499, 90_000, 2_159_999] {
            assert_eq!(TimeCode::from_frames(n, 25).to_frames(25), n);
        }
    }

    #[test]
    fn hostile_frames_do_not_panic() {
        let mut x = 0x1234_5678u32;
        for len in 0..600usize {
            let b: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            if let Ok(f) = Frame::decode(&b) {
                let _ = decode_unit_info(&f);
                let _ = decode_subunit_info(&f);
                let _ = TransportState::decode(&f).map(|t| t.describe());
                let _ = decode_time_code(&f);
                let _ = MediumInfo::decode(&f);
                let _ = f.operand(9);
            }
        }
    }
}
