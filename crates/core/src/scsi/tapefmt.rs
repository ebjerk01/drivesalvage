// SPDX-License-Identifier: GPL-3.0-or-later
//! What a tape file holds, from its first bytes: tar (v7, ustar, GNU, pax),
//! cpio (binary, odc, newc, crc), dump, LTFS, ANSI/IBM labels, MTF and a
//! few compressed streams.
//!
//! Provenance: original code from the published format descriptions:
//! POSIX.1-2017 `pax` (ustar header: magic "ustar" at 257, typeflag at 156,
//! checksum at 148 as octal over the header with the field read as
//! spaces; pax extended headers are typeflag 'x'/'g'), the cpio formats in
//! the same `pax` description and cpio(5) ("070707" odc, "070701"/"070702"
//! newc/crc, binary magic 070707 octal as a 16-bit word), the BSD dump
//! format in dump(5)/`<protocols/dumprestore.h>` (header `c_magic` at byte
//! 24, 60011 or 60012), the LTFS Format Specification 2.4 (VOL1 label with
//! implementation identifier "LTFS"; XML `ltfslabel` and `ltfsindex`), ANSI
//! X3.27 / ECMA-13 labels ("VOL1", "HDR1", "EOF1"), Microsoft Tape Format
//! 1.00a (descriptor block types "TAPE", "SSET", "VOLB", ...), RFC 1952
//! (gzip 1F 8B), the bzip2 "BZh" signature, the xz and zstd frame magics.
//! Detection only; no file is extracted.

use serde::Serialize;

/// What the start of a tape file looks like.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Detected {
    /// Short name: "tar", "cpio", "dump", "ltfs", "label", "mtf", "gzip",
    /// "bzip2", "xz", "zstd", "zeros", "unknown", "empty".
    pub format: &'static str,
    /// For people: "tar (POSIX pax)", "cpio (newc)", ...
    pub detail: String,
}

fn d(format: &'static str, detail: impl Into<String>) -> Detected {
    Detected {
        format,
        detail: detail.into(),
    }
}

/// The checksum of a tar header is valid (POSIX ustar and v7).
fn tar_checksum_ok(h: &[u8]) -> bool {
    if h.len() < 512 {
        return false;
    }
    let field = &h[148..156];
    let digits: String = field
        .iter()
        .map(|&c| c as char)
        .take_while(|c| *c != '\0')
        .collect();
    let Ok(want) = u32::from_str_radix(digits.trim(), 8) else {
        return false;
    };
    let sum: u32 = h[..512]
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                u32::from(b' ')
            } else {
                u32::from(b)
            }
        })
        .sum();
    sum == want && h[0] != 0
}

fn contains(h: &[u8], needle: &[u8]) -> bool {
    h.windows(needle.len()).any(|w| w == needle)
}

