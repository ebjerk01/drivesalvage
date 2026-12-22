// SPDX-License-Identifier: GPL-3.0-or-later
//! AaruFormat images (`.aaruf`, `.aif`, the native format of the Aaru data
//! preservation suite), read-only: versions 1 and 2.
//!
//! The image is decoded on the fly into a plain stream: for a CD (a track table
//! with CD track types) raw 2352-byte sectors from LBA 0, the sync, header, EDC and
//! ECC rebuilt where the image records them as regenerable and taken from the
//! image where it stores them; for anything else the user data as stored (2048
//! bytes per sector for DVD/BD, 512 for disks). The CD track table becomes the disc
//! layout, so `inspect`, `convert`, the disc commands and the virtual drive see the
//! tracks.
//!
//! Read: the header (v1 UTF-16 and v2 UTF-8 application name, feature bits),
//! the index (`INDX`, `IDX2`, `IDX3` with child indexes), data blocks (`DBLK`:
//! none, LZMA, FLAC, Zstandard), deduplication tables (`DDT*` of version 1;
//! `DDT2` with one or two levels and `DDTS`/`TDTS` subtables), the per-sector
//! status (not dumped, errored, ...), CD sector prefix and suffix tables (types
//! 69/70 of version 2, the "corrected" 76/77 of version 1) and the track table
//! (`TRKS`). Every CRC64 is checked (byte-swapped in version 1 images, as the
//! specification says). Not exported: negative and overflow sectors (lead-in,
//! lead-out), subchannel, media and sector tags, flux and bitstream data, Mode 2
//! sectors stored without their subheader (refused when read, not guessed).
//!
//! Hostile input: every table and block size is checked against the file size and
//! the container caps before anything is allocated or decompressed, every pointer
//! against its block, and index recursion is bounded.
//!
//! # Provenance
//!
//! Written from the AaruFormat specification only (the `docs/spec` AsciiDoc of
//! libaaruformat, https://github.com/aaru-dps/libaaruformat, commit 3ae2633:
//! header, index 1-3, data block, DDT and DDT2, tracks, compression and CRC64
//! appendices). No code of libaaruformat or Aaru was read. Facts the specification
//! leaves open were observed black-box on files Aaru 5.4.2 (version 1) and Aaru
//! 6.0.0-beta.4 (version 2) wrote from known CUE/BIN and ISO images: version 1
//! `DDT*` tables store a zero CRC64; the user-data table entries of CD data
//! sectors carry status 3; `DDT2` entries are 8 bytes with the status in the top 4
//! bits; a track's `start` includes its pregap, except that of the first track
//! (which lies before LBA 0); version 1 audio blocks are FLAC streams.

use std::fs::File;
use std::io;
use std::sync::Arc;

use drivesalvage_cdsector::layout::SYNC;
use drivesalvage_cdsector::{build_sector, build_xa_sector, Mode, Msf, Subheader, SECTOR_SIZE};

use crate::container::{
    bad, le16, le32, le64, pread, pread_vec, ChecksumCheck, ContainerInfo, ContainerKind, Decoder,
    Progress, MAX_CHUNK, MAX_TABLE,
};
use crate::layout::{
    CdText, DiscLayout, Extent, ExtentData, Flags, ImageFile, Index, SectorFormat, Track, TrackMode,
};

/// The file magic.
pub(crate) const MAGIC: &[u8; 8] = b"AARUFRMT";

const fn id(b: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*b)
}
const ID_DBLK: u32 = id(b"DBLK");
const ID_DDT1: u32 = id(b"DDT*");
const ID_DDT2: u32 = id(b"DDT2");
const ID_DDTS: u32 = id(b"DDTS");
const ID_TDTS: u32 = id(b"TDTS");
const ID_INDX: u32 = id(b"INDX");
const ID_IDX2: u32 = id(b"IDX2");
const ID_IDX3: u32 = id(b"IDX3");
const ID_TRKS: u32 = id(b"TRKS");

/// Data types (specification annex B) used here.
const DT_USER: u16 = 1;
const DT_PREFIX: u16 = 69;
const DT_SUFFIX: u16 = 70;
const DT_SUBCHANNEL: u16 = 71;
const DT_PREFIX_CORRECTED: u16 = 76;
const DT_SUFFIX_CORRECTED: u16 = 77;

/// Feature bits of `featureIncompatible` this reader implements: Zstandard
/// blocks, and `biggestSectorSize` holding a shift (the field is not used).
const KNOWN_INCOMPATIBLE: u64 = 0b11;

/// Most index entries accepted, over all (child) indexes.
const MAX_INDEX_ENTRIES: u64 = 1 << 20;
/// Deepest chain of child indexes followed.
const MAX_INDEX_DEPTH: u32 = 16;
/// Decoded blocks kept.
const CACHE_BLOCKS: usize = 4;

/// Sector statuses of `DDT2` entries.
const ST_NOT_DUMPED: u8 = 0;
const ST_DUMPED: u8 = 1;
const ST_ERRORED: u8 = 2;
const ST_MODE1_CORRECT: u8 = 3;
const ST_FORM1_OK: u8 = 4;
const ST_FORM2_OK: u8 = 5;
const ST_FORM2_NO_CRC: u8 = 6;
const ST_UNRECORDED: u8 = 8;
const ST_ENCRYPTED: u8 = 9;

