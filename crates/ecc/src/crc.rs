// SPDX-License-Identifier: GPL-3.0-or-later
//! CRC-32 checksums, slice-by-8.
//!
//! - CRC-32C (Castagnoli, reflected polynomial 0x82F63B78, init and final XOR
//!   0xFFFFFFFF; check value of "123456789" = 0xE3069283; RFC 3720 appendix B.4):
//!   the block checksums of our own format.
//! - CRC-32/ISO-HDLC (zlib, reflected 0xEDB88320) without the final XOR: the
//!   checksum dvdisaster stores for each sector. The codec specification says
//!   only "CRC32"; the variant was identified black-box by comparing an RS01 file
//!   made by dvdisaster 0.79.10 with candidate CRCs of the image's sectors.
//!
//! Provenance: textbook table-driven CRC (Williams, "A painless guide to CRC
//! error detection algorithms"); slicing-by-8 after Kounavis and Berry (2005).

const fn tables(poly: u32) -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ poly } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut s = 1;
    while s < 8 {
        let mut i = 0;
        while i < 256 {
            let p = t[s - 1][i];
            t[s][i] = (p >> 8) ^ t[0][(p & 0xff) as usize];
            i += 1;
        }
        s += 1;
    }
    t
}

static CASTAGNOLI: [[u32; 256]; 8] = tables(0x82F6_3B78);
static ISO_HDLC: [[u32; 256]; 8] = tables(0xEDB8_8320);

fn update(t: &[[u32; 256]; 8], mut crc: u32, data: &[u8]) -> u32 {
    let (chunks, rest) = data.as_chunks::<8>();
    for c in chunks {
        let lo = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        crc = t[7][(lo & 0xff) as usize]
            ^ t[6][((lo >> 8) & 0xff) as usize]
            ^ t[5][((lo >> 16) & 0xff) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xff) as usize]
            ^ t[2][((hi >> 8) & 0xff) as usize]
            ^ t[1][((hi >> 16) & 0xff) as usize]
            ^ t[0][(hi >> 24) as usize];
    }
    for &b in rest {
        crc = (crc >> 8) ^ t[0][((crc ^ u32::from(b)) & 0xff) as usize];
    }
    crc
}

/// CRC-32C of `data`.
pub fn crc32c(data: &[u8]) -> u32 {
    !update(&CASTAGNOLI, !0, data)
}

/// The zlib CRC-32 of `data`.
pub fn crc32(data: &[u8]) -> u32 {
    !update(&ISO_HDLC, !0, data)
}

/// dvdisaster's sector CRC: the zlib CRC-32 without its final XOR.
pub fn crc32_dvdisaster(data: &[u8]) -> u32 {
    update(&ISO_HDLC, !0, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_values() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_dvdisaster(b"123456789"), !0xCBF4_3926);
        assert_eq!(crc32c(b""), 0);
        // An all-zero 2048-byte sector, as seen in a dvdisaster RS01 file.
        assert_eq!(crc32_dvdisaster(&[0u8; 2048]), 0x0E17_4561);
        // Slicing agrees with the bytewise path at every length.
        let data: Vec<u8> = (0..100u32).map(|i| (i * 37 + 11) as u8).collect();
        for n in 0..data.len() {
            let mut c = !0u32;
            for &b in &data[..n] {
                c = (c >> 8) ^ CASTAGNOLI[0][((c ^ u32::from(b)) & 0xff) as usize];
            }
            assert_eq!(!c, crc32c(&data[..n]));
        }
    }
}
