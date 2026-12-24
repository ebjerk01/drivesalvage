// SPDX-License-Identifier: GPL-3.0-or-later
//! The sector map model: which parts of a medium are read, unreadable,
//! waiting for a retry or not tried yet, as runs of equal state, and its
//! reduction to a grid of cells that each show the worst state they cover.
//!
//! Provenance: original code. The states are those of the 1.0.0-rc2
//! desktop app's map (its `crates/ui/src/sectormap.rs`, read for the
//! feature set only); ddrescue
//! mapfile states per the GNU ddrescue manual, chapter 8, through
//! `drivesalvage-image`.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::ops::Range;

use drivesalvage_image::{BlockStatus, Mapfile};

/// The state of one sector of the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Cell {
    /// Read on the first try.
    Good,
    /// Failed at first, read by a later attempt.
    Recovered,
    /// Not read yet.
    Untried,
    /// Failed; more attempts are planned.
    Pending,
    /// Failed every attempt.
    Bad,
    /// Between two sessions of a multi-session CD: no data, never read.
    Gap,
}

impl Cell {
    /// Every state, in legend order.
    pub const ALL: [Cell; 6] = [
        Cell::Good,
        Cell::Recovered,
        Cell::Untried,
        Cell::Pending,
        Cell::Bad,
        Cell::Gap,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Cell::Good => "Read",
            Cell::Recovered => "Read on retry",
            Cell::Untried => "Not tried",
            Cell::Pending => "Retry pending",
            Cell::Bad => "Unreadable",
            Cell::Gap => "Between sessions",
        }
    }

    /// How much a cell showing several states should stand out: a single
    /// unreadable sector among thousands stays visible.
    pub fn severity(self) -> u8 {
        match self {
            Cell::Gap => 0,
            Cell::Good => 1,
            Cell::Recovered => 2,
            Cell::Untried => 3,
            Cell::Pending => 4,
            Cell::Bad => 5,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Cell::Good => 0,
            Cell::Recovered => 1,
            Cell::Untried => 2,
            Cell::Pending => 3,
            Cell::Bad => 4,
            Cell::Gap => 5,
        }
    }

    /// The state of a ddrescue block status.
    pub fn from_block(s: BlockStatus) -> Cell {
        match s {
            BlockStatus::Finished => Cell::Good,
            BlockStatus::NonTried => Cell::Untried,
            BlockStatus::BadSector => Cell::Bad,
            _ => Cell::Pending,
        }
    }
}

/// A map of sectors `[start, end)` as runs of equal state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectorMap {
    start: u64,
    end: u64,
    /// Run start -> (run end, state); covers `[start, end)` without gaps.
    runs: BTreeMap<u64, (u64, Cell)>,
    /// Bytes per sector (2048 or 2352).
    pub unit_bytes: u64,
    /// Where the drive is reading, when known.
    pub position: Option<u64>,
}

impl SectorMap {
    /// A map of `range`, all untried.
    pub fn new(range: Range<u64>, unit_bytes: u64) -> SectorMap {
        let mut runs = BTreeMap::new();
        if range.start < range.end {
            runs.insert(range.start, (range.end, Cell::Untried));
        }
        SectorMap {
            start: range.start,
            end: range.end.max(range.start),
            runs,
            unit_bytes,
            position: None,
        }
    }

    /// From a ddrescue mapfile (byte positions), in `sector`-byte sectors. A
    /// sector is as bad as the worst byte in it.
    pub fn from_mapfile(m: &Mapfile, sector: u64) -> SectorMap {
        let sector = sector.max(1);
        let blocks = &m.blocks;
        let end = blocks
            .last()
            .map_or(0, |b| (b.pos + b.size).div_ceil(sector));
        let mut map = SectorMap::new(0..end, sector);
        for b in blocks {
            let a = b.pos / sector;
            let e = (b.pos + b.size).div_ceil(sector);
            let cell = Cell::from_block(b.status);
            if cell == Cell::Good {
                // Whole sectors only, so a partly bad sector stays bad.
                let a = b.pos.div_ceil(sector);
                let e = (b.pos + b.size) / sector;
                if a < e {
                    map.set_if_worse_or_untried(a..e, cell);
                }
            } else {
                map.set_if_worse_or_untried(a..e, cell);
            }
        }
        map
    }

