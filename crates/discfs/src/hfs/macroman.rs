// SPDX-FileCopyrightText: 2026 The drivesalvage contributors
// SPDX-FileCopyrightText: WHATWG (Apple, Google, Mozilla, Microsoft)
// SPDX-License-Identifier: GPL-3.0-or-later AND BSD-3-Clause
//! Mac OS Roman text encoding, the encoding of HFS file and volume names.
//!
//! Provenance: original code. The table of bytes 0x80..=0xFF is the
//! `macintosh` index of the WHATWG Encoding Standard
//! (<https://encoding.spec.whatwg.org/#macintosh>, file
//! <https://encoding.spec.whatwg.org/index-macintosh.txt>, identifier
//! f2c6a4f6406b3e86a50a5dba4d2b7dd48e2e33c0d82aefe764535c934ec11764, dated
//! 2024-09-18), which has 0xDB as the euro sign as in Mac OS 8.5 and later
//! and 0xF0 as U+F8FF. Apple's ROMAN.TXT was not used. The standard is (c) WHATWG
//! (Apple, Google, Mozilla, Microsoft), CC BY 4.0, and portions incorporated
//! into source code, like this table, are under the BSD 3-Clause License
//! (see LICENSES/BSD-3-Clause.txt and THIRD-PARTY-LICENSES.md). Bytes
//! 0x00..0x7F are ASCII.

/// Unicode scalar values of bytes 0x80..=0xFF (WHATWG index pointers 0..=127).
const HIGH: [char; 128] = [
    '\u{00C4}', '\u{00C5}', '\u{00C7}', '\u{00C9}', '\u{00D1}', '\u{00D6}', '\u{00DC}', '\u{00E1}',
    '\u{00E0}', '\u{00E2}', '\u{00E4}', '\u{00E3}', '\u{00E5}', '\u{00E7}', '\u{00E9}', '\u{00E8}',
    '\u{00EA}', '\u{00EB}', '\u{00ED}', '\u{00EC}', '\u{00EE}', '\u{00EF}', '\u{00F1}', '\u{00F3}',
    '\u{00F2}', '\u{00F4}', '\u{00F6}', '\u{00F5}', '\u{00FA}', '\u{00F9}', '\u{00FB}', '\u{00FC}',
    '\u{2020}', '\u{00B0}', '\u{00A2}', '\u{00A3}', '\u{00A7}', '\u{2022}', '\u{00B6}', '\u{00DF}',
    '\u{00AE}', '\u{00A9}', '\u{2122}', '\u{00B4}', '\u{00A8}', '\u{2260}', '\u{00C6}', '\u{00D8}',
    '\u{221E}', '\u{00B1}', '\u{2264}', '\u{2265}', '\u{00A5}', '\u{00B5}', '\u{2202}', '\u{2211}',
    '\u{220F}', '\u{03C0}', '\u{222B}', '\u{00AA}', '\u{00BA}', '\u{03A9}', '\u{00E6}', '\u{00F8}',
    '\u{00BF}', '\u{00A1}', '\u{00AC}', '\u{221A}', '\u{0192}', '\u{2248}', '\u{2206}', '\u{00AB}',
    '\u{00BB}', '\u{2026}', '\u{00A0}', '\u{00C0}', '\u{00C3}', '\u{00D5}', '\u{0152}', '\u{0153}',
    '\u{2013}', '\u{2014}', '\u{201C}', '\u{201D}', '\u{2018}', '\u{2019}', '\u{00F7}', '\u{25CA}',
    '\u{00FF}', '\u{0178}', '\u{2044}', '\u{20AC}', '\u{2039}', '\u{203A}', '\u{FB01}', '\u{FB02}',
    '\u{2021}', '\u{00B7}', '\u{201A}', '\u{201E}', '\u{2030}', '\u{00C2}', '\u{00CA}', '\u{00C1}',
    '\u{00CB}', '\u{00C8}', '\u{00CD}', '\u{00CE}', '\u{00CF}', '\u{00CC}', '\u{00D3}', '\u{00D4}',
    '\u{F8FF}', '\u{00D2}', '\u{00DA}', '\u{00DB}', '\u{00D9}', '\u{0131}', '\u{02C6}', '\u{02DC}',
    '\u{00AF}', '\u{02D8}', '\u{02D9}', '\u{02DA}', '\u{00B8}', '\u{02DD}', '\u{02DB}', '\u{02C7}',
];

/// Decode Mac OS Roman bytes.
pub fn decode(b: &[u8]) -> String {
    b.iter()
        .map(|&c| {
            if c < 0x80 {
                char::from(c)
            } else {
                HIGH[usize::from(c - 0x80)]
            }
        })
        .collect()
}

/// Encode to Mac OS Roman; characters outside the encoding become `?`.
pub fn encode(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| {
            if (c as u32) < 0x80 {
                c as u8
            } else {
                HIGH.iter()
                    .position(|&h| h == c)
                    .map_or(b'?', |i| 0x80 + i as u8)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_known_values() {
        let all: Vec<u8> = (0u8..=255).collect();
        assert_eq!(encode(&decode(&all)), all);
        assert_eq!(decode(&[0x8A, 0x9F, 0xA5, 0xDB, 0xF0]), "äü•€\u{F8FF}");
        assert_eq!(encode("Ça"), vec![0x82, b'a']);
        assert_eq!(encode("日"), b"?".to_vec());
    }
}
