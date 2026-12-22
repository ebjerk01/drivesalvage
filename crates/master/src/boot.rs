// SPDX-License-Identifier: GPL-3.0-or-later
//! El Torito boot catalogs and hybrid (USB stick) partition tables.
//!
//! What is generated: the boot record volume descriptor, the boot catalog with a
//! validation entry, a default entry and section headers/entries for further
//! images (BIOS platform 0, UEFI platform EFh), the optional boot information
//! table patched into a BIOS image as it is written, and for hybrid images an MBR
//! partition table (or a protective MBR and GPT) in the system area.
//!
//! What is not generated: boot loaders. No isolinux, GRUB or shim binary is
//! shipped; the user supplies every boot image (and, for BIOS booting from a USB
//! stick, the MBR boot code). The UEFI image must be a FAT file system image
//! (an EFI system partition holding `\EFI\BOOT\BOOTX64.EFI` or similar).
//!
//! # Provenance
//!
//! - "El Torito" Bootable CD-ROM Format Specification 1.0 (Phoenix/IBM, 1995):
//!   2.0 boot record volume descriptor at sector 17 ("EL TORITO SPECIFICATION",
//!   catalog sector at byte 71), 2.1 validation entry (header ID 1, platform ID,
//!   ID string, checksum making the 16-bit words sum to 0, key bytes 55 AA), 2.2
//!   initial/default entry (boot indicator 88h, media type 0 = no emulation, load
//!   segment 0 = 7C0h, sector count of virtual 512-byte sectors, load RBA), 2.3
//!   section header (90h more follow / 91h last, platform ID, entry count, ID
//!   string), 2.4 section entry.
//! - UEFI specification 2.10, 13.3.2.1: platform ID EFh for UEFI images; a
//!   no-emulation entry whose image is an EFI system partition image.
//! - mkisofs(8) manual, option `-boot-info-table`: a 56-byte table at offset 8
//!   of the boot file (LBA of the primary volume descriptor, LBA of the boot file,
//!   its length, a 32-bit checksum of its 32-bit little-endian words from byte 64,
//!   40 reserved bytes). Taken from the manual's description, not its code.
//! - MBR layout as documented publicly (boot code 0-439, disk signature 440,
//!   four 16-byte partition entries at 446, signature 55 AA at 510; type EFh =
//!   EFI system partition, EEh = GPT protective) and isohybrid(1)'s documented
//!   default partition type 17h for the image partition.
//! - UEFI specification 2.10, 5.2.3 protective MBR and 5.3 GPT: header at LBA 1
//!   ("EFI PART", revision 1.0, 92-byte header, CRC32s, my/alternate LBA, first and
//!   last usable LBA, disk GUID, 128 entries of 128 bytes from LBA 2) and the
//!   backup array and header at the end of the disk; EFI system partition type
//!   GUID C12A7328-F81F-11D2-BA4B-00A0C93EC93B.
//!
//! No mastering tool's source code was read. Original code.

use serde::Serialize;

use crate::bytes::{crc32, fnv64, put, put16, put32, put64, SECTOR};
use crate::flat::DataItem;
use crate::tree::Source;

/// Which firmware a boot entry is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    /// PC BIOS (El Torito platform ID 0, 80x86).
    Bios,
    /// UEFI (platform ID EFh).
    Efi,
}

impl Platform {
    fn id(self) -> u8 {
        match self {
            Platform::Bios => 0,
            Platform::Efi => 0xEF,
        }
    }
}

/// Where a boot image comes from.
#[derive(Debug, Clone)]
pub enum BootImage {
    /// A regular file of the tree being mastered (`/`-separated path); it stays
    /// visible in the file systems.
    Tree(String),
    /// A file outside the tree; it is recorded in the image but listed in no
    /// directory.
    External {
        /// A name for messages.
        name: String,
        /// The bytes.
        source: Source,
    },
}

