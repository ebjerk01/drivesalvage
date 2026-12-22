// SPDX-License-Identifier: GPL-3.0-or-later
//! The compile-time allow-list of everything drivesalvage may send on a
//! FireWire bus, each with an [`Effect`] and its source.
//!
//! - AV/C STATUS commands and register reads return data and change nothing:
//!   [`Effect::Read`]. A SPECIFIC or GENERAL INQUIRY of a listed command asks
//!   whether the unit would accept it and executes nothing: also Read.
//! - Tape transport control and the playback connection are
//!   [`Effect::TapeMotion`]: they move the tape or route its playback to us,
//!   and never write to the tape or to the camera's memory.
//! - Anything else is refused before I/O: RECORD (C2h), INPUT SIGNAL MODE
//!   control (79h), LOAD MEDIUM (C1h, eject), POWER (B2h), VENDOR-DEPENDENT
//!   (00h), NOTIFY, and every opcode or operand not listed below.
//!
//! Provenance: opcodes and operands from the 1394 TA AV/C General
//! Specification 4.2 and AV/C Tape Recorder/Player Subunit Specification 2.1;
//! register map from IEEE 1394 / ISO/IEC 13213 and IEC 61883-1.

use drivesalvage_core::{Effect, Policy, Refused};

use crate::avc::{ctype, opcode, play, subunit, wind, Frame};
use crate::bus::{CONFIG_ROM, CONFIG_ROM_END, OMPR};
use crate::cmp::Pcr;

/// One permitted AV/C command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvcEntry {
    pub name: &'static str,
    /// [`ctype::STATUS`] or [`ctype::CONTROL`].
    pub ctype: u8,
    pub subunit: u8,
    pub opcode: u8,
    /// The exact operands (zero padding to a quadlet boundary is allowed after
    /// them).
    pub operands: &'static [u8],
    pub effect: Effect,
    pub source: &'static str,
}

const GEN: &str = "1394 TA AV/C Digital Interface Command Set General Specification 4.2";
const TAPE: &str = "1394 TA AV/C Tape Recorder/Player Subunit Specification 2.1";

const fn status(
    name: &'static str,
    su: u8,
    op: u8,
    operands: &'static [u8],
    src: &'static str,
) -> AvcEntry {
    AvcEntry {
        name,
        ctype: ctype::STATUS,
        subunit: su,
        opcode: op,
        operands,
        effect: Effect::Read,
        source: src,
    }
}

const fn motion(name: &'static str, op: u8, operands: &'static [u8]) -> AvcEntry {
    AvcEntry {
        name,
        ctype: ctype::CONTROL,
        subunit: subunit::TAPE,
        opcode: op,
        operands,
        effect: Effect::TapeMotion,
        source: TAPE,
    }
}

/// Every AV/C command drivesalvage may send.
pub const AVC_ALLOW: &[AvcEntry] = &[
    status(
        "UNIT INFO",
        subunit::UNIT,
        opcode::UNIT_INFO,
        &[0xFF; 5],
        GEN,
    ),
    status(
        "SUBUNIT INFO",
        subunit::UNIT,
        opcode::SUBUNIT_INFO,
        &[0x07, 0xFF, 0xFF, 0xFF, 0xFF],
        GEN,
    ),
    status(
        "PLUG INFO",
        subunit::UNIT,
        opcode::PLUG_INFO,
        &[0x00, 0xFF, 0xFF, 0xFF, 0xFF],
        GEN,
    ),
    status(
        "TRANSPORT STATE",
        subunit::TAPE,
        opcode::TRANSPORT_STATE,
        &[0x7F],
        TAPE,
    ),
    status(
        "TIME CODE (status)",
        subunit::TAPE,
        opcode::TIME_CODE,
        &[0x71, 0xFF, 0xFF, 0xFF, 0xFF],
        TAPE,
    ),
    status(
        "MEDIUM INFO",
        subunit::TAPE,
        opcode::MEDIUM_INFO,
        &[0x7F, 0x7F],
        TAPE,
    ),
    status(
        "OUTPUT SIGNAL MODE (status)",
        subunit::TAPE,
        opcode::OUTPUT_SIGNAL_MODE,
        &[0xFF],
        TAPE,
    ),
    motion("PLAY FORWARD", opcode::PLAY, &[play::FORWARD]),
    motion("PLAY FORWARD PAUSE", opcode::PLAY, &[play::FORWARD_PAUSE]),
    motion("PLAY REVERSE", opcode::PLAY, &[play::REVERSE]),
    motion("PLAY REVERSE PAUSE", opcode::PLAY, &[play::REVERSE_PAUSE]),
    motion("PLAY NEXT FRAME", opcode::PLAY, &[play::NEXT_FRAME]),
    motion("PLAY PREVIOUS FRAME", opcode::PLAY, &[play::PREVIOUS_FRAME]),
    motion(
        "PLAY FASTEST FORWARD",
        opcode::PLAY,
        &[play::FASTEST_FORWARD],
    ),
    motion(
        "PLAY FASTEST REVERSE",
        opcode::PLAY,
        &[play::FASTEST_REVERSE],
    ),
    motion("WIND STOP", opcode::WIND, &[wind::STOP]),
    motion("WIND REWIND", opcode::WIND, &[wind::REWIND]),
    motion("WIND FAST FORWARD", opcode::WIND, &[wind::FAST_FORWARD]),
];

