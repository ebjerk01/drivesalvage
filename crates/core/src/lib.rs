// SPDX-License-Identifier: GPL-3.0-or-later
//! Core types for drivesalvage: the safety policy every transport must apply, and
//! pure parsers for the standard data structures that read-only commands return.
//!
//! [`Policy::ReadOnly`] is the default. Three opt-in policies exist, each chosen
//! only when the operator asks for it explicitly:
//!
//! - [`Policy::ReadOnlyWithDriveState`] additionally permits volatile drive
//!   settings ([`Effect::DriveState`]);
//! - [`Policy::WriteMedium`] additionally permits writing, blanking, formatting
//!   and closing an optical medium ([`Effect::WriteMedium`]; `burn`);
//! - [`Policy::WriteDevice`] additionally permits writes to a block device
//!   ([`Effect::WriteDevice`]; `write-image`);
//! - [`Policy::ReadOnlyWithTapeMotion`] additionally permits tape transport
//!   control and the playback connection of a DV camcorder
//!   ([`Effect::TapeMotion`]; `dv control`, `dv capture`, `dv recover`).
//!
//! No policy permits [`Effect::Write`] (firmware, settings, logs, security
//! state) or [`Effect::Unknown`], and no policy permits two write classes at
//! once (see docs/SAFETY.md).
//!
//! This crate contains no `unsafe` code and performs no I/O.
//!
//! Provenance: original code. The effect classes and policies are our own
//! design (docs/SAFETY.md); the command groups they name come from MMC-3/MMC-6,
//! IEC 61883-1 and the 1394 TA AV/C Tape Recorder/Player Subunit specification.
//! Each parser module carries its own provenance note.

use std::fmt;

pub mod ata;
pub mod atip;
pub mod guess;
pub mod mmc;
pub mod nvme;
pub mod parse;
pub mod pcm;
pub mod scsi;

pub use parse::ParseError;

/// What a command does to the drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Effect {
    /// Returns data and changes no persistent state on the drive.
    Read,
    /// Changes a drive setting that is not stored on the medium and not kept
    /// across a power cycle: the read speed (MMC SET CD SPEED / SET STREAMING) or
    /// the current, unsaved value of a mode page field (MODE SELECT with SP = 0).
    /// Never permitted by [`Policy::ReadOnly`].
    DriveState,
    /// Records, blanks, formats or closes an optical medium (MMC write
    /// commands: WRITE, SEND CUE SHEET, RESERVE TRACK, CLOSE TRACK/SESSION,
    /// BLANK, FORMAT UNIT, the write parameters page, the write speed). Only
    /// [`Policy::WriteMedium`] permits it.
    WriteMedium,
    /// Writes user data to a block device (a USB stick or disk the operator
    /// chose, through `write(2)` on its block node, and the cache flush that
    /// follows). Only [`Policy::WriteDevice`] permits it.
    WriteDevice,
    /// Moves a tape or changes what a tape device plays (IEC 61883 / AV/C tape
    /// transport control: PLAY, PAUSE, WIND rewind/fast forward/stop), or sets
    /// up the volatile isochronous output connection playback is sent on (the
    /// IEC 61883-1 output plug register, the bus's channel and bandwidth).
    /// Never records, erases or changes what is on the tape or stored in the
    /// device. Only [`Policy::ReadOnlyWithTapeMotion`] permits it.
    TapeMotion,
    /// Changes persistent state: user data, firmware, settings, logs, security state,
    /// or starts an operation that may do so (self-test, background scan).
    /// No policy permits it.
    Write,
    /// Not yet classified. Always treated as [`Effect::Write`].
    Unknown,
}

/// The policy a transport checks before sending any command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Policy {
    /// Only commands proven to be [`Effect::Read`] may be sent.
    #[default]
    ReadOnly,
    /// [`Effect::Read`] and [`Effect::DriveState`] commands. Opt-in only: chosen
    /// when the operator explicitly allows drive-setting changes (for example
    /// `optical read --allow-drive-state`). Writes and unknown commands are still
    /// refused.
    ReadOnlyWithDriveState,
    /// [`Effect::Read`] and [`Effect::WriteMedium`]: burning, blanking and
    /// formatting an optical medium. Opt-in only: chosen by `burn` after the
    /// operator confirmed the target drive and medium. Drive-state commands,
    /// device writes and unknown commands are still refused.
    WriteMedium,
    /// [`Effect::Read`] and [`Effect::WriteDevice`]: writing an image to a block
    /// device. Opt-in only: chosen by `write-image` after the operator confirmed
    /// the target's identity. Medium writes, drive state and unknown commands
    /// are still refused.
    WriteDevice,
    /// [`Effect::Read`] and [`Effect::TapeMotion`]: playing, pausing, winding
    /// and stopping a DV camcorder's tape and connecting its output for
    /// capture. Chosen by `dv control`, `dv capture` and `dv recover`, which
    /// cannot work without moving the tape. Recording and every other write
    /// are still refused.
    ReadOnlyWithTapeMotion,
}

