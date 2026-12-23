// SPDX-License-Identifier: GPL-3.0-or-later
//! Length-prefixed H.264 / H.265 NAL units and access units, and the cheap
//! raw-AAC frame boundary tests used to find samples in an `mdat` without a
//! sample table.
//!
//! Provenance: NAL unit header syntax and `nal_unit_type` values from ITU-T
//! H.264 (05/2003 and later) 7.3.1 / Table 7-1 and the `nal_ref_idc`
//! constraints of 7.4.1; the access unit boundary rules of 7.4.1.2.3; the
//! first slice header field `first_mb_in_slice` (ue(v), so a first bit of 1
//! means 0) of 7.3.3. H.265 (04/2013 and later) 7.3.1.2 NAL header, Table 7-1
//! types, 7.4.2.4.4 access unit order and `first_slice_segment_in_pic_flag`
//! (7.3.6.1). The length prefix of ISO/IEC 14496-15 5.3.2 / 8.3.2. For AAC,
//! ISO/IEC 14496-3 4.4.2.1 `raw_data_block()`: syntactic elements start with
//! a 3-bit `id_syn_ele` and 4-bit `element_instance_tag`, and the block ends
//! with `ID_END` (0b111) and byte alignment. The use of those facts as frame
//! boundary tests, learnt from a reference file, is original. No decoder or
//! demuxer source was read; no video or audio is decoded.

use std::io;

use super::moov::Codec;
use crate::source::Window;

/// Largest NAL unit accepted (bytes).
pub(crate) const MAX_NAL: u64 = 64 << 20;
/// Most NAL units in one access unit.
const MAX_NALS: usize = 4096;

/// What a NAL header says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Nal {
    /// Starts a new access unit (when one is under way).
    pub au_start: bool,
    /// Coded slice.
    pub vcl: bool,
    /// IDR / IRAP picture.
    pub sync: bool,
}

/// Classify a NAL header (`h` holds the header bytes and the first payload
/// byte). `None`: not a valid header.
pub(crate) fn classify(codec: Codec, h: &[u8]) -> Option<Nal> {
    match codec {
        Codec::Avc { .. } => {
            let b = *h.first()?;
            if b & 0x80 != 0 {
                return None;
            }
            let nri = (b >> 5) & 3;
            let t = b & 0x1F;
            match t {
                5 if nri == 0 => return None,
                6 | 9 | 10 | 11 | 12 if nri != 0 => return None,
                1..=15 | 19..=21 => {}
                _ => return None,
            }
            let first_mb0 = h.get(1).is_some_and(|p| p & 0x80 != 0);
            let vcl = (1..=5).contains(&t);
            Some(Nal {
                au_start: matches!(t, 6..=9 | 14..=18) || (vcl && first_mb0),
                vcl,
                sync: t == 5,
            })
        }
        Codec::Hevc { .. } => {
            let (b0, b1) = (*h.first()?, *h.get(1)?);
            if b0 & 0x80 != 0 || b1 & 7 == 0 {
                return None;
            }
            let t = (b0 >> 1) & 0x3F;
            let layer = ((b0 & 1) << 5) | (b1 >> 3);
            if layer != 0 && t < 48 {
                return None;
            }
            if !matches!(t, 0..=9 | 16..=21 | 32..=40 | 48..=63) {
                return None;
            }
            let vcl = t <= 31;
            let first = h.get(2).is_some_and(|p| p & 0x80 != 0);
            Some(Nal {
                au_start: matches!(t, 32..=35 | 39 | 48..=55) || (vcl && first),
                vcl,
                sync: (16..=21).contains(&t),
            })
        }
        _ => None,
    }
}

/// The NAL length size of a video codec.
pub(crate) fn len_size(codec: Codec) -> Option<usize> {
    match codec {
        Codec::Avc { len } | Codec::Hevc { len } if matches!(len, 1 | 2 | 4) => {
            Some(usize::from(len))
        }
        _ => None,
    }
}

/// The NAL unit type in the first header byte.
fn nal_type(codec: Codec, b0: u8) -> u32 {
    match codec {
        Codec::Hevc { .. } => u32::from((b0 >> 1) & 0x3F),
        _ => u32::from(b0 & 0x1F),
    }
}

