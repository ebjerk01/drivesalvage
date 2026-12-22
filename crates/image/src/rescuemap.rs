// SPDX-License-Identifier: GPL-3.0-or-later
//! The in-memory rescue map used by the native imaging engine, and the rescue
//! domain.
//!
//! # Provenance
//!
//! Written from the public GNU ddrescue manual, version 1.30 (1 January 2026):
//! chapter 2, "Basic concepts" (the rescue domain: the block or set of blocks to be
//! acted upon; nothing outside it is read); chapter 6, "Invoking ddrescue"
//! (`--input-position`, `--size` and `--domain-mapfile`, which restricts the domain
//! to the blocks marked finished in another mapfile; `--complete-only`: without it,
//! the map is extended with non-tried blocks before and after the listed ones);
//! chapter 8, "Mapfile structure" (contiguous, non-overlapping blocks). No ddrescue
//! source code was read.
//!
//! # Model
//!
//! A [`RescueMap`] always covers `[0, size)` of the source with contiguous blocks,
//! and adjacent blocks never share a status (they are merged), so a map has one
//! canonical form. A [`Domain`] is a sorted set of disjoint byte ranges; the engine
//! reads only inside it, while the map keeps covering the whole source, as a GNU
//! ddrescue mapfile does.

use serde::Serialize;

use crate::mapfile::{Block, BlockStatus, CurrentStatus, Mapfile};

/// A set of byte ranges: sorted, disjoint, non-adjacent and non-empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Domain {
    ranges: Vec<(u64, u64)>,
}

impl Domain {
    /// The whole of `[0, size)`.
    pub fn full(size: u64) -> Self {
        Domain::from_ranges([(0, size)])
    }

    /// Build from arbitrary `(start, end)` ranges; empty ranges are dropped and
    /// overlapping or touching ones merged.
    pub fn from_ranges(ranges: impl IntoIterator<Item = (u64, u64)>) -> Self {
        let mut v: Vec<(u64, u64)> = ranges.into_iter().filter(|r| r.0 < r.1).collect();
        v.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
        for (s, e) in v {
            match out.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => out.push((s, e)),
            }
        }
        Domain { ranges: out }
    }

    /// `--input-position` / `--size`: `[start, start + size)`, or to `total` when
    /// `size` is `None`, clipped to `total`.
    pub fn span(start: u64, size: Option<u64>, total: u64) -> Self {
        let end = match size {
            Some(s) => start.saturating_add(s).min(total),
            None => total,
        };
        Domain::from_ranges([(start, end)])
    }

    /// `--domain-mapfile`: the blocks marked finished (`+`) in `map`.
    pub fn from_finished(map: &Mapfile) -> Self {
        Domain::from_ranges(
            map.blocks
                .iter()
                .filter(|b| b.status == BlockStatus::Finished)
                .map(|b| (b.pos, b.end())),
        )
    }

    /// The ranges, sorted.
    pub fn ranges(&self) -> &[(u64, u64)] {
        &self.ranges
    }

    /// Whether the domain is empty.
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Total bytes.
    pub fn size(&self) -> u64 {
        self.ranges.iter().map(|r| r.1 - r.0).sum()
    }

    /// First byte (0 when empty).
    pub fn start(&self) -> u64 {
        self.ranges.first().map_or(0, |r| r.0)
    }

    /// End, exclusive (0 when empty).
    pub fn end(&self) -> u64 {
        self.ranges.last().map_or(0, |r| r.1)
    }

    /// Whether `pos` is inside.
    pub fn contains(&self, pos: u64) -> bool {
        let i = self.ranges.partition_point(|r| r.1 <= pos);
        self.ranges.get(i).is_some_and(|r| r.0 <= pos)
    }

    /// The bytes in both domains.
    pub fn intersect(&self, other: &Domain) -> Domain {
        let (mut i, mut j) = (0, 0);
        let mut out = Vec::new();
        while i < self.ranges.len() && j < other.ranges.len() {
            let (a, b) = (self.ranges[i], other.ranges[j]);
            let (s, e) = (a.0.max(b.0), a.1.min(b.1));
            if s < e {
                out.push((s, e));
            }
            if a.1 < b.1 {
                i += 1;
            } else {
                j += 1;
            }
        }
        Domain::from_ranges(out)
    }

    /// The bytes in `self` but not in `other`.
    pub fn subtract(&self, other: &Domain) -> Domain {
        let mut out = Vec::new();
        let mut j = 0;
        for &(s, e) in &self.ranges {
            let mut cur = s;
            while j < other.ranges.len() && other.ranges[j].1 <= cur {
                j += 1;
            }
            let mut k = j;
            while cur < e && k < other.ranges.len() && other.ranges[k].0 < e {
                let (os, oe) = other.ranges[k];
                if os > cur {
                    out.push((cur, os));
                }
                cur = cur.max(oe);
                k += 1;
            }
            if cur < e {
                out.push((cur, e));
            }
        }
        Domain::from_ranges(out)
    }
}

