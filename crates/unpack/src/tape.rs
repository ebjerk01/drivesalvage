// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage tape read` folders: `file-NNNN.bin` images plus
//! `report.json`, which lists every tape file's blocks, block sizes and the
//! blocks that could not be read (absent from the image).
//!
//! A bad block is turned into a hole of its (assumed) length at the right
//! place in the image. The length is exact when the report has the block
//! layout (`block_runs`) and the file used one block size, else it is the
//! file's most common block size, flagged as a guess.
//!
//! Provenance: original code; the report is drivesalvage's own format
//! (crates/cli/src/scsitape.rs).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::input::Gap;

/// A bad block in the report.
#[derive(Debug, Clone, Deserialize)]
pub struct BadBlock {
    /// Block number within the tape file.
    pub block_in_file: u64,
}

/// One tape file in the report.
#[derive(Debug, Clone, Deserialize)]
pub struct TapeFile {
    /// Index on the tape.
    pub index: u32,
    /// Image file name in the folder.
    pub image: String,
    /// Logical object of the first block.
    #[serde(default)]
    pub first_position: Option<u64>,
    /// Blocks, bad ones included.
    pub blocks: u64,
    /// Bytes in the image.
    pub bytes: u64,
    /// Block size -> count (good blocks).
    #[serde(default)]
    pub block_sizes: BTreeMap<String, u64>,
    /// Unreadable blocks.
    #[serde(default)]
    pub bad_blocks: Vec<BadBlock>,
    /// The block layout in order: `[size, count]`, size 0 for an
    /// unreadable block (newer reports).
    #[serde(default)]
    pub block_runs: Vec<[u64; 2]>,
}

/// The parts of `report.json` used here.
#[derive(Debug, Clone, Deserialize)]
pub struct TapeReport {
    /// Tape files in order.
    pub files: Vec<TapeFile>,
    /// First logical object.
    #[serde(default)]
    pub start_position: Option<u64>,
}

/// Read `DIR/report.json`.
pub fn load(dir: &Path) -> Result<TapeReport, String> {
    let p = dir.join("report.json");
    let meta = std::fs::metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    if meta.len() > 256 << 20 {
        return Err(format!("{}: too large for a tape report", p.display()));
    }
    let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: not a tape read report: {e}", p.display()))
}

/// If `image` is a `file-NNNN.bin` of a tape read folder: the folder, the
/// report and the file's entry.
pub fn find(image: &Path) -> Option<(PathBuf, TapeFile)> {
    let dir = image.parent()?;
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let name = image.file_name()?.to_str()?;
    if !dir.join("report.json").is_file() {
        return None;
    }
    let r = load(dir).ok()?;
    let f = r.files.into_iter().find(|f| f.image == name)?;
    Some((dir.to_path_buf(), f))
}

/// The most common good block size and whether it is the only one.
pub fn usual_size(f: &TapeFile) -> (u64, bool) {
    let mut best = (0u64, 0u64);
    for (k, &n) in &f.block_sizes {
        if let Ok(s) = k.parse::<u64>() {
            if n > best.1 {
                best = (s, n);
            }
        }
    }
    (best.0, f.block_sizes.len() <= 1)
}

/// One run of blocks: `count` blocks of `size` bytes, at `image` in the
/// image (`None`: unreadable, `size` assumed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRun {
    /// First block within the file.
    pub first: u64,
    /// Blocks.
    pub count: u64,
    /// Bytes per block.
    pub size: u64,
    /// Image offset of the first block.
    pub image: Option<u64>,
    /// The size is known (not assumed).
    pub exact: bool,
}

/// The block layout of a tape file: from `block_runs`, else assuming every
/// good block has the usual size except where the sizes say otherwise.
pub fn layout(f: &TapeFile) -> Vec<BlockRun> {
    let (usual, single) = usual_size(f);
    let mut out: Vec<BlockRun> = Vec::new();
    let push = |out: &mut Vec<BlockRun>, size: u64, n: u64, image: Option<u64>, exact: bool| {
        if n == 0 {
            return;
        }
        let first = out.last().map_or(0, |r| r.first + r.count);
        if let Some(l) = out.last_mut() {
            if l.size == size && l.exact == exact && l.image.is_some() == image.is_some() {
                let cont = match (l.image, image) {
                    (Some(a), Some(b)) => a + l.count * l.size == b,
                    (None, None) => true,
                    _ => false,
                };
                if cont {
                    l.count += n;
                    return;
                }
            }
        }
        out.push(BlockRun {
            first,
            count: n,
            size,
            image,
            exact,
        });
    };
    let mut img = 0u64;
    if !f.block_runs.is_empty() {
        for &[size, n] in &f.block_runs {
            if size == 0 {
                push(&mut out, usual, n, None, single);
            } else {
                push(&mut out, size, n, Some(img), true);
                img += size * n;
            }
        }
        return out;
    }
    let mut bad: Vec<u64> = f.bad_blocks.iter().map(|b| b.block_in_file).collect();
    bad.sort_unstable();
    bad.dedup();
    let mut b = 0u64;
    for &k in &bad {
        if k >= f.blocks {
            break;
        }
        push(&mut out, usual, k - b, Some(img), single);
        img += usual * (k - b);
        push(&mut out, usual, 1, None, single);
        b = k + 1;
    }
    if f.blocks > b {
        // The last good block takes what is left (a short last block).
        let n = f.blocks - b;
        let left = f.bytes.saturating_sub(img);
        if usual > 0 && left == usual * n {
            push(&mut out, usual, n, Some(img), single);
        } else if usual > 0 && left > usual * (n - 1) && left < usual * n {
            push(&mut out, usual, n - 1, Some(img), single);
            let last = left - usual * (n - 1);
            push(&mut out, last, 1, Some(img + usual * (n - 1)), single);
        } else {
            push(&mut out, usual, n, Some(img), false);
        }
    }
    out
}

/// The holes to insert into a tape file's image for its bad blocks.
pub fn gaps(f: &TapeFile) -> Vec<Gap> {
    let mut out = Vec::new();
    let mut img = 0u64;
    for r in layout(f) {
        match r.image {
            Some(i) => img = i + r.size * r.count,
            None => out.push(Gap {
                at: img,
                len: r.size.max(1) * r.count,
                exact: r.exact,
            }),
        }
    }
    out
}