/// What the reference's access units are made of: the NAL unit types that
/// occur, and whether a picture ever has more than one coded slice. Bytes
/// of another track that happen to look like a NAL unit seldom match both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NalProfile {
    pub types: u64,
    pub multi_slice: bool,
}

impl NalProfile {
    /// Accept everything (no reference samples to learn from).
    pub const ANY: Self = Self {
        types: u64::MAX,
        multi_slice: true,
    };

    /// Learn from (offset, size) of reference samples.
    pub fn learn(w: &mut Window<'_>, codec: Codec, samples: &[(u64, u64)]) -> io::Result<Self> {
        let Some(ls) = len_size(codec) else {
            return Ok(Self::ANY);
        };
        let mut prof = Self {
            types: 0,
            multi_slice: false,
        };
        for &(off, size) in samples {
            let end = off + size;
            let (mut p, mut slices, mut n) = (off, 0u32, 0usize);
            while p < end && n < MAX_NALS * 4 {
                let b = w.get(p, ls + 3)?;
                if b.len() < ls + 1 {
                    break;
                }
                let l = read_len(b, ls);
                let Some(nal) = classify(codec, &b[ls..]) else {
                    break;
                };
                if l == 0 || p + ls as u64 + l > end {
                    break;
                }
                prof.types |= 1u64 << nal_type(codec, b[ls]);
                slices += u32::from(nal.vcl);
                p += ls as u64 + l;
                n += 1;
            }
            prof.multi_slice |= slices > 1;
        }
        Ok(if prof.types == 0 { Self::ANY } else { prof })
    }

    fn allows(&self, codec: Codec, b0: u8) -> bool {
        self.types & (1u64 << nal_type(codec, b0)) != 0
    }
}

fn read_len(b: &[u8], ls: usize) -> u64 {
    b[..ls].iter().fold(0u64, |a, &x| (a << 8) | u64::from(x))
}

/// Whether `[off, off + size)` is a chain of valid length-prefixed NAL units
/// that exactly fills it, with at least one coded slice. Returns the sync
/// flag found in the stream when it is.
pub(crate) fn sample_ok(
    w: &mut Window<'_>,
    codec: Codec,
    off: u64,
    size: u64,
) -> io::Result<Option<bool>> {
    let Some(ls) = len_size(codec) else {
        return Ok(Some(true));
    };
    let end = off + size;
    let mut p = off;
    let (mut vcl, mut sync) = (false, false);
    let mut n = 0;
    while p < end {
        let b = w.get(p, ls + 3)?;
        if b.len() < ls + 1 {
            return Ok(None);
        }
        let l = read_len(b, ls);
        if l == 0 || p + ls as u64 + l > end {
            return Ok(None);
        }
        let Some(nal) = classify(codec, &b[ls..]) else {
            return Ok(None);
        };
        vcl |= nal.vcl;
        sync |= nal.sync;
        p += ls as u64 + l;
        n += 1;
        if n > MAX_NALS * 4 {
            return Ok(None);
        }
    }
    Ok(vcl.then_some(sync))
}

/// An access unit found in the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Au {
    pub end: u64,
    pub sync: bool,
    pub nals: usize,
    /// The unit after it was cut by `end` (the file ended inside a NAL).
    pub cut: bool,
    /// Offset of the first coded slice's NAL header.
    pub first_vcl: Option<u64>,
}

