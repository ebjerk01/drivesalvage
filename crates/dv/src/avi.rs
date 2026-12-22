// SPDX-License-Identifier: GPL-3.0-or-later
//! DV-AVI type 2 writer with OpenDML extensions.
//!
//! Type 2: a video stream ('vids', handler and compression 'dvsd') holding
//! the complete DV frames, and a separate PCM audio stream ('auds') holding
//! the decoded first stereo pair. Over the RIFF size limit (1 GiB by
//! default) the file continues in 'AVIX' RIFF chunks; every RIFF has standard
//! index chunks ('ix00', 'ix01'), each stream header list a super index
//! ('indx'), the header list an 'odml'/'dmlh' total frame count, and the
//! first RIFF a legacy 'idx1' index.
//!
//! Provenance: Microsoft AVI RIFF File Reference (avih, strh, strf, idx1,
//! BITMAPINFOHEADER, WAVEFORMATEX) and the OpenDML AVI File Format
//! Extensions 1.02 (AVISUPERINDEX, AVISTDINDEX, dmlh). Validated with ffprobe
//! and ffmpeg as black boxes.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde::Serialize;

use crate::dif::System;

/// Default RIFF segment size limit.
pub const RIFF_LIMIT: u64 = 1 << 30;
/// Super index slots reserved per stream (each RIFF uses one).
const SUPER_SLOTS: usize = 512;

fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*s)
}

struct Seg {
    /// Offset of the 'movi' fourcc of this segment's LIST.
    movi: u64,
    /// Offset of the RIFF header.
    riff: u64,
    video: Vec<(u32, u32)>,
    audio: Vec<(u32, u32)>,
}

/// Totals of a written file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct AviStats {
    pub frames: u64,
    pub audio_samples: u64,
    pub riff_segments: u32,
    pub bytes: u64,
}

/// A DV-AVI type 2 file being written.
pub struct AviWriter {
    f: File,
    system: System,
    audio_rate: Option<u32>,
    limit: u64,
    seg: Seg,
    idx1: Vec<(u32, u32, u32)>,
    super_v: Vec<(u64, u32, u32)>,
    super_a: Vec<(u64, u32, u32)>,
    first_riff_frames: u64,
    stats: AviStats,
    pos_avih_frames: u64,
    pos_strh_v_len: u64,
    pos_strh_a_len: u64,
    pos_indx_v: u64,
    pos_indx_a: u64,
    pos_dmlh: u64,
}

fn le16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn le32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

impl AviWriter {
    /// Create `path` (never replacing a file). `audio_rate`: 16-bit stereo
    /// PCM at this rate, or no audio stream.
    pub fn create(
        path: &Path,
        system: System,
        audio_rate: Option<u32>,
        limit: u64,
    ) -> io::Result<AviWriter> {
        let f = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(path)?;
        let mut w = AviWriter {
            f,
            system,
            audio_rate,
            limit: limit.max(1 << 20),
            seg: Seg {
                movi: 0,
                riff: 0,
                video: Vec::new(),
                audio: Vec::new(),
            },
            idx1: Vec::new(),
            super_v: Vec::new(),
            super_a: Vec::new(),
            first_riff_frames: 0,
            stats: AviStats::default(),
            pos_avih_frames: 0,
            pos_strh_v_len: 0,
            pos_strh_a_len: 0,
            pos_indx_v: 0,
            pos_indx_a: 0,
            pos_dmlh: 0,
        };
        w.write_headers()?;
        Ok(w)
    }

