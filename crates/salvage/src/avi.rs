// SPDX-License-Identifier: GPL-3.0-or-later
//! AVI: the `movi` data walked chunk by chunk (resynchronising after damage)
//! and a new file written with the intact chunks and a fresh `idx1` index.
//! Lost video frames become empty "drop" frames so the time line holds.
//!
//! Provenance: Microsoft's AVI RIFF File Reference (RIFF 'AVI ', `hdrl` with
//! `avih` / `strl` (`strh`, `strf`), `movi` with `##dc`, `##db`, `##wb`,
//! `##tx` chunks and `LIST rec `, `idx1` entries with `AVIIF_KEYFRAME`
//! 0x10 and offsets from the `movi` four-cc), and the OpenDML AVI File Format
//! Extensions 1.02 (`RIFF AVIX`, `indx` / `ix##`, `odml`). Keyframe tests use
//! start codes only: ISO/IEC 14496-2 `vop_coding_type`, ITU-T H.264 Annex B
//! NAL type 5, JPEG SOI. Original code.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use crate::source::{read_vec, Plan, ReadAt, Window};
use crate::{Details, Holes, MediaOutcome, UnitRange, Usable};

/// One AVI stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AviStream {
    /// `vids`, `auds`, `txts`, ...
    pub kind: String,
    /// Handler or compression four-cc.
    pub codec: String,
    /// Chunks found.
    pub chunks: u64,
    /// Chunks intact.
    pub intact: u64,
    /// Chunks written (video: from an intact keyframe on).
    pub kept: u64,
}

/// AVI findings.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AviInfo {
    /// Frame size.
    pub width: u32,
    /// Frame size.
    pub height: u32,
    /// Frames per second.
    pub fps: f64,
    /// OpenDML (`RIFF AVIX` parts) present.
    pub open_dml: bool,
    /// An `idx1` index was found intact.
    pub had_index: bool,
    /// Streams.
    pub streams: Vec<AviStream>,
    /// Times the chunk walk lost its place and found it again.
    pub resyncs: u64,
    /// Video frames estimated lost.
    pub frames_lost_estimate: u64,
    /// Video frames in the repaired copy (drop frames included).
    pub frames_written: u64,
}

fn le32(b: &[u8], p: usize) -> u32 {
    b.get(p..p + 4)
        .map_or(0, |x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]))
}

fn ck(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend_from_slice(&(body.len() as u32).to_le_bytes());
    v.extend_from_slice(body);
    if body.len() % 2 == 1 {
        v.push(0);
    }
    v
}

fn list(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut b = kind.to_vec();
    b.extend_from_slice(body);
    ck(b"LIST", &b)
}

/// Children of a chunk body: (id, body range in `b`).
fn kids(b: &[u8]) -> Vec<([u8; 4], usize, usize)> {
    let mut v = Vec::new();
    let mut p = 0;
    while p + 8 <= b.len() && v.len() < 4096 {
        let mut id = [0u8; 4];
        id.copy_from_slice(&b[p..p + 4]);
        let n = le32(b, p + 4) as usize;
        if p + 8 + n > b.len() {
            break;
        }
        v.push((id, p + 8, p + 8 + n));
        p += 8 + n + (n & 1);
    }
    v
}

/// A `movi` data chunk id: two digits and a type.
fn data_id(id: &[u8]) -> Option<(u16, [u8; 2])> {
    if id.len() < 4 || !id[0].is_ascii_digit() || !id[1].is_ascii_digit() {
        return None;
    }
    let t = [id[2], id[3]];
    if !matches!(&t, b"dc" | b"db" | b"wb" | b"tx" | b"pc") {
        return None;
    }
    Some((u16::from(id[0] - b'0') * 10 + u16::from(id[1] - b'0'), t))
}

/// A chunk of the new `movi`: source range (none: an empty drop frame), id,
/// size, keyframe.
type MoviEntry = (Option<(u64, u32)>, [u8; 4], u32, bool);

#[derive(Clone, Copy)]
struct Chunk {
    stream: u16,
    typ: [u8; 2],
    off: u64,
    size: u32,
    key: bool,
    intact: bool,
}