/// Parse the access unit starting at `pos` (which must start one), not
/// reading past `end`.
pub(crate) fn parse_au(
    w: &mut Window<'_>,
    codec: Codec,
    prof: &NalProfile,
    pos: u64,
    end: u64,
) -> io::Result<Option<Au>> {
    let Some(ls) = len_size(codec) else {
        return Ok(None);
    };
    let mut p = pos;
    let (mut vcl, mut sync, mut n, mut cut) = (false, false, 0usize, false);
    let mut first_vcl = None;
    while p < end && n < MAX_NALS {
        let b = w.get(p, ls + 3)?;
        if b.len() < ls + 3 {
            cut = n > 0 || b.len() >= ls;
            break;
        }
        let l = read_len(b, ls);
        let Some(nal) = classify(codec, &b[ls..]) else {
            break;
        };
        if l == 0 || l > MAX_NAL {
            break;
        }
        if p + ls as u64 + l > end {
            cut = true;
            break;
        }
        if n == 0 && !(nal.au_start && prof.allows(codec, b[ls])) {
            return Ok(None);
        }
        if n > 0
            && ((vcl && nal.au_start)
                || !prof.allows(codec, b[ls])
                || (vcl && nal.vcl && !prof.multi_slice))
        {
            break;
        }
        if nal.vcl && first_vcl.is_none() {
            first_vcl = Some(p + ls as u64);
        }
        vcl |= nal.vcl;
        sync |= nal.sync;
        n += 1;
        p += ls as u64 + l;
    }
    if !vcl {
        return Ok(None);
    }
    Ok(Some(Au {
        end: p,
        sync,
        nals: n,
        cut,
        first_vcl,
    }))
}

/// What the reference file says about its audio frames.
#[derive(Debug, Clone)]
pub(crate) struct AacModel {
    /// First bytes seen at frame starts.
    pub first: [bool; 256],
    /// First bytes seen at under 2 % of the frame starts (a fill element
    /// first, say): a split that needs one costs more.
    pub rare: [bool; 256],
    /// Frames end with ID_END and zero padding (checked on the reference).
    pub end_check: bool,
    pub min: u32,
    pub max: u32,
    pub mean: f64,
    /// Frames per chunk when the reference keeps it constant.
    pub per_chunk: Option<u32>,
    /// The reference's frames are not [`Ics::Bad`].
    pub ics_check: bool,
    /// `window_shape` and `max_sfb` of long-window frames seen in the
    /// reference ([`Ics::Long`]); encoders keep `max_sfb` to their
    /// bandwidth, so this tells frame starts from chance matches.
    pub long: [bool; 128],
    pub long_check: bool,
}

impl AacModel {
    /// Whether a frame can start with these bytes.
    pub fn start_ok(&self, b: &[u8]) -> bool {
        let Some(&f) = b.first() else {
            return false;
        };
        self.first[usize::from(f)]
            && (!self.ics_check
                || match aac_ics(b) {
                    Ics::Bad => false,
                    Ics::Long(s) => !self.long_check || self.long[usize::from(s)],
                    Ics::Pass => true,
                })
    }
}

/// What the first element of a raw data block shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ics {
    /// Impossible header fields.
    Bad,
    /// Plausible, or not checkable (other elements, short input).
    Pass,
    /// A long window (`ONLY_LONG_SEQUENCE`): `window_shape << 6 | max_sfb`.
    Long(u8),
}

/// [`aac_ics`] is not [`Ics::Bad`].
#[cfg(test)]
pub(crate) fn aac_ics_ok(b: &[u8]) -> bool {
    aac_ics(b) != Ics::Bad
}

/// Whether a raw data block starts with a plausible first element (ISO/IEC
/// 14496-3 4.4.2.1 / 4.4.2.6): for a single channel, LFE or channel pair
/// element, `ics_info` must have its reserved bit clear, `max_sfb` within
/// the band count and no prediction data (AAC-LC), and a common window's
/// `ms_mask_present` must not be the reserved value 3. Other elements pass.
pub(crate) fn aac_ics(b: &[u8]) -> Ics {
    let mut bits = 0u64;
    for (i, &x) in b.iter().take(6).enumerate() {
        bits |= u64::from(x) << (56 - 8 * i);
    }
    let avail = 8 * b.len().min(6) as u32;
    let mut p = 0u32;
    let mut take = |n: u32| -> Option<u32> {
        if p + n > avail {
            return None;
        }
        let v = ((bits << p) >> (64 - n)) as u32;
        p += n;
        Some(v)
    };
    let mut check = || -> Option<Ics> {
        let id = take(3)?;
        let _tag = take(4)?;
        let common = match id {
            0 | 3 => false,
            1 => take(1)? == 1,
            _ => return Some(Ics::Pass),
        };
        if !common {
            let _global_gain = take(8)?;
        }
        if take(1)? != 0 {
            return Some(Ics::Bad);
        }
        let ws = take(2)?;
        let shape = take(1)?;
        let mut long = None;
        if ws == 2 {
            if take(4)? > 15 {
                return Some(Ics::Bad);
            }
            let _grouping = take(7)?;
        } else {
            let sfb = take(6)?;
            if sfb > 51 || take(1)? != 0 {
                return Some(Ics::Bad);
            }
            if ws == 0 {
                long = Some(((shape << 6) | sfb) as u8);
            }
        }
        if common && take(2)? == 3 {
            return Some(Ics::Bad);
        }
        Some(long.map_or(Ics::Pass, Ics::Long))
    };
    check().unwrap_or(Ics::Pass)
}