/// Known commands that are never sent, with the reason (for clear refusals).
pub const NEVER: &[(u8, &str)] = &[
    (opcode::RECORD, "RECORD (would write to the tape)"),
    (
        opcode::INPUT_SIGNAL_MODE,
        "INPUT SIGNAL MODE (changes what the unit records)",
    ),
    (opcode::LOAD_MEDIUM, "LOAD MEDIUM (eject)"),
    (opcode::POWER, "POWER"),
    (opcode::VENDOR_DEPENDENT, "VENDOR-DEPENDENT"),
];

fn operands_match(given: &[u8], want: &[u8]) -> bool {
    given.len() >= want.len()
        && given.len() - want.len() < 4
        && given[..want.len()] == *want
        && given[want.len()..].iter().all(|&b| b == 0)
        && (3 + given.len()).is_multiple_of(4)
        || given == want
}

fn refused(command: &'static str, effect: Effect, policy: Policy) -> Refused {
    Refused {
        command,
        effect,
        policy,
    }
}

/// The allow-list entry for an AV/C command frame and the effect it has (an
/// inquiry about a listed command is [`Effect::Read`]), checked against
/// `policy`.
pub fn check_avc(frame: &[u8], policy: Policy) -> Result<(&'static AvcEntry, Effect), Refused> {
    let not_listed = |p| refused("AV/C command not in the allow-list", Effect::Unknown, p);
    let Ok(f) = Frame::decode(frame) else {
        return Err(not_listed(policy));
    };
    if f.code == ctype::CONTROL
        || f.code == ctype::SPECIFIC_INQUIRY
        || f.code == ctype::GENERAL_INQUIRY
    {
        if let Some((_, why)) = NEVER.iter().find(|(op, _)| *op == f.opcode) {
            if f.code == ctype::CONTROL {
                return Err(refused(why, Effect::Write, policy));
            }
        }
    }
    let entry = match f.code {
        ctype::STATUS | ctype::CONTROL => AVC_ALLOW.iter().find(|e| {
            e.ctype == f.code
                && e.subunit == f.subunit
                && e.opcode == f.opcode
                && operands_match(&f.operands, e.operands)
        }),
        ctype::SPECIFIC_INQUIRY => AVC_ALLOW.iter().find(|e| {
            e.ctype == ctype::CONTROL
                && e.subunit == f.subunit
                && e.opcode == f.opcode
                && operands_match(&f.operands, e.operands)
        }),
        ctype::GENERAL_INQUIRY => AVC_ALLOW.iter().find(|e| {
            e.subunit == f.subunit
                && e.opcode == f.opcode
                && f.operands.iter().all(|&b| b == 0xFF || b == 0)
        }),
        _ => None,
    };
    let Some(entry) = entry else {
        return Err(not_listed(policy));
    };
    let effect = if f.code == ctype::SPECIFIC_INQUIRY || f.code == ctype::GENERAL_INQUIRY {
        Effect::Read
    } else {
        entry.effect
    };
    policy.check(entry.name, effect)?;
    Ok((entry, effect))
}

/// A register read: the configuration ROM and the plug registers
/// (oMPR, oPCR[0..30], iMPR, iPCR[0..30]) only.
pub fn check_read(addr: u64, policy: Policy) -> Result<(), Refused> {
    let ok = addr.is_multiple_of(4)
        && ((CONFIG_ROM..CONFIG_ROM_END).contains(&addr) || (OMPR..OMPR + 0x100).contains(&addr));
    if !ok {
        return Err(refused(
            "quadlet read outside ROM and plug registers",
            Effect::Unknown,
            policy,
        ));
    }
    policy.check(
        "quadlet read (configuration ROM / plug register)",
        Effect::Read,
    )
}