fn is_key(b: &[u8], kind: &[u8; 4]) -> bool {
    if kind != b"vids" {
        return true;
    }
    if b.len() >= 2 && b[0] == 0xFF && b[1] == 0xD8 {
        return true;
    }
    // MPEG-4 part 2: VOP start code, coding type in the top two bits.
    for i in 0..b.len().saturating_sub(4) {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            match b[i + 3] {
                0xB6 => return b[i + 4] >> 6 == 0,
                0xB0 | 0xB3 => return true,
                x if x & 0x1F == 5 && x & 0x80 == 0 => return true,
                x if x & 0x1F == 1 && x & 0x80 == 0 => return false,
                _ => {}
            }
        }
    }
    // No start codes (DV, raw, unknown): every frame stands alone.
    !b.windows(3).any(|w| w == [0, 0, 1])
}

/// Analyse and repair an AVI file.
pub(crate) fn repair(
    src: &dyn ReadAt,
    holes: &Holes,
    want_output: bool,
    cancel: Option<&AtomicBool>,
) -> io::Result<MediaOutcome> {
    let len = src.size();
    let mut o = MediaOutcome::new(Details::None);
    let mut info = AviInfo::default();
    let head = read_vec(src, 0, 12)?;
    let fail = |o: &mut MediaOutcome, info: AviInfo, why: &str| {
        o.summary = format!("AVI: {why}");
        o.details = Details::Avi(info);
    };
    if head.len() < 12 || holes.overlaps(0, 12) || &head[8..12] != b"AVI " {
        fail(&mut o, info, "the RIFF header is damaged");
        return Ok(o);
    }
    // hdrl: the first LIST.
    let h8 = read_vec(src, 12, 12)?;
    if h8.len() < 12 || &h8[..4] != b"LIST" || &h8[8..12] != b"hdrl" {
        fail(&mut o, info, "no header list (hdrl) at the start");
        return Ok(o);
    }
    let hsize = u64::from(le32(&h8, 4));
    if hsize > (16 << 20) || 20 + hsize > len || holes.overlaps(12, (20 + hsize) as usize) {
        fail(&mut o, info, "the header list (hdrl) is damaged");
        return Ok(o);
    }
    let hdrl = read_vec(src, 24, (hsize - 4) as usize)?;
    let mut kinds: Vec<[u8; 4]> = Vec::new();
    let mut avih: Vec<u8> = Vec::new();
    let mut strls: Vec<Vec<u8>> = Vec::new();
    // Offset of each stream's strh body in its strl list bytes.
    let mut strh_at: Vec<Option<usize>> = Vec::new();
    let mut extra: Vec<u8> = Vec::new();
    let mut frame_us = 0u32;
    for (id, a, b) in kids(&hdrl) {
        let body = &hdrl[a..b];
        match &id {
            b"avih" => {
                avih = body.to_vec();
                frame_us = le32(body, 0);
                info.width = le32(body, 32);
                info.height = le32(body, 36);
            }
            b"LIST" if body.get(..4) == Some(b"strl") => {
                let mut s = Vec::new();
                let mut kind = *b"????";
                let mut codec = String::new();
                let mut at = None;
                for (cid, ca, cb) in kids(&body[4..]) {
                    let cbody = &body[4 + ca..4 + cb];
                    if &cid == b"indx" {
                        info.open_dml = true;
                        continue;
                    }
                    if &cid == b"strh" && cbody.len() >= 8 {
                        kind.copy_from_slice(&cbody[..4]);
                        codec = String::from_utf8_lossy(&cbody[4..8]).trim().to_string();
                    }
                    if &cid == b"strf" && &kind == b"vids" && cbody.len() >= 20 {
                        codec = String::from_utf8_lossy(&cbody[16..20]).trim().to_string();
                    }
                    if &cid == b"strh" {
                        at = Some(12 + s.len() + 8);
                    }
                    s.extend(ck(&cid, cbody));
                }
                kinds.push(kind);
                info.streams.push(AviStream {
                    kind: String::from_utf8_lossy(&kind).into_owned(),
                    codec,
                    ..AviStream::default()
                });
                strls.push(list(b"strl", &s));
                strh_at.push(at);
            }
            b"LIST" if body.get(..4) == Some(b"odml") => info.open_dml = true,
            b"JUNK" => {}
            _ => extra.extend(ck(&id, body)),
        }
    }
    if frame_us > 0 {
        info.fps = (1e6 / f64::from(frame_us) * 1000.0).round() / 1000.0;
    }
    // Find every movi list (in RIFF AVI and RIFF AVIX parts).
    let mut w = Window::new(src, 4 << 20);
    let mut movis: Vec<(u64, u64)> = Vec::new();
    let mut idx1: Option<(u64, u64)> = None;
    let mut p = 20 + hsize + (hsize & 1);
    let mut riff_end = 8 + u64::from(le32(&head, 4));
    while p + 12 <= len && movis.len() < 1024 {
        if holes.overlaps(p as usize, (p + 12) as usize) {
            break;
        }
        let b = w.get(p, 12)?.to_vec();
        let size = u64::from(le32(&b, 4));
        match (&b[..4], &b[8..12]) {
            (b"LIST", b"movi") => {
                movis.push((p + 12, (p + 8 + size).min(len)));
            }
            (b"RIFF", b"AVIX") => {
                info.open_dml = true;
                riff_end = p + 8 + size;
                p += 12;
                continue;
            }
            (b"idx1", _) => idx1 = Some((p + 8, (p + 8 + size).min(len))),
            _ => {}
        }
        if !b[..4].iter().all(|c| (0x20..=0x7E).contains(c)) {
            break;
        }
        p = p.saturating_add(8 + size + (size & 1));
        if p > riff_end && p < len {
            riff_end = len;
        }
    }
    if movis.is_empty() {
        // Cut before the movi list header was written in full: look for it.
        fail(&mut o, info, "no movi list found");
        return Ok(o);
    }
    // A truncated movi list: walk to the end of the file.
    if let Some(l) = movis.last_mut() {
        if l.1 >= len {
            l.1 = len;
        }
    }
    info.had_index = idx1.is_some_and(|(a, b)| !holes.overlaps(a as usize, b as usize));
    // Walk the chunks.
    let ns = kinds.len() as u16;
    let mut chunks: Vec<Chunk> = Vec::new();
    for &(ms, me) in &movis {
        let mut p = ms;
        let mut steps = 0u64;
        while p + 8 <= me && chunks.len() < 20_000_000 {
            steps += 1;
            if steps.is_multiple_of(65536) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let hdr_ok = !holes.overlaps(p as usize, (p + 8) as usize);
            let b = w.get(p, 12)?.to_vec();
            let size = u64::from(le32(&b, 4));
            let parsed = if hdr_ok { data_id(&b[..4]) } else { None };
            if let Some((s, t)) = parsed.filter(|x| x.0 < ns) {
                let end = p + 8 + size;
                let intact = end <= me && !holes.overlaps((p + 8) as usize, end as usize);
                let kind = kinds[usize::from(s)];
                let key = if intact && kind == *b"vids" && size > 0 {
                    let d = read_vec(src, p + 8, size.min(256) as usize)?;
                    is_key(&d, &kind)
                } else {
                    kind != *b"vids"
                };
                chunks.push(Chunk {
                    stream: s,
                    typ: t,
                    off: p,
                    size: size.min(u64::from(u32::MAX)) as u32,
                    key,
                    intact,
                });
                if end > me {
                    break;
                }
                p = end + (size & 1);
                continue;
            }
            if hdr_ok && &b[..4] == b"LIST" && b.len() >= 12 && &b[8..12] == b"rec " {
                p += 12;
                continue;
            }
            if hdr_ok && (&b[..2] == b"ix" || &b[..4] == b"JUNK") && p + 8 + size <= me {
                p += 8 + size + (size & 1);
                continue;
            }
            // Lost: search the next plausible chunk header (word aligned).
            info.resyncs += 1;
            let mut q = p + 2;
            let mut found = None;
            while q + 8 <= me {
                let s = holes.skip(q as usize) as u64;
                if s != q {
                    q = s + (s & 1);
                    continue;
                }
                let c = w.get(q, 8)?;
                if c.len() == 8 {
                    if let Some((st, _)) = data_id(&c[..4]) {
                        let sz = u64::from(le32(c, 4));
                        if st < ns && q + 8 + sz <= me.max(q + 8) + (16 << 20) {
                            found = Some(q);
                            break;
                        }
                    }
                }
                q += 2;
            }
            // Estimate lost video frames from the bytes skipped.
            let skipped = found.unwrap_or(me) - p;
            let vbytes: u64 = chunks
                .iter()
                .filter(|c| kinds[usize::from(c.stream)] == *b"vids")
                .map(|c| u64::from(c.size))
                .sum();
            let all: u64 = chunks.iter().map(|c| u64::from(c.size) + 8).sum();
            let vn = chunks
                .iter()
                .filter(|c| kinds[usize::from(c.stream)] == *b"vids")
                .count() as u64;
            if vn > 0 && all > 0 && vbytes > 0 {
                let est = (skipped as f64 * vn as f64 / all as f64).round() as u64;
                info.frames_lost_estimate += est;
                if let Some(vs) = kinds.iter().position(|k| k == b"vids") {
                    for _ in 0..est.min(1_000_000) {
                        chunks.push(Chunk {
                            stream: vs as u16,
                            typ: *b"dc",
                            off: p,
                            size: 0,
                            key: false,
                            intact: false,
                        });
                    }
                }
            }
            match found {
                Some(q) => p = q,
                None => break,
            }
        }
    }
    // Keep: video from an intact keyframe until the next damaged frame.
    let mut chain = vec![false; kinds.len()];
    let mut keep = Vec::with_capacity(chunks.len());
    for c in &chunks {
        let si = usize::from(c.stream);
        let st = &mut info.streams[si];
        st.chunks += 1;
        if c.intact {
            st.intact += 1;
        }
        let k = if kinds[si] == *b"vids" {
            chain[si] = c.intact && (c.key || chain[si]);
            chain[si]
        } else {
            c.intact
        };
        if k {
            st.kept += 1;
        }
        keep.push(k);
    }
    let vs = kinds.iter().position(|k| k == b"vids");
    let vok: Vec<bool> = chunks
        .iter()
        .zip(&keep)
        .filter(|(c, _)| Some(usize::from(c.stream)) == vs)
        .map(|(_, &k)| k)
        .collect();
    let damaged_any = !holes.is_empty() || info.resyncs > 0 || keep.iter().any(|k| !k);
    if !vok.is_empty() {
        let before = vok.iter().take_while(|&&b| b).count() as u64;
        let u = Usable::new("video_frames", vok.len() as u64, before, &vok);
        if info.fps > 0.0 {
            o.seconds = Some((before as f64 / info.fps * 1000.0).round() / 1000.0);
        }
        o.usable = Some(u);
    } else if !keep.is_empty() {
        let before = keep.iter().take_while(|&&b| b).count() as u64;
        o.usable = Some(Usable::new("chunks", keep.len() as u64, before, &keep));
    }
    o.width = (info.width > 0).then_some(info.width);
    o.height = (info.height > 0).then_some(info.height);
    if want_output && damaged_any && keep.iter().any(|&k| k) {
        // movi: kept chunks; lost video frames become empty drop frames.
        let mut plan_movi: Vec<MoviEntry> = Vec::new();
        let mut total = 4u64;
        let limit = u64::from(u32::MAX) - (64 << 20);
        let mut cut = false;
        let mut vframes = 0u64;
        let mut seen_kept_video = false;
        for (c, &k) in chunks.iter().zip(&keep) {
            let id = [
                b'0' + (c.stream / 10) as u8,
                b'0' + (c.stream % 10) as u8,
                c.typ[0],
                c.typ[1],
            ];
            let is_v = Some(usize::from(c.stream)) == vs;
            let (src_part, size) = if k {
                (Some((c.off + 8, c.size)), c.size)
            } else if is_v && seen_kept_video {
                (None, 0)
            } else {
                continue;
            };
            if is_v && k {
                seen_kept_video = true;
            }
            let add = 8 + u64::from(size) + u64::from(size & 1) + 16;
            if total + add > limit {
                cut = true;
                break;
            }
            total += add;
            if is_v {
                vframes += 1;
            }
            plan_movi.push((src_part, id, size, k && c.key));
        }
        info.frames_written = vframes;
        let movi_len: u64 = 4 + plan_movi
            .iter()
            .map(|x| 8 + u64::from(x.2) + u64::from(x.2 & 1))
            .sum::<u64>();
        let mut idx = Vec::with_capacity(plan_movi.len() * 16);
        let mut rel = 4u64;
        for (_, id, size, key) in &plan_movi {
            idx.extend_from_slice(id);
            idx.extend_from_slice(&(if *key { 0x10u32 } else { 0 }).to_le_bytes());
            idx.extend_from_slice(&(rel as u32).to_le_bytes());
            idx.extend_from_slice(&size.to_le_bytes());
            rel += 8 + u64::from(*size) + u64::from(size & 1);
        }
        let mut avih2 = avih.clone();
        if avih2.len() >= 20 {
            avih2[16..20].copy_from_slice(&(vframes as u32).to_le_bytes());
            // AVIF_HASINDEX: the copy has an idx1.
            avih2[12] |= 0x10;
        }
        let mut hb = ck(b"avih", &avih2);
        for (i, s) in strls.iter().enumerate() {
            let mut s = s.clone();
            // The video stream's length (dwLength) is the frames written.
            if Some(i) == vs {
                if let Some(at) = strh_at.get(i).copied().flatten() {
                    if let Some(f) = s.get_mut(at + 32..at + 36) {
                        f.copy_from_slice(&(vframes as u32).to_le_bytes());
                    }
                }
            }
            hb.extend_from_slice(&s);
        }
        hb.extend(extra);
        let hdrl_list = list(b"hdrl", &hb);
        let riff_size = 4 + hdrl_list.len() as u64 + 8 + movi_len + 8 + idx.len() as u64;
        let mut head = b"RIFF".to_vec();
        head.extend_from_slice(&(riff_size as u32).to_le_bytes());
        head.extend_from_slice(b"AVI ");
        head.extend(hdrl_list);
        head.extend_from_slice(b"LIST");
        head.extend_from_slice(&(movi_len as u32).to_le_bytes());
        head.extend_from_slice(b"movi");
        let mut plan = Plan::default();
        plan.bytes(head);
        for (sp, id, size, _) in &plan_movi {
            let mut h = id.to_vec();
            h.extend_from_slice(&size.to_le_bytes());
            plan.bytes(h);
            if let Some((off, n)) = sp {
                plan.copy(*off, u64::from(*n));
            }
            if size & 1 == 1 {
                plan.bytes(vec![0]);
            }
        }
        let mut tail = b"idx1".to_vec();
        tail.extend_from_slice(&(idx.len() as u32).to_le_bytes());
        tail.extend(idx);
        plan.bytes(tail);
        if cut {
            o.notes.push(
                "the repaired copy stops at 4 GiB (AVI 1.0); later chunks are left out".into(),
            );
        }
        o.plan = Some((
            plan,
            format!(
                "{} chunk(s) kept with a new idx1 index; lost video frames as empty drop frames",
                plan_movi.iter().filter(|x| x.0.is_some()).count()
            ),
        ));
    }
    if info.open_dml {
        o.notes
            .push("OpenDML (large) AVI: the repaired copy is a plain AVI 1.0 file".into());
    }
    let lost: Vec<UnitRange> = o.usable.as_ref().map_or(Vec::new(), |u| u.lost.clone());
    o.summary = format!(
        "AVI {}x{} {:.2} fps: {}{}",
        info.width,
        info.height,
        info.fps,
        info.streams
            .iter()
            .map(|s| format!("{} {} {}/{}", s.kind, s.codec, s.kept, s.chunks))
            .collect::<Vec<_>>()
            .join(", "),
        if lost.is_empty() {
            String::new()
        } else {
            format!("; {} damaged run(s)", lost.len())
        }
    );
    o.details = Details::Avi(info);
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::Rng;
    use crate::Span;

    /// A small AVI: one video stream (MPEG-4 part 2 style start codes, a
    /// keyframe every 5 frames) and one audio stream.
    fn avi(frames: usize) -> Vec<u8> {
        let mut avih = vec![0u8; 56];
        avih[..4].copy_from_slice(&40_000u32.to_le_bytes());
        avih[16..20].copy_from_slice(&(frames as u32).to_le_bytes());
        avih[24..28].copy_from_slice(&2u32.to_le_bytes());
        avih[32..36].copy_from_slice(&320u32.to_le_bytes());
        avih[36..40].copy_from_slice(&240u32.to_le_bytes());
        let mut strh = b"vidsXVID".to_vec();
        strh.resize(56, 0);
        let mut strf = vec![0u8; 40];
        strf[16..20].copy_from_slice(b"XVID");
        let mut v = ck(b"strh", &strh);
        v.extend(ck(b"strf", &strf));
        let mut strh_a = b"auds\0\0\0\0".to_vec();
        strh_a.resize(56, 0);
        let mut a = ck(b"strh", &strh_a);
        a.extend(ck(
            b"strf",
            &[1, 0, 2, 0, 0x44, 0xAC, 0, 0, 0x10, 0xB1, 2, 0, 4, 0, 16, 0],
        ));
        let mut hb = ck(b"avih", &avih);
        hb.extend(list(b"strl", &v));
        hb.extend(list(b"strl", &a));
        let mut movi = Vec::new();
        for i in 0..frames {
            let mut f = vec![0, 0, 1, 0xB6, if i % 5 == 0 { 0x10 } else { 0x50 }];
            f.extend(std::iter::repeat_n((i % 200) as u8 + 7, 500));
            movi.extend(ck(b"00dc", &f));
            movi.extend(ck(b"01wb", &[3u8; 176]));
        }
        let mut body = b"AVI ".to_vec();
        body.extend(list(b"hdrl", &hb));
        body.extend(list(b"movi", &movi));
        ck(b"RIFF", &body)
    }

    fn run(d: &[u8], holes: &[Span]) -> MediaOutcome {
        let h = Holes::new(holes, d.len());
        repair(&d.to_vec(), &h, true, None).unwrap()
    }

    #[test]
    fn index_rebuilt_and_damage_skipped() {
        let f = avi(40);
        let o = run(&f, &[]);
        let Details::Avi(i) = &o.details else {
            panic!()
        };
        assert_eq!(i.streams[0].chunks, 40, "{}", o.summary);
        assert!(!i.had_index);
        // An intact file needs no copy.
        assert!(o.plan.is_none());
        // Damage frame 12 (and its audio): frames 12..14 lost (P frames
        // until the keyframe at 15), drop frames keep the count.
        let at = f.windows(4).position(|w| w == b"movi").unwrap() + 4;
        let per = 8 + 506 + 8 + 176; // 505 bytes padded to 506
        let a = at + 12 * per + 30;
        let mut d = f.clone();
        d[a..a + 400].fill(0);
        let o = run(&d, &[Span::new(a as u64, a as u64 + 400)]);
        let Details::Avi(i) = &o.details else {
            panic!()
        };
        assert_eq!(i.streams[0].kept, 37, "{}", o.summary);
        assert_eq!(i.frames_written, 40);
        let out = o.plan.unwrap().0.to_vec(&d).unwrap();
        assert_eq!(le32(&out, 4) as usize, out.len() - 8);
        let again = run(&out, &[]);
        let Details::Avi(j) = &again.details else {
            panic!()
        };
        assert_eq!(j.streams[0].chunks, 40);
        assert!(j.had_index);
    }

    #[test]
    fn fuzz_never_panics() {
        let seed = avi(6);
        let mut g = Rng(13);
        for n in (0..seed.len()).step_by(7) {
            let _ = run(&seed[..n], &[]);
        }
        for _ in 0..300 {
            let mut d = seed.clone();
            for _ in 0..4 {
                let i = (g.next() as usize) % d.len();
                d[i] ^= 1 << (g.next() % 8);
            }
            let a = (g.next() as usize) % d.len();
            let _ = run(&d, &[Span::new(a as u64, a as u64 + 64)]);
        }
    }
}
