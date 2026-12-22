// SPDX-License-Identifier: GPL-3.0-or-later
//! Redump-style hashes: CRC32, MD5 and SHA-1 of each track as a dump database
//! stores it.
//!
//! A track's bytes are its stored sectors from its first sector (index 00, the
//! pregap, where the image stores it) to the sector before the next track's first
//! sector, in the image's storage form: 2352 bytes for raw sectors, 2048 for
//! 2048-byte (ISO) sectors, 2336 for Mode 2 bodies. For a BIN/CUE image laid out
//! like a redump.org dump (one BIN per track, each starting at its pregap) these
//! are exactly the BIN files' hashes; for an ISO it is the whole file. Unstored
//! gaps (cue `PREGAP`/`POSTGAP`) are not part of any file and are not hashed.
//!
//! Provenance: the per-track BIN convention of redump.org's public dump guides
//! and DAT files; CRC-32 (ISO 3309 / ITU-T V.42), MD5 (RFC 1321) and SHA-1
//! (FIPS 180-4) through the crc32fast, md-5 and sha1 crates. Original code.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use md5::{Digest, Md5};
use serde::Serialize;
use sha1::Sha1;

use crate::container::{hex, Progress};
use crate::error::FormatError;
use crate::layout::{SectorFormat, TrackMode};
use crate::open::{Format, Image};
use crate::source::{Content, SectorSource};

/// Size and digests of a byte stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Digests {
    /// Bytes.
    pub size: u64,
    /// CRC-32, 8 lowercase hex digits.
    pub crc32: String,
    /// MD5, lowercase hex.
    pub md5: String,
    /// SHA-1, lowercase hex.
    pub sha1: String,
}

/// CRC32, MD5 and SHA-1 at once.
#[derive(Clone, Default)]
pub struct Hasher {
    crc: crc32fast::Hasher,
    md5: Md5,
    sha1: Sha1,
    size: u64,
}

impl Hasher {
    /// A new hasher.
    pub fn new() -> Hasher {
        Hasher::default()
    }
    /// Adds bytes.
    pub fn update(&mut self, b: &[u8]) {
        self.crc.update(b);
        self.md5.update(b);
        self.sha1.update(b);
        self.size += b.len() as u64;
    }
    /// The digests.
    pub fn finish(self) -> Digests {
        Digests {
            size: self.size,
            crc32: format!("{:08x}", self.crc.finalize()),
            md5: hex(&self.md5.finalize()),
            sha1: hex(&self.sha1.finalize()),
        }
    }
}

/// The hashes of one track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrackHash {
    /// Track number.
    pub number: u8,
    /// Session.
    pub session: u8,
    /// Mode.
    pub mode: TrackMode,
    /// Storage form of its sectors.
    pub format: SectorFormat,
    /// First LBA hashed region (pregap included).
    pub first: i64,
    /// One past its last LBA.
    pub end: i64,
    /// Sectors hashed.
    pub sectors: u64,
    /// Sectors of unstored gaps (not hashed).
    pub unstored: u64,
    /// Sectors the files do not hold (the hash is then not that of a full dump).
    pub missing: u64,
    /// Its name in a DAT (`NAME (Track N).bin`, `NAME.bin` or `NAME.iso`).
    pub rom_name: String,
    /// Digests.
    pub digests: Digests,
}

/// The hashes of a file kept as is (the cue sheet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileHash {
    /// Its name in a DAT.
    pub rom_name: String,
    /// Path.
    pub path: String,
    /// Digests.
    pub digests: Digests,
}

/// The hashes of an image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HashReport {
    /// The image.
    pub image: String,
    /// Its format.
    pub format: Format,
    /// Name used for the DAT game and its files.
    pub game: String,
    /// One entry per track.
    pub tracks: Vec<TrackHash>,
    /// The cue sheet, when the image is one (hashed as it is on disk).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cue: Option<FileHash>,
    /// Whether every sector was present.
    pub complete: bool,
    /// Observations.
    pub notes: Vec<String>,
}

/// Hashes all of a reader (at most `limit` bytes).
pub fn hash_reader(
    r: &mut impl Read,
    limit: u64,
    progress: Progress,
) -> Result<Digests, FormatError> {
    let mut h = Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0u64;
    while done < limit {
        let want = (limit - done).min(buf.len() as u64) as usize;
        let n = r.read(&mut buf[..want]).map_err(|e| FormatError::Io {
            context: format!("cannot read at byte {done}"),
            error: e,
        })?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        done += n as u64;
        if !progress(done, limit) {
            return Err(FormatError::Refused("cancelled".into()));
        }
    }
    Ok(h.finish())
}