/// One El Torito no-emulation boot entry.
#[derive(Debug, Clone)]
pub struct BootEntry {
    /// Firmware.
    pub platform: Platform,
    /// The image.
    pub image: BootImage,
    /// Virtual 512-byte sectors the firmware loads. Default: 4 for BIOS (one
    /// 2048-byte sector, what isolinux-style loaders expect), the whole image for
    /// UEFI (0 when it is larger than 65535 sectors: UEFI then uses the image up
    /// to the end of the medium).
    pub load_size: Option<u16>,
    /// Patch a boot information table into the image (BIOS loaders that ask for
    /// it, such as isolinux). The source file is never changed.
    pub boot_info_table: bool,
}

impl BootEntry {
    /// A BIOS entry for a file of the tree.
    pub fn bios(path: &str) -> BootEntry {
        BootEntry {
            platform: Platform::Bios,
            image: BootImage::Tree(path.to_string()),
            load_size: None,
            boot_info_table: false,
        }
    }

    /// A UEFI entry for a file of the tree.
    pub fn efi(path: &str) -> BootEntry {
        BootEntry {
            platform: Platform::Efi,
            image: BootImage::Tree(path.to_string()),
            load_size: None,
            boot_info_table: false,
        }
    }
}

/// Partition table written into the system area for USB sticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PartitionScheme {
    /// MBR: partition 1 (type 17h) covers the image, partition 2 (type EFh)
    /// the first UEFI boot image.
    Mbr,
    /// Protective MBR and GPT with an EFI system partition over the first UEFI
    /// boot image.
    Gpt,
}

/// Hybrid image settings.
#[derive(Debug, Clone)]
pub struct Hybrid {
    /// The partition table.
    pub scheme: PartitionScheme,
    /// MBR boot code (at most 440 bytes, copied to the start of sector 0) for
    /// BIOS booting from a stick. Supplied by the user; none is shipped.
    pub mbr_code: Option<Vec<u8>>,
}

/// A boot entry with its image located.
#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub platform: Platform,
    pub data: usize,
    pub load: u16,
    pub size: u64,
    /// Checksum for the boot information table.
    pub info_csum: Option<u32>,
    pub name: String,
}

/// Boot record volume descriptor (sector 17).
pub(crate) fn brvd(catalog: u32) -> Vec<u8> {
    let mut b = vec![0u8; SECTOR as usize];
    put(&mut b, 1, b"CD001");
    b[6] = 1;
    put(&mut b, 7, b"EL TORITO SPECIFICATION");
    put32(&mut b, 71, catalog);
    b
}

const ID_STRING: &[u8] = b"DRIVESALVAGE";

fn boot_entry(r: &Resolved, data: &[DataItem]) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[0] = 0x88;
    put16(&mut e, 6, r.load);
    put32(&mut e, 8, data[r.data].sector as u32);
    e
}

/// The boot catalog (one sector).
pub(crate) fn catalog(entries: &[Resolved], data: &[DataItem]) -> Vec<u8> {
    let mut b = vec![0u8; SECTOR as usize];
    let first = &entries[0];
    // Validation entry.
    b[0] = 1;
    b[1] = first.platform.id();
    put(&mut b, 4, ID_STRING);
    b[30] = 0x55;
    b[31] = 0xAA;
    let sum = b[..32].as_chunks::<2>().0.iter().fold(0u16, |a, w| {
        a.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
    });
    put16(&mut b, 28, 0u16.wrapping_sub(sum));
    put(&mut b, 32, &boot_entry(first, data));
    // Further entries, grouped into sections of one platform.
    let rest = &entries[1..];
    let mut groups: Vec<Vec<&Resolved>> = Vec::new();
    for r in rest {
        match groups.last_mut() {
            Some(g) if g[0].platform == r.platform => g.push(r),
            _ => groups.push(vec![r]),
        }
    }
    let mut o = 64;
    for (k, g) in groups.iter().enumerate() {
        b[o] = if k + 1 < groups.len() { 0x90 } else { 0x91 };
        b[o + 1] = g[0].platform.id();
        put16(&mut b, o + 2, g.len() as u16);
        put(&mut b, o + 4, ID_STRING);
        o += 32;
        for r in g {
            put(&mut b, o, &boot_entry(r, data));
            o += 32;
        }
    }
    b
}