    fn write_headers(&mut self) -> io::Result<()> {
        let sys = self.system;
        let (num, den) = sys.rate();
        let fb = sys.frame_bytes() as u32;
        let streams = if self.audio_rate.is_some() { 2 } else { 1 };
        let mut h = Vec::new();
        h.extend_from_slice(b"RIFF");
        le32(&mut h, 0);
        h.extend_from_slice(b"AVI ");
        h.extend_from_slice(b"LIST");
        let hdrl_size_at = h.len();
        le32(&mut h, 0);
        h.extend_from_slice(b"hdrl");
        // avih
        h.extend_from_slice(b"avih");
        le32(&mut h, 56);
        le32(
            &mut h,
            (1_000_000u64 * u64::from(den) / u64::from(num)) as u32,
        );
        le32(&mut h, fb * 30 + 200_000);
        le32(&mut h, 0);
        le32(&mut h, 0x10 | 0x100);
        self.pos_avih_frames = h.len() as u64;
        le32(&mut h, 0);
        le32(&mut h, 0);
        le32(&mut h, streams);
        le32(&mut h, fb + 8192);
        le32(&mut h, 720);
        le32(&mut h, sys.height());
        h.extend_from_slice(&[0u8; 16]);
        // Video stream.
        let strl_v = h.len();
        h.extend_from_slice(b"LIST");
        le32(&mut h, 0);
        h.extend_from_slice(b"strl");
        h.extend_from_slice(b"strh");
        le32(&mut h, 56);
        h.extend_from_slice(b"vids");
        h.extend_from_slice(b"dvsd");
        le32(&mut h, 0);
        le32(&mut h, 0);
        le32(&mut h, 0);
        le32(&mut h, den);
        le32(&mut h, num);
        le32(&mut h, 0);
        self.pos_strh_v_len = h.len() as u64;
        le32(&mut h, 0);
        le32(&mut h, fb);
        le32(&mut h, u32::MAX);
        le32(&mut h, 0);
        for v in [0u16, 0, 720, sys.height() as u16] {
            le16(&mut h, v);
        }
        h.extend_from_slice(b"strf");
        le32(&mut h, 40);
        le32(&mut h, 40);
        le32(&mut h, 720);
        le32(&mut h, sys.height());
        le16(&mut h, 1);
        le16(&mut h, 24);
        h.extend_from_slice(b"dvsd");
        le32(&mut h, fb);
        h.extend_from_slice(&[0u8; 16]);
        self.pos_indx_v = h.len() as u64;
        Self::super_index(&mut h, b"00dc");
        let len = (h.len() - strl_v - 8) as u32;
        h[strl_v + 4..strl_v + 8].copy_from_slice(&len.to_le_bytes());
        if let Some(rate) = self.audio_rate {
            let strl_a = h.len();
            h.extend_from_slice(b"LIST");
            le32(&mut h, 0);
            h.extend_from_slice(b"strl");
            h.extend_from_slice(b"strh");
            le32(&mut h, 56);
            h.extend_from_slice(b"auds");
            le32(&mut h, 0);
            le32(&mut h, 0);
            le32(&mut h, 0);
            le32(&mut h, 0);
            le32(&mut h, 4);
            le32(&mut h, rate * 4);
            le32(&mut h, 0);
            self.pos_strh_a_len = h.len() as u64;
            le32(&mut h, 0);
            le32(&mut h, rate * 4 / 25 + 1024);
            le32(&mut h, u32::MAX);
            le32(&mut h, 4);
            h.extend_from_slice(&[0u8; 8]);
            h.extend_from_slice(b"strf");
            le32(&mut h, 18);
            le16(&mut h, 1);
            le16(&mut h, 2);
            le32(&mut h, rate);
            le32(&mut h, rate * 4);
            le16(&mut h, 4);
            le16(&mut h, 16);
            le16(&mut h, 0);
            self.pos_indx_a = h.len() as u64;
            Self::super_index(&mut h, b"01wb");
            let len = (h.len() - strl_a - 8) as u32;
            h[strl_a + 4..strl_a + 8].copy_from_slice(&len.to_le_bytes());
        }
        h.extend_from_slice(b"LIST");
        le32(&mut h, 4 + 8 + 248);
        h.extend_from_slice(b"odml");
        h.extend_from_slice(b"dmlh");
        le32(&mut h, 248);
        self.pos_dmlh = h.len() as u64;
        h.extend_from_slice(&[0u8; 248]);
        let hdrl_len = (h.len() - hdrl_size_at - 4) as u32;
        h[hdrl_size_at..hdrl_size_at + 4].copy_from_slice(&hdrl_len.to_le_bytes());
        h.extend_from_slice(b"LIST");
        le32(&mut h, 0);
        self.seg.movi = h.len() as u64;
        h.extend_from_slice(b"movi");
        self.f.write_all(&h)?;
        Ok(())
    }