/// Whether the two bytes before a boundary end an AAC raw data block:
/// `ID_END` (0b111) followed by fewer than 8 zero bits.
pub(crate) fn aac_end_ok(prev: u8, last: u8) -> bool {
    let w = (u16::from(prev) << 8) | u16::from(last);
    if w == 0 {
        return false;
    }
    let tz = w.trailing_zeros();
    tz <= 7 && (w >> tz) & 7 == 7
}

/// Split an audio chunk into AAC frames. `final_chunk`: the chunk was cut
/// (end of file or damage) and may end inside a frame. Returns the frame
/// boundaries (start of each frame plus the end of the last).
pub(crate) fn split_aac(c: &[u8], m: &AacModel, final_chunk: bool) -> Option<Vec<usize>> {
    let n = c.len();
    if n < 2 {
        return None;
    }
    let lo = ((f64::from(m.min) * 0.5) as usize).max(2);
    let hi = ((f64::from(m.max) * 1.5) as usize + 16).min(1 << 16);
    let start_ok = |i: usize| -> bool {
        i == 0
            || (m.start_ok(&c[i..]) && i >= 2 && (!m.end_check || aac_end_ok(c[i - 2], c[i - 1])))
    };
    let end_ok = |i: usize| i >= 2 && (!m.end_check || aac_end_ok(c[i - 2], c[i - 1]));
    if !m.start_ok(c) {
        return None;
    }
    // Candidate boundaries: frame starts, and the chunk end.
    let mut cand: Vec<usize> = (0..n).filter(|&i| start_ok(i)).collect();
    if cand.len() > 20_000 {
        return None;
    }
    cand.push(n);
    let mean = m.mean.max(1.0);
    let expect = match m.per_chunk {
        Some(k) if !final_chunk => k as usize,
        _ => ((n as f64 / mean).round() as usize).max(1),
    };
    let kmax = (expect * 3 + 4).min(4096);
    let nc = cand.len();
    // cost[j * (kmax+1) + k]: frames 0..k ending at cand[j].
    let width = kmax + 1;
    if nc.saturating_mul(width) > 8_000_000 {
        return None;
    }
    let inf = f64::INFINITY;
    let mut cost = vec![inf; nc * width];
    let mut from = vec![u32::MAX; nc * width];
    cost[0] = 0.0;
    for j in 1..nc {
        let e = cand[j];
        if !end_ok(e) {
            continue;
        }
        // Starts i with e - hi <= cand[i] <= e - lo.
        let lo_i = cand.partition_point(|&x| x + hi < e);
        for i in lo_i..j {
            let len = e - cand[i];
            if len < lo {
                break;
            }
            let d = (len as f64 - mean) / mean;
            let rare = if m.rare[usize::from(c[cand[i]])] {
                0.5
            } else {
                0.0
            };
            for k in 0..kmax {
                let c0 = cost[i * width + k];
                if c0.is_finite() {
                    let v = c0 + d * d + rare;
                    if v < cost[j * width + k + 1] {
                        cost[j * width + k + 1] = v;
                        from[j * width + k + 1] = i as u32;
                    }
                }
            }
        }
    }
    // Best end: the chunk end with the frame count closest to the
    // expectation; for a cut chunk, the furthest boundary reached. Ties: the
    // lowest mean squared size deviation.
    let mut best: Option<(usize, usize, usize, f64)> = None;
    let ends: Vec<usize> = if final_chunk {
        (1..nc).collect()
    } else {
        vec![nc - 1]
    };
    for j in ends {
        for k in 1..=kmax {
            let c0 = cost[j * width + k];
            if !c0.is_finite() {
                continue;
            }
            let rank = if final_chunk {
                n - cand[j]
            } else {
                k.abs_diff(expect)
            };
            let mean_cost = c0 / k as f64;
            let better = match best {
                None => true,
                Some((_, _, r, mc)) => rank < r || (rank == r && mean_cost < mc),
            };
            if better {
                best = Some((j, k, rank, mean_cost));
            }
        }
    }
    let (mut j, mut k, _, _) = best?;
    let mut v = vec![cand[j]];
    while k > 0 {
        let i = from[j * width + k] as usize;
        if i == u32::MAX as usize {
            return None;
        }
        v.push(cand[i]);
        j = i;
        k -= 1;
    }
    v.reverse();
    (v[0] == 0).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AVC: Codec = Codec::Avc { len: 4 };
    const HEVC: Codec = Codec::Hevc { len: 4 };

    #[test]
    fn avc_headers() {
        assert_eq!(
            classify(AVC, &[0x65, 0x88]),
            Some(Nal {
                au_start: true,
                vcl: true,
                sync: true
            })
        );
        assert!(!classify(AVC, &[0x41, 0x1A]).unwrap().au_start);
        assert!(classify(AVC, &[0x05, 0x88]).is_none()); // IDR with nri 0
        assert!(classify(AVC, &[0x66, 0x00]).is_none()); // SEI with nri 3
        assert!(classify(AVC, &[0x06, 0x05]).unwrap().au_start);
        assert!(classify(AVC, &[0x80, 0x00]).is_none());
        assert!(classify(AVC, &[0x00, 0x00]).is_none());
    }

    #[test]
    fn hevc_headers() {
        // IDR_W_RADL (19), tid 1, first slice.
        let n = classify(HEVC, &[19 << 1, 1, 0x80]).unwrap();
        assert!(n.sync && n.vcl && n.au_start);
        // TRAIL_R (1), not first slice.
        let n = classify(HEVC, &[1 << 1, 1, 0x00]).unwrap();
        assert!(!n.sync && n.vcl && !n.au_start);
        assert!(classify(HEVC, &[1 << 1, 0, 0]).is_none()); // tid 0
        assert!(classify(HEVC, &[12 << 1, 1, 0]).is_none()); // reserved
        assert!(classify(HEVC, &[40 << 1, 1, 0]).is_some()); // suffix SEI
    }

    fn nal(t: &[u8], len: usize) -> Vec<u8> {
        let mut v = (len as u32).to_be_bytes().to_vec();
        v.extend_from_slice(t);
        v.resize(4 + len, 0x55);
        v
    }

    #[test]
    fn access_units_split_on_new_pictures() {
        let mut s = nal(&[0x06, 0x05], 20); // SEI
        s.extend(nal(&[0x65, 0x88], 300)); // IDR, first mb 0
        s.extend(nal(&[0x65, 0x08], 200)); // IDR, second slice
        let au1 = s.len() as u64;
        s.extend(nal(&[0x41, 0x9A], 100)); // P, first mb 0
        let au2 = s.len() as u64;
        s.extend([0x21, 0x10, 0x56, 0x07]); // AAC-like bytes
        let mut w = Window::new(&s, 1 << 16);
        let end = s.len() as u64;
        let a = parse_au(&mut w, AVC, &NalProfile::ANY, 0, end)
            .unwrap()
            .unwrap();
        assert_eq!((a.end, a.sync, a.nals), (au1, true, 3));
        let b = parse_au(&mut w, AVC, &NalProfile::ANY, au1, end)
            .unwrap()
            .unwrap();
        assert_eq!((b.end, b.sync, b.nals), (au2, false, 1));
        assert!(parse_au(&mut w, AVC, &NalProfile::ANY, au2, end)
            .unwrap()
            .is_none());
        // A slice that is not the first of its picture does not start one.
        assert!(parse_au(&mut w, AVC, &NalProfile::ANY, au1 - 204, end)
            .unwrap()
            .is_none());
        assert_eq!(sample_ok(&mut w, AVC, 0, au1).unwrap(), Some(true));
        assert_eq!(sample_ok(&mut w, AVC, au1, au2 - au1).unwrap(), Some(false));
        assert_eq!(sample_ok(&mut w, AVC, 0, au1 - 1).unwrap(), None);
        // Cut by the end of the file.
        let c = parse_au(&mut w, AVC, &NalProfile::ANY, au1, au2 - 10).unwrap();
        assert!(c.is_none());
    }

    #[test]
    fn aac_end_pattern() {
        assert!(aac_end_ok(0, 0b0000_0111));
        assert!(aac_end_ok(0, 0b1110_0000));
        assert!(aac_end_ok(0b0000_0011, 0b1000_0000));
        assert!(!aac_end_ok(0, 0b0000_0110));
        assert!(!aac_end_ok(0b0000_0111, 0));
        assert!(!aac_end_ok(0, 0));
    }

    fn pack(fields: &[(u32, u32)]) -> Vec<u8> {
        let mut v = Vec::new();
        let (mut acc, mut n) = (0u64, 0u32);
        for &(bits, val) in fields {
            acc = (acc << bits) | u64::from(val);
            n += bits;
            while n >= 8 {
                v.push((acc >> (n - 8)) as u8);
                n -= 8;
            }
        }
        if n > 0 {
            v.push((acc << (8 - n)) as u8);
        }
        v.resize(6, 0);
        v
    }

    #[test]
    fn ics_header_checks() {
        // SCE, tag 0, gain 100, long window, max_sfb 49, no prediction.
        let sce = |res, sfb, pred| {
            pack(&[
                (3, 0),
                (4, 0),
                (8, 100),
                (1, res),
                (2, 0),
                (1, 0),
                (6, sfb),
                (1, pred),
            ])
        };
        assert!(aac_ics_ok(&sce(0, 49, 0)));
        assert!(!aac_ics_ok(&sce(1, 49, 0)));
        assert!(!aac_ics_ok(&sce(0, 60, 0)));
        assert!(!aac_ics_ok(&sce(0, 49, 1)));
        // CPE with a common window: ms_mask_present 3 is reserved.
        let cpe = |ms| {
            pack(&[
                (3, 1),
                (4, 0),
                (1, 1),
                (1, 0),
                (2, 0),
                (1, 1),
                (6, 40),
                (1, 0),
                (2, ms),
            ])
        };
        assert!(aac_ics_ok(&cpe(1)));
        assert!(!aac_ics_ok(&cpe(3)));
        // Eight short windows: max_sfb has 4 bits.
        assert!(aac_ics_ok(&pack(&[
            (3, 0),
            (4, 0),
            (8, 90),
            (1, 0),
            (2, 2),
            (1, 0),
            (4, 14),
            (7, 0)
        ])));
        assert_eq!(aac_ics(&sce(0, 49, 0)), Ics::Long(49));
        // Other elements and short input pass.
        assert!(aac_ics_ok(&[0xC0]));
        assert!(aac_ics_ok(&[]));
    }

    fn model() -> AacModel {
        let mut first = [false; 256];
        first[0x21] = true;
        AacModel {
            first,
            rare: [false; 256],
            end_check: true,
            min: 150,
            max: 400,
            mean: 250.0,
            per_chunk: None,
            ics_check: false,
            long: [false; 128],
            long_check: false,
        }
    }

    fn frame(len: usize, fill: u8) -> Vec<u8> {
        let mut f = vec![fill; len];
        f[0] = 0x21;
        f[len - 1] = 0x38; // ...111 000
        f
    }

    #[test]
    fn aac_chunks_split_into_frames() {
        let c = [frame(240, 0x44), frame(260, 0x12), frame(250, 0x44)].concat();
        assert_eq!(split_aac(&c, &model(), false).unwrap(), [0, 240, 500, 750]);
        // A cut chunk keeps the complete frames.
        let cut = &c[..600];
        assert_eq!(split_aac(cut, &model(), true).unwrap(), [0, 240, 500]);
        // Not an AAC start.
        assert!(split_aac(&c[1..], &model(), false).is_none());
    }
}