/// Boot information table checksum: 32-bit little-endian words from byte 64.
pub(crate) fn info_checksum(file: &[u8]) -> u32 {
    file.get(64..).unwrap_or(&[]).chunks(4).fold(0u32, |a, w| {
        let mut x = [0u8; 4];
        x[..w.len()].copy_from_slice(w);
        a.wrapping_add(u32::from_le_bytes(x))
    })
}

/// The 56 bytes patched at offset 8 of the boot file.
pub(crate) fn info_table(pvd: u32, file: u32, len: u32, csum: u32) -> Vec<u8> {
    let mut t = vec![0u8; 56];
    put32(&mut t, 0, pvd);
    put32(&mut t, 4, file);
    put32(&mut t, 8, len);
    put32(&mut t, 12, csum);
    t
}

/// One MBR partition entry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MbrPart {
    pub active: bool,
    pub ptype: u8,
    /// First 512-byte sector.
    pub start: u64,
    /// 512-byte sectors.
    pub count: u64,
}

/// Cylinder/head/sector address with 255 heads and 63 sectors per track,
/// FE FF FF beyond cylinder 1023.
fn chs(lba: u64) -> [u8; 3] {
    let (h, s) = (255u64, 63u64);
    let c = lba / (h * s);
    if c > 1023 {
        return [0xFE, 0xFF, 0xFF];
    }
    let head = (lba / s) % h;
    let sector = lba % s + 1;
    [
        head as u8,
        (sector as u8 & 0x3F) | ((c >> 2) as u8 & 0xC0),
        c as u8,
    ]
}

/// A master boot record.
pub(crate) fn mbr(code: Option<&[u8]>, signature: u32, parts: &[MbrPart]) -> Vec<u8> {
    let mut b = vec![0u8; 512];
    if let Some(c) = code {
        let n = c.len().min(440);
        b[..n].copy_from_slice(&c[..n]);
    }
    put32(&mut b, 440, signature);
    for (i, p) in parts.iter().take(4).enumerate() {
        let o = 446 + 16 * i;
        b[o] = if p.active { 0x80 } else { 0 };
        put(&mut b, o + 1, &chs(p.start));
        b[o + 4] = p.ptype;
        put(&mut b, o + 5, &chs(p.start + p.count.max(1) - 1));
        put32(&mut b, o + 8, u32::try_from(p.start).unwrap_or(u32::MAX));
        put32(&mut b, o + 12, u32::try_from(p.count).unwrap_or(u32::MAX));
    }
    b[510] = 0x55;
    b[511] = 0xAA;
    b
}

/// A GUID from a stable hash, as RFC 4122 version 4 / variant 1, in the mixed
/// byte order GPT stores (UEFI 2.10 appendix A).
pub(crate) fn guid(seed: u64, data: &[u8]) -> [u8; 16] {
    let a = fnv64(seed, data).to_le_bytes();
    let b = fnv64(seed ^ 0x5A5A_5A5A_5A5A_5A5A, data).to_le_bytes();
    let mut g = [0u8; 16];
    g[..8].copy_from_slice(&a);
    g[8..].copy_from_slice(&b);
    g[7] = (g[7] & 0x0F) | 0x40;
    g[8] = (g[8] & 0x3F) | 0x80;
    g
}

/// The EFI system partition type GUID in GPT byte order.
pub(crate) const ESP_TYPE: [u8; 16] = [
    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
];

/// One GPT partition.
#[derive(Debug, Clone)]
pub(crate) struct GptPart {
    pub type_guid: [u8; 16],
    pub guid: [u8; 16],
    pub first: u64,
    pub last: u64,
    pub name: String,
}

const GPT_ENTRIES: usize = 128;
const GPT_ENTRY: usize = 128;