    fn super_index(h: &mut Vec<u8>, id: &[u8; 4]) {
        h.extend_from_slice(b"indx");
        le32(h, (24 + 16 * SUPER_SLOTS) as u32);
        le16(h, 4);
        h.push(0);
        h.push(0);
        le32(h, 0);
        h.extend_from_slice(id);
        h.extend_from_slice(&[0u8; 12]);
        h.extend(std::iter::repeat_n(0u8, 16 * SUPER_SLOTS));
    }

    fn pos(&mut self) -> io::Result<u64> {
        self.f.stream_position()
    }

    fn chunk(&mut self, id: &[u8; 4], data: &[u8]) -> io::Result<(u32, u32)> {
        let at = self.pos()?;
        let mut hdr = [0u8; 8];
        hdr[..4].copy_from_slice(id);
        hdr[4..].copy_from_slice(&(data.len() as u32).to_le_bytes());
        self.f.write_all(&hdr)?;
        self.f.write_all(data)?;
        if data.len() % 2 == 1 {
            self.f.write_all(&[0])?;
        }
        // Standard index offsets point at the data, relative to 'movi'.
        Ok(((at + 8 - self.seg.movi) as u32, data.len() as u32))
    }

    /// Append one DV frame and its audio (interleaved 16-bit stereo).
    pub fn write_frame(&mut self, dv: &[u8], audio: &[i16]) -> io::Result<()> {
        let need = dv.len() as u64 + audio.len() as u64 * 2 + 64;
        if self.pos()? - self.seg.riff + need > self.limit {
            self.close_segment()?;
            self.open_segment()?;
        }
        let first = self.super_v.is_empty();
        let (off, size) = self.chunk(b"00dc", dv)?;
        self.seg.video.push((off, size));
        if first {
            self.idx1.push((fourcc(b"00dc"), off - 8, size));
            self.first_riff_frames += 1;
        }
        if self.audio_rate.is_some() {
            let bytes: Vec<u8> = audio.iter().flat_map(|s| s.to_le_bytes()).collect();
            let (off, size) = self.chunk(b"01wb", &bytes)?;
            self.seg.audio.push((off, size));
            if first {
                self.idx1.push((fourcc(b"01wb"), off - 8, size));
            }
            self.stats.audio_samples += audio.len() as u64 / 2;
        }
        self.stats.frames += 1;
        Ok(())
    }

    fn std_index(&mut self, id: &[u8; 4], entries: &[(u32, u32)]) -> io::Result<(u64, u32)> {
        let at = self.pos()?;
        let mut d = Vec::with_capacity(24 + entries.len() * 8);
        le16(&mut d, 2);
        d.push(0);
        d.push(1);
        le32(&mut d, entries.len() as u32);
        d.extend_from_slice(id);
        d.extend_from_slice(&self.seg.movi.to_le_bytes());
        le32(&mut d, 0);
        for &(o, s) in entries {
            le32(&mut d, o);
            le32(&mut d, s);
        }
        let tag = if id == b"00dc" { b"ix00" } else { b"ix01" };
        self.chunk(tag, &d)?;
        Ok((at, d.len() as u32 + 8))
    }

    fn close_segment(&mut self) -> io::Result<()> {
        let video = std::mem::take(&mut self.seg.video);
        let audio = std::mem::take(&mut self.seg.audio);
        if self.super_v.len() >= SUPER_SLOTS {
            return Err(io::Error::other("AVI file too large for the index"));
        }
        let (o, s) = self.std_index(b"00dc", &video)?;
        self.super_v.push((o, s, video.len() as u32));
        if self.audio_rate.is_some() {
            let samples: u32 = audio.iter().map(|a| a.1 / 4).sum();
            let (o, s) = self.std_index(b"01wb", &audio)?;
            self.super_a.push((o, s, samples));
        }
        let end = self.pos()?;
        // movi LIST size: from after its size field to the end.
        let movi_len = (end - (self.seg.movi - 4) - 4) as u32;
        self.patch(self.seg.movi - 4, movi_len)?;
        if self.super_v.len() == 1 {
            // Legacy index after the first movi list.
            let mut d = Vec::with_capacity(self.idx1.len() * 16);
            for &(id, off, size) in &self.idx1 {
                le32(&mut d, id);
                le32(&mut d, 0x10);
                le32(&mut d, off + 4);
                le32(&mut d, size);
            }
            self.f.seek(SeekFrom::End(0))?;
            self.chunk(b"idx1", &d)?;
        }
        let end = self.pos()?;
        self.patch(self.seg.riff + 4, (end - self.seg.riff - 8) as u32)?;
        self.f.seek(SeekFrom::Start(end))?;
        self.stats.riff_segments += 1;
        Ok(())
    }

