// SPDX-License-Identifier: GPL-3.0-or-later
//! DV and HDV tape capture.
//!
//! - [`dif`], [`packs`], [`audio`], [`frame`]: the 25 Mbit/s DV stream
//!   (DIF sequences and blocks, subcode/VAUX/AAUX packs, audio shuffling,
//!   per-block error status).
//! - [`assemble`]: isochronous packets (IEC 61883-2 / -4) into DV frames with
//!   missing-packet detection, or into an MPEG-2 transport stream (HDV).
//! - [`avi`]: DV-AVI type 2 writer with OpenDML (files over 1 GiB).
//! - [`scene`]: scene splitting by recording date/time, time code breaks and
//!   format changes.
//! - [`project`], [`capture`], [`recover`], [`info`], [`convert`]: the capture
//!   project folder, `dv capture`, multi-pass dropout recovery, `dv info` and
//!   the optional MP4 conversion through ffmpeg.
//! - [`synth`]: synthetic DV frames and a tape with scenes, blank stretches and
//!   dropouts, played by `drivesalvage_firewire::sim`.
//!
//! # Provenance
//!
//! Written from public documents only: IEC 61834-2 and -4 and SMPTE 314M as
//! described publicly in ITU-R BT.1618 and RFC 6469 (DIF block and sequence
//! layout, block IDs, header DSF/APT, video STA codes, pack layout of time
//! code 13h, recording date 62h/52h and time 63h/53h, VAUX source 60h and
//! source control 61h, AAUX source 50h and source control 51h, audio sample
//! shuffling and the 12-bit nonlinear quantisation), IEC 61883-1/-2/-4 (CIP
//! streams), the DVRescue project's public documentation of STA codes and
//! multi-pass comparison (documentation only, no code), Microsoft's AVI RIFF
//! reference and the OpenDML AVI File Format Extensions 1.02 (DV-AVI type 2,
//! super and standard indexes), and our own observations of frames produced by
//! ffmpeg's DV encoder used as a black box (pack placement, padding). No
//! dvgrab, libdv, libiec61883, ffmpeg, DVRescue or other implementation source
//! was read.

pub mod assemble;
pub mod audio;
pub mod avi;
pub mod capture;
pub mod convert;
pub mod dif;
pub mod frame;
pub mod info;
pub mod packs;
pub mod project;
pub mod recover;
pub mod scene;
pub mod synth;