    fn set_if_worse_or_untried(&mut self, range: Range<u64>, cell: Cell) {
        let current: Vec<(Range<u64>, Cell)> = self.runs_in(range.clone()).collect();
        for (r, c) in current {
            if c == Cell::Untried || cell.severity() > c.severity() {
                self.set(r, cell);
            }
        }
    }

    pub fn range(&self) -> Range<u64> {
        self.start..self.end
    }

    pub fn len(&self) -> u64 {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    /// The state of one sector (`None` outside the map).
    pub fn get(&self, unit: u64) -> Option<Cell> {
        let (_, &(end, c)) = self.runs.range(..=unit).next_back()?;
        (unit < end).then_some(c)
    }

    /// Make `at` a run boundary.
    fn split(&mut self, at: u64) {
        if let Some((&s, &(e, c))) = self.runs.range(..at).next_back() {
            if e > at {
                self.runs.insert(s, (at, c));
                self.runs.insert(at, (e, c));
            }
        }
    }

    /// Set `range` (clipped to the map) to `cell`.
    pub fn set(&mut self, range: Range<u64>, cell: Cell) {
        let a = range.start.max(self.start);
        let b = range.end.min(self.end);
        if a >= b {
            return;
        }
        self.split(a);
        self.split(b);
        let inside: Vec<u64> = self.runs.range(a..b).map(|(&k, _)| k).collect();
        for k in inside {
            self.runs.remove(&k);
        }
        let mut start = a;
        let mut end = b;
        if let Some((&ps, &(pe, pc))) = self.runs.range(..a).next_back() {
            if pe == a && pc == cell {
                self.runs.remove(&ps);
                start = ps;
            }
        }
        if let Some(&(ne, nc)) = self.runs.get(&b) {
            if nc == cell {
                self.runs.remove(&b);
                end = ne;
            }
        }
        self.runs.insert(start, (end, cell));
    }

    /// The runs overlapping `range`, clipped to it.
    pub fn runs_in(&self, range: Range<u64>) -> impl Iterator<Item = (Range<u64>, Cell)> + '_ {
        let first = self
            .runs
            .range(..=range.start)
            .next_back()
            .map_or(range.start, |(&s, _)| s);
        self.runs
            .range(first..range.end.max(first))
            .filter_map(move |(&s, &(e, c))| {
                let a = s.max(range.start);
                let b = e.min(range.end);
                (a < b).then_some((a..b, c))
            })
    }

    /// Sectors per state, in [`Cell::ALL`] order.
    pub fn counts(&self) -> [u64; 6] {
        let mut out = [0; 6];
        for (&s, &(e, c)) in &self.runs {
            out[c.index()] += e - s;
        }
        out
    }

    /// Sectors per state within `range`.
    pub fn counts_in(&self, range: Range<u64>) -> [u64; 6] {
        let mut out = [0; 6];
        for (r, c) in self.runs_in(range) {
            out[c.index()] += r.end - r.start;
        }
        out
    }

    pub fn runs(&self) -> usize {
        self.runs.len()
    }

    /// Split `view` (clipped to the map) into at most `n` equal cells and
    /// give each the worst state in it. Returns the cells and the sectors
    /// per cell (the last cell may cover fewer).
    pub fn buckets(&self, view: Range<u64>, n: usize) -> (Vec<Cell>, u64) {
        let a = view.start.max(self.start);
        let b = view.end.min(self.end);
        if a >= b || n == 0 {
            return (Vec::new(), 1);
        }
        let len = b - a;
        let per = len.div_ceil(n as u64).max(1);
        let used = len.div_ceil(per) as usize;
        let mut out: Vec<Option<Cell>> = vec![None; used];
        for (r, c) in self.runs_in(a..b) {
            let first = ((r.start - a) / per) as usize;
            let last = ((r.end - 1 - a) / per) as usize;
            for slot in &mut out[first..=last.min(used - 1)] {
                if slot.is_none_or(|s| c.severity() > s.severity()) {
                    *slot = Some(c);
                }
            }
        }
        (
            out.into_iter()
                .map(|c| c.unwrap_or(Cell::Untried))
                .collect(),
            per,
        )
    }

