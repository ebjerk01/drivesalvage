// SPDX-License-Identifier: GPL-3.0-or-later
//! H.264 picture order counts, to give rebuilt video with B-frames its
//! composition offsets.
//!
//! Provenance: ITU-T H.264 7.3.2.1.1 (sequence parameter set syntax up to
//! `frame_mbs_only_flag`, including the scaling list syntax of 7.3.2.1.1.1 that
//! has to be skipped), 7.3.2.2 (picture parameter set: the two ids), 7.3.3
//! (slice header up to `pic_order_cnt_lsb`), 7.4.1.1 (emulation prevention
//! bytes), 9.1 (Exp-Golomb codes) and 8.2.1.1 (decoding process for picture
//! order count type 0). Only these header fields are read; nothing is decoded.
//! Original code.

use std::collections::HashMap;

/// The bits of an RBSP.
struct Bits {
    b: Vec<u8>,
    p: usize,
}

impl Bits {
    /// From NAL payload bytes (after the header), emulation prevention
    /// bytes removed.
    fn new(payload: &[u8]) -> Self {
        let mut b = Vec::with_capacity(payload.len());
        let mut zeros = 0;
        for &x in payload {
            if zeros >= 2 && x == 3 {
                zeros = 0;
                continue;
            }
            zeros = if x == 0 { zeros + 1 } else { 0 };
            b.push(x);
        }
        Bits { b, p: 0 }
    }
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.b.get(self.p / 8)?;
        let v = (byte >> (7 - self.p % 8)) & 1;
        self.p += 1;
        Some(u32::from(v))
    }
    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n.min(32) {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut z = 0;
        while self.bit()? == 0 {
            z += 1;
            if z > 31 {
                return None;
            }
        }
        Some(((1u64 << z) - 1 + u64::from(self.u(z)?)).min(u64::from(u32::MAX)) as u32)
    }
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        Some(if k % 2 == 1 {
            k.div_ceil(2) as i32
        } else {
            -((k / 2) as i32)
        })
    }
}

/// What a slice header needs from its sequence parameter set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sps {
    log2_max_frame_num: u32,
    poc_type: u32,
    log2_max_poc_lsb: u32,
    frame_mbs_only: bool,
    separate_colour_plane: bool,
}

impl Sps {
    /// `log2_max_pic_order_cnt_lsb`.
    pub fn log2_max_poc_lsb(&self) -> u32 {
        self.log2_max_poc_lsb
    }
}

fn skip_scaling_list(r: &mut Bits, size: u32) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let d = r.se()?;
            next = (last + d + 256).rem_euclid(256);
        }
        last = if next == 0 { last } else { next };
    }
    Some(())
}

/// Parse an SPS NAL unit (header byte included). Returns its id.
fn parse_sps(nal: &[u8]) -> Option<(u32, Sps)> {
    let mut r = Bits::new(nal.get(1..)?);
    let profile = r.u(8)?;
    r.u(16)?;
    let id = r.ue()?;
    let mut separate = false;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = r.ue()?;
        if chroma == 3 {
            separate = r.bit()? == 1;
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.bit()? == 1 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let log2_max_frame_num = r.ue()? + 4;
    let poc_type = r.ue()?;
    let mut log2_max_poc_lsb = 0;
    if poc_type == 0 {
        log2_max_poc_lsb = r.ue()? + 4;
    } else if poc_type == 1 {
        r.bit()?;
        r.se()?;
        r.se()?;
        let n = r.ue()?;
        for _ in 0..n.min(255) {
            r.se()?;
        }
    }
    r.ue()?;
    r.bit()?;
    r.ue()?;
    r.ue()?;
    let frame_mbs_only = r.bit()? == 1;
    if log2_max_frame_num > 16 || log2_max_poc_lsb > 16 {
        return None;
    }
    Some((
        id,
        Sps {
            log2_max_frame_num,
            poc_type,
            log2_max_poc_lsb,
            frame_mbs_only,
            separate_colour_plane: separate,
        },
    ))
}

/// Parse a PPS NAL unit: its id and its SPS id.
fn parse_pps(nal: &[u8]) -> Option<(u32, u32)> {
    let mut r = Bits::new(nal.get(1..)?);
    Some((r.ue()?, r.ue()?))
}

/// Parameter sets seen so far.
#[derive(Debug, Default)]
pub(crate) struct Params {
    sps: HashMap<u32, Sps>,
    pps: HashMap<u32, u32>,
}

impl Params {
    /// Learn from an SPS or PPS NAL unit (other units are ignored).
    pub fn add(&mut self, nal: &[u8]) {
        match nal.first().map(|h| h & 0x1F) {
            Some(7) => {
                if let Some((id, s)) = parse_sps(nal) {
                    self.sps.insert(id, s);
                }
            }
            Some(8) => {
                if let Some((id, s)) = parse_pps(nal) {
                    self.pps.insert(id, s);
                }
            }
            _ => {}
        }
    }

    /// `pic_order_cnt_lsb` of a slice (header byte and the first bytes of
    /// the slice), with the SPS it uses. `None` when the parameter sets are
    /// unknown or the SPS uses another POC type.
    pub fn poc_lsb(&self, nal: &[u8]) -> Option<(u32, Sps)> {
        let h = *nal.first()?;
        let idr = h & 0x1F == 5;
        let mut r = Bits::new(nal.get(1..)?);
        r.ue()?; // first_mb_in_slice
        r.ue()?; // slice_type
        let pps = r.ue()?;
        let sps = *self.sps.get(self.pps.get(&pps)?)?;
        if sps.poc_type != 0 {
            return None;
        }
        if sps.separate_colour_plane {
            r.u(2)?;
        }
        r.u(sps.log2_max_frame_num)?;
        if !sps.frame_mbs_only && r.bit()? == 1 {
            r.bit()?;
        }
        if idr {
            r.ue()?;
        }
        Some((r.u(sps.log2_max_poc_lsb)?, sps))
    }
}

/// One picture in decode order: `pic_order_cnt_lsb`, the SPS, whether it is
/// an IDR picture and whether it is a reference picture (`nal_ref_idc` > 0).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pic {
    pub lsb: u32,
    pub log2_max_lsb: u32,
    pub idr: bool,
    pub reference: bool,
}

