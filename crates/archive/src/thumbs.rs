// SPDX-License-Identifier: GPL-3.0-or-later
//! Photo thumbnails for the catalogue: small PNGs of a few photos per disc.
//!
//! Provenance: original code over `drivesalvage-salvage`, whose JPEG, PNG and
//! GIF decoders (written from ITU-T T.81, the W3C PNG specification and
//! GIF89a) make a box-downscaled preview with bounded memory.

use std::fs;
use std::path::Path;

use drivesalvage_salvage::{analyze, AnalyzeOptions};

/// Longest side of a thumbnail, in pixels.
pub const SIDE: u32 = 160;
/// Largest photo decoded for a thumbnail.
pub const MAX_INPUT: u64 = 64 << 20;

/// A PNG thumbnail of the image file at `path`, or `None` when it is not a
/// decodable photo (or too large).
pub fn make(path: &Path) -> Option<Vec<u8>> {
    let len = fs::metadata(path).ok()?.len();
    if len == 0 || len > MAX_INPUT {
        return None;
    }
    let data = fs::read(path).ok()?;
    let name = path.file_name()?.to_string_lossy().into_owned();
    let s = analyze(
        &name,
        &data,
        &[],
        &AnalyzeOptions {
            preview: true,
            preview_side: SIDE,
            partial: false,
        },
    );
    s.preview
}