/// A compare-swap on an output plug register: only a point-to-point
/// connection change (IEC 61883-1 § CMP): the p2p counter goes up or down by
/// one, the channel may be set only while the plug has no connection, and
/// nothing else changes.
pub fn check_pcr_lock(addr: u64, old: u32, new: u32, policy: Policy) -> Result<(), Refused> {
    let name = "oPCR compare-swap (point-to-point connection)";
    let bad = || {
        refused(
            "oPCR change other than a connection count",
            Effect::Unknown,
            policy,
        )
    };
    if !(OMPR + 4..OMPR + 0x80).contains(&addr) || !addr.is_multiple_of(4) {
        return Err(bad());
    }
    let (o, n) = (Pcr(old), Pcr(new));
    let step = i32::from(n.p2p()) - i32::from(o.p2p());
    if step.abs() != 1
        || o.online() != n.online()
        || o.broadcast() != n.broadcast()
        || o.rate() != n.rate()
        || o.overhead_id() != n.overhead_id()
        || o.payload() != n.payload()
        || o.reserved() != n.reserved()
    {
        return Err(bad());
    }
    if o.channel() != n.channel() && !(step == 1 && o.p2p() == 0 && !o.broadcast()) {
        return Err(bad());
    }
    policy.check(name, Effect::TapeMotion)
}

/// Reserving or releasing an isochronous channel and bandwidth at the
/// isochronous resource manager (a lock on its CHANNELS_AVAILABLE and
/// BANDWIDTH_AVAILABLE registers, IEEE 1394a 8.3.2.3), needed for a
/// point-to-point playback connection.
pub fn check_iso_resource(policy: Policy) -> Result<(), Refused> {
    policy.check("IRM channel/bandwidth allocation", Effect::TapeMotion)
}

/// Listening to an isochronous channel: nothing is sent.
pub fn check_iso_receive(policy: Policy) -> Result<(), Refused> {
    policy.check("isochronous receive", Effect::Read)
}

/// Compile-time proof that each entry is Read (status) or TapeMotion
/// (control), cites a source, and that no listed opcode is a never-send one.
const fn table_is_sound(t: &[AvcEntry]) -> bool {
    let mut i = 0;
    while i < t.len() {
        let e = &t[i];
        let ok = match e.ctype {
            ctype::STATUS => matches!(e.effect, Effect::Read),
            ctype::CONTROL => matches!(e.effect, Effect::TapeMotion) && e.subunit == subunit::TAPE,
            _ => false,
        };
        if !ok || e.source.is_empty() || e.name.is_empty() {
            return false;
        }
        let mut j = 0;
        while j < NEVER.len() {
            if NEVER[j].0 == e.opcode {
                return false;
            }
            j += 1;
        }
        i += 1;
    }
    true
}

