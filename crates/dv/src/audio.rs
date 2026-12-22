// SPDX-License-Identifier: GPL-3.0-or-later
//! DV audio: sample shuffling and the 12-bit nonlinear code (IEC 61834-2,
//! SMPTE 314M).
//!
//! Each channel (16-bit) or stereo pair (12-bit) occupies half the DIF
//! sequences: sequences 0-5 (625/50) or 0-4 (525/60) for CH1 or CH1+CH2,
//! the rest for CH2 or CH3+CH4. Sample n of a channel goes to
//!
//! - DIF sequence (n/3 + 2(n mod 3)) mod S, S = 6 (625/50) or 5 (525/60),
//! - audio block 3(n mod 3) + (n mod 3S·3)/(3S),
//! - bytes 8 + w·(n / (9S)), w = 2 (16-bit, big-endian) or 3 (12-bit: upper
//!   8 bits of the left sample, upper 8 bits of the right sample, then the
//!   low nibbles of left and right).
//!
//! The 12-bit code is linear for |x| < 512 and then doubles its step every
//! 256 codes, symmetrically for negative values (ones' complement mirror).
//! Error samples: 8000h (16-bit) and 800h (12-bit).
//!
//! Provenance: IEC 61834-2 and SMPTE 314M as described publicly in ITU-R
//! BT.1618 and RFC 6469 (sample shuffling, the 12-bit nonlinear code, error
//! codes). Synthetic audio written here is decoded by ffmpeg as a black-box
//! oracle in tests/e2e.rs. Original code.

use crate::dif::{System, BLOCK, PER_SEQ};
use crate::packs::AudioInfo;

/// Where sample `n` of the first channel (pair) lives: (sequence, audio
/// block, byte offset in the block).
pub fn position(sys: System, n: usize, width: usize) -> (usize, usize, usize) {
    let s = sys.sequences() / 2;
    let seq = (n / 3 + 2 * (n % 3)) % s;
    let blk = 3 * (n % 3) + (n % (9 * s)) / (3 * s);
    let off = 8 + width * (n / (9 * s));
    (seq, blk, off)
}

/// Byte offset in the frame of audio block `blk` of sequence `seq`.
pub fn block_offset(seq: usize, blk: usize) -> usize {
    (seq * PER_SEQ + 6 + blk * 16) * BLOCK
}

/// 12-bit nonlinear code to 16-bit linear.
pub fn expand12(code: u16) -> i16 {
    fn pos(s: i32) -> i32 {
        let seg = s >> 8;
        if seg < 2 {
            s
        } else {
            let shift = seg - 1;
            (s - 256 * shift) << shift
        }
    }
    let c = i32::from(code & 0xFFF);
    let s = if c & 0x800 != 0 { c - 0x1000 } else { c };
    let v = if s >= 0 { pos(s) } else { -pos(-s - 1) - 1 };
    v as i16
}

/// 16-bit linear to the 12-bit nonlinear code.
pub fn compress12(x: i16) -> u16 {
    fn pos(x: i32) -> i32 {
        if x < 512 {
            x
        } else {
            let shift = (31 - x.leading_zeros() as i32) - 8;
            (x >> shift) + 256 * shift
        }
    }
    // 800h is the error code: the most negative value maps to 801h.
    let x = i32::from(x).clamp(-32704, 32704);
    let s = if x >= 0 { pos(x) } else { -pos(-x - 1) - 1 };
    (s & 0xFFF) as u16
}

/// Decoded audio of one frame: interleaved stereo pairs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameAudio {
    /// CH1/CH2, interleaved L R L R.
    pub pair1: Vec<i16>,
    /// CH3/CH4 (12-bit four-channel recordings), interleaved.
    pub pair2: Vec<i16>,
    /// Samples that carried the error code (muted to 0).
    pub errors: usize,
}

/// Extract the audio of a frame. Error samples become 0 and are counted.
pub fn extract(frame: &[u8], sys: System, a: &AudioInfo) -> FrameAudio {
    let half = sys.sequences() / 2;
    let n = a.samples as usize;
    let mut out = FrameAudio::default();
    let max = 9 * half * if a.bits == 12 { 24 } else { 36 };
    let n = n.min(max);
    if a.bits == 16 {
        out.pair1 = vec![0; n * 2];
        for i in 0..n {
            let (seq, blk, off) = position(sys, i, 2);
            for ch in 0..2 {
                let o = block_offset(seq + ch * half, blk) + off;
                let v = i16::from_be_bytes([frame[o], frame[o + 1]]);
                if v == i16::MIN {
                    out.errors += 1;
                } else {
                    out.pair1[i * 2 + ch] = v;
                }
            }
        }
    } else {
        out.pair1 = vec![0; n * 2];
        out.pair2 = vec![0; n * 2];
        for i in 0..n {
            let (seq, blk, off) = position(sys, i, 3);
            for pair in 0..2 {
                let o = block_offset(seq + pair * half, blk) + off;
                let (b0, b1, b2) = (frame[o], frame[o + 1], frame[o + 2]);
                let l = u16::from(b0) << 4 | u16::from(b2 >> 4);
                let r = u16::from(b1) << 4 | u16::from(b2 & 0x0F);
                let dst = if pair == 0 {
                    &mut out.pair1
                } else {
                    &mut out.pair2
                };
                for (k, code) in [l, r].into_iter().enumerate() {
                    if code == 0x800 {
                        out.errors += 1;
                    } else {
                        dst[i * 2 + k] = expand12(code);
                    }
                }
            }
        }
    }
    out
}