/// Byte totals per status inside a domain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Totals {
    /// Domain size.
    pub domain: u64,
    /// Finished (`+`).
    pub rescued: u64,
    /// Non-tried (`?`).
    pub non_tried: u64,
    /// Non-trimmed (`*`).
    pub non_trimmed: u64,
    /// Non-scraped (`/`).
    pub non_scraped: u64,
    /// Bad sector (`-`).
    pub bad_sector: u64,
    /// Separate bad-sector blocks inside the domain.
    pub bad_areas: u64,
}

/// The status of every byte of the source, as contiguous merged blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RescueMap {
    size: u64,
    blocks: Vec<Block>,
}

impl RescueMap {
    /// A map of `size` bytes, all non-tried.
    pub fn new(size: u64) -> Self {
        let blocks = if size == 0 {
            Vec::new()
        } else {
            vec![Block {
                pos: 0,
                size,
                status: BlockStatus::NonTried,
            }]
        };
        RescueMap { size, blocks }
    }

    /// Load a mapfile for a source of `size` bytes. Gaps before the first and
    /// after the last listed block become non-tried (as ddrescue does without
    /// `--complete-only`); a mapfile reaching past `size` is refused, because it
    /// belongs to a different (larger) source.
    pub fn from_mapfile(map: &Mapfile, size: u64) -> Result<Self, String> {
        map.validate()
            .map_err(|e| format!("invalid mapfile: {e}"))?;
        if map.domain_end() > size {
            return Err(format!(
                "the mapfile covers {} bytes but the source has only {size}; it belongs to \
                 another source",
                map.domain_end()
            ));
        }
        let mut m = RescueMap::new(size);
        for b in &map.blocks {
            if b.status != BlockStatus::NonTried {
                m.set(b.pos, b.end(), b.status);
            }
        }
        Ok(m)
    }

    /// Source size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The blocks, sorted, contiguous and merged.
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Index of the block containing `pos` (`pos < size`).
    fn index_of(&self, pos: u64) -> usize {
        self.blocks.partition_point(|b| b.end() <= pos)
    }

    /// Status of the byte at `pos`, or `None` outside the map.
    pub fn status_at(&self, pos: u64) -> Option<BlockStatus> {
        (pos < self.size).then(|| self.blocks[self.index_of(pos)].status)
    }

    /// Set `[start, end)` (clipped to the map) to `status`, keeping the map merged.
    pub fn set(&mut self, start: u64, end: u64, status: BlockStatus) {
        let end = end.min(self.size);
        if start >= end {
            return;
        }
        let i = self.index_of(start);
        let j = self.index_of(end - 1);
        if i == j && self.blocks[i].status == status {
            return;
        }
        let (first, last) = (self.blocks[i], self.blocks[j]);
        // Replace blocks i..=j plus one neighbour on each side, merging equal
        // statuses as the pieces are pushed.
        let lo = i.saturating_sub(1);
        let hi = (j + 2).min(self.blocks.len());
        let mut repl: Vec<Block> = Vec::with_capacity(5);
        let mut push = |b: Block| match repl.last_mut() {
            Some(l) if l.status == b.status => l.size += b.size,
            _ => repl.push(b),
        };
        if lo < i {
            push(self.blocks[lo]);
        }
        if first.pos < start {
            push(Block {
                pos: first.pos,
                size: start - first.pos,
                status: first.status,
            });
        }
        push(Block {
            pos: start,
            size: end - start,
            status,
        });
        if last.end() > end {
            push(Block {
                pos: end,
                size: last.end() - end,
                status: last.status,
            });
        }
        if hi > j + 1 {
            push(self.blocks[j + 1]);
        }
        self.blocks.splice(lo..hi, repl);
    }

