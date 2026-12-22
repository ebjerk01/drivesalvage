// SPDX-License-Identifier: GPL-3.0-or-later
//! Directory indexes ($I30: $INDEX_ROOT and the `INDX` records of
//! $INDEX_ALLOCATION). The listing is built from the MFT records' own parent
//! references; indexes are read only to name files whose MFT records are
//! unreadable.
//!
//! Provenance: written from public format documentation only: the Linux-NTFS
//! project's "NTFS Documentation" (R. Russon, Y. Fledel), chapters
//! "$INDEX_ROOT", "$INDEX_ALLOCATION", "Index record" and "Index entry";
//! J. Metz, "New Technologies File System (NTFS)" (libyal documentation,
//! section "Indexes"); B. Carrier, *File System Forensic Analysis* (2005),
//! ch. 13. No file system implementation was read.
//!
//! $INDEX_ROOT: the indexed attribute type (u32, 0x30 for file names) at 0,
//! then at 0x10 a node header: offset of the first entry (relative to the
//! node header) at 0, the end of the used entries at 4. An `INDX` record is a
//! multi-sector structure (fixups) with its node header at 0x18. An entry:
//! the file reference (u64) at 0, the entry length (u16) at 8, the key length
//! (u16) at 0x0A, flags (u32: 1 = has a sub-node, 2 = last entry) at 0x0C,
//! the key (a $FILE_NAME value) at 0x10.

use crate::ntfs::record::{file_name, fixup, FileName};
use crate::ntfs::util::{le16, le32, le64};

/// Entries of one node: `node` is the bytes from the node header on.
pub fn node_entries(node: &[u8], out: &mut Vec<(u64, FileName)>) {
    let (Some(first), Some(end)) = (le32(node, 0), le32(node, 4)) else {
        return;
    };
    let end = (end as usize).min(node.len());
    let mut p = first as usize;
    let mut n = 0;
    while p + 0x10 <= end && n < 65536 {
        n += 1;
        let (Some(r), Some(len), Some(klen), Some(flags)) = (
            le64(node, p),
            le16(node, p + 8),
            le16(node, p + 0x0A),
            le32(node, p + 0x0C),
        ) else {
            return;
        };
        if flags & 2 != 0 {
            return;
        }
        let len = usize::from(len);
        if len < 0x10 || !len.is_multiple_of(8) || p + len > end {
            return;
        }
        let k = usize::from(klen);
        if k >= 0x42 && 0x10 + k <= len {
            if let Some(f) = file_name(&node[p + 0x10..p + 0x10 + k]) {
                out.push((r, f));
            }
        }
        p += len;
    }
}

/// The entries of an $INDEX_ROOT value of a file name index.
pub fn root_entries(v: &[u8], out: &mut Vec<(u64, FileName)>) {
    if le32(v, 0) == Some(0x30) {
        if let Some(node) = v.get(0x10..) {
            node_entries(node, out);
        }
    }
}

/// The entries of one `INDX` record (fixups applied here). Returns false when
/// the buffer is not an index record.
pub fn indx_entries(b: &mut [u8], out: &mut Vec<(u64, FileName)>) -> bool {
    if b.get(0..4) != Some(b"INDX") || fixup(b).is_err() {
        return false;
    }
    if let Some(node) = b.get(0x18..) {
        node_entries(node, out);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn garbage_never_panics() {
        let mut x = 0x0BAD_5EED_u32;
        let mut out = Vec::new();
        for i in 0..2000 {
            let mut b = vec![0u8; 4096];
            for v in b.iter_mut() {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *v = x as u8;
            }
            b[0..4].copy_from_slice(b"INDX");
            b[4..6].copy_from_slice(&0x28u16.to_le_bytes());
            b[6..8].copy_from_slice(&9u16.to_le_bytes());
            b[0x18..0x1C].copy_from_slice(&((i % 64) as u32 * 8).to_le_bytes());
            indx_entries(&mut b, &mut out);
            root_entries(&b[i..], &mut out);
        }
    }
}