/// The primary GPT (LBA 1 to 33) and the backup (the last 33 LBAs) of a disk of
/// `total` 512-byte sectors: `(primary bytes from byte 512, backup bytes ending at
/// the end of the disk)`.
pub(crate) fn gpt(total: u64, disk: [u8; 16], parts: &[GptPart]) -> (Vec<u8>, Vec<u8>) {
    let mut arr = vec![0u8; GPT_ENTRIES * GPT_ENTRY];
    for (i, p) in parts.iter().enumerate() {
        let o = i * GPT_ENTRY;
        put(&mut arr, o, &p.type_guid);
        put(&mut arr, o + 16, &p.guid);
        put64(&mut arr, o + 32, p.first);
        put64(&mut arr, o + 40, p.last);
        for (k, u) in p.name.encode_utf16().take(36).enumerate() {
            put16(&mut arr, o + 56 + 2 * k, u);
        }
    }
    let arr_crc = crc32(&arr);
    let last = total - 1;
    let arr_lbas = (arr.len() / 512) as u64;
    let header = |my: u64, alt: u64, entries: u64| -> Vec<u8> {
        let mut h = vec![0u8; 512];
        put(&mut h, 0, b"EFI PART");
        put32(&mut h, 8, 0x0001_0000);
        put32(&mut h, 12, 92);
        put64(&mut h, 24, my);
        put64(&mut h, 32, alt);
        put64(&mut h, 40, 2 + arr_lbas);
        put64(&mut h, 48, last - 1 - arr_lbas);
        put(&mut h, 56, &disk);
        put64(&mut h, 72, entries);
        put32(&mut h, 80, GPT_ENTRIES as u32);
        put32(&mut h, 84, GPT_ENTRY as u32);
        put32(&mut h, 88, arr_crc);
        let c = crc32(&h[..92]);
        put32(&mut h, 16, c);
        h
    };
    let mut primary = header(1, last, 2);
    primary.extend_from_slice(&arr);
    let mut backup = arr;
    backup.extend(header(last, 1, last - arr_lbas));
    (primary, backup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mbr_and_chs() {
        assert_eq!(chs(0), [0, 1, 0]);
        assert_eq!(chs(63), [1, 1, 0]);
        assert_eq!(chs(255 * 63 * 2000), [0xFE, 0xFF, 0xFF]);
        let m = mbr(
            Some(&[0xEB; 600]),
            0x1234_5678,
            &[MbrPart {
                active: true,
                ptype: 0x17,
                start: 0,
                count: 4096,
            }],
        );
        assert_eq!(m[439], 0xEB);
        assert_eq!(&m[440..444], &0x1234_5678u32.to_le_bytes());
        assert_eq!(m[446], 0x80);
        assert_eq!(m[450], 0x17);
        assert_eq!(&m[458..462], &4096u32.to_le_bytes());
        assert_eq!(&m[510..], &[0x55, 0xAA]);
    }

    #[test]
    fn gpt_crcs() {
        let parts = [GptPart {
            type_guid: ESP_TYPE,
            guid: guid(1, b"x"),
            first: 100,
            last: 199,
            name: "EFI".into(),
        }];
        let (p, b) = gpt(10_000, guid(2, b"d"), &parts);
        assert_eq!(p.len(), 512 + 16384);
        assert_eq!(b.len(), 16384 + 512);
        let h = &p[..512];
        let mut z = h[..92].to_vec();
        z[16..20].fill(0);
        assert_eq!(&h[16..20], &crc32(&z).to_le_bytes());
        assert_eq!(&h[88..92], &crc32(&p[512..]).to_le_bytes());
        assert_eq!(
            u64::from_le_bytes(h[48..56].try_into().unwrap()),
            10_000 - 34
        );
        let bh = &b[16384..];
        assert_eq!(u64::from_le_bytes(bh[24..32].try_into().unwrap()), 9_999);
        assert_eq!(
            u64::from_le_bytes(bh[72..80].try_into().unwrap()),
            9_999 - 32
        );
        let g = guid(3, b"y");
        assert_eq!(g[7] >> 4, 4);
        assert_eq!(g[8] >> 6, 2);
    }

    #[test]
    fn info_checksum_words() {
        let mut f = vec![0u8; 64];
        f.extend_from_slice(&[1, 0, 0, 0, 2, 0, 0, 0, 3]);
        assert_eq!(info_checksum(&f), 6);
        assert_eq!(info_checksum(&[0; 10]), 0);
    }
}