    /// The first range at or after `from`, inside `dom`, whose status satisfies
    /// `want`: the part of one block that lies in one domain range.
    pub fn next_fwd(
        &self,
        want: impl Fn(BlockStatus) -> bool,
        from: u64,
        dom: &Domain,
    ) -> Option<(u64, u64)> {
        let ranges = dom.ranges();
        let mut pos = from;
        let mut di = ranges.partition_point(|r| r.1 <= pos);
        while di < ranges.len() {
            let (d0, d1) = ranges[di];
            pos = pos.max(d0);
            if pos >= self.size {
                return None;
            }
            let mut bi = self.index_of(pos);
            while let Some(b) = self.blocks.get(bi) {
                if b.pos >= d1 {
                    break;
                }
                if want(b.status) {
                    return Some((b.pos.max(pos), b.end().min(d1)));
                }
                bi += 1;
            }
            di += 1;
        }
        None
    }

    /// The last range ending at or before `before`, inside `dom`, whose status
    /// satisfies `want`.
    pub fn next_bwd(
        &self,
        want: impl Fn(BlockStatus) -> bool,
        before: u64,
        dom: &Domain,
    ) -> Option<(u64, u64)> {
        let ranges = dom.ranges();
        let mut pos = before.min(self.size);
        let mut di = ranges.partition_point(|r| r.0 < pos);
        while di > 0 {
            di -= 1;
            let (d0, d1) = ranges[di];
            let hi = pos.min(d1);
            if hi <= d0 {
                continue;
            }
            let mut bi = self.index_of(hi - 1);
            loop {
                let b = self.blocks[bi];
                if b.end() <= d0 {
                    break;
                }
                if want(b.status) {
                    return Some((b.pos.max(d0), b.end().min(hi)));
                }
                if bi == 0 {
                    break;
                }
                bi -= 1;
            }
            pos = d0;
        }
        None
    }

    /// Byte totals per status inside `dom`.
    pub fn totals(&self, dom: &Domain) -> Totals {
        let mut t = Totals {
            domain: dom.size(),
            ..Totals::default()
        };
        let mut last_bad_block = None;
        for &(d0, d1) in dom.ranges() {
            if d0 >= self.size {
                break;
            }
            let mut bi = self.index_of(d0);
            while let Some(b) = self.blocks.get(bi) {
                if b.pos >= d1 {
                    break;
                }
                let n = b.end().min(d1) - b.pos.max(d0);
                match b.status {
                    BlockStatus::Finished => t.rescued += n,
                    BlockStatus::NonTried => t.non_tried += n,
                    BlockStatus::NonTrimmed => t.non_trimmed += n,
                    BlockStatus::NonScraped => t.non_scraped += n,
                    BlockStatus::BadSector => {
                        t.bad_sector += n;
                        if last_bad_block != Some(bi) {
                            t.bad_areas += 1;
                            last_bad_block = Some(bi);
                        }
                    }
                }
                bi += 1;
            }
        }
        t
    }

