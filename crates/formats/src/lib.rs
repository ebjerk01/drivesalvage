// SPDX-License-Identifier: GPL-3.0-or-later
//! Optical disc image formats: a common disc layout model, readers and writers for
//! CUE/BIN, ISO and CloneCD (CCD/IMG/SUB), and conversion between them that reports
//! every lossy step.
//!
//! - [`layout`]: sessions, tracks, indexes, gaps, flags, ISRC/catalog and the
//!   mapping of each LBA to the file bytes that hold it ([`DiscLayout`]).
//! - [`source`]: [`SectorSource`], one sector by absolute LBA from the image files,
//!   with what is stored (raw 2352, 2048 user data, 2336 Mode 2 body, subchannel).
//! - [`cue`]: CUE sheet parser and writer, and the mapping to the layout.
//! - [`iso`]: a single Mode 1 data track of 2048-byte sectors.
//! - [`ccd`]: the CloneCD control file (INI), with its raw TOC entries.
//! - [`chd`]: MAME CHD v5 (read v3-v5, write v5) of CD-ROMs and DVD-ROMs, with
//!   SHA-1 verification; codecs from the `chd` crate.
//! - [`mds`]: Alcohol 120% MDS/MDF (read and write; recorded read-error/DPM data
//!   kept as evidence).
//! - [`nrg`]: Nero NRG, version 1 and 2 footers (read; disc-at-once write).
//! - [`cdi`]: DiscJuggler CDI (read).
//! - [`userdata`]: the 2048-byte user data of an image's data tracks as one
//!   seekable stream, for file system analysis.
//! - [`subq`]: subchannel layouts and the Q-channel CRC; Q/P generation.
//! - [`open`]: format detection and opening an image from a path.
//! - [`convert`]: conversion between formats with a [`ConvertReport`].
//! - [`inspect`]: a summary of an image, with optional per-sector verification.
//! - [`container`]: container formats decoded on the fly to the plain image they
//!   hold: [`dmg`] (Apple UDIF), [`vhd`], [`vhdx`], [`isz`], [`aaruf`]
//!   (AaruFormat 1 and 2, CDs as raw sectors with their track table), and the
//!   virtual-machine and forensic disk formats [`qcow2`], [`vmdk`], [`vdi`] and
//!   [`ewf`] (E01). Apple `.cdr` masters are plain images and open like ISO files.
//! - [`redumper`]: import of a redumper dump (`.scram`, `.subcode`, `.toc`) to
//!   BIN/CUE.
//! - [`hash`] and [`dat`]: redump-style per-track CRC32/MD5/SHA-1, clrmamepro/Logiqx
//!   DAT files, and verification of an image against a DAT.
//! - [`fsio`]: file safety: inputs must be regular files, outputs never replace an
//!   input and never an existing file without `force`.
//!
//! # Provenance
//!
//! Written from public documentation only; each module cites its sources:
//! the CDRWIN cue sheet format as documented publicly (the cdrdao and CDRWIN
//! user documentation, the Hydrogenaudio knowledgebase article "Cue sheet") and the
//! MMC-6 (T10/1836-D) clause on the SEND CUE SHEET command for the CONTROL/ADR
//! semantics; ECMA-130 (2nd ed., 1996) for sector layouts and the subcode Q channel;
//! the Red Book (IEC 60908) Q-channel CRC as summarised in ECMA-130 clause 22;
//! community descriptions of the CloneCD control file (INI keys, the 96-byte
//! de-interleaved subchannel); the MMC-6 READ TOC/PMA/ATIP format 0010b (raw TOC)
//! for TOC entry fields; the RIFF/WAVE layout from the Microsoft Multimedia
//! Programmer's Reference. No code of libmirage, cdrdao, bchunk, ccd2iso, Aaru,
//! redumper or any other image tool was read or copied.
//!
//! Raw sector building and checking use `drivesalvage-cdsector`.

pub mod aaruf;
mod bytes;
pub mod ccd;
pub mod cdi;
pub mod cdtext;
pub mod chd;
pub mod container;
pub mod convert;
pub mod cue;
pub mod dat;
pub mod dmg;
pub mod error;
pub mod ewf;
pub mod fsio;
pub mod hash;
pub mod inspect;
pub mod iso;
pub mod isz;
pub mod layout;
pub mod mds;
pub mod msf;
pub mod nrg;
pub mod open;
pub mod qcode;
pub mod qcow2;
pub mod redumper;
pub mod source;
pub mod subq;
pub mod userdata;
pub mod vdi;
pub mod vhd;
pub mod vhdx;
pub mod vmdk;
mod wave;

#[cfg(test)]
mod oracle_tests;

pub use convert::{convert, ConvertOptions, ConvertReport, Loss, LossKind, Target};
pub use error::FormatError;
pub use inspect::{inspect, InspectReport};
pub use layout::{
    CdText, DiscLayout, DiscType, Extent, ExtentData, FileKind, Flags, ImageFile, Index,
    SectorFormat, Session, Track, TrackMode,
};
pub use open::{open, Container, Format, Image};
pub use source::{Content, FileSource, Sector, SectorSource};
