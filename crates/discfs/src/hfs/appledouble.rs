// SPDX-License-Identifier: GPL-3.0-or-later
//! AppleDouble version 2 headers, the `._name` files that carry a Mac file's
//! Finder information and resource fork on file systems without forks.
//!
//! Provenance: original code, written from "AppleSingle/AppleDouble Formats for
//! Foreign Files Developer's Note" (Apple Computer, 1990; version 2) and RFC
//! 1740 (MIME encapsulation of Macintosh files), which describes the same
//! header. No implementation source code was read.
//!
//! Layout (all big-endian): magic number 0x00051607, version 0x00020000, 16
//! filler bytes, the number of entries (u16), then per entry its id, offset and
//! length (u32 each). Entry id 9 is the Finder information (32 bytes: FInfo and
//! FXInfo), id 2 the resource fork.

/// AppleDouble magic number.
pub const MAGIC: u32 = 0x0005_1607;
/// Format version 2.
pub const VERSION: u32 = 0x0002_0000;
/// Entry id of the resource fork.
pub const ENTRY_RESOURCE_FORK: u32 = 2;
/// Entry id of the Finder information.
pub const ENTRY_FINDER_INFO: u32 = 9;
/// Bytes of the header this reader generates: 26 fixed bytes, two entry
/// descriptors and the 32 bytes of Finder information. The resource fork
/// follows directly.
pub const HEADER_LEN: u64 = 26 + 2 * 12 + 32;

/// The AppleDouble header (Finder information included) for a resource fork of
/// `rsrc_len` bytes, which follows at offset [`HEADER_LEN`].
pub fn header(finder_info: &[u8; 32], rsrc_len: u64) -> Vec<u8> {
    let mut h = Vec::with_capacity(HEADER_LEN as usize);
    h.extend(MAGIC.to_be_bytes());
    h.extend(VERSION.to_be_bytes());
    h.extend([0u8; 16]);
    h.extend(2u16.to_be_bytes());
    let fi_off = 26 + 2 * 12u32;
    for (id, off, len) in [
        (ENTRY_FINDER_INFO, fi_off, 32u32),
        (
            ENTRY_RESOURCE_FORK,
            HEADER_LEN as u32,
            u32::try_from(rsrc_len).unwrap_or(u32::MAX),
        ),
    ] {
        h.extend(id.to_be_bytes());
        h.extend(off.to_be_bytes());
        h.extend(len.to_be_bytes());
    }
    h.extend_from_slice(finder_info);
    debug_assert_eq!(h.len() as u64, HEADER_LEN);
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout() {
        let mut fi = [0u8; 32];
        fi[..8].copy_from_slice(b"TEXTttxt");
        let h = header(&fi, 300);
        assert_eq!(h.len() as u64, HEADER_LEN);
        assert_eq!(&h[..8], &[0, 5, 0x16, 7, 0, 2, 0, 0]);
        assert_eq!(&h[24..26], &[0, 2]);
        // Finder info entry: id 9 at 50, 32 bytes.
        assert_eq!(&h[26..38], &[0, 0, 0, 9, 0, 0, 0, 50, 0, 0, 0, 32]);
        // Resource fork entry: id 2 at 82, 300 bytes.
        assert_eq!(&h[38..50], &[0, 0, 0, 2, 0, 0, 0, 82, 0, 0, 1, 44]);
        assert_eq!(&h[50..58], b"TEXTttxt");
    }
}