    /// The map as a mapfile with the given status line and heading comments.
    pub fn to_mapfile(&self, current: CurrentStatus, comments: Vec<String>) -> Mapfile {
        Mapfile {
            comments,
            current,
            blocks: self.blocks.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BlockStatus::*;

    fn st(m: &RescueMap) -> Vec<(u64, u64, char)> {
        m.blocks()
            .iter()
            .map(|b| (b.pos, b.size, b.status.as_char()))
            .collect()
    }

    fn check(m: &RescueMap) {
        let mut pos = 0;
        let mut prev = None;
        for b in m.blocks() {
            assert_eq!(b.pos, pos);
            assert!(b.size > 0);
            assert_ne!(Some(b.status), prev, "unmerged: {:?}", st(m));
            prev = Some(b.status);
            pos = b.end();
        }
        assert_eq!(pos, m.size());
    }

    #[test]
    fn set_splits_and_merges() {
        let mut m = RescueMap::new(100);
        m.set(10, 20, Finished);
        assert_eq!(st(&m), [(0, 10, '?'), (10, 10, '+'), (20, 80, '?')]);
        m.set(20, 30, Finished);
        assert_eq!(st(&m), [(0, 10, '?'), (10, 20, '+'), (30, 70, '?')]);
        m.set(0, 10, Finished);
        assert_eq!(st(&m), [(0, 30, '+'), (30, 70, '?')]);
        m.set(25, 35, BadSector);
        assert_eq!(st(&m), [(0, 25, '+'), (25, 10, '-'), (35, 65, '?')]);
        m.set(0, 100, NonScraped);
        assert_eq!(st(&m), [(0, 100, '/')]);
        m.set(50, 200, Finished);
        assert_eq!(st(&m), [(0, 50, '/'), (50, 50, '+')]);
        m.set(10, 10, BadSector);
        assert_eq!(st(&m), [(0, 50, '/'), (50, 50, '+')]);
        check(&m);
    }

    #[test]
    fn set_random_against_bytes() {
        // A byte array is the reference model.
        let mut seed = 0x1234_5678u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut m = RescueMap::new(300);
        let mut model = vec![NonTried; 300];
        for _ in 0..3000 {
            let a = rnd(310);
            let b = rnd(310);
            let s = BlockStatus::ALL[rnd(5) as usize];
            let (a, b) = (a.min(b), a.max(b));
            m.set(a, b, s);
            for x in &mut model[(a.min(300) as usize)..(b.min(300) as usize)] {
                *x = s;
            }
            check(&m);
            for (i, &s) in model.iter().enumerate() {
                assert_eq!(m.status_at(i as u64), Some(s));
            }
        }
    }

    #[test]
    fn search_in_domain() {
        let mut m = RescueMap::new(100);
        m.set(10, 20, Finished);
        m.set(40, 60, Finished);
        let full = Domain::full(100);
        let q = |s: BlockStatus| move |x: BlockStatus| x == s;
        assert_eq!(m.next_fwd(q(NonTried), 0, &full), Some((0, 10)));
        assert_eq!(m.next_fwd(q(NonTried), 5, &full), Some((5, 10)));
        assert_eq!(m.next_fwd(q(NonTried), 10, &full), Some((20, 40)));
        assert_eq!(m.next_fwd(q(NonTried), 60, &full), Some((60, 100)));
        assert_eq!(m.next_fwd(q(NonTried), 100, &full), None);
        assert_eq!(m.next_bwd(q(NonTried), 100, &full), Some((60, 100)));
        assert_eq!(m.next_bwd(q(NonTried), 60, &full), Some((20, 40)));
        assert_eq!(m.next_bwd(q(NonTried), 30, &full), Some((20, 30)));
        assert_eq!(m.next_bwd(q(NonTried), 10, &full), Some((0, 10)));
        assert_eq!(m.next_bwd(q(NonTried), 0, &full), None);
        let dom = Domain::from_ranges([(5, 15), (30, 50), (95, 120)]);
        assert_eq!(m.next_fwd(q(NonTried), 0, &dom), Some((5, 10)));
        assert_eq!(m.next_fwd(q(NonTried), 10, &dom), Some((30, 40)));
        assert_eq!(m.next_fwd(q(NonTried), 41, &dom), Some((95, 100)));
        assert_eq!(m.next_bwd(q(NonTried), 100, &dom), Some((95, 100)));
        assert_eq!(m.next_bwd(q(NonTried), 95, &dom), Some((30, 40)));
        assert_eq!(m.next_bwd(q(Finished), 95, &dom), Some((40, 50)));
        assert_eq!(m.next_bwd(q(Finished), 40, &dom), Some((10, 15)));
        let t = m.totals(&dom);
        // The domain is not clipped to the map here (the engine clips it).
        assert_eq!((t.domain, t.rescued, t.non_tried), (55, 15, 20));
    }

    #[test]
    fn domain_algebra() {
        let a = Domain::from_ranges([(0, 10), (5, 20), (30, 40), (40, 50)]);
        assert_eq!(a.ranges(), [(0, 20), (30, 50)]);
        let b = Domain::from_ranges([(15, 35), (45, 100)]);
        assert_eq!(a.intersect(&b).ranges(), [(15, 20), (30, 35), (45, 50)]);
        assert_eq!(a.subtract(&b).ranges(), [(0, 15), (35, 45)]);
        assert_eq!(b.subtract(&a).ranges(), [(20, 30), (50, 100)]);
        assert!(a.contains(0) && a.contains(19) && !a.contains(20) && a.contains(49));
        assert_eq!(Domain::span(10, Some(1000), 100).ranges(), [(10, 100)]);
        assert!(Domain::span(100, None, 100).is_empty());
    }

    #[test]
    fn bad_areas_counted_once_per_block() {
        let mut m = RescueMap::new(100);
        m.set(10, 30, BadSector);
        m.set(50, 60, BadSector);
        let t = m.totals(&Domain::from_ranges([(0, 15), (20, 55)]));
        assert_eq!((t.bad_sector, t.bad_areas), (20, 2));
    }
}
