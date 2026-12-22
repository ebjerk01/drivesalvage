// SPDX-License-Identifier: GPL-3.0-or-later
//! RIFF WAVE for CD audio: the 44-byte header of 44.1 kHz, 16-bit stereo PCM,
//! and a reader that finds the PCM data of such a file.
//!
//! Provenance: the RIFF/WAVE layout from the Microsoft Multimedia Programmer's
//! Reference (RIFF chunks, the `fmt ` chunk of WAVE_FORMAT_PCM). Original code.

use std::io::{self, Read, Seek, SeekFrom};

/// Bytes of the canonical header.
pub const HEADER_LEN: usize = 44;
/// Largest PCM data a WAV file can describe (its sizes are 32-bit).
pub const MAX_DATA: u64 = u32::MAX as u64 - 36;

/// The header of a CD-audio WAV file with `data_len` bytes of PCM.
pub fn header(data_len: u32) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&data_len.saturating_add(36).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&2u16.to_le_bytes()); // channels
    h[24..28].copy_from_slice(&44_100u32.to_le_bytes());
    h[28..32].copy_from_slice(&(44_100u32 * 4).to_le_bytes());
    h[32..34].copy_from_slice(&4u16.to_le_bytes()); // block align
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_len.to_le_bytes());
    h
}

/// Where the PCM of a WAV file is: `(offset, length)`. Only 44.1 kHz 16-bit
/// stereo PCM is accepted. At most 64 chunks are skipped looking for `data`.
pub fn locate<R: Read + Seek>(r: &mut R) -> Result<(u64, u64), String> {
    let mut h = [0u8; 12];
    r.read_exact(&mut h)
        .map_err(|e| format!("not a WAV file: {e}"))?;
    if &h[0..4] != b"RIFF" || &h[8..12] != b"WAVE" {
        return Err("not a RIFF WAVE file".into());
    }
    let mut pos = 12u64;
    let mut fmt_ok = false;
    for _ in 0..64 {
        let mut c = [0u8; 8];
        r.read_exact(&mut c)
            .map_err(|_| "no data chunk in the WAV file".to_string())?;
        let len = u64::from(u32::from_le_bytes([c[4], c[5], c[6], c[7]]));
        pos += 8;
        match &c[0..4] {
            b"fmt " => {
                if !(16..=1024).contains(&len) {
                    return Err("bad fmt chunk".into());
                }
                let mut f = vec![0u8; len as usize];
                r.read_exact(&mut f).map_err(|e| e.to_string())?;
                let tag = u16::from_le_bytes([f[0], f[1]]);
                let ch = u16::from_le_bytes([f[2], f[3]]);
                let rate = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
                let bits = u16::from_le_bytes([f[14], f[15]]);
                if !(tag == 1 || tag == 0xFFFE) || ch != 2 || rate != 44_100 || bits != 16 {
                    return Err(format!(
                        "WAV is not CD audio (format {tag}, {ch} channels, {rate} Hz, {bits} bits)"
                    ));
                }
                fmt_ok = true;
                pos += len + (len & 1);
                r.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
            }
            b"data" => {
                if !fmt_ok {
                    return Err("WAV data before its fmt chunk".into());
                }
                return Ok((pos, len));
            }
            _ => {
                pos += len + (len & 1);
                r.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
            }
        }
    }
    Err("no data chunk in the first 64 chunks".into())
}

/// Reads the whole PCM of a WAV file (at most `max` bytes).
pub fn read_pcm<R: Read + Seek>(r: &mut R, max: u64) -> Result<Vec<u8>, String> {
    let (off, len) = locate(r)?;
    if len > max {
        return Err(format!("WAV data of {len} bytes is larger than {max}"));
    }
    r.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
    let mut v = Vec::with_capacity(len as usize);
    r.take(len)
        .read_to_end(&mut v)
        .map_err(|e: io::Error| e.to_string())?;
    if (v.len() as u64) < len {
        return Err(format!("WAV data is truncated: {} of {len} bytes", v.len()));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn header_round_trip_and_hostile_input() {
        let mut f = header(8).to_vec();
        f.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(locate(&mut Cursor::new(&f)).unwrap(), (44, 8));
        assert_eq!(
            read_pcm(&mut Cursor::new(&f), 100).unwrap(),
            vec![1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert!(read_pcm(&mut Cursor::new(&f[..48]), 100).is_err());
        for cut in 0..f.len() {
            let _ = read_pcm(&mut Cursor::new(&f[..cut]), 100);
        }
        let mut x = 7u64;
        for i in 0..2000 {
            let mut g = f.clone();
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            g[(x % 52) as usize] ^= 1 << (i % 8);
            let _ = read_pcm(&mut Cursor::new(&g), 1 << 20);
        }
    }
}