const fn crc_table() -> [u64; 256] {
    let mut t = [0u64; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u64;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xC96C_5795_D787_0F42
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC_TABLE: [u64; 256] = crc_table();

/// CRC64-ECMA as the specification uses it (reflected, all-ones initial value and
/// final XOR).
pub(crate) fn crc64(data: &[u8]) -> u64 {
    let mut c = !0u64;
    for &b in data {
        c = CRC_TABLE[((c ^ b as u64) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

fn unsupported(m: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, m.into())
}

/// The master header.
#[derive(Debug, Clone)]
struct Header {
    major: u8,
    minor: u8,
    app: String,
    app_major: u8,
    app_minor: u8,
    media: u32,
    index: u64,
    guid: Option<[u8; 16]>,
    incompatible: u64,
    compatible_ro: u64,
}

fn parse_header(f: &File, len: u64) -> io::Result<Header> {
    if len < 0x68 {
        return Err(bad("shorter than an AaruFormat header"));
    }
    let n = len.min(0x93) as usize;
    let mut h = vec![0u8; n];
    pread(f, 0, &mut h)?;
    if &h[..8] != MAGIC {
        return Err(bad("no AaruFormat magic"));
    }
    let (major, minor) = (h[0x48], h[0x49]);
    if !(1..=2).contains(&major) {
        return Err(unsupported(format!(
            "AaruFormat version {major}.{minor} is not supported (versions 1 and 2 are)"
        )));
    }
    let name = &h[8..0x48];
    let app = if major == 1 {
        let u: Vec<u16> = name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        String::from_utf16_lossy(&u)
    } else {
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        String::from_utf8_lossy(&name[..end]).into_owned()
    };
    let mut hd = Header {
        major,
        minor,
        app,
        app_major: h[0x4a],
        app_minor: h[0x4b],
        media: le32(&h, 0x4c),
        index: le64(&h, 0x50),
        guid: None,
        incompatible: 0,
        compatible_ro: 0,
    };
    if major >= 2 {
        if n < 0x93 {
            return Err(bad("shorter than an AaruFormat version 2 header"));
        }
        let mut g = [0u8; 16];
        g.copy_from_slice(&h[0x68..0x78]);
        hd.guid = Some(g);
        hd.compatible_ro = le64(&h, 0x83);
        hd.incompatible = le64(&h, 0x8b);
        let unknown = hd.incompatible & !KNOWN_INCOMPATIBLE;
        if unknown != 0 {
            return Err(unsupported(format!(
                "the image needs AaruFormat features this reader does not implement \
                 (featureIncompatible bits {unknown:#x})"
            )));
        }
    }
    if hd.index == 0 || hd.index >= len {
        return Err(bad(format!(
            "the index offset {} is outside the file",
            hd.index
        )));
    }
    Ok(hd)
}

/// One index entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    block: u32,
    dtype: u16,
    off: u64,
}

/// Compares a stored CRC64 with data; version 1 stores it byte-swapped.
fn crc_matches(v1: bool, data: &[u8], stored: u64) -> bool {
    let c = crc64(data);
    stored == if v1 { c.swap_bytes() } else { c }
}

fn read_index(
    f: &File,
    len: u64,
    off: u64,
    v1: bool,
    depth: u32,
    out: &mut Vec<Entry>,
    crc_ok: &mut bool,
) -> io::Result<()> {
    if depth > MAX_INDEX_DEPTH {
        return Err(bad("the index chain is deeper than accepted"));
    }
    if off.saturating_add(28) > len {
        return Err(bad(format!("the index at {off} is outside the file")));
    }
    let mut h = [0u8; 28];
    let hn = (len - off).min(28) as usize;
    pread(f, off, &mut h[..hn])?;
    let (n, crc, hl) = match le32(&h, 0) {
        ID_INDX => (le16(&h, 4) as u64, le64(&h, 6), 14u64),
        ID_IDX2 => (le64(&h, 4), le64(&h, 12), 20),
        ID_IDX3 => (le64(&h, 4), le64(&h, 12), 28),
        _ => return Err(bad(format!("no index block at {off}"))),
    };
    if n.saturating_add(out.len() as u64) > MAX_INDEX_ENTRIES || off + hl + n * 14 > len {
        return Err(bad(format!(
            "the index at {off} has an impossible size ({n} entries)"
        )));
    }
    let raw = pread_vec(f, off + hl, n * 14, MAX_TABLE, "index")?;
    if !crc_matches(v1, &raw, crc) {
        *crc_ok = false;
    }
    for e in raw.as_chunks::<14>().0 {
        let e = Entry {
            block: le32(e, 0),
            dtype: le16(e, 4),
            off: le64(e, 6),
        };
        if e.block == ID_IDX3 && e.off != off {
            read_index(f, len, e.off, v1, depth + 1, out, crc_ok)?;
        } else {
            out.push(e);
        }
    }
    Ok(())
}

/// Decompresses one payload.
fn decompress(comp: u16, payload: &[u8], len: usize, what: &str) -> io::Result<Vec<u8>> {
    let out = match comp {
        0 => {
            if payload.len() < len {
                return Err(bad(format!(
                    "{what}: {} bytes stored, {len} expected",
                    payload.len()
                )));
            }
            payload[..len].to_vec()
        }
        1 => {
            if payload.len() < 5 {
                return Err(bad(format!("{what}: LZMA payload without its properties")));
            }
            let opts = lzma_rs::decompress::Options {
                unpacked_size: lzma_rs::decompress::UnpackedSize::UseProvided(Some(len as u64)),
                memlimit: Some(2 * MAX_CHUNK as usize),
                allow_incomplete: false,
            };
            let mut out = Vec::with_capacity(len);
            lzma_rs::lzma_decompress_with_options(&mut &payload[..], &mut out, &opts)
                .map_err(|e| bad(format!("{what}: LZMA: {e}")))?;
            out
        }
        2 => flac(payload, len).map_err(|e| bad(format!("{what}: FLAC: {e}")))?,
        4 => zrip::decompress_with_limit(payload, len)
            .map_err(|e| bad(format!("{what}: Zstandard: {e:?}")))?,
        3 | 5 => {
            return Err(unsupported(format!(
                "{what}: subchannel compression (CST) is only used for subchannel data, \
                 which is not read"
            )))
        }
        c => return Err(unsupported(format!("{what}: unknown compression {c}"))),
    };
    if out.len() != len {
        return Err(bad(format!(
            "{what}: decompressed to {} bytes, {len} expected",
            out.len()
        )));
    }
    Ok(out)
}

/// A FLAC stream of 16-bit stereo audio, as little-endian interleaved samples.
fn flac(payload: &[u8], len: usize) -> io::Result<Vec<u8>> {
    let mut r =
        claxon::FlacReader::new(io::Cursor::new(payload)).map_err(|e| bad(e.to_string()))?;
    let si = r.streaminfo();
    if si.channels != 2 || si.bits_per_sample != 16 {
        return Err(bad(format!(
            "{} channels of {} bits, not CD audio",
            si.channels, si.bits_per_sample
        )));
    }
    let mut out = Vec::with_capacity(len);
    for s in r.samples() {
        let s = s.map_err(|e| bad(e.to_string()))?;
        // Observed: the stream may run past the block (encoder padding); the
        // block's length is what counts.
        if out.len() >= len {
            break;
        }
        out.extend_from_slice(&(s as i16).to_le_bytes());
    }
    Ok(out)
}

/// How the entries of a deduplication table are decoded.
#[derive(Debug, Clone, Copy)]
enum Enc {
    /// `DDT2`: a status in the top four bits, then the pointer.
    V2 { sbits: u32, dshift: u32, bas: u32 },
    /// `DDT*`: `offset << shift | item`; 0 is a sector not dumped.
    V1 { shift: u32 },
    /// `DDT*` of corrected prefixes/suffixes: flags in bits 24..32.
    V1Corrected,
}

/// A deduplication table, flattened to one entry per sector.
#[derive(Debug, Clone)]
struct Ddt {
    raw: Vec<u64>,
    enc: Enc,
    negative: u64,
    overflow: u64,
    levels: u8,
    width: usize,
}

/// Where a sector is: block offset and item.
type Loc = Option<(u64, u64)>;

impl Ddt {
    /// Sectors of the user area (without negative and overflow sectors).
    fn user_sectors(&self) -> u64 {
        (self.raw.len() as u64).saturating_sub(self.negative + self.overflow)
    }

    /// Status and location of internal entry `i`.
    fn get(&self, i: u64) -> (u8, Loc) {
        let Some(&v) = self.raw.get(i as usize) else {
            return (ST_NOT_DUMPED, None);
        };
        match self.enc {
            Enc::V2 { sbits, dshift, bas } => {
                let st = (v >> sbits) as u8;
                let ptr = v & ((1u64 << sbits) - 1);
                if ptr == 0 {
                    return (st, None);
                }
                let off = (ptr >> dshift)
                    .checked_shl(bas)
                    .filter(|o| o >> bas == ptr >> dshift);
                (st, off.map(|o| (o, ptr & ((1u64 << dshift) - 1))))
            }
            Enc::V1 { shift } => {
                if v == 0 {
                    (ST_NOT_DUMPED, None)
                } else {
                    (ST_DUMPED, Some((v >> shift, v & ((1u64 << shift) - 1))))
                }
            }
            Enc::V1Corrected => {
                // Flags (specification, corrected sector tables) as DDT2 statuses.
                let st = match v & 0xFF00_0000 {
                    0x1000_0000 => ST_NOT_DUMPED,
                    0x2000_0000 => ST_MODE1_CORRECT,
                    0x3000_0000 => ST_FORM1_OK,
                    0x4000_0000 => ST_FORM2_OK,
                    0x5000_0000 => ST_FORM2_NO_CRC,
                    _ => ST_DUMPED,
                };
                (st, None)
            }
        }
    }
}

/// Reads a table payload after a header of `hl` bytes at `off`.
#[allow(clippy::too_many_arguments)]
fn table_payload(
    f: &File,
    flen: u64,
    off: u64,
    hl: u64,
    comp: u16,
    clen: u64,
    len: u64,
    crc: u64,
    v1: bool,
    what: &str,
) -> io::Result<Vec<u8>> {
    if len > MAX_TABLE || clen > MAX_TABLE || off + hl + clen > flen {
        return Err(bad(format!(
            "{what}: impossible size ({clen} stored, {len} decoded)"
        )));
    }
    let p = pread_vec(f, off + hl, clen, MAX_TABLE, what)?;
    let d = decompress(comp, &p, len as usize, what)?;
    // Version 1 deduplication tables were observed to store 0 here.
    if crc != 0 && !crc_matches(v1, &d, crc) {
        return Err(bad(format!("{what} fails its CRC64")));
    }
    Ok(d)
}

fn entries_of(d: &[u8], n: u64, what: &str) -> io::Result<(Vec<u64>, usize)> {
    if n == 0 || !(d.len() as u64).is_multiple_of(n) {
        return Err(bad(format!("{what}: {} bytes for {n} entries", d.len())));
    }
    let w = (d.len() as u64 / n) as usize;
    let v = match w {
        4 => d
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| le32(c, 0) as u64)
            .collect(),
        8 => d.as_chunks::<8>().0.iter().map(|c| le64(c, 0)).collect(),
        _ => return Err(bad(format!("{what}: {w}-byte entries"))),
    };
    Ok((v, w))
}

/// A `DDT2` header.
#[derive(Debug, Clone, Copy)]
struct Ddt2Head {
    id: u32,
    dtype: u16,
    comp: u16,
    levels: u8,
    level: u8,
    negative: u64,
    blocks: u64,
    overflow: u64,
    start: u64,
    bas: u8,
    dshift: u8,
    tshift: u8,
    entries: u64,
    clen: u64,
    len: u64,
    crc: u64,
}

const DDT2_HEADER: u64 = 85;
const DDT1_HEADER: u64 = 49;
const DBLK_HEADER: u64 = 36;

fn ddt2_head(f: &File, flen: u64, off: u64) -> io::Result<Ddt2Head> {
    if off.saturating_add(DDT2_HEADER) > flen {
        return Err(bad(format!(
            "deduplication table at {off} is outside the file"
        )));
    }
    let mut h = [0u8; DDT2_HEADER as usize];
    pread(f, off, &mut h)?;
    Ok(Ddt2Head {
        id: le32(&h, 0),
        dtype: le16(&h, 4),
        comp: le16(&h, 6),
        levels: h[8],
        level: h[9],
        negative: le32(&h, 18) as u64,
        blocks: le64(&h, 22),
        overflow: le32(&h, 30) as u64,
        start: le64(&h, 34),
        bas: h[42],
        dshift: h[43],
        tshift: h[44],
        entries: le64(&h, 45),
        clen: le64(&h, 53),
        len: le64(&h, 61),
        crc: le64(&h, 77),
    })
}

fn load_ddt2(f: &File, flen: u64, off: u64) -> io::Result<Ddt> {
    let h = ddt2_head(f, flen, off)?;
    let what = format!("deduplication table (type {}) at {off}", h.dtype);
    if h.id != ID_DDT2 || h.level != 0 || h.levels == 0 {
        return Err(bad(format!("{what}: not a first-level DDT2 header")));
    }
    if h.levels > 2 {
        return Err(unsupported(format!(
            "{what}: {} table levels (one and two are read)",
            h.levels
        )));
    }
    if h.dshift > 32 || h.bas > 40 || h.tshift > 30 {
        return Err(bad(format!("{what}: impossible shifts")));
    }
    if h.blocks > MAX_TABLE / 8 || h.negative + h.overflow > h.blocks {
        return Err(bad(format!("{what}: impossible sector count {}", h.blocks)));
    }
    let d = table_payload(
        f,
        flen,
        off,
        DDT2_HEADER,
        h.comp,
        h.clen,
        h.len,
        h.crc,
        false,
        &what,
    )?;
    let (top, width) = entries_of(&d, h.entries, &what)?;
    let sbits = if width == 8 { 60 } else { 28 };
    let enc = Enc::V2 {
        sbits,
        dshift: h.dshift as u32,
        bas: h.bas as u32,
    };
    let raw = if h.levels == 1 {
        if h.entries != h.blocks {
            return Err(bad(format!(
                "{what}: {} entries for {} sectors",
                h.entries, h.blocks
            )));
        }
        top
    } else {
        let span = 1u64 << h.tshift;
        if h.entries != h.blocks.div_ceil(span) {
            return Err(bad(format!(
                "{what}: {} first-level entries for {} sectors of {span}",
                h.entries, h.blocks
            )));
        }
        let mut all = vec![0u64; h.blocks as usize];
        for (i, &v) in top.iter().enumerate() {
            let ptr = v & ((1u64 << sbits) - 1);
            if ptr == 0 {
                continue;
            }
            let sub = ptr
                .checked_shl(h.bas as u32)
                .filter(|s| s >> h.bas == ptr)
                .ok_or_else(|| bad(format!("{what}: subtable pointer out of range")))?;
            let s = ddt2_head(f, flen, sub)?;
            let swhat = format!("deduplication subtable at {sub}");
            if !matches!(s.id, ID_DDTS | ID_TDTS | ID_DDT2) || s.level != 1 {
                return Err(bad(format!("{swhat}: not a second-level table")));
            }
            if s.dshift != h.dshift || s.bas != h.bas || s.dtype != h.dtype {
                return Err(bad(format!("{swhat}: differs from its first level")));
            }
            let first = i as u64 * span;
            let n = span.min(h.blocks - first);
            if s.entries != n && s.entries != span {
                return Err(bad(format!("{swhat}: {} entries, {n} expected", s.entries)));
            }
            if s.start != 0 && s.start != first {
                return Err(bad(format!(
                    "{swhat}: starts at {}, {first} expected",
                    s.start
                )));
            }
            let sd = table_payload(
                f,
                flen,
                sub,
                DDT2_HEADER,
                s.comp,
                s.clen,
                s.len,
                s.crc,
                false,
                &swhat,
            )?;
            let (sv, sw) = entries_of(&sd, s.entries, &swhat)?;
            if sw != width {
                return Err(bad(format!(
                    "{swhat}: entry width differs from its first level"
                )));
            }
            all[first as usize..(first + n) as usize].copy_from_slice(&sv[..n as usize]);
        }
        all
    };
    Ok(Ddt {
        raw,
        enc,
        negative: h.negative,
        overflow: h.overflow,
        levels: h.levels,
        width,
    })
}

fn load_ddt1(f: &File, flen: u64, off: u64) -> io::Result<(u16, Ddt)> {
    if off.saturating_add(DDT1_HEADER) > flen {
        return Err(bad(format!(
            "deduplication table at {off} is outside the file"
        )));
    }
    let mut h = [0u8; DDT1_HEADER as usize];
    pread(f, off, &mut h)?;
    let (dtype, comp, shift, n) = (le16(&h, 4), le16(&h, 6), h[8], le64(&h, 9));
    let what = format!("deduplication table (type {dtype}) at {off}");
    if le32(&h, 0) != ID_DDT1 || shift > 40 || n > MAX_TABLE / 8 {
        return Err(bad(format!("{what}: not a usable DDT header")));
    }
    let d = table_payload(
        f,
        flen,
        off,
        DDT1_HEADER,
        comp,
        le64(&h, 17),
        le64(&h, 25),
        le64(&h, 41),
        true,
        &what,
    )?;
    let (raw, width) = entries_of(&d, n, &what)?;
    let enc = if matches!(dtype, DT_PREFIX_CORRECTED | DT_SUFFIX_CORRECTED) {
        Enc::V1Corrected
    } else {
        Enc::V1 {
            shift: shift as u32,
        }
    };
    Ok((
        dtype,
        Ddt {
            raw,
            enc,
            negative: 0,
            overflow: 0,
            levels: 1,
            width,
        },
    ))
}

/// One track of the `TRKS` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AaruTrack {
    pub sequence: u8,
    pub kind: u8,
    pub start: i64,
    pub end: i64,
    pub pregap: i64,
    pub session: u8,
    pub isrc: Option<String>,
    pub flags: u8,
}

impl AaruTrack {
    fn is_cd(&self) -> bool {
        matches!(self.kind, 0 | 2..=5)
    }
    fn mode(&self) -> TrackMode {
        match self.kind {
            0 => TrackMode::Audio,
            3..=5 => TrackMode::Mode2,
            _ => TrackMode::Mode1,
        }
    }
}

fn read_tracks(f: &File, flen: u64, off: u64, v1: bool) -> io::Result<(Vec<AaruTrack>, bool)> {
    if off.saturating_add(14) > flen {
        return Err(bad("the track table is outside the file"));
    }
    let mut h = [0u8; 14];
    pread(f, off, &mut h)?;
    let n = le16(&h, 4) as u64;
    if le32(&h, 0) != ID_TRKS || off + 14 + n * 41 > flen {
        return Err(bad("not a usable track table"));
    }
    let raw = pread_vec(f, off + 14, n * 41, MAX_TABLE, "track table")?;
    let ok = crc_matches(v1, &raw, le64(&h, 6));
    let tracks = raw
        .as_chunks::<41>()
        .0
        .iter()
        .map(|e| {
            let isrc = &e[27..40];
            let end = isrc.iter().position(|&b| b == 0).unwrap_or(isrc.len());
            let isrc = String::from_utf8_lossy(&isrc[..end]).trim().to_string();
            AaruTrack {
                sequence: e[0],
                kind: e[1],
                start: le64(e, 2) as i64,
                end: le64(e, 10) as i64,
                pregap: le64(e, 18) as i64,
                session: e[26],
                isrc: (!isrc.is_empty()).then_some(isrc),
                flags: e[40],
            }
        })
        .collect();
    Ok((tracks, ok))
}

/// What the header, index and track table say, without the tables.
struct Outline {
    head: Header,
    entries: Vec<Entry>,
    index_crc_ok: bool,
    tracks: Vec<AaruTrack>,
    tracks_crc_ok: bool,
}

fn outline(f: &File, flen: u64) -> io::Result<Outline> {
    let head = parse_header(f, flen)?;
    let v1 = head.major == 1;
    let mut entries = Vec::new();
    let mut index_crc_ok = true;
    read_index(f, flen, head.index, v1, 0, &mut entries, &mut index_crc_ok)?;
    let (tracks, tracks_crc_ok) = match entries.iter().rev().find(|e| e.block == ID_TRKS) {
        Some(e) => read_tracks(f, flen, e.off, v1)?,
        None => (Vec::new(), true),
    };
    Ok(Outline {
        head,
        entries,
        index_crc_ok,
        tracks,
        tracks_crc_ok,
    })
}

/// The track table of the image at `f`, if it describes a CD (else empty).
pub(crate) fn cd_tracks(f: &File, flen: u64) -> io::Result<Vec<AaruTrack>> {
    let o = outline(f, flen)?;
    Ok(if o.tracks.iter().any(AaruTrack::is_cd) {
        o.tracks
    } else {
        Vec::new()
    })
}

/// One decoded data block.
struct Block {
    ss: u64,
    data: Vec<u8>,
}

/// An opened AaruFormat image.
pub(crate) struct Aaru {
    f: File,
    flen: u64,
    head: Header,
    entries: Vec<Entry>,
    user: Ddt,
    prefix: Option<Ddt>,
    suffix: Option<Ddt>,
    /// CD: raw sectors are rebuilt; else the user data is the stream.
    cd: bool,
    /// Track regions (first LBA, one past the last, track type) for CD sectors.
    regions: Vec<(u64, u64, u8)>,
    tracks: Vec<AaruTrack>,
    out: u64,
    sectors: u64,
    cache: Vec<(u64, Arc<Block>)>,
    last: Option<(u64, Vec<u8>)>,
    fields: Vec<(String, String)>,
    notes: Vec<String>,
    index_crc_ok: bool,
}

impl Aaru {
    /// Opens the image in `f` of `flen` bytes.
    pub(crate) fn open(f: File, flen: u64) -> io::Result<Aaru> {
        let o = outline(&f, flen)?;
        let v1 = o.head.major == 1;
        let mut user = None;
        let mut prefix = None;
        let mut suffix = None;
        let mut subchannel = false;
        let mut tags = 0usize;
        for e in &o.entries {
            match e.block {
                ID_DDT2 => {
                    if matches!(e.dtype, DT_USER | DT_PREFIX | DT_SUFFIX) {
                        let t = load_ddt2(&f, flen, e.off)?;
                        match e.dtype {
                            DT_USER => user = Some(t),
                            DT_PREFIX => prefix = Some(t),
                            _ => suffix = Some(t),
                        }
                    } else {
                        tags += 1;
                    }
                }
                ID_DDT1 => {
                    let (dtype, t) = load_ddt1(&f, flen, e.off)?;
                    match dtype {
                        DT_USER => user = Some(t),
                        DT_PREFIX_CORRECTED | DT_PREFIX => prefix = Some(t),
                        DT_SUFFIX_CORRECTED | DT_SUFFIX => suffix = Some(t),
                        _ => tags += 1,
                    }
                }
                ID_DBLK if e.dtype == DT_SUBCHANNEL => subchannel = true,
                ID_DBLK
                    if e.dtype != DT_USER
                        && !matches!(
                            e.dtype,
                            DT_PREFIX | DT_SUFFIX | DT_PREFIX_CORRECTED | DT_SUFFIX_CORRECTED
                        ) =>
                {
                    tags += 1
                }
                _ => {}
            }
        }
        let user = user.ok_or_else(|| {
            unsupported("the image has no user-data deduplication table (not a sector image: flux, tape or other content is not read)")
        })?;
        let cd = o.tracks.iter().any(AaruTrack::is_cd);
        let sectors = user.user_sectors();
        let mut a = Aaru {
            f,
            flen,
            head: o.head,
            entries: o.entries,
            user,
            prefix,
            suffix,
            cd,
            regions: Vec::new(),
            tracks: o.tracks,
            out: SECTOR_SIZE as u64,
            sectors,
            cache: Vec::new(),
            last: None,
            fields: Vec::new(),
            notes: Vec::new(),
            index_crc_ok: o.index_crc_ok,
        };
        if !o.tracks_crc_ok {
            a.notes.push("the track table fails its CRC64".into());
        }
        if !a.index_crc_ok {
            a.notes
                .push("the index fails its CRC64; its entries were used anyway".into());
        }
        if a.cd {
            let mut t: Vec<&AaruTrack> = a.tracks.iter().collect();
            t.sort_by_key(|t| t.start);
            for (i, tr) in t.iter().enumerate() {
                let first = tr.start.max(0) as u64;
                let end = t.get(i + 1).map_or(sectors, |n| n.start.max(0) as u64);
                a.regions.push((first, end.max(first), tr.kind));
            }
        } else {
            // The stream's sector size is that of the first stored sector.
            let first = (0..sectors).find_map(|l| a.user.get(a.user.negative + l).1);
            a.out = match first {
                Some((off, _)) => {
                    if off.saturating_add(DBLK_HEADER) > flen {
                        return Err(bad(format!("data block at {off} is outside the file")));
                    }
                    let mut h = [0u8; DBLK_HEADER as usize];
                    pread(&a.f, off, &mut h)?;
                    le32(&h, 8) as u64
                }
                None => 2048,
            };
            if a.out == 0 || a.out > 1 << 16 {
                return Err(bad(format!("sector size {} is not usable", a.out)));
            }
        }
        // Statuses of the user area.
        let mut missing = 0u64;
        let mut errored = 0u64;
        let mut unrecorded = 0u64;
        let mut encrypted = 0u64;
        for l in 0..sectors {
            let (st, loc) = a.user.get(a.user.negative + l);
            if loc.is_none() || st == ST_NOT_DUMPED {
                missing += 1;
            }
            match st {
                ST_ERRORED => errored += 1,
                ST_UNRECORDED => unrecorded += 1,
                ST_ENCRYPTED => encrypted += 1,
                _ => {}
            }
        }
        let h = &a.head;
        let mut fields = vec![
            (
                "format version".to_string(),
                format!("{}.{}", h.major, h.minor),
            ),
            (
                "application".to_string(),
                format!("{} {}.{}", h.app, h.app_major, h.app_minor),
            ),
            ("media type".to_string(), h.media.to_string()),
            ("sectors".to_string(), sectors.to_string()),
            (
                "deduplication table".to_string(),
                format!(
                    "{}, {} level(s), {}-byte entries",
                    if v1 { "DDT (version 1)" } else { "DDT2" },
                    a.user.levels,
                    a.user.width
                ),
            ),
        ];
        if let Some(g) = h.guid {
            fields.push(("guid".into(), crate::container::guid_le(&g)));
        }
        if h.compatible_ro != 0 {
            fields.push((
                "read-only features".into(),
                format!("{:#x}", h.compatible_ro),
            ));
        }
        if a.cd {
            fields.push(("tracks".into(), a.tracks.len().to_string()));
        } else {
            fields.push(("sector size".into(), a.out.to_string()));
        }
        fields.push(("sectors not dumped".into(), missing.to_string()));
        if errored > 0 {
            fields.push(("sectors dumped with errors".into(), errored.to_string()));
        }
        a.fields = fields;
        if missing > 0 {
            a.notes.push(format!(
                "{missing} sectors were not dumped: they read as zeros"
            ));
        }
        if unrecorded > 0 {
            a.notes.push(format!(
                "{unrecorded} sectors are marked physically unrecorded"
            ));
        }
        if encrypted > 0 {
            a.notes.push(format!(
                "{encrypted} sectors are stored encrypted, as on the medium (not decrypted)"
            ));
        }
        if a.user.negative + a.user.overflow > 0 {
            a.notes.push(format!(
                "{} sectors before LBA 0 and {} after the user area are stored but not exported",
                a.user.negative, a.user.overflow
            ));
        }
        if subchannel {
            a.notes
                .push("the image stores subchannel data; it is not exported".into());
        }
        if tags > 0 {
            a.notes
                .push(format!("{tags} media/sector tag blocks are not exported"));
        }
        if a.cd {
            if a.prefix.is_none() && a.suffix.is_none() {
                a.notes.push(
                    "no sector prefix/suffix tables: sync, header, EDC and ECC of data \
                     sectors stored as user data are generated"
                        .into(),
                );
            }
            if v1 {
                let unplaced = (0..sectors)
                    .filter(|&l| {
                        [&a.prefix, &a.suffix].iter().any(|t| {
                            t.as_ref().is_some_and(|t| {
                                t.get(l).0 == ST_DUMPED && t.raw.get(l as usize) != Some(&0)
                            })
                        })
                    })
                    .count();
                if unplaced > 0 {
                    a.notes.push(format!(
                        "{unplaced} sectors have a stored (incorrect) prefix or suffix in a \
                         version 1 corrected table, which this reader cannot place: their \
                         sync/header or EDC/ECC bytes read as zeros"
                    ));
                }
            }
        }
        Ok(a)
    }

    /// The description for `inspect`.
    pub(crate) fn info(&self) -> ContainerInfo {
        ContainerInfo {
            kind: ContainerKind::Aaru,
            path: String::new(),
            file_bytes: self.flen,
            size: self.sectors * self.out,
            variant: format!(
                "version {}{}",
                self.head.major,
                if self.cd {
                    ", CD (raw 2352-byte sectors rebuilt)"
                } else {
                    ""
                }
            ),
            fields: self.fields.clone(),
            parents: Vec::new(),
            notes: self.notes.clone(),
        }
    }

    fn v1(&self) -> bool {
        self.head.major == 1
    }

    /// Reads and decodes the data block at `off`; with `verify`, a CRC64 mismatch
    /// is an error, otherwise it is returned as `false`.
    fn read_block(&self, off: u64, verify: bool) -> io::Result<(Block, bool)> {
        if off.saturating_add(DBLK_HEADER) > self.flen {
            return Err(bad(format!("data block at {off} is outside the file")));
        }
        let mut h = [0u8; DBLK_HEADER as usize];
        pread(&self.f, off, &mut h)?;
        let what = format!("data block at {off}");
        if le32(&h, 0) != ID_DBLK {
            return Err(bad(format!("{what}: no block header")));
        }
        let (comp, ss, clen, len, crc) = (
            le16(&h, 6),
            le32(&h, 8) as u64,
            le32(&h, 12) as u64,
            le32(&h, 16) as u64,
            le64(&h, 28),
        );
        if len > MAX_CHUNK || clen > 2 * MAX_CHUNK || off + DBLK_HEADER + clen > self.flen {
            return Err(bad(format!(
                "{what}: impossible size ({clen} stored, {len} decoded)"
            )));
        }
        let p = pread_vec(&self.f, off + DBLK_HEADER, clen, 2 * MAX_CHUNK, &what)?;
        let data = decompress(comp, &p, len as usize, &what)?;
        let ok = crc_matches(self.v1(), &data, crc);
        if verify && !ok {
            return Err(bad(format!(
                "{what} fails its CRC64 (the image is damaged; `inspect --verify` lists \
                 every block)"
            )));
        }
        Ok((Block { ss, data }, ok))
    }

    fn block(&mut self, off: u64) -> io::Result<Arc<Block>> {
        if let Some(i) = self.cache.iter().position(|(o, _)| *o == off) {
            let e = self.cache.remove(i);
            let b = e.1.clone();
            self.cache.push(e);
            return Ok(b);
        }
        let (b, _) = self.read_block(off, true)?;
        let b = Arc::new(b);
        if self.cache.len() >= CACHE_BLOCKS {
            self.cache.remove(0);
        }
        self.cache.push((off, b.clone()));
        Ok(b)
    }

    /// Item `item` of the block at `off`, which must be `want` bytes (any size
    /// when `want` is 0).
    fn item(&mut self, off: u64, item: u64, want: u64) -> io::Result<Vec<u8>> {
        let b = self.block(off)?;
        if b.ss == 0 || (want != 0 && b.ss != want) {
            return Err(bad(format!(
                "data block at {off} holds {}-byte items, {want} expected",
                b.ss
            )));
        }
        let s = item
            .checked_mul(b.ss)
            .filter(|s| s + b.ss <= b.data.len() as u64)
            .ok_or_else(|| bad(format!("item {item} is past the end of the block at {off}")))?;
        Ok(b.data[s as usize..(s + b.ss) as usize].to_vec())
    }

    fn track_kind(&self, lba: u64) -> u8 {
        self.regions
            .iter()
            .find(|r| r.0 <= lba && lba < r.1)
            .or(self.regions.last())
            .map_or(2, |r| r.2)
    }

    /// Sector `lba` of the stream into `out` (`self.out` bytes).
    fn sector(&mut self, lba: u64, out: &mut [u8]) -> io::Result<()> {
        let i = self.user.negative + lba;
        let (st, loc) = self.user.get(i);
        out.fill(0);
        let Some((off, item)) = loc.filter(|_| st != ST_NOT_DUMPED || self.v1()) else {
            return Ok(());
        };
        if !self.cd {
            let d = self.item(off, item, self.out)?;
            out.copy_from_slice(&d);
            return Ok(());
        }
        let d = self.item(off, item, 0)?;
        if d.len() == SECTOR_SIZE {
            out.copy_from_slice(&d);
            return Ok(());
        }
        let kind = self.track_kind(lba);
        let msf =
            Msf::from_lba(lba as i32).ok_or_else(|| bad(format!("LBA {lba} has no CD address")))?;
        let (pst, ploc) = self
            .prefix
            .as_ref()
            .map_or((ST_MODE1_CORRECT, None), |t| t.get(i));
        let (sst, sloc) = self
            .suffix
            .as_ref()
            .map_or((ST_MODE1_CORRECT, None), |t| t.get(i));
        let s = match (d.len(), kind) {
            (2048, 0..=2) => build_sector(Mode::Mode1, msf, &d),
            (2336, 3..=5) => {
                let sub = Subheader::from_bytes([d[0], d[1], d[2], d[3]]);
                match sst {
                    ST_FORM1_OK => build_xa_sector(msf, sub, &d[8..2056], true),
                    ST_FORM2_OK | ST_FORM2_NO_CRC => {
                        build_xa_sector(msf, sub, &d[8..2332], sst == ST_FORM2_OK)
                    }
                    _ => {
                        let mut s = [0u8; SECTOR_SIZE];
                        s[..12].copy_from_slice(&SYNC);
                        s[12..15].copy_from_slice(&msf.to_bcd());
                        s[15] = 2;
                        s[16..].copy_from_slice(&d);
                        Ok(s)
                    }
                }
            }
            (n, k) => {
                return Err(unsupported(format!(
                    "LBA {lba}: {n}-byte user data in a track of type {k} (Mode 2 sectors \
                     stored without their subheader are not rebuilt)"
                )))
            }
        }
        .map_err(|e| bad(format!("LBA {lba}: {e}")))?;
        out.copy_from_slice(&s);
        // Stored prefix/suffix replace the generated ones; not dumped ones are zero.
        match (pst, ploc) {
            (ST_DUMPED | ST_ERRORED, Some((o, it))) => {
                let p = self.item(o, it, 16)?;
                out[..16].copy_from_slice(&p);
            }
            (ST_NOT_DUMPED | ST_DUMPED | ST_ERRORED, _) => out[..16].fill(0),
            _ => {}
        }
        match (sst, sloc) {
            (ST_DUMPED | ST_ERRORED, Some((o, it))) if d.len() == 2048 => {
                let p = self.item(o, it, 288)?;
                out[2064..].copy_from_slice(&p);
            }
            (ST_NOT_DUMPED | ST_DUMPED | ST_ERRORED, _) if d.len() == 2048 => out[2064..].fill(0),
            _ => {}
        }
        Ok(())
    }

    /// Decodes every data block and checks the CRC64s the image stores.
    pub(crate) fn check(
        &mut self,
        checks: &mut Vec<ChecksumCheck>,
        progress: Progress,
    ) -> io::Result<u64> {
        checks.push(ChecksumCheck {
            what: "index".into(),
            algorithm: "CRC64-ECMA".into(),
            stored: "index entries".into(),
            computed: if self.index_crc_ok {
                "match"
            } else {
                "mismatch"
            }
            .into(),
            ok: self.index_crc_ok,
        });
        let blocks: Vec<u64> = self
            .entries
            .iter()
            .filter(|e| e.block == ID_DBLK)
            .map(|e| e.off)
            .collect();
        let total = blocks.len() as u64;
        let (mut good, mut bytes) = (0u64, 0u64);
        let mut first_bad = None;
        for (i, &off) in blocks.iter().enumerate() {
            match self.read_block(off, false) {
                Ok((b, true)) => {
                    good += 1;
                    bytes += b.data.len() as u64;
                }
                Ok((b, false)) => {
                    bytes += b.data.len() as u64;
                    first_bad.get_or_insert(off);
                }
                Err(e) if e.kind() == io::ErrorKind::Unsupported => good += 1,
                Err(_) => {
                    first_bad.get_or_insert(off);
                }
            }
            if !progress(i as u64 + 1, total) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
        }
        checks.push(ChecksumCheck {
            what: format!(
                "data blocks{}",
                first_bad.map_or(String::new(), |o| format!(" (first bad at byte {o})"))
            ),
            algorithm: "CRC64-ECMA".into(),
            stored: format!("{total} blocks"),
            computed: format!("{good} match"),
            ok: good == total,
        });
        Ok(bytes)
    }
}

impl Decoder for Aaru {
    fn size(&self) -> u64 {
        self.sectors * self.out
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = self.size().saturating_sub(off).min(buf.len() as u64);
        if want == 0 {
            return Ok(0);
        }
        let lba = off / self.out;
        let rel = (off % self.out) as usize;
        if self.last.as_ref().is_none_or(|(l, _)| *l != lba) {
            let mut s = vec![0u8; self.out as usize];
            self.sector(lba, &mut s)?;
            self.last = Some((lba, s));
        }
        let s = self.last.as_ref().map_or(&[][..], |(_, s)| s.as_slice());
        let n = s.len().saturating_sub(rel).min(want as usize);
        buf[..n].copy_from_slice(&s[rel..rel + n]);
        Ok(n)
    }
}

/// The disc layout of a CD image's stream (`sectors` raw sectors in `file`) from
/// its track table; `None` when the table does not give a consistent layout.
pub(crate) fn cd_layout(file: ImageFile, tracks: &[AaruTrack], sectors: u64) -> Option<DiscLayout> {
    let mut t: Vec<&AaruTrack> = tracks.iter().collect();
    t.sort_by_key(|t| t.start);
    let mut out = Vec::new();
    let mut extents = Vec::new();
    for (i, tr) in t.iter().enumerate() {
        let first = tr.start.max(0);
        let end = t.get(i + 1).map_or(sectors as i64, |n| n.start.max(0));
        if end <= first || end > sectors as i64 || tr.sequence == 0 || tr.sequence > 99 {
            return None;
        }
        // The pregap of the first track lies before LBA 0; the start of every
        // other track includes its pregap.
        let idx1 = if i == 0 && tr.start >= 0 {
            first
        } else {
            (tr.start + tr.pregap.clamp(0, 1 << 20)).clamp(first, end - 1)
        };
        let mut indexes = Vec::new();
        if idx1 > first {
            indexes.push(Index {
                number: 0,
                lba: first,
            });
        }
        indexes.push(Index {
            number: 1,
            lba: idx1,
        });
        let mode = tr.mode();
        out.push(Track {
            number: tr.sequence,
            session: tr.session.max(1),
            mode,
            format: SectorFormat::Raw2352,
            flags: Flags::from_control(tr.flags),
            isrc: tr.isrc.clone().filter(|s| s.len() == 12),
            cdtext: CdText::default(),
            indexes,
            pregap_unstored: 0,
            postgap_unstored: 0,
            first,
            end,
            rems: Vec::new(),
        });
        extents.push(Extent {
            start: first,
            sectors: (end - first) as u64,
            track: i,
            data: ExtentData::Stored {
                file: 0,
                offset: first as u64 * SECTOR_SIZE as u64,
            },
        });
    }
    let mut layout = DiscLayout {
        files: vec![file],
        tracks: out,
        extents,
        ..DiscLayout::default()
    };
    layout.rebuild_sessions(&[]);
    layout.validate().ok().map(|_| layout)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::container::testutil::mutations;
    use crate::container::{open, open_image};
    use crate::vhd::tests::tmp;
    use std::io::Read;

    /// How a spec-built test image is written.
    #[derive(Clone)]
    pub struct Spec {
        pub v1: bool,
        /// Compression of data blocks and tables: 0, 1 (LZMA) or 4 (zstd).
        pub comp: u16,
        /// Sector size of the user data.
        pub ss: usize,
        /// Sectors per data block.
        pub per_block: usize,
        /// LBAs not dumped.
        pub missing: Vec<usize>,
        /// Two-level DDT2 with this table shift.
        pub two_level: Option<u8>,
        /// CD tracks: (type, first LBA, last LBA, pregap) - user data of type 0
        /// is 2352 bytes, else 2048; prefix/suffix tables say "correct".
        pub tracks: Vec<(u8, i64, i64, i64)>,
    }

    impl Default for Spec {
        fn default() -> Spec {
            Spec {
                v1: false,
                comp: 0,
                ss: 2048,
                per_block: 8,
                missing: Vec::new(),
                two_level: None,
                tracks: Vec::new(),
            }
        }
    }

    fn compress(comp: u16, d: &[u8]) -> Vec<u8> {
        match comp {
            0 => d.to_vec(),
            1 => {
                let mut o = Vec::new();
                lzma_rs::lzma_compress(&mut &d[..], &mut o).unwrap();
                let mut p = o[..5].to_vec();
                p.extend_from_slice(&o[13..]);
                p
            }
            _ => zrip::compress(d, 3).unwrap(),
        }
    }

    fn crc(spec: &Spec, d: &[u8]) -> u64 {
        if spec.v1 {
            crc64(d).swap_bytes()
        } else {
            crc64(d)
        }
    }

    fn align(f: &mut Vec<u8>) {
        while !f.len().is_multiple_of(512) {
            f.push(0);
        }
    }

    fn put_block(f: &mut Vec<u8>, spec: &Spec, dtype: u16, ss: usize, data: &[u8]) -> u64 {
        align(f);
        let off = f.len() as u64;
        let c = compress(spec.comp, data);
        f.extend_from_slice(b"DBLK");
        f.extend_from_slice(&dtype.to_le_bytes());
        f.extend_from_slice(&spec.comp.to_le_bytes());
        f.extend_from_slice(&(ss as u32).to_le_bytes());
        f.extend_from_slice(&(c.len() as u32).to_le_bytes());
        f.extend_from_slice(&(data.len() as u32).to_le_bytes());
        f.extend_from_slice(&0u64.to_le_bytes());
        f.extend_from_slice(&crc(spec, data).to_le_bytes());
        f.extend_from_slice(&c);
        off
    }

    #[allow(clippy::too_many_arguments)]
    fn put_ddt2(
        f: &mut Vec<u8>,
        spec: &Spec,
        id: &[u8; 4],
        dtype: u16,
        levels: u8,
        level: u8,
        blocks: u64,
        start: u64,
        tshift: u8,
        entries: &[u64],
    ) -> u64 {
        align(f);
        let off = f.len() as u64;
        let d: Vec<u8> = entries.iter().flat_map(|e| e.to_le_bytes()).collect();
        let c = compress(spec.comp, &d);
        f.extend_from_slice(id);
        f.extend_from_slice(&dtype.to_le_bytes());
        f.extend_from_slice(&spec.comp.to_le_bytes());
        f.push(levels);
        f.push(level);
        f.extend_from_slice(&0u64.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(&blocks.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(&start.to_le_bytes());
        f.extend_from_slice(&[9, 12, tshift]);
        f.extend_from_slice(&(entries.len() as u64).to_le_bytes());
        f.extend_from_slice(&(c.len() as u64).to_le_bytes());
        f.extend_from_slice(&(d.len() as u64).to_le_bytes());
        f.extend_from_slice(&0u64.to_le_bytes());
        f.extend_from_slice(&crc(spec, &d).to_le_bytes());
        f.extend_from_slice(&c);
        off
    }

    fn put_ddt1(
        f: &mut Vec<u8>,
        spec: &Spec,
        dtype: u16,
        shift: u8,
        entries: &[u64],
        w: usize,
    ) -> u64 {
        let off = f.len() as u64;
        let d: Vec<u8> = entries
            .iter()
            .flat_map(|e| e.to_le_bytes()[..w].to_vec())
            .collect();
        let c = compress(spec.comp, &d);
        f.extend_from_slice(b"DDT*");
        f.extend_from_slice(&dtype.to_le_bytes());
        f.extend_from_slice(&spec.comp.to_le_bytes());
        f.push(shift);
        f.extend_from_slice(&(entries.len() as u64).to_le_bytes());
        f.extend_from_slice(&(c.len() as u64).to_le_bytes());
        f.extend_from_slice(&(d.len() as u64).to_le_bytes());
        f.extend_from_slice(&0u64.to_le_bytes());
        f.extend_from_slice(&0u64.to_le_bytes());
        f.extend_from_slice(&c);
        off
    }

    /// Builds an image of `user` (one item per sector, `spec.ss` or 2352 bytes) as
    /// the specification describes it.
    pub fn build(spec: &Spec, user: &[Vec<u8>]) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(MAGIC);
        let mut app = [0u8; 64];
        if spec.v1 {
            for (i, c) in "Test".encode_utf16().enumerate() {
                app[2 * i..2 * i + 2].copy_from_slice(&c.to_le_bytes());
            }
        } else {
            app[..4].copy_from_slice(b"Test");
        }
        f.extend_from_slice(&app);
        f.extend_from_slice(&[if spec.v1 { 1 } else { 2 }, 0, 9, 1]);
        f.extend_from_slice(&(if spec.tracks.is_empty() { 50u32 } else { 15 }).to_le_bytes());
        f.extend_from_slice(&0u64.to_le_bytes()); // index offset, patched
        f.extend_from_slice(&[0u8; 16]);
        if !spec.v1 {
            f.extend_from_slice(&[0x5a; 16]);
            f.push(9);
            f.extend_from_slice(&(spec.ss as u16).to_le_bytes());
            f.extend_from_slice(&[0u8; 24]);
        }
        let mut index: Vec<(u32, u16, u64)> = Vec::new();
        // Data blocks, deduplicated per size: identical sectors share an item.
        let mut ptrs = vec![0u64; user.len()];
        let mut by_size: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
        for (l, s) in user.iter().enumerate() {
            if !spec.missing.contains(&l) {
                by_size.entry(s.len()).or_default().push(l);
            }
        }
        for (ss, lbas) in by_size {
            let mut uniq: Vec<&Vec<u8>> = Vec::new();
            let mut item_of = Vec::new();
            for &l in &lbas {
                let i = match uniq.iter().position(|u| **u == user[l]) {
                    Some(i) => i,
                    None => {
                        uniq.push(&user[l]);
                        uniq.len() - 1
                    }
                };
                item_of.push((l, i));
            }
            for (b, chunk) in uniq.chunks(spec.per_block).enumerate() {
                let data: Vec<u8> = chunk.iter().flat_map(|s| s.to_vec()).collect();
                let off = put_block(&mut f, spec, DT_USER, ss, &data);
                index.push((ID_DBLK, DT_USER, off));
                for &(l, i) in &item_of {
                    if i / spec.per_block == b {
                        let item = (i % spec.per_block) as u64;
                        ptrs[l] = if spec.v1 {
                            (off << 12) | item
                        } else {
                            ((off >> 9) << 12) | item
                        };
                    }
                }
            }
        }
        let st_user = if spec.tracks.is_empty() { 1u64 } else { 3 };
        if spec.v1 {
            let o = put_ddt1(&mut f, spec, DT_USER, 12, &ptrs, 8);
            index.push((ID_DDT1, DT_USER, o));
            if !spec.tracks.is_empty() {
                let flags: Vec<u64> = user
                    .iter()
                    .map(|s| if s.len() == 2048 { 0x2000_0000 } else { 0 })
                    .collect();
                for t in [DT_PREFIX_CORRECTED, DT_SUFFIX_CORRECTED] {
                    let o = put_ddt1(&mut f, spec, t, 0, &flags, 4);
                    index.push((ID_DDT1, t, o));
                }
            }
        } else {
            let entries: Vec<u64> = ptrs
                .iter()
                .map(|&p| if p == 0 { 0 } else { (st_user << 60) | p })
                .collect();
            let n = entries.len() as u64;
            match spec.two_level {
                None => {
                    let o = put_ddt2(&mut f, spec, b"DDT2", DT_USER, 1, 0, n, 0, 0, &entries);
                    index.push((ID_DDT2, DT_USER, o));
                }
                Some(ts) => {
                    let span = 1usize << ts;
                    let mut top = Vec::new();
                    for (i, c) in entries.chunks(span).enumerate() {
                        let mut c = c.to_vec();
                        c.resize(span, 0);
                        if c.iter().all(|&e| e == 0) {
                            top.push(0);
                            continue;
                        }
                        let o = put_ddt2(
                            &mut f,
                            spec,
                            b"DDTS",
                            DT_USER,
                            2,
                            1,
                            n,
                            (i * span) as u64,
                            0,
                            &c,
                        );
                        top.push((1u64 << 60) | (o >> 9));
                    }
                    let o = put_ddt2(&mut f, spec, b"DDT2", DT_USER, 2, 0, n, 0, ts, &top);
                    index.push((ID_DDT2, DT_USER, o));
                }
            }
            if !spec.tracks.is_empty() {
                let e: Vec<u64> = user
                    .iter()
                    .map(|s| if s.len() == 2048 { 3u64 << 60 } else { 0 })
                    .collect();
                for t in [DT_PREFIX, DT_SUFFIX] {
                    let o = put_ddt2(&mut f, spec, b"DDT2", t, 1, 0, n, 0, 0, &e);
                    index.push((ID_DDT2, t, o));
                }
            }
        }
        if !spec.tracks.is_empty() {
            align(&mut f);
            let off = f.len() as u64;
            let mut raw = Vec::new();
            for (i, &(ty, s, e, pg)) in spec.tracks.iter().enumerate() {
                raw.push(i as u8 + 1);
                raw.push(ty);
                raw.extend_from_slice(&s.to_le_bytes());
                raw.extend_from_slice(&e.to_le_bytes());
                raw.extend_from_slice(&pg.to_le_bytes());
                raw.push(1);
                raw.extend_from_slice(&[0u8; 13]);
                raw.push(if ty == 0 { 0 } else { 4 });
            }
            f.extend_from_slice(b"TRKS");
            f.extend_from_slice(&(spec.tracks.len() as u16).to_le_bytes());
            f.extend_from_slice(&crc(spec, &raw).to_le_bytes());
            f.extend_from_slice(&raw);
            index.push((ID_TRKS, 0, off));
        }
        align(&mut f);
        let idx = f.len() as u64;
        let raw: Vec<u8> = index
            .iter()
            .flat_map(|&(b, t, o)| {
                let mut v = b.to_le_bytes().to_vec();
                v.extend_from_slice(&t.to_le_bytes());
                v.extend_from_slice(&o.to_le_bytes());
                v
            })
            .collect();
        if spec.v1 {
            f.extend_from_slice(b"INDX");
            f.extend_from_slice(&(index.len() as u16).to_le_bytes());
        } else {
            f.extend_from_slice(b"IDX3");
            f.extend_from_slice(&(index.len() as u64).to_le_bytes());
        }
        f.extend_from_slice(&crc(spec, &raw).to_le_bytes());
        if !spec.v1 {
            f.extend_from_slice(&0u64.to_le_bytes());
        }
        f.extend_from_slice(&raw);
        f[0x50..0x58].copy_from_slice(&idx.to_le_bytes());
        f
    }

    /// `n` sectors of `size` bytes with repeats (for deduplication).
    pub fn sectors(n: usize, size: usize, seed: u8) -> Vec<Vec<u8>> {
        (0..n)
            .map(|l| {
                let k = if l % 5 == 4 { 1 } else { l };
                (0..size)
                    .map(|i| (i as u8).wrapping_mul(7) ^ (k as u8).wrapping_mul(31) ^ seed)
                    .collect()
            })
            .collect()
    }

    fn decode(p: &std::path::Path) -> (ContainerInfo, Vec<u8>) {
        let (info, mut r) = open(p).unwrap().unwrap();
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        (info, v)
    }

    #[test]
    fn crc64_is_the_ecma_variant() {
        // The CRC-64/XZ check value.
        assert_eq!(crc64(b"123456789"), 0x995D_C9BB_DF19_39FA);
    }

    #[test]
    fn plain_images_of_every_variant() {
        let d = tmp("aaru1");
        let user = sectors(40, 2048, 3);
        let variants = [
            Spec::default(),
            Spec {
                comp: 1,
                ..Spec::default()
            },
            Spec {
                comp: 4,
                ..Spec::default()
            },
            Spec {
                v1: true,
                comp: 1,
                ..Spec::default()
            },
            Spec {
                two_level: Some(3),
                missing: (8..16).collect(),
                ..Spec::default()
            },
            Spec {
                ss: 512,
                ..Spec::default()
            },
        ];
        for (i, s) in variants.iter().enumerate() {
            let u = if s.ss == 512 {
                sectors(40, 512, 1)
            } else {
                user.clone()
            };
            let p = d.join(format!("v{i}.aif"));
            std::fs::write(&p, build(s, &u)).unwrap();
            let (info, got) = decode(&p);
            assert_eq!(info.kind, ContainerKind::Aaru);
            let mut want: Vec<u8> = Vec::new();
            for (l, x) in u.iter().enumerate() {
                if s.missing.contains(&l) {
                    want.extend(std::iter::repeat_n(0u8, x.len()));
                } else {
                    want.extend_from_slice(x);
                }
            }
            assert_eq!(got.len(), want.len(), "variant {i}");
            assert!(got == want, "variant {i}");
            let nd = info
                .fields
                .iter()
                .find(|f| f.0 == "sectors not dumped")
                .unwrap();
            assert_eq!(nd.1, s.missing.len().to_string(), "variant {i}");
            let r = crate::container::check(&p, &mut |_, _| true).unwrap();
            assert!(r.ok, "variant {i}: {:?}", r.checks);
        }
    }

    #[test]
    fn cd_images_rebuild_raw_sectors_and_tracks() {
        let d = tmp("aaru2");
        // Track 1 Mode 1 (LBA 0..30), track 2 audio from 30 with a 5-sector pregap.
        let mut user = sectors(30, 2048, 9);
        user.extend(sectors(20, 2352, 4));
        let tracks = vec![(2u8, 0i64, 29i64, 150i64), (0, 30, 49, 5)];
        for v1 in [false, true] {
            let s = Spec {
                v1,
                comp: 1,
                tracks: tracks.clone(),
                ..Spec::default()
            };
            let p = d.join(format!("cd{v1}.aif"));
            std::fs::write(&p, build(&s, &user)).unwrap();
            let (info, got) = decode(&p);
            assert_eq!(got.len(), 50 * SECTOR_SIZE);
            for (l, u) in user.iter().enumerate() {
                let want = if u.len() == 2048 {
                    build_sector(Mode::Mode1, Msf::from_lba(l as i32).unwrap(), u)
                        .unwrap()
                        .to_vec()
                } else {
                    u.clone()
                };
                assert!(
                    got[l * SECTOR_SIZE..(l + 1) * SECTOR_SIZE] == want[..],
                    "LBA {l}"
                );
            }
            assert!(info.variant.contains("CD"));
            let img = open_image(&p).unwrap().unwrap();
            let t = &img.layout.tracks;
            assert_eq!(t.len(), 2);
            assert_eq!(
                (t[0].mode, t[0].first, t[0].start(), t[0].end),
                (TrackMode::Mode1, 0, 0, 30)
            );
            assert_eq!(
                (t[1].mode, t[1].first, t[1].start(), t[1].end),
                (TrackMode::Audio, 30, 35, 50)
            );
            assert_eq!(img.format, crate::Format::Aaru);
        }
    }

    #[test]
    fn damage_and_unknown_features_are_refused() {
        let d = tmp("aaru3");
        let s = Spec::default();
        let good = build(&s, &sectors(16, 2048, 1));
        // A flipped byte inside the first data block's payload.
        let mut bad = good.clone();
        bad[0x200 + 36 + 100] ^= 1;
        let p = d.join("bad.aif");
        std::fs::write(&p, &bad).unwrap();
        let (_, mut r) = open(&p).unwrap().unwrap();
        let mut v = Vec::new();
        let e = r.read_to_end(&mut v).unwrap_err().to_string();
        assert!(e.contains("fails its CRC64"), "{e}");
        let c = crate::container::check(&p, &mut |_, _| true).unwrap();
        assert!(!c.ok);
        // An incompatible feature this reader does not know.
        let mut x = good.clone();
        x[0x8b] |= 0x10;
        std::fs::write(d.join("x.aif"), &x).unwrap();
        let e = open(&d.join("x.aif")).err().unwrap().to_string();
        assert!(e.contains("featureIncompatible"), "{e}");
        // Version 3.
        let mut x = good;
        x[0x48] = 3;
        std::fs::write(d.join("y.aif"), &x).unwrap();
        let e = open(&d.join("y.aif")).err().unwrap().to_string();
        assert!(e.contains("version 3.0"), "{e}");
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let d = tmp("aaru4");
        let mut user = sectors(12, 2048, 2);
        user.extend(sectors(4, 2352, 5));
        let specs = [
            Spec {
                comp: 1,
                tracks: vec![(2, 0, 11, 150), (0, 12, 15, 0)],
                ..Spec::default()
            },
            Spec {
                v1: true,
                ..Spec::default()
            },
            Spec {
                two_level: Some(2),
                ..Spec::default()
            },
        ];
        for (k, s) in specs.iter().enumerate() {
            let u = if s.tracks.is_empty() {
                sectors(16, 2048, 7)
            } else {
                user.clone()
            };
            let good = build(s, &u);
            for (i, m) in mutations(&good, 11 + k as u64, 300).into_iter().enumerate() {
                let p = d.join(format!("m{k}-{i}.aif"));
                std::fs::write(&p, &m).unwrap();
                if let Ok(Some((_, r))) = open(&p) {
                    let mut v = Vec::new();
                    let _ = r.take(4 << 20).read_to_end(&mut v);
                }
                let _ = open_image(&p);
                let _ = crate::container::check(&p, &mut |_, _| true);
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}
