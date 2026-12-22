// SPDX-License-Identifier: GPL-3.0-or-later
//! 7z archives through the `sevenz-rust2` crate (Apache-2.0), read in memory
//! only (nothing is ever extracted to a path). The span of an
//! embedded archive comes from the public 7z format description (7-Zip's
//! 7zFormat.txt): a 32-byte signature header holding the next header's
//! offset and size.
//!
//! Provenance: original glue code; decoding is the crate's.

use std::io::{Cursor, Read};

use super::{le64, Budget, Member, Opened};

pub(crate) const SIGNATURE: &[u8; 6] = b"7z\xbc\xaf\x27\x1c";

/// The archive's total length when `d` starts with a signature header.
pub(crate) fn span(d: &[u8]) -> Option<usize> {
    if !d.starts_with(SIGNATURE) {
        return None;
    }
    let off = le64(d, 12)?;
    let size = le64(d, 20)?;
    let total = 32u64.checked_add(off)?.checked_add(size)?;
    let total = usize::try_from(total).ok()?;
    (size > 0 && total <= d.len()).then_some(total)
}

pub(crate) fn open(d: &[u8], budget: &mut Budget) -> Opened {
    let mut o = Opened::default();
    let len = span(d).unwrap_or(d.len());
    let mut reader = match sevenz_rust2::ArchiveReader::new(
        Cursor::new(&d[..len]),
        sevenz_rust2::Password::empty(),
    ) {
        Ok(r) => r,
        Err(e) => {
            o.warnings.push(format!("cannot read the 7z archive: {e}"));
            return o;
        }
    };
    let mut members = Vec::new();
    let mut warnings = Vec::new();
    let r = reader.for_each_entries(|entry, rd| {
        if entry.is_directory() || !entry.has_stream() {
            return Ok(true);
        }
        let name = entry.name().to_string();
        if let Err(e) = budget.take(entry.size()) {
            warnings.push(format!("{name}: {e}; skipped"));
            // Drain so the next entry of a solid block can be read.
            std::io::copy(&mut rd.take(entry.size()), &mut std::io::sink())?;
            return Ok(true);
        }
        let mut buf = Vec::new();
        rd.take(entry.size()).read_to_end(&mut buf)?;
        members.push(Member { name, data: buf });
        Ok(true)
    });
    if let Err(e) = r {
        warnings.push(format!(
            "7z archive is damaged or uses an unsupported method: {e}"
        ));
    }
    o.members = members;
    o.warnings = warnings;
    o
}