/// Composition offsets in frames for pictures in decode order (8.2.1.1),
/// and the delay that makes them all non-negative. `None` for a picture
/// breaks the period (its offset is the delay).
pub(crate) fn offsets(pics: &[Option<Pic>]) -> (Vec<i64>, i64) {
    let n = pics.len();
    let mut poc = vec![0i64; n];
    let (mut prev_msb, mut prev_lsb) = (0i64, 0i64);
    // Periods: from an IDR (or unknown picture) to the next.
    let mut period = vec![0usize; n];
    let mut cur = 0usize;
    for (i, p) in pics.iter().enumerate() {
        match p {
            Some(p) => {
                if p.idr {
                    prev_msb = 0;
                    prev_lsb = 0;
                    cur = i;
                }
                let max = 1i64 << p.log2_max_lsb;
                let lsb = i64::from(p.lsb);
                let msb = if lsb < prev_lsb && prev_lsb - lsb >= max / 2 {
                    prev_msb + max
                } else if lsb > prev_lsb && lsb - prev_lsb > max / 2 {
                    prev_msb - max
                } else {
                    prev_msb
                };
                poc[i] = msb + lsb;
                if p.reference {
                    prev_msb = msb;
                    prev_lsb = lsb;
                }
            }
            None => {
                cur = i;
                prev_msb = 0;
                prev_lsb = 0;
            }
        }
        period[i] = cur;
    }
    // Presentation index: period start plus the rank by POC in the period.
    let mut pres = vec![0i64; n];
    let mut i = 0;
    while i < n {
        let s = period[i];
        let mut j = i;
        while j < n && period[j] == s {
            j += 1;
        }
        let mut idx: Vec<usize> = (i..j).collect();
        idx.sort_by_key(|&k| (poc[k], k));
        for (r, &k) in idx.iter().enumerate() {
            pres[k] = (i + r) as i64;
        }
        i = j;
    }
    let delay = (0..n).map(|k| k as i64 - pres[k]).max().unwrap_or(0).max(0);
    let v = (0..n).map(|k| pres[k] - k as i64 + delay).collect();
    (v, delay)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb() {
        // 1 | 010 | 011 | 00100 | 00101 -> 0, 1, 2, 3, 4
        let mut r = Bits::new(&[0b1010_0110, 0b0100_0010, 0b1000_0000]);
        let v: Vec<u32> = (0..5).map(|_| r.ue().unwrap()).collect();
        assert_eq!(v, [0, 1, 2, 3, 4]);
        let mut r = Bits::new(&[0b0100_1100]);
        assert_eq!((r.se().unwrap(), r.se().unwrap()), (1, -1));
        // Emulation prevention removed.
        let r = Bits::new(&[0, 0, 3, 1]);
        assert_eq!(r.b, [0, 0, 1]);
    }

    #[test]
    fn ibbp_order() {
        // Decode order I0 P3 B1 B2 P6 B4 B5 (POC = 2 * display index).
        let lsbs = [0u32, 6, 2, 4, 12, 8, 10];
        let pics: Vec<Option<Pic>> = lsbs
            .iter()
            .enumerate()
            .map(|(i, &l)| {
                Some(Pic {
                    lsb: l,
                    log2_max_lsb: 8,
                    idr: i == 0,
                    reference: !matches!(i, 2 | 3 | 5 | 6),
                })
            })
            .collect();
        let (v, d) = offsets(&pics);
        assert_eq!(d, 1);
        // pts = dts + offset: I0 at 1, P3 at 4, B1 at 2, ...
        let pts: Vec<i64> = v.iter().enumerate().map(|(k, o)| k as i64 + o).collect();
        assert_eq!(pts, [1, 4, 2, 3, 7, 5, 6]);
    }

    #[test]
    fn hostile_headers() {
        let mut p = Params::default();
        for n in [
            &[0x67u8][..],
            &[0x67, 0xFF, 0xFF],
            &[0x68, 0],
            &[0x67, 100, 0, 0, 0xFF],
        ] {
            p.add(n);
        }
        assert!(p.poc_lsb(&[0x65, 0x88, 0x84]).is_none());
        assert!(p.poc_lsb(&[]).is_none());
    }
}