const _: () = assert!(table_is_sound(AVC_ALLOW));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avc;

    #[test]
    fn status_is_read_and_motion_needs_its_policy() {
        let ro = Policy::ReadOnly;
        assert!(check_avc(&avc::unit_info().encode(), ro).is_ok());
        assert!(check_avc(&avc::transport_state().encode(), ro).is_ok());
        assert!(check_avc(&avc::time_code().encode(), ro).is_ok());
        assert!(check_avc(&avc::medium_info().encode(), ro).is_ok());
        let p = avc::play(play::FORWARD).encode();
        let e = check_avc(&p, ro).unwrap_err();
        assert_eq!(e.effect, Effect::TapeMotion);
        let tm = Policy::ReadOnlyWithTapeMotion;
        assert_eq!(check_avc(&p, tm).unwrap().1, Effect::TapeMotion);
        // Asking whether PLAY would be accepted is a read.
        let q = avc::specific_inquiry(&avc::play(play::FORWARD)).encode();
        assert_eq!(check_avc(&q, ro).unwrap().1, Effect::Read);
    }

    #[test]
    fn recording_and_unknown_commands_are_never_sent() {
        for p in [
            Policy::ReadOnly,
            Policy::ReadOnlyWithTapeMotion,
            Policy::ReadOnlyWithDriveState,
            Policy::WriteMedium,
            Policy::WriteDevice,
        ] {
            let rec = Frame::new(ctype::CONTROL, subunit::TAPE, opcode::RECORD, &[0x75]).encode();
            let e = check_avc(&rec, p).unwrap_err();
            assert!(e.command.starts_with("RECORD"), "{e}");
            let ism = Frame::new(
                ctype::CONTROL,
                subunit::TAPE,
                opcode::INPUT_SIGNAL_MODE,
                &[0x80],
            )
            .encode();
            assert!(check_avc(&ism, p).is_err());
            let eject =
                Frame::new(ctype::CONTROL, subunit::TAPE, opcode::LOAD_MEDIUM, &[0x60]).encode();
            assert!(check_avc(&eject, p).is_err());
            let vendor =
                Frame::new(ctype::CONTROL, subunit::UNIT, 0x00, &[0, 0x80, 0x45, 1]).encode();
            assert!(check_avc(&vendor, p).is_err());
            let notify = Frame::new(
                ctype::NOTIFY,
                subunit::TAPE,
                opcode::TRANSPORT_STATE,
                &[0x7F],
            )
            .encode();
            assert!(check_avc(&notify, p).is_err());
            // Recording-mode PLAY operands and odd WIND operands are not listed.
            let odd = Frame::new(ctype::CONTROL, subunit::TAPE, opcode::PLAY, &[0x7E]).encode();
            assert!(check_avc(&odd, p).is_err());
            // PLAY addressed to the camera subunit is not listed.
            let cam = Frame::new(ctype::CONTROL, subunit::CAMERA, opcode::PLAY, &[0x75]).encode();
            assert!(check_avc(&cam, p).is_err());
            // Trailing non-zero operands are refused.
            let extra =
                Frame::new(ctype::CONTROL, subunit::TAPE, opcode::PLAY, &[0x75, 0x01]).encode();
            assert!(check_avc(&extra, p).is_err());
        }
    }

    #[test]
    fn fuzzed_frames_never_reach_a_write_effect() {
        let mut x = 0x9E37_79B9u32;
        let mut rnd = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for _ in 0..200_000 {
            let len = (rnd() % 12) as usize;
            let mut b: Vec<u8> = (0..len).map(|_| rnd() as u8).collect();
            if b.len() >= 3 && rnd() % 2 == 0 {
                b[0] &= 0x0F;
                b[1] = [subunit::TAPE, subunit::UNIT, subunit::CAMERA][(rnd() % 3) as usize];
                b[2] = [
                    opcode::PLAY,
                    opcode::WIND,
                    opcode::RECORD,
                    opcode::TIME_CODE,
                ][(rnd() % 4) as usize];
            }
            if let Ok((e, eff)) = check_avc(&b, Policy::ReadOnlyWithTapeMotion) {
                assert!(matches!(eff, Effect::Read | Effect::TapeMotion));
                assert_ne!(e.opcode, opcode::RECORD);
                let f = Frame::decode(&b).unwrap();
                assert!(f.code <= ctype::GENERAL_INQUIRY && f.code != ctype::NOTIFY);
            }
        }
    }

    #[test]
    fn registers() {
        let ro = Policy::ReadOnly;
        assert!(check_read(CONFIG_ROM, ro).is_ok());
        assert!(check_read(OMPR + 4, ro).is_ok());
        assert!(check_read(crate::bus::FCP_COMMAND, ro).is_err());
        assert!(check_read(0, ro).is_err());
        let tm = Policy::ReadOnlyWithTapeMotion;
        let idle = Pcr::new(true, false, 0, 63, 0, 0, 122).0;
        let conn = Pcr(idle).with_p2p(1).with_channel(5).0;
        assert!(check_pcr_lock(OMPR + 4, idle, conn, ro).is_err());
        assert!(check_pcr_lock(OMPR + 4, idle, conn, tm).is_ok());
        assert!(check_pcr_lock(OMPR + 4, conn, Pcr(conn).with_p2p(0).0, tm).is_ok());
        // Changing the channel of a live connection, the payload or two steps at once is refused.
        assert!(
            check_pcr_lock(OMPR + 4, conn, Pcr(conn).with_p2p(2).with_channel(9).0, tm).is_err()
        );
        assert!(check_pcr_lock(OMPR + 4, idle, Pcr(idle).with_p2p(2).0, tm).is_err());
        assert!(check_pcr_lock(OMPR + 4, idle, Pcr(conn).with_payload(7).0, tm).is_err());
        assert!(check_pcr_lock(crate::bus::IMPR + 4, idle, conn, tm).is_err());
        assert!(check_iso_resource(ro).is_err());
        assert!(check_iso_receive(ro).is_ok());
    }
}
