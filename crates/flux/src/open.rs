// SPDX-License-Identifier: GPL-3.0-or-later
//! Opening an input by its contents.
//!
//! Provenance: original code; signatures from the format documents cited
//! in each reader.

use std::io::Read;
use std::path::Path;

use serde::Serialize;

use crate::disk::{self, DecodeOptions, Decoded};
use crate::error::bad;
use crate::g64::G64;
use crate::hfe::Hfe;
use crate::kryoflux::KryoFlux;
use crate::scp::Scp;
use crate::secimg::SectorImage;
use crate::track::TrackSource;
use crate::{g64, hfe, imd, kryoflux, scp, td0, Error};

/// What an input is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputKind {
    Scp,
    KryoFlux,
    Hfe,
    Imd,
    Td0,
    G64,
}

/// An opened input.
pub enum Input {
    Flux(InputKind, Box<dyn TrackSource>),
    Sectors(InputKind, SectorImage),
}

impl Input {
    pub fn kind(&self) -> InputKind {
        match self {
            Input::Flux(k, _) | Input::Sectors(k, _) => *k,
        }
    }
}

fn read_capped(path: &Path, cap: u64) -> Result<Vec<u8>, Error> {
    let f = std::fs::File::open(path).map_err(|e| bad(format!("{}: {e}", path.display())))?;
    let len = f.metadata()?.len();
    if len > cap {
        return Err(bad(format!(
            "{}: {len} bytes is more than this format allows ({cap})",
            path.display()
        )));
    }
    let mut v = Vec::with_capacity(len as usize);
    f.take(cap).read_to_end(&mut v)?;
    Ok(v)
}

/// Open a flux or sector image: an `.scp`, `.hfe`, `.g64`, `.imd` or `.td0` file
/// (recognised by content), or a KryoFlux stream folder or one of its
/// `trackCC.H.raw` files.
pub fn open(path: &Path) -> Result<Input, Error> {
    if path.is_dir() {
        return Ok(Input::Flux(
            InputKind::KryoFlux,
            Box::new(KryoFlux::open(path)?),
        ));
    }
    let mut head = [0u8; 16];
    let n = {
        let mut f =
            std::fs::File::open(path).map_err(|e| bad(format!("{}: {e}", path.display())))?;
        let mut n = 0;
        while n < head.len() {
            match f.read(&mut head[n..])? {
                0 => break,
                k => n += k,
            }
        }
        n
    };
    let h = &head[..n];
    if h.starts_with(b"SCP") {
        let d = read_capped(path, scp::MAX_FILE)?;
        return Ok(Input::Flux(InputKind::Scp, Box::new(Scp::parse(d)?)));
    }
    if h.starts_with(b"HXCPICFE") || h.starts_with(b"HXCHFEV3") {
        let d = read_capped(path, hfe::MAX_FILE)?;
        return Ok(Input::Flux(InputKind::Hfe, Box::new(Hfe::parse(d)?)));
    }
    if h.starts_with(b"GCR-15") {
        let d = read_capped(path, g64::MAX_FILE)?;
        return Ok(Input::Flux(InputKind::G64, Box::new(G64::parse(d)?)));
    }
    if h.starts_with(b"IMD ") {
        let d = read_capped(path, imd::MAX_FILE)?;
        return Ok(Input::Sectors(InputKind::Imd, imd::parse(&d)?));
    }
    let td0_name = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("td0"));
    // A Teledisk header is recognised by its CRC, or by the name when the
    // header itself is damaged (the parser then warns).
    if td0::sniff(h) || (td0_name && (h.starts_with(b"TD") || h.starts_with(b"td"))) {
        let d = read_capped(path, td0::MAX_FILE)?;
        return Ok(Input::Sectors(InputKind::Td0, td0::parse(&d)?));
    }
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if kryoflux::parse_name(name).is_some() {
        return Ok(Input::Flux(
            InputKind::KryoFlux,
            Box::new(KryoFlux::open(path)?),
        ));
    }
    Err(bad(format!(
        "{}: not a recognised flux or sector image (SuperCard Pro .scp, KryoFlux trackCC.H.raw or its folder, HxC .hfe, Commodore .g64, ImageDisk .imd, Teledisk .td0)",
        path.display()
    )))
}

/// Decode an opened input and lay it out as a sector image (when a layout
/// is known or can be inferred).
pub fn decode(
    input: &Input,
    opts: &DecodeOptions,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Decoded, Error> {
    let d = match input {
        Input::Flux(_, src) => disk::decode_source(src.as_ref(), opts, cancel, progress),
        Input::Sectors(_, img) => {
            let d = img.to_decode();
            progress(d.tracks.len(), d.tracks.len());
            d
        }
    };
    Decoded::new(d, opts)
}
