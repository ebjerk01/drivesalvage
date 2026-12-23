// SPDX-License-Identifier: GPL-3.0-or-later
//! An array assembled from member sources, read-only, with reconstruction.
//!
//! Reads go to the member that holds the bytes. When that member is missing,
//! its bytes are marked unreadable by its mapfile, or the read fails, the
//! bytes are rebuilt from the others: RAID-4/5 by XOR with the parity, RAID-6
//! from P and/or Q (one or two lost data chunks per row), RAID-1/10 from
//! another copy. Every byte of the array that no member and no parity can
//! give back is listed in [`Array::bad`] (and reads as zeros), so the file
//! system readers report exactly which file bytes are damaged.
//!
//! Provenance: original code over [`crate::geometry`] and [`crate::gf`]
//! (H. P. Anvin, "The mathematics of RAID-6").

use std::io;

use drivesalvage_discfs::{BadRanges, ByteRange};
use serde::Serialize;

use crate::geometry::{Geometry, Level};
use crate::gf::{mul_xor_into, scale, xor_into, GF};
use crate::source::{bad_in, Shared, Source};

/// Most bad ranges listed for one array; past this, the rest of the array is
/// listed as one bad range (and a note says so).
pub const MAX_RANGES: usize = 1 << 20;

/// What state an assembled array is in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArrayState {
    /// Member slots.
    pub slots: usize,
    /// Slots with no member.
    pub missing: Vec<usize>,
    /// How many more whole members could be lost without losing data.
    pub redundancy_left: i64,
    /// Bytes of the array that cannot be read or rebuilt.
    pub bad_bytes: u64,
}

/// An assembled array.
pub struct Array {
    geo: Geometry,
    members: Vec<Option<Shared>>,
    size: u64,
    bad: BadRanges,
    name: String,
    notes: Vec<String>,
}

impl std::fmt::Debug for Array {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Array")
            .field("geo", &self.geo)
            .field("size", &self.size)
            .finish()
    }
}

impl Array {
    /// Assembles `members` (one per slot; `None` = missing) with `geo`.
    pub fn new(geo: Geometry, members: Vec<Option<Shared>>, name: &str) -> Result<Array, String> {
        geo.validate()?;
        if members.len() != geo.slots() {
            return Err(format!(
                "{} members for {} slots",
                members.len(),
                geo.slots()
            ));
        }
        let size = geo.size();
        let mut a = Array {
            geo,
            members,
            size,
            bad: BadRanges::new(),
            name: name.to_string(),
            notes: Vec::new(),
        };
        let (bad, notes) = a.compute_bad();
        a.bad = bad;
        a.notes = notes;
        Ok(a)
    }

    /// The geometry.
    pub fn geometry(&self) -> &Geometry {
        &self.geo
    }

    /// Observations made while assembling.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// The state.
    pub fn state(&self) -> ArrayState {
        let missing: Vec<usize> = (0..self.geo.slots())
            .filter(|&i| self.members[i].is_none())
            .collect();
        let tolerance: i64 = match self.geo.level {
            Level::Linear | Level::Raid0 => 0,
            Level::Raid1 => self.geo.slots() as i64 - 1,
            Level::Raid10 { copies } => i64::from(copies.copies()) - 1,
            l => l.parity_count() as i64,
        };
        ArrayState {
            slots: self.geo.slots(),
            redundancy_left: tolerance - missing.len() as i64,
            missing,
            bad_bytes: self.bad.total_below(self.size),
        }
    }

    /// Unavailable bytes of slot `s`, in its data-area coordinates.
    fn unavail(&self, s: usize) -> BadRanges {
        let len = self.geo.sizes[s];
        match &self.members[s] {
            None => BadRanges::from_ranges([ByteRange::new(0, len)]),
            Some(m) => {
                let o = self.geo.offsets[s];
                BadRanges::from_ranges(
                    bad_in(m.as_ref(), o, o.saturating_add(len))
                        .into_iter()
                        .map(|r| ByteRange::new(r.start - o, r.end - o)),
                )
            }
        }
    }