/// Hashes a regular file.
pub fn hash_file(path: &Path, progress: Progress) -> Result<Digests, FormatError> {
    let m = crate::fsio::regular_input(path)?;
    let mut f = File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
    hash_reader(&mut f, m.len(), progress)
}

/// The DAT file name of track `n` of `count` (redump.org naming).
pub fn rom_name(game: &str, n: u8, count: usize, format: SectorFormat) -> String {
    if count == 1 {
        let ext = if format == SectorFormat::User2048 {
            "iso"
        } else {
            "bin"
        };
        format!("{game}.{ext}")
    } else if count >= 10 {
        format!("{game} (Track {n:02}).bin")
    } else {
        format!("{game} (Track {n}).bin")
    }
}

/// Hashes every track of `img`. `game` names the files (default: the image's
/// file stem).
pub fn hash_image(
    img: &Image,
    game: Option<&str>,
    progress: Progress,
) -> Result<HashReport, FormatError> {
    let game = game.map(str::to_string).unwrap_or_else(|| {
        img.path
            .file_stem()
            .map_or("image".into(), |s| s.to_string_lossy().into_owned())
    });
    let mut src = img.source()?;
    let layout = img.layout.clone();
    let total: u64 = layout
        .tracks
        .iter()
        .map(|t| (t.end - t.first).max(0) as u64)
        .sum();
    let mut done = 0u64;
    let mut tracks = Vec::new();
    let mut notes = Vec::new();
    let count = layout.tracks.len();
    for t in &layout.tracks {
        let mut h = Hasher::new();
        let (mut sectors, mut unstored, mut missing) = (0u64, 0u64, 0u64);
        for lba in t.first..t.end {
            let s = src.read(lba)?;
            match &s.content {
                Content::Raw(b) => h.update(&b[..]),
                Content::User2048(b) | Content::Mode2Body(b) => h.update(b),
                Content::Unstored => {
                    unstored += 1;
                    continue;
                }
                Content::Missing => {
                    missing += 1;
                    continue;
                }
            }
            sectors += 1;
            done += 1;
            if done.is_multiple_of(256) && !progress(done, total) {
                return Err(FormatError::Refused("cancelled".into()));
            }
        }
        if missing > 0 {
            notes.push(format!(
                "track {}: {missing} sectors are missing from the files; its hashes are not \
                 those of a complete dump",
                t.number
            ));
        }
        tracks.push(TrackHash {
            number: t.number,
            session: t.session,
            mode: t.mode,
            format: t.format,
            first: t.first,
            end: t.end,
            sectors,
            unstored,
            missing,
            rom_name: rom_name(&game, t.number, count, t.format),
            digests: h.finish(),
        });
    }
    progress(total, total);
    let cue = if img.format == Format::Cue {
        let d = hash_file(&img.path, &mut |_, _| true)?;
        Some(FileHash {
            rom_name: format!("{game}.cue"),
            path: img.path.display().to_string(),
            digests: d,
        })
    } else {
        None
    };
    if tracks
        .iter()
        .any(|t| t.format == SectorFormat::Mode2Body2336)
    {
        notes.push("Mode 2 tracks stored as 2336-byte bodies: dump databases hash 2352-byte sectors, so these hashes will not match them".into());
    }
    if tracks.iter().any(|t| t.format == SectorFormat::User2048) && count > 1 {
        notes.push(
            "tracks stored as 2048-byte sectors: CD dump databases hash raw 2352-byte sectors"
                .into(),
        );
    }
    let complete = tracks.iter().all(|t| t.missing == 0);
    Ok(HashReport {
        image: img.path.display().to_string(),
        format: img.format,
        game,
        tracks,
        cue,
        complete,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        let mut h = Hasher::new();
        h.update(b"abc");
        let d = h.finish();
        assert_eq!(d.crc32, "352441c2");
        assert_eq!(d.md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(d.sha1, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(d.size, 3);
    }

    #[test]
    fn names() {
        assert_eq!(rom_name("G", 1, 1, SectorFormat::User2048), "G.iso");
        assert_eq!(rom_name("G", 1, 1, SectorFormat::Raw2352), "G.bin");
        assert_eq!(
            rom_name("G", 2, 3, SectorFormat::Raw2352),
            "G (Track 2).bin"
        );
        assert_eq!(
            rom_name("G", 2, 12, SectorFormat::Raw2352),
            "G (Track 02).bin"
        );
    }
}