/// Write audio into a frame (our encoder). `pair1`/`pair2` interleaved; for
/// 16-bit only `pair1` is used.
pub fn embed(frame: &mut [u8], sys: System, a: &AudioInfo, pair1: &[i16], pair2: &[i16]) {
    let half = sys.sequences() / 2;
    let n = a.samples as usize;
    // Unused sample positions are zero.
    for seq in 0..sys.sequences() {
        for blk in 0..9 {
            let o = block_offset(seq, blk);
            frame[o + 8..o + BLOCK].fill(0);
        }
    }
    for i in 0..n {
        if a.bits == 16 {
            let (seq, blk, off) = position(sys, i, 2);
            for ch in 0..2 {
                let o = block_offset(seq + ch * half, blk) + off;
                let v = pair1.get(i * 2 + ch).copied().unwrap_or(0);
                frame[o..o + 2].copy_from_slice(&v.to_be_bytes());
            }
        } else {
            let (seq, blk, off) = position(sys, i, 3);
            for (pair, src) in [pair1, pair2].into_iter().enumerate() {
                let o = block_offset(seq + pair * half, blk) + off;
                let l = compress12(src.get(i * 2).copied().unwrap_or(0));
                let r = compress12(src.get(i * 2 + 1).copied().unwrap_or(0));
                frame[o] = (l >> 4) as u8;
                frame[o + 1] = (r >> 4) as u8;
                frame[o + 2] = ((l & 0xF) << 4 | (r & 0xF)) as u8;
            }
        }
    }
}

/// Whether an audio DIF block carries error samples (any error code).
pub fn block_has_errors(block: &[u8], bits: u8) -> bool {
    if bits == 12 {
        block[8..]
            .as_chunks::<3>()
            .0
            .iter()
            .any(|g| g[0] == 0x80 && g[2] >> 4 == 0 || g[1] == 0x80 && g[2] & 0xF == 0)
    } else {
        block[8..]
            .as_chunks::<2>()
            .0
            .iter()
            .any(|w| w[0] == 0x80 && w[1] == 0)
    }
}

/// Fill an audio block's samples with the error code.
pub fn mark_block_error(block: &mut [u8], bits: u8) {
    if bits == 12 {
        for g in block[8..].as_chunks_mut::<3>().0 {
            g.copy_from_slice(&[0x80, 0x80, 0x00]);
        }
    } else {
        for w in block[8..].as_chunks_mut::<2>().0 {
            w.copy_from_slice(&[0x80, 0x00]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dif::System;

    #[test]
    fn twelve_bit_code_is_monotonic_and_invertible() {
        let mut prev = i32::MIN;
        for c in (0x800u16..0x1000).chain(0..0x800) {
            let v = i32::from(expand12(c));
            assert!(v > prev, "code {c:#x}");
            prev = v;
            if c != 0x800 {
                assert_eq!(compress12(v as i16), c, "code {c:#x} -> {v}");
            }
        }
        assert_eq!(compress12(i16::MIN), 0x801);
        assert_eq!(expand12(0x7FF), 32704);
        assert_eq!(expand12(0x800), -32705);
        assert_eq!(expand12(0xFFF), -1);
    }

    #[test]
    fn shuffle_covers_each_position_once() {
        for (sys, width, per) in [
            (System::Pal, 2, 36),
            (System::Ntsc, 2, 36),
            (System::Pal, 3, 24),
            (System::Ntsc, 3, 24),
        ] {
            let half = sys.sequences() / 2;
            let total = 9 * half * per;
            let mut seen = std::collections::HashSet::new();
            for n in 0..total {
                let (s, b, o) = position(sys, n, width);
                assert!(s < half && b < 9 && o + width <= BLOCK);
                assert!(seen.insert((s, b, o)), "{sys:?} {n}");
            }
        }
    }

    #[test]
    fn embed_extract_roundtrip() {
        for (sys, bits, rate, n) in [
            (System::Pal, 16, 48000, 1920u16),
            (System::Ntsc, 16, 48000, 1602),
            (System::Pal, 12, 32000, 1280),
            (System::Ntsc, 12, 32000, 1068),
        ] {
            let a = AudioInfo {
                rate,
                bits,
                channels: if bits == 12 { 4 } else { 2 },
                samples: n,
                locked: true,
            };
            let p1: Vec<i16> = (0..n as i32 * 2)
                .map(|i| ((i * 37) % 20000 - 10000) as i16)
                .collect();
            let p2: Vec<i16> = p1.iter().map(|v| v / 3).collect();
            let mut f = vec![0u8; sys.frame_bytes()];
            embed(&mut f, sys, &a, &p1, &p2);
            let out = extract(&f, sys, &a);
            if bits == 16 {
                assert_eq!(out.pair1, p1);
            } else {
                for (x, y) in out.pair1.iter().zip(&p1) {
                    assert_eq!(*x, expand12(compress12(*y)));
                }
                assert_eq!(out.pair2.len(), p2.len());
            }
            assert_eq!(out.errors, 0);
        }
    }
}