    fn compute_bad(&self) -> (BadRanges, Vec<String>) {
        let n = self.geo.slots();
        let un: Vec<BadRanges> = (0..n).map(|s| self.unavail(s)).collect();
        let mut out: Vec<ByteRange> = Vec::new();
        let mut notes = Vec::new();
        let cut = |out: &mut Vec<ByteRange>, from: u64, notes: &mut Vec<String>| {
            out.push(ByteRange::new(from, u64::MAX));
            notes.push(format!(
                "more than {MAX_RANGES} separate damaged areas: everything from byte {from} \
                 on is listed as damaged"
            ));
        };
        match self.geo.level {
            Level::Linear => {
                let mut base = 0;
                for (s, u) in un.iter().enumerate() {
                    out.extend(
                        u.ranges()
                            .iter()
                            .map(|r| ByteRange::new(base + r.start, base + r.end)),
                    );
                    base += self.geo.sizes[s];
                }
            }
            Level::Raid1 => {
                let mut acc = un[0].clone();
                for u in &un[1..] {
                    acc = intersect(&acc, u);
                }
                out.extend_from_slice(acc.ranges());
            }
            Level::Raid10 { copies } => {
                let chunk = self.geo.chunk;
                'outer: for (s, u) in un.iter().enumerate() {
                    for r in u.ranges() {
                        let r0 = r.start / chunk;
                        let r1 = r.end.div_ceil(chunk).min(self.geo.rows());
                        for row in r0..r1 {
                            let Some(ch) = self.geo.r10_chunk_at(copies, s, row) else {
                                continue;
                            };
                            let a = r.start.max(row * chunk) - row * chunk;
                            let b = r.end.min((row + 1) * chunk) - row * chunk;
                            let mut inner = BadRanges::from_ranges([ByteRange::new(a, b)]);
                            for (s2, r2) in self.geo.r10_copies(copies, ch) {
                                if s2 == s && r2 == row {
                                    continue;
                                }
                                let other = BadRanges::from_ranges(
                                    un[s2]
                                        .intersect(r2 * chunk, (r2 + 1) * chunk)
                                        .into_iter()
                                        .map(|x| {
                                            ByteRange::new(x.start - r2 * chunk, x.end - r2 * chunk)
                                        }),
                                );
                                inner = intersect(&inner, &other);
                            }
                            for x in inner.ranges() {
                                out.push(ByteRange::new(ch * chunk + x.start, ch * chunk + x.end));
                            }
                            if out.len() > MAX_RANGES {
                                let from = out.iter().map(|x| x.start).min().unwrap_or(0);
                                cut(&mut out, from, &mut notes);
                                break 'outer;
                            }
                        }
                    }
                }
            }
            level => {
                // Striped: sweep member data-area positions with the set of
                // members unavailable there.
                let tolerance = level.parity_count();
                let chunk = self.geo.chunk;
                let rows = self.geo.rows();
                let end = rows * chunk;
                let mut ev: Vec<(u64, bool, usize)> = Vec::new();
                for (s, u) in un.iter().enumerate() {
                    for r in u.intersect(0, end) {
                        ev.push((r.start, true, s));
                        ev.push((r.end, false, s));
                    }
                }
                ev.sort();
                let mut active = vec![0u32; n];
                let mut i = 0;
                let d = self.geo.data_per_row() as u64;
                'sweep: while i < ev.len() {
                    let x = ev[i].0;
                    while i < ev.len() && ev[i].0 == x {
                        let (_, start, s) = ev[i];
                        if start {
                            active[s] += 1;
                        } else {
                            active[s] -= 1;
                        }
                        i += 1;
                    }
                    let Some(&(next, _, _)) = ev.get(i) else {
                        break;
                    };
                    let set: Vec<usize> = (0..n).filter(|&s| active[s] > 0).collect();
                    if set.len() <= tolerance || next <= x {
                        continue;
                    }
                    for row in x / chunk..next.div_ceil(chunk) {
                        let a = x.max(row * chunk) - row * chunk;
                        let b = next.min((row + 1) * chunk) - row * chunk;
                        let layout = self.geo.row(row);
                        for (k, slot) in layout.data.iter().enumerate() {
                            if set.contains(slot) {
                                let base = (row * d + k as u64) * chunk;
                                out.push(ByteRange::new(base + a, base + b));
                            }
                        }
                        if out.len() > MAX_RANGES {
                            cut(&mut out, row * d * chunk, &mut notes);
                            break 'sweep;
                        }
                    }
                }
            }
        }
        let mut bad = BadRanges::from_ranges(out);
        bad = BadRanges::from_ranges(bad.intersect(0, self.size));
        (bad, notes)
    }

    /// Reads `buf.len()` bytes of slot `s` at data-area offset `off`; false
    /// when the member is missing, the bytes are marked bad, or the read fails.
    fn read_slot(&self, s: usize, off: u64, buf: &mut [u8]) -> bool {
        let Some(m) = &self.members[s] else {
            return false;
        };
        let at = self.geo.offsets[s] + off;
        if !bad_in(m.as_ref(), at, at + buf.len() as u64).is_empty() {
            return false;
        }
        m.read_at(at, buf).is_ok()
    }

    /// Split `[a, b)` (data-area offsets, the same on every slot in `slots`)
    /// where any slot's availability changes.
    fn segments(&self, slots: &[(usize, u64)], a: u64, b: u64) -> Vec<(u64, u64)> {
        let mut cuts = vec![a, b];
        for &(s, base) in slots {
            if let Some(m) = &self.members[s] {
                let o = self.geo.offsets[s] + base;
                for r in bad_in(m.as_ref(), o + a, o + b) {
                    cuts.push(r.start - o);
                    cuts.push(r.end - o);
                }
            }
        }
        cuts.sort();
        cuts.dedup();
        cuts.windows(2).map(|w| (w[0], w[1])).collect()
    }

    /// Reads data chunk `k` of row `row`, bytes `[a, b)` of the chunk, into
    /// `out`; rebuilds from parity when needed. Returns false when the bytes
    /// cannot be had (they are zeros then).
    fn read_striped(&self, row: u64, k: usize, a: u64, b: u64, out: &mut [u8]) -> bool {
        let chunk = self.geo.chunk;
        let layout = self.geo.row(row);
        let base = row * chunk;
        let n = self.geo.slots();
        let all: Vec<(usize, u64)> = (0..n).map(|s| (s, base)).collect();
        let mut ok = true;
        for (sa, sb) in self.segments(&all, a, b) {
            let seg = &mut out[(sa - a) as usize..(sb - a) as usize];
            let t = layout.data[k];
            if self.read_slot(t, base + sa, seg) {
                continue;
            }
            if !self.rebuild(&layout, k, base + sa, seg) {
                seg.fill(0);
                ok = false;
            }
        }
        ok
    }

    /// Rebuilds data chunk `k` of a row at data-area offset `off` into `seg`.
    fn rebuild(&self, layout: &crate::geometry::Row, k: usize, off: u64, seg: &mut [u8]) -> bool {
        let len = seg.len();
        let d = layout.data.len();
        let qe = layout.q_exponents(self.geo.slots());
        // Read every other data chunk; note which are lost.
        let mut bufs: Vec<Option<Vec<u8>>> = vec![None; d];
        let mut lost = vec![k];
        for (j, &s) in layout.data.iter().enumerate() {
            if j == k {
                continue;
            }
            let mut b = vec![0u8; len];
            if self.read_slot(s, off, &mut b) {
                bufs[j] = Some(b);
            } else {
                lost.push(j);
            }
        }
        let read_par = |s: Option<usize>| -> Option<Vec<u8>> {
            let s = s?;
            let mut b = vec![0u8; len];
            self.read_slot(s, off, &mut b).then_some(b)
        };
        let p = read_par(layout.p);
        if lost.len() == 1 {
            if let Some(p) = p {
                seg.copy_from_slice(&p);
                for b in bufs.iter().flatten() {
                    xor_into(seg, b);
                }
                return true;
            }
            if let Some(q) = read_par(layout.q) {
                // D_k = (Q + sum_{j != k} g^j D_j) / g^k
                seg.copy_from_slice(&q);
                for (j, b) in bufs.iter().enumerate() {
                    if let Some(b) = b {
                        mul_xor_into(seg, b, GF.pow2(qe[j]));
                    }
                }
                scale(seg, GF.div(1, GF.pow2(qe[k])));
                return true;
            }
            return false;
        }
        if lost.len() == 2 {
            let (Some(p), Some(q)) = (p, read_par(layout.q)) else {
                return false;
            };
            let (x, y) = (lost[0].min(lost[1]), lost[0].max(lost[1]));
            let mut pp = p;
            let mut qq = q;
            for (j, b) in bufs.iter().enumerate() {
                if let Some(b) = b {
                    xor_into(&mut pp, b);
                    mul_xor_into(&mut qq, b, GF.pow2(qe[j]));
                }
            }
            // D_x = (Q' + g^y P') / (g^x + g^y); D_y = P' + D_x (x, y the
            // Q exponents of the two lost chunks).
            let gy = GF.pow2(qe[y]);
            let inv = GF.div(1, GF.pow2(qe[x]) ^ gy);
            let mut dx = qq;
            mul_xor_into(&mut dx, &pp, gy);
            scale(&mut dx, inv);
            if k == x {
                seg.copy_from_slice(&dx);
            } else {
                seg.copy_from_slice(&pp);
                xor_into(seg, &dx);
            }
            return true;
        }
        false
    }

    /// Reads `[a, b)` of copies `copies` (slot, data-area offset) into `out`.
    fn read_copies(&self, copies: &[(usize, u64)], a: u64, b: u64, out: &mut [u8]) -> bool {
        let mut ok = true;
        // Copies may sit at different offsets: split by each one's damage.
        let mut cuts = vec![a, b];
        for &(s, base) in copies {
            for (x, y) in self.segments(&[(s, base)], a, b) {
                cuts.push(x);
                cuts.push(y);
            }
        }
        cuts.sort();
        cuts.dedup();
        for w in cuts.windows(2) {
            let seg = &mut out[(w[0] - a) as usize..(w[1] - a) as usize];
            if !copies
                .iter()
                .any(|&(s, base)| self.read_slot(s, base + w[0], seg))
            {
                seg.fill(0);
                ok = false;
            }
        }
        ok
    }

    /// Reads array bytes at `off` into `buf`; false when some could not be
    /// read or rebuilt (they are zeros).
    pub fn read_checked(&self, off: u64, buf: &mut [u8]) -> bool {
        let avail = self.size.saturating_sub(off).min(buf.len() as u64) as usize;
        buf[avail..].fill(0);
        let mut ok = true;
        let mut done = 0usize;
        while done < avail {
            let pos = off + done as u64;
            let n = match self.geo.level {
                Level::Linear => {
                    let mut base = 0u64;
                    let mut s = 0;
                    while s < self.geo.slots() && pos >= base + self.geo.sizes[s] {
                        base += self.geo.sizes[s];
                        s += 1;
                    }
                    let local = pos - base;
                    let n = ((self.geo.sizes[s] - local) as usize).min(avail - done);
                    ok &= self.read_copies(
                        &[(s, 0)],
                        local,
                        local + n as u64,
                        &mut buf[done..done + n],
                    );
                    n
                }
                Level::Raid1 => {
                    let n = (avail - done).min(1 << 20);
                    let copies: Vec<(usize, u64)> = (0..self.geo.slots()).map(|s| (s, 0)).collect();
                    ok &= self.read_copies(&copies, pos, pos + n as u64, &mut buf[done..done + n]);
                    n
                }
                Level::Raid10 { copies } => {
                    let chunk = self.geo.chunk;
                    let ch = pos / chunk;
                    let inner = pos % chunk;
                    let n = ((chunk - inner) as usize).min(avail - done);
                    let cp: Vec<(usize, u64)> = self
                        .geo
                        .r10_copies(copies, ch)
                        .into_iter()
                        .map(|(s, r)| (s, r * chunk))
                        .collect();
                    ok &= self.read_copies(&cp, inner, inner + n as u64, &mut buf[done..done + n]);
                    n
                }
                _ => {
                    let chunk = self.geo.chunk;
                    let d = self.geo.data_per_row() as u64;
                    let l = pos / chunk;
                    let inner = pos % chunk;
                    let n = ((chunk - inner) as usize).min(avail - done);
                    ok &= self.read_striped(
                        l / d,
                        (l % d) as usize,
                        inner,
                        inner + n as u64,
                        &mut buf[done..done + n],
                    );
                    n
                }
            };
            done += n;
        }
        ok
    }
}

/// Intersection of two range lists.
pub fn intersect(a: &BadRanges, b: &BadRanges) -> BadRanges {
    let mut v = Vec::new();
    for r in a.ranges() {
        v.extend(b.intersect(r.start, r.end));
    }
    BadRanges::from_ranges(v)
}

impl Source for Array {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let len = buf.len() as u64;
        if !self.read_checked(off, buf) && self.bad.intersect(off, off + len).is_empty() {
            // Not foreseen from the mapfiles: a member read failed.
            return Err(io::Error::other(format!(
                "{}: bytes {off}..{} could not be read from any member or rebuilt",
                self.name,
                off + len
            )));
        }
        Ok(())
    }

    fn bad(&self) -> &BadRanges {
        &self.bad
    }

    fn name(&self) -> String {
        self.name.clone()
    }
}