    fn open_segment(&mut self) -> io::Result<()> {
        let at = self.pos()?;
        self.seg.riff = at;
        let mut h = Vec::new();
        h.extend_from_slice(b"RIFF");
        le32(&mut h, 0);
        h.extend_from_slice(b"AVIX");
        h.extend_from_slice(b"LIST");
        le32(&mut h, 0);
        h.extend_from_slice(b"movi");
        self.f.write_all(&h)?;
        self.seg.movi = at + 20;
        Ok(())
    }

    fn patch(&mut self, at: u64, v: u32) -> io::Result<()> {
        let back = self.pos()?;
        self.f.seek(SeekFrom::Start(at))?;
        self.f.write_all(&v.to_le_bytes())?;
        self.f.seek(SeekFrom::Start(back))?;
        Ok(())
    }

    fn patch_super(&mut self, at: u64, entries: &[(u64, u32, u32)]) -> io::Result<()> {
        // nEntriesInUse is 12 bytes after 'indx'.
        self.patch(at + 12, entries.len() as u32)?;
        let mut d = Vec::new();
        for &(o, s, dur) in entries {
            d.extend_from_slice(&o.to_le_bytes());
            le32(&mut d, s);
            le32(&mut d, dur);
        }
        let back = self.pos()?;
        self.f.seek(SeekFrom::Start(at + 32))?;
        self.f.write_all(&d)?;
        self.f.seek(SeekFrom::Start(back))?;
        Ok(())
    }

    /// Write the indexes and totals.
    pub fn finish(mut self) -> io::Result<AviStats> {
        self.close_segment()?;
        let frames = self.stats.frames as u32;
        self.patch(self.pos_avih_frames, self.first_riff_frames as u32)?;
        self.patch(self.pos_strh_v_len, frames)?;
        self.patch(self.pos_dmlh, frames)?;
        let sv = self.super_v.clone();
        self.patch_super(self.pos_indx_v, &sv)?;
        if self.audio_rate.is_some() {
            self.patch(self.pos_strh_a_len, self.stats.audio_samples as u32)?;
            let sa = self.super_a.clone();
            self.patch_super(self.pos_indx_a, &sa)?;
        }
        self.f.flush()?;
        self.f.sync_all()?;
        self.stats.bytes = self.f.metadata()?.len();
        Ok(self.stats)
    }
}

/// Walk a RIFF file's top-level chunks: (fourcc, form type, size).
pub fn riff_chunks(path: &Path) -> io::Result<Vec<(String, String, u64)>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut at = 0u64;
    let mut out = Vec::new();
    while at + 12 <= len {
        f.seek(SeekFrom::Start(at))?;
        let mut h = [0u8; 12];
        f.read_exact(&mut h)?;
        let size = u64::from(u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
        out.push((
            String::from_utf8_lossy(&h[..4]).into_owned(),
            String::from_utf8_lossy(&h[8..12]).into_owned(),
            size,
        ));
        at += 8 + size + (size & 1);
        if out.len() > 100_000 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_and_sizes_add_up() {
        let dir = std::env::temp_dir().join(format!("ds-avi-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("t.avi");
        let _ = std::fs::remove_file(&p);
        let mut w = AviWriter::create(&p, System::Pal, Some(48000), 2 << 20).unwrap();
        let frame = vec![7u8; 144_000];
        let audio = vec![1i16; 3840];
        for _ in 0..40 {
            w.write_frame(&frame, &audio).unwrap();
        }
        let st = w.finish().unwrap();
        assert_eq!(st.frames, 40);
        assert_eq!(st.audio_samples, 40 * 1920);
        assert!(st.riff_segments >= 3, "{st:?}");
        let c = riff_chunks(&p).unwrap();
        assert_eq!(c[0].1, "AVI ");
        assert!(c[1..].iter().all(|x| x.0 == "RIFF" && x.1 == "AVIX"));
        let total: u64 = c.iter().map(|x| x.2 + 8).sum();
        assert_eq!(total, st.bytes);
        // Never replaces a file.
        assert!(AviWriter::create(&p, System::Pal, None, RIFF_LIMIT).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
