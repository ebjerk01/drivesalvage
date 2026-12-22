// SPDX-License-Identifier: GPL-3.0-or-later
//! Locating the PCM samples of a RIFF WAVE file named by a cue sheet.
//!
//! # Provenance
//!
//! The RIFF container and the WAVE `fmt ` / `data` chunks as described in the
//! Microsoft *Multimedia Programmer's Reference* (RIFF: a "RIFF" chunk of form type
//! "WAVE" holding sub-chunks, each an ASCII id, a little-endian 32-bit size and the
//! data padded to an even length; `fmt `: format tag 1 = PCM, channels, sample
//! rate, byte rate, block align, bits per sample). Only CD audio is accepted:
//! PCM, 2 channels, 44 100 Hz, 16 bits, which is byte for byte the CD-DA sector
//! layout (ECMA-130 / IEC 60908: little-endian 16-bit samples, left first).
//! Original code.

use std::io::{self, Read, Seek, SeekFrom};

/// Most chunks examined before giving up.
const MAX_CHUNKS: usize = 256;

/// Where the samples are: (byte offset, byte length).
pub(crate) fn locate<R: Read + Seek>(r: &mut R, file_len: u64) -> Result<(u64, u64), String> {
    let mut hdr = [0u8; 12];
    r.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    read_exact(r, &mut hdr).map_err(|_| "too short for a RIFF header".to_string())?;
    if &hdr[..4] != b"RIFF" || &hdr[8..12] != b"WAVE" {
        return Err("not a RIFF WAVE file".into());
    }
    let mut pos = 12u64;
    let mut fmt_ok = false;
    for _ in 0..MAX_CHUNKS {
        let mut ch = [0u8; 8];
        r.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        if read_exact(r, &mut ch).is_err() {
            break;
        }
        let size = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]) as u64;
        let body = pos + 8;
        match &ch[..4] {
            b"fmt " => {
                let mut f = [0u8; 16];
                if size < 16 || read_exact(r, &mut f).is_err() {
                    return Err("truncated fmt chunk".into());
                }
                let tag = u16::from_le_bytes([f[0], f[1]]);
                let channels = u16::from_le_bytes([f[2], f[3]]);
                let rate = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
                let bits = u16::from_le_bytes([f[14], f[15]]);
                if tag != 1 || channels != 2 || rate != 44_100 || bits != 16 {
                    return Err(format!(
                        "not CD audio (format {tag}, {channels} channels, {rate} Hz, {bits} \
                         bits; need PCM, 2, 44100, 16)"
                    ));
                }
                fmt_ok = true;
            }
            b"data" => {
                if !fmt_ok {
                    return Err("data chunk before the fmt chunk".into());
                }
                // A size past the end of file (a stream that was cut) is clipped.
                let len = size.min(file_len.saturating_sub(body));
                return Ok((body, len));
            }
            _ => {}
        }
        pos = body + size + (size & 1);
        if pos >= file_len {
            break;
        }
    }
    Err("no data chunk".into())
}

fn read_exact<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<()> {
    r.read_exact(buf)
}

/// A WAVE file of CD audio holding `samples` (test helper).
#[cfg(test)]
pub(crate) fn build(samples: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&44_100u32.to_le_bytes());
    v.extend_from_slice(&176_400u32.to_le_bytes());
    v.extend_from_slice(&4u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    v.extend_from_slice(samples);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn finds_samples_and_rejects_others() {
        let w = build(&[7u8; 2352 * 2]);
        let n = w.len() as u64;
        assert_eq!(locate(&mut Cursor::new(&w), n), Ok((44, 4704)));
        let mut mono = w.clone();
        mono[22] = 1;
        assert!(locate(&mut Cursor::new(&mono), n)
            .unwrap_err()
            .contains("not CD audio"));
        assert!(locate(&mut Cursor::new(b"RIFX".to_vec()), 4).is_err());
        // Garbage never panics.
        let mut x = 99u32;
        for len in 0..200usize {
            let mut g = b"RIFF\0\0\0\0WAVE".to_vec();
            for _ in 0..len {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                g.push((x >> 16) as u8);
            }
            let n = g.len() as u64;
            let _ = locate(&mut Cursor::new(g), n);
        }
    }
}