/// Classify the first bytes of a tape file (its first block or more).
pub fn detect(h: &[u8]) -> Detected {
    if h.is_empty() {
        return d("empty", "no data");
    }
    if h.len() >= 512 && &h[257..262] == b"ustar" {
        let gnu = &h[257..265] == b"ustar  \0";
        let detail = match h[156] {
            b'x' | b'g' => "tar (POSIX pax)",
            _ if gnu => "tar (GNU)",
            _ => "tar (POSIX ustar)",
        };
        return d("tar", detail);
    }
    if tar_checksum_ok(h) {
        return d("tar", "tar (v7)");
    }
    if h.len() >= 6 {
        match &h[..6] {
            b"070707" => return d("cpio", "cpio (POSIX odc)"),
            b"070701" => return d("cpio", "cpio (SVR4 newc)"),
            b"070702" => return d("cpio", "cpio (SVR4 newc with CRC)"),
            _ => {}
        }
    }
    if h.len() >= 2 && (h[..2] == [0xc7, 0x71] || h[..2] == [0x71, 0xc7]) {
        return d("cpio", "cpio (binary)");
    }
    if h.len() >= 28 {
        let m = [h[24], h[25], h[26], h[27]];
        for (magic, what) in [(60011u32, "old"), (60012, "new")] {
            if u32::from_le_bytes(m) == magic || u32::from_be_bytes(m) == magic {
                return d("dump", format!("BSD/Linux dump ({what} format)"));
            }
        }
    }
    if h.len() >= 4 && &h[..4] == b"VOL1" {
        if h.len() >= 28 && &h[24..28] == b"LTFS" {
            return d("ltfs", "LTFS volume label (VOL1)");
        }
        return d("label", "ANSI/IBM standard label (VOL1)");
    }
    if h.len() >= 4 && matches!(&h[..4], b"HDR1" | b"HDR2" | b"EOF1" | b"EOV1") {
        return d(
            "label",
            format!(
                "ANSI/IBM standard label ({})",
                String::from_utf8_lossy(&h[..4])
            ),
        );
    }
    let head = &h[..h.len().min(4096)];
    if contains(head, b"<ltfslabel") {
        return d("ltfs", "LTFS label (XML)");
    }
    if contains(head, b"<ltfsindex") {
        return d("ltfs", "LTFS index (XML)");
    }
    if h.len() >= 4 {
        let t = &h[..4];
        if matches!(
            t,
            b"TAPE" | b"SSET" | b"VOLB" | b"DIRB" | b"FILE" | b"ESET" | b"EOTM" | b"SFMB"
        ) {
            return d(
                "mtf",
                format!(
                    "Microsoft Tape Format (NTBackup), {} block",
                    String::from_utf8_lossy(t)
                ),
            );
        }
    }
    if h.len() >= 2 && h[..2] == [0x1f, 0x8b] {
        return d("gzip", "gzip stream");
    }
    if h.len() >= 3 && &h[..3] == b"BZh" {
        return d("bzip2", "bzip2 stream");
    }
    if h.len() >= 6 && h[..6] == [0xfd, b'7', b'z', b'X', b'Z', 0] {
        return d("xz", "xz stream");
    }
    if h.len() >= 4 && h[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
        return d("zstd", "zstd stream");
    }
    if h.iter().all(|&b| b == 0) {
        return d("zeros", "all zero bytes");
    }
    d("unknown", "unknown")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_header(magic: &[u8], typeflag: u8) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..8].copy_from_slice(b"file.txt");
        h[100..107].copy_from_slice(b"0000644");
        h[156] = typeflag;
        h[257..257 + magic.len()].copy_from_slice(magic);
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        let s = format!("{sum:06o}\0 ");
        h[148..156].copy_from_slice(s.as_bytes());
        h
    }

    #[test]
    fn formats() {
        assert_eq!(
            detect(&tar_header(b"ustar\x0000", b'0')).detail,
            "tar (POSIX ustar)"
        );
        assert_eq!(
            detect(&tar_header(b"ustar\x0000", b'x')).detail,
            "tar (POSIX pax)"
        );
        assert_eq!(detect(&tar_header(b"ustar  \0", b'0')).detail, "tar (GNU)");
        assert_eq!(detect(&tar_header(b"", b'0')).detail, "tar (v7)");
        let mut bad = tar_header(b"", b'0');
        bad[0] ^= 1;
        assert_ne!(detect(&bad).format, "tar", "a v7 header needs its checksum");
        assert_eq!(detect(b"070701000000").detail, "cpio (SVR4 newc)");
        assert_eq!(detect(b"070707000000").format, "cpio");
        assert_eq!(detect(&[0xc7, 0x71, 0, 0]).detail, "cpio (binary)");
        let mut dump = vec![0u8; 1024];
        dump[0] = 1;
        dump[24..28].copy_from_slice(&60012u32.to_le_bytes());
        assert_eq!(detect(&dump).format, "dump");
        let mut vol1 = b"VOL1ABC123                  ".to_vec();
        vol1.resize(80, b' ');
        assert_eq!(detect(&vol1).format, "label");
        vol1[24..28].copy_from_slice(b"LTFS");
        assert_eq!(detect(&vol1).format, "ltfs");
        assert_eq!(
            detect(b"<?xml version=\"1.0\"?>\n<ltfslabel version=\"2.4.0\">").detail,
            "LTFS label (XML)"
        );
        assert_eq!(detect(b"TAPE\0\0\0\0").format, "mtf");
        assert_eq!(detect(&[0x1f, 0x8b, 8, 0]).format, "gzip");
        assert_eq!(detect(&[0u8; 100]).format, "zeros");
        assert_eq!(detect(b"hello world").format, "unknown");
        assert_eq!(detect(&[]).format, "empty");
    }

    #[test]
    fn fuzz_never_panics() {
        let good = tar_header(b"ustar\x0000", b'0');
        crate::scsi::fuzz::run(&good, 3000, &mut |b| {
            let _ = detect(b);
        });
    }
}