impl Policy {
    /// Whether a command with this effect may be sent under this policy.
    pub fn permits(self, effect: Effect) -> bool {
        match self {
            Policy::ReadOnly => effect == Effect::Read,
            Policy::ReadOnlyWithDriveState => matches!(effect, Effect::Read | Effect::DriveState),
            Policy::WriteMedium => matches!(effect, Effect::Read | Effect::WriteMedium),
            Policy::WriteDevice => matches!(effect, Effect::Read | Effect::WriteDevice),
            Policy::ReadOnlyWithTapeMotion => matches!(effect, Effect::Read | Effect::TapeMotion),
        }
    }

    /// Check a named command, returning [`Refused`] if the policy forbids it.
    pub fn check(self, command: &'static str, effect: Effect) -> Result<(), Refused> {
        if self.permits(effect) {
            Ok(())
        } else {
            Err(Refused {
                command,
                effect,
                policy: self,
            })
        }
    }
}

/// A command was refused by the safety policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub command: &'static str,
    pub effect: Effect,
    pub policy: Policy,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "refused {} ({:?}) under policy {:?}",
            self.command, self.effect, self.policy
        )
    }
}

impl std::error::Error for Refused {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_permits_reads() {
        assert!(Policy::default()
            .check("IDENTIFY DEVICE", Effect::Read)
            .is_ok());
    }

    #[test]
    fn read_only_refuses_writes_and_unknowns() {
        let p = Policy::ReadOnly;
        assert!(!p.permits(Effect::Write));
        assert!(!p.permits(Effect::Unknown));
        let err = p.check("DOWNLOAD MICROCODE", Effect::Write).unwrap_err();
        assert_eq!(err.command, "DOWNLOAD MICROCODE");
        assert!(err.to_string().contains("refused"));
    }

    #[test]
    fn drive_state_needs_the_opt_in_policy() {
        // The default policy refuses volatile drive-setting changes.
        let p = Policy::default();
        assert!(!p.permits(Effect::DriveState));
        let err = p.check("SET CD SPEED", Effect::DriveState).unwrap_err();
        assert_eq!(err.effect, Effect::DriveState);
        // The opt-in policy permits reads and drive state, nothing else.
        let o = Policy::ReadOnlyWithDriveState;
        assert!(o.permits(Effect::Read));
        assert!(o.permits(Effect::DriveState));
        assert!(!o.permits(Effect::Write));
        assert!(!o.permits(Effect::Unknown));
        assert!(!o.permits(Effect::WriteMedium));
        assert!(!o.permits(Effect::WriteDevice));
    }

    #[test]
    fn each_write_class_needs_its_own_policy() {
        let all = [
            Effect::Read,
            Effect::DriveState,
            Effect::WriteMedium,
            Effect::WriteDevice,
            Effect::TapeMotion,
            Effect::Write,
            Effect::Unknown,
        ];
        let allowed = |p: Policy| {
            all.iter()
                .copied()
                .filter(|&e| p.permits(e))
                .collect::<Vec<_>>()
        };
        assert_eq!(allowed(Policy::ReadOnly), [Effect::Read]);
        assert_eq!(
            allowed(Policy::ReadOnlyWithDriveState),
            [Effect::Read, Effect::DriveState]
        );
        assert_eq!(
            allowed(Policy::WriteMedium),
            [Effect::Read, Effect::WriteMedium]
        );
        assert_eq!(
            allowed(Policy::WriteDevice),
            [Effect::Read, Effect::WriteDevice]
        );
        // The default refuses both write classes and says which.
        let e = Policy::default()
            .check("WRITE (10)", Effect::WriteMedium)
            .unwrap_err();
        assert_eq!(e.policy, Policy::ReadOnly);
        assert!(Policy::default()
            .check("block write", Effect::WriteDevice)
            .is_err());
        // Neither write policy permits the other's writes or generic writes.
        assert!(!Policy::WriteMedium.permits(Effect::WriteDevice));
        assert!(!Policy::WriteDevice.permits(Effect::WriteMedium));
        // Tape motion is its own class: only its policy permits it, and that
        // policy permits no write class.
        assert_eq!(
            allowed(Policy::ReadOnlyWithTapeMotion),
            [Effect::Read, Effect::TapeMotion]
        );
        for p in [
            Policy::ReadOnly,
            Policy::ReadOnlyWithDriveState,
            Policy::WriteMedium,
            Policy::WriteDevice,
        ] {
            assert!(!p.permits(Effect::TapeMotion), "{p:?}");
        }
    }
}
