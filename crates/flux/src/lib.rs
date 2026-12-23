// SPDX-License-Identifier: GPL-3.0-or-later
//! Floppy disk recovery from flux captures and sector images.
//!
//! A flux image ([`scp`] SuperCard Pro, [`kryoflux`] stream files, [`hfe`]
//! HxC bitcells) gives, per track, the time between magnetic flux
//! transitions over several revolutions. [`pll`] recovers the bit cells
//! from it with a software phase-locked loop that follows speed drift; the
//! decoders find sectors in the cells: [`mfm`] (IBM System 34 MFM: PC,
//! Atari ST, Amstrad, MSX), [`fm`] (IBM 3740 FM: 8" and single density),
//! [`amiga`] (AmigaDOS trackdisk MFM), [`apple2`] (Apple II 6-and-2
//! GCR), [`dos32`] (Apple II 5-and-3 GCR, DOS 3.2), [`mac`] (Macintosh
//! 400K/800K GCR, speed zones, tag bytes) and [`c64`] (Commodore 1541
//! 4-to-5 GCR, speed zones). [`g64`] reads 1541 bit-level images and
//! [`container`] writes D64 (with error bytes) and DiskCopy 4.2 images.
//! [`vote`] merges the copies of each
//! sector from all revolutions: the first copy whose CRC is good wins;
//! otherwise the copies are voted bit by bit and sectors whose bits differ
//! between revolutions are reported as weak. [`disk`] lays the sectors out
//! as a plain sector image (`.img`, `.st`, `.adf`) with a list of good and
//! bad byte ranges for a GNU ddrescue style mapfile, and reports every
//! track (format, sectors good/bad/missing, RPM, data rate).
//!
//! Sector images made by other tools, [`imd`] (ImageDisk) and [`td0`]
//! (Teledisk, including its LZSS/adaptive-Huffman "advanced" compression,
//! [`lzhuf`]), are converted to the same sector image plus map.
//!
//! [`synth`] is the other direction, used as the fixture generator of the
//! tests: sector data to MFM/FM/Amiga cells, cells to flux with jitter,
//! drift and weak bits, and writers for every input format.
//!
//! Provenance: original code. The formats and encodings are implemented
//! from public documents, cited in each module: the SuperCard Pro image
//! specification 2.5 (Jim Drew), the KryoFlux stream file documentation
//! rev. 1.1 (Jean Louis-Guerin), the HxC "HFE file format" document, ECMA-70
//! / ECMA-125 / ISO 8860 and ECMA-59 / ISO 7065 (IBM-compatible MFM and FM
//! track formats), the Amiga Hardware Reference Manual (disk DMA, MFM
//! odd/even encoding) and the AmigaDOS trackdisk sector layout, Dave
//! Dunfield's ImageDisk documentation (IMD file format) and the public
//! Teledisk format notes, and H. Okumura's description of LZSS with
//! adaptive Huffman coding (LZHUF), *Beneath Apple DOS* (Apple II
//! GCR, 6-and-2 and 5-and-3) and *Understanding the Apple II*, Peter
//! Schepers' D64 and G64 notes and the VICE manual (Commodore 1541), the
//! Macintosh hardware guide, Wikipedia's GCR pages and the "Crazy Disk
//! Encoding Schemes" write-up (Macintosh GCR), and the DiskCopy 4.2
//! format description. No source code of Greaseweazle,
//! FluxEngine, HxC tools, SAMdisk, disk-analyse, fluxfox, KryoFlux DTC or
//! any other floppy tool was read; Greaseweazle's `gw convert` was run as a
//! black box to make test images (see `tests/oracle.sh`).
//!
//! # Safety
//!
//! Read-only: inputs are files that are only read. Nothing here talks to a
//! drive. Every parser is bounds-checked, refuses inputs over its size cap
//! and is fuzz-tested with truncated and bit-flipped inputs.

pub mod amiga;
pub mod apple2;
pub mod c64;
pub mod container;
pub mod crc;
pub mod disk;
pub mod dos32;
pub mod fm;
pub mod g64;
pub mod hfe;
pub mod imd;
pub mod kryoflux;
pub mod lzhuf;
pub mod mac;
pub mod mfm;
pub mod pll;
pub mod scp;
pub mod secimg;
pub mod synth;
pub mod td0;
pub mod track;
pub mod vote;

mod error;
mod open;

pub use disk::{DecodeOptions, DiskReport, Geometry};
pub use error::Error;
pub use open::{decode, open, Input, InputKind};
pub use track::{BitTrack, Encoding, FluxTrack, RawTrack, TrackSource};

#[cfg(test)]
mod gcr_tests;
#[cfg(test)]
mod tests;
