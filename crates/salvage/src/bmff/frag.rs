// SPDX-License-Identifier: GPL-3.0-or-later
//! Movie fragments (`moof`): the samples each fragment describes.
//!
//! Provenance: ISO/IEC 14496-12 8.8.4 `moof`, 8.8.5 `mfhd`, 8.8.6 `traf`,
//! 8.8.7 `tfhd` (flags 0x01 base-data-offset, 0x02 sample-description-index,
//! 0x08/0x10/0x20 defaults, 0x020000 default-base-is-moof and the default
//! base rules), 8.8.8 `trun` (flags 0x01 data-offset, 0x04
//! first-sample-flags, 0x100..0x800 per-sample fields), 8.8.12 `tfdt`, and
//! the sample flags of 8.8.3.1 (`sample_is_non_sync_sample`). Original code.

use std::collections::HashMap;

use super::boxes::{atoms, Be};
use super::moov::{Sample, Trex};

/// Samples of one fragment, per track id, with absolute file offsets.
pub(crate) fn parse_moof(
    body: &[u8],
    moof_off: u64,
    trex: &dyn Fn(u32) -> Option<Trex>,
    next_dts: &mut HashMap<u32, u64>,
) -> Option<Vec<(u32, Sample)>> {
    let mut out = Vec::new();
    let mut prev_end: Option<u64> = None;
    let mut any = false;
    for traf in atoms(body).into_iter().filter(|a| &a.typ == b"traf") {
        any = true;
        let kids = atoms(traf.body);
        let tfhd = kids.iter().find(|a| &a.typ == b"tfhd")?;
        let mut r = Be::new(tfhd.body);
        r.skip(1)?;
        let fl = r.u24()?;
        let id = r.u32()?;
        let tx = trex(id).unwrap_or_default();
        let base_off = if fl & 1 != 0 { Some(r.u64()?) } else { None };
        let sdi = if fl & 2 != 0 { r.u32()? } else { tx.sdi.max(1) };
        let d_dur = if fl & 8 != 0 { r.u32()? } else { tx.dur };
        let d_size = if fl & 0x10 != 0 { r.u32()? } else { tx.size };
        let d_flags = if fl & 0x20 != 0 { r.u32()? } else { tx.flags };
        let base = match base_off {
            Some(b) => b,
            None if fl & 0x2_0000 != 0 => moof_off,
            None => prev_end.unwrap_or(moof_off),
        };
        let mut dts = match kids.iter().find(|a| &a.typ == b"tfdt") {
            Some(t) => {
                let mut q = Be::new(t.body);
                let v = q.u8()?;
                q.skip(3)?;
                if v == 1 {
                    q.u64()?
                } else {
                    u64::from(q.u32()?)
                }
            }
            None => next_dts.get(&id).copied().unwrap_or(0),
        };
        let mut cursor = base;
        for (k, trun) in kids.iter().filter(|a| &a.typ == b"trun").enumerate() {
            let mut q = Be::new(trun.body);
            let ver = q.u8()?;
            let tf = q.u24()?;
            let count = q.u32()?;
            if tf & 1 != 0 {
                let off = q.u32()? as i32;
                cursor = base.checked_add_signed(i64::from(off))?;
            } else if k == 0 {
                cursor = base;
            }
            let first_flags = if tf & 4 != 0 { Some(q.u32()?) } else { None };
            let per = [0x100u32, 0x200, 0x400, 0x800]
                .iter()
                .filter(|&&b| tf & b != 0)
                .count()
                * 4;
            let bound = q.rest().len().checked_div(per).unwrap_or(1 << 20);
            if count as usize > bound {
                return None;
            }
            for i in 0..count {
                let dur = if tf & 0x100 != 0 { q.u32()? } else { d_dur };
                let size = if tf & 0x200 != 0 { q.u32()? } else { d_size };
                let flags = if tf & 0x400 != 0 {
                    q.u32()?
                } else if i == 0 {
                    first_flags.unwrap_or(d_flags)
                } else {
                    d_flags
                };
                let cto = if tf & 0x800 != 0 {
                    let c = q.u32()?;
                    if ver == 0 {
                        c.min(i32::MAX as u32) as i32
                    } else {
                        c as i32
                    }
                } else {
                    0
                };
                out.push((
                    id,
                    Sample {
                        off: cursor,
                        dts,
                        size,
                        dur,
                        cto,
                        n: 1,
                        sdi: sdi.min(u32::from(u16::MAX)) as u16,
                        sync: flags & 0x0001_0000 == 0,
                    },
                ));
                cursor = cursor.checked_add(u64::from(size))?;
                dts = dts.saturating_add(u64::from(dur));
                if out.len() > 4_000_000 {
                    return None;
                }
            }
        }
        next_dts.insert(id, dts);
        prev_end = Some(cursor);
    }
    any.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::super::boxes::{make_box, make_full};
    use super::*;

    fn traf(id: u32, tfdt: u64, sizes: &[u32], data_off: i32) -> Vec<u8> {
        let mut tfhd = id.to_be_bytes().to_vec();
        tfhd.extend_from_slice(&40u32.to_be_bytes()); // default duration
        tfhd.extend_from_slice(&0x0101_0000u32.to_be_bytes()); // default: not sync
        let mut b = make_full(b"tfhd", 0, 0x2_0028, &tfhd);
        b.extend(make_full(b"tfdt", 1, 0, &tfdt.to_be_bytes()));
        let mut t = (sizes.len() as u32).to_be_bytes().to_vec();
        t.extend_from_slice(&data_off.to_be_bytes());
        t.extend_from_slice(&0x0200_0000u32.to_be_bytes()); // first: sync
        for s in sizes {
            t.extend_from_slice(&s.to_be_bytes());
        }
        b.extend(make_full(b"trun", 0, 0x0205, &t));
        make_box(b"traf", &b)
    }

    #[test]
    fn trun_samples() {
        let mut body = make_full(b"mfhd", 0, 0, &1u32.to_be_bytes());
        body.extend(traf(1, 1000, &[100, 50, 60], 200));
        let mut nd = HashMap::new();
        let v = parse_moof(&body, 5000, &|_| None, &mut nd).unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].1.off, 5200);
        assert_eq!(v[1].1.off, 5300);
        assert_eq!(v[2].1.dts, 1080);
        assert!(v[0].1.sync && !v[1].1.sync);
        assert_eq!(nd[&1], 1120);
        // Truncated trun: no result.
        let cut = &body[..body.len() - 3];
        assert!(parse_moof(cut, 0, &|_| None, &mut nd).is_none());
    }
}
