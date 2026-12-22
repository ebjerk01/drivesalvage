// SPDX-License-Identifier: GPL-3.0-or-later
//! ISO images: the user data of one Mode 1 data track, 2048 bytes per sector, from
//! LBA 0. No sync, header, EDC/ECC, subchannel, TOC or other tracks.
//!
//! Provenance: the ISO image convention (a byte copy of the 2048-byte logical
//! sectors of an ECMA-119 data track; ECMA-130 Mode 1 user data). Original code.

use crate::error::FormatError;
use crate::layout::{
    CdText, DiscLayout, Extent, ExtentData, Flags, ImageFile, Index, SectorFormat, Track, TrackMode,
};

/// A layout of one track over all of `file`, in session 1 from LBA 0.
pub fn single_track(
    file: ImageFile,
    mode: TrackMode,
    format: SectorFormat,
    notes: &mut Vec<String>,
) -> Result<DiscLayout, FormatError> {
    let size = format.size();
    let sectors = file.data_len / size;
    if !file.data_len.is_multiple_of(size) {
        notes.push(format!(
            "{} ends with {} bytes that do not form a whole {size}-byte sector; ignored",
            file.name,
            file.data_len % size
        ));
    }
    if sectors == 0 {
        return Err(FormatError::Layout(format!(
            "{} holds no whole sector",
            file.name
        )));
    }
    let mut layout = DiscLayout {
        files: vec![file],
        tracks: vec![Track {
            number: 1,
            session: 1,
            mode,
            format,
            flags: Flags::default(),
            isrc: None,
            cdtext: CdText::default(),
            indexes: vec![Index { number: 1, lba: 0 }],
            pregap_unstored: 0,
            postgap_unstored: 0,
            first: 0,
            end: sectors as i64,
            rems: Vec::new(),
        }],
        extents: vec![Extent {
            start: 0,
            sectors,
            track: 0,
            data: ExtentData::Stored { file: 0, offset: 0 },
        }],
        ..DiscLayout::default()
    };
    layout.rebuild_sessions(&[]);
    layout.validate().map_err(FormatError::Layout)?;
    Ok(layout)
}

/// The layout of an ISO image.
pub fn layout(file: ImageFile, notes: &mut Vec<String>) -> Result<DiscLayout, FormatError> {
    single_track(file, TrackMode::Mode1, SectorFormat::User2048, notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn iso_layout() {
        let mut notes = Vec::new();
        let l = layout(
            ImageFile::binary("a.iso", PathBuf::from("a.iso"), 2048 * 300 + 5),
            &mut notes,
        )
        .unwrap();
        assert_eq!(l.leadout(), 300);
        assert_eq!(l.tracks[0].mode, TrackMode::Mode1);
        assert_eq!(notes.len(), 1);
        assert!(layout(
            ImageFile::binary("b.iso", PathBuf::from("b.iso"), 100),
            &mut notes
        )
        .is_err());
    }
}