    /// One line for screen readers and the status line.
    pub fn summary(&self) -> String {
        let c = self.counts();
        let total = self.len().max(1);
        let read = c[Cell::Good.index()] + c[Cell::Recovered.index()];
        let mut parts = vec![format!("{:.1}% read", read as f64 * 100.0 / total as f64)];
        for cell in [Cell::Recovered, Cell::Pending, Cell::Bad, Cell::Untried] {
            let n = c[cell.index()];
            if n > 0 {
                parts.push(format!(
                    "{} {}",
                    crate::human::count(n),
                    cell.label().to_lowercase()
                ));
            }
        }
        parts.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_splits_and_merges() {
        let mut m = SectorMap::new(0..100, 2048);
        m.set(10..20, Cell::Good);
        m.set(20..30, Cell::Good);
        assert_eq!(m.runs(), 3);
        assert_eq!(m.get(15), Some(Cell::Good));
        assert_eq!(m.get(30), Some(Cell::Untried));
        m.set(15..25, Cell::Bad);
        assert_eq!(m.counts()[Cell::Bad.index()], 10);
        m.set(0..100, Cell::Good);
        assert_eq!(m.runs(), 1);
        m.set(90..200, Cell::Bad);
        assert_eq!(m.counts()[Cell::Bad.index()], 10);
        assert_eq!(m.get(100), None);
    }

    #[test]
    fn random_sets_keep_the_map_consistent() {
        let mut m = SectorMap::new(0..1000, 2048);
        let mut shadow = vec![Cell::Untried; 1000];
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..2000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let a = x % 1000;
            let b = a + (x >> 20) % 50;
            let c = Cell::ALL[(x >> 40) as usize % 6];
            m.set(a..b, c);
            for s in &mut shadow[a as usize..(b as usize).min(1000)] {
                *s = c;
            }
        }
        for (i, c) in shadow.iter().enumerate() {
            assert_eq!(m.get(i as u64), Some(*c), "sector {i}");
        }
        assert_eq!(m.counts().iter().sum::<u64>(), 1000);
        // Neighbouring runs never share a state.
        let runs: Vec<_> = m.runs_in(0..1000).collect();
        for w in runs.windows(2) {
            assert_ne!(w[0].1, w[1].1);
            assert_eq!(w[0].0.end, w[1].0.start);
        }
    }

    #[test]
    fn buckets_show_the_worst_state() {
        let mut m = SectorMap::new(0..1000, 2048);
        m.set(0..1000, Cell::Good);
        m.set(555..556, Cell::Bad);
        m.set(800..810, Cell::Pending);
        let (cells, per) = m.buckets(0..1000, 10);
        assert_eq!(per, 100);
        assert_eq!(cells.len(), 10);
        assert_eq!(cells[5], Cell::Bad);
        assert_eq!(cells[8], Cell::Pending);
        assert_eq!(cells[0], Cell::Good);
        // More cells than sectors: one sector per cell.
        let (cells, per) = m.buckets(550..560, 64);
        assert_eq!((cells.len(), per), (10, 1));
        assert_eq!(cells[5], Cell::Bad);
        // Uneven split: the last cell is short.
        let (cells, per) = m.buckets(0..1000, 7);
        assert_eq!(per, 143);
        assert_eq!(cells.len(), 7);
        assert!(m.buckets(2000..3000, 7).0.is_empty());
        assert!(m.buckets(0..10, 0).0.is_empty());
    }

    #[test]
    fn mapfiles_become_sectors() {
        let text = "# test\n0x0 + 1\n0x0 0x1000 +\n0x1000 0x800 -\n0x1800 0x1000 ?\n";
        let m = Mapfile::parse(text).unwrap();
        let s = SectorMap::from_mapfile(&m, 2048);
        assert_eq!(s.range(), 0..5);
        assert_eq!(s.get(0), Some(Cell::Good));
        assert_eq!(s.get(1), Some(Cell::Good));
        assert_eq!(s.get(2), Some(Cell::Bad));
        assert_eq!(s.get(3), Some(Cell::Untried));
        assert!(s.summary().contains("40.0% read"));
    }
}
