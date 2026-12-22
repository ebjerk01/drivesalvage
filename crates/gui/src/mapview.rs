// SPDX-License-Identifier: GPL-3.0-or-later
//! The view of a [`SectorMap`] in a SectorMap component: the grid size the
//! component reports, the zoomed range, and the cells, legend and texts it
//! shows. Toolkit-free except for producing the Slint models in
//! [`MapView::render`].
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use std::ops::Range;

use crate::human;
use crate::map::{Cell, SectorMap};

/// Zoom factor of one step.
pub const ZOOM: u64 = 8;

#[derive(Debug, Clone, Default)]
pub struct MapView {
    pub cols: usize,
    pub rows: usize,
    /// The shown range; `None` is the whole map.
    pub view: Option<Range<u64>>,
    /// What the last render produced: the cells and sectors per cell.
    pub cells: Vec<Cell>,
    pub per: u64,
    pub start: u64,
}

impl MapView {
    /// The grid size the component has room for.
    pub fn set_geometry(&mut self, cols: i32, rows: i32) -> bool {
        let (c, r) = (cols.clamp(1, 4096) as usize, rows.clamp(1, 4096) as usize);
        let changed = (c, r) != (self.cols, self.rows);
        self.cols = c;
        self.rows = r;
        changed
    }

    pub fn capacity(&self) -> usize {
        (self.cols * self.rows).min(200_000)
    }

    fn range(&self, map: &SectorMap) -> Range<u64> {
        let full = map.range();
        match &self.view {
            Some(v) => v.start.max(full.start)..v.end.min(full.end),
            None => full,
        }
    }

    /// Recompute the cells of `map`.
    pub fn render(&mut self, map: &SectorMap) {
        let r = self.range(map);
        let (cells, per) = map.buckets(r.clone(), self.capacity());
        self.cells = cells;
        self.per = per;
        self.start = r.start;
    }

    /// The sectors of cell `i`.
    pub fn cell_range(&self, i: usize) -> Option<Range<u64>> {
        (i < self.cells.len()).then(|| {
            let a = self.start + i as u64 * self.per;
            a..a + self.per
        })
    }

    /// The cell holding `lba`, if shown.
    pub fn cell_of(&self, lba: u64) -> Option<usize> {
        if lba < self.start || self.per == 0 {
            return None;
        }
        let i = ((lba - self.start) / self.per) as usize;
        (i < self.cells.len()).then_some(i)
    }

    /// Zoom into cell `i`: show `ZOOM` times fewer sectors around it.
    pub fn zoom_in(&mut self, map: &SectorMap, i: usize) -> bool {
        let Some(cell) = self.cell_range(i) else {
            return false;
        };
        let current = self.range(map);
        let len = current.end - current.start;
        let min = self.capacity().max(1) as u64;
        if len <= min {
            return false;
        }
        let new_len = (len / ZOOM).max(min);
        // Stay inside what is shown: zooming in never reveals new sectors.
        let centre = cell.start + (cell.end - cell.start) / 2;
        let mut a = centre.saturating_sub(new_len / 2).max(current.start);
        let b = (a + new_len).min(current.end);
        a = b.saturating_sub(new_len).max(current.start);
        self.view = Some(a..b);
        true
    }

    pub fn zoom_out(&mut self, map: &SectorMap) -> bool {
        let Some(v) = self.view.clone() else {
            return false;
        };
        let full = map.range();
        let len = (v.end - v.start).saturating_mul(ZOOM);
        if len >= full.end - full.start {
            self.view = None;
            return true;
        }
        let centre = v.start + (v.end - v.start) / 2;
        let mut a = centre.saturating_sub(len / 2).max(full.start);
        let b = (a + len).min(full.end);
        a = b.saturating_sub(len).max(full.start);
        self.view = Some(a..b);
        true
    }

    pub fn reset(&mut self) -> bool {
        self.view.take().is_some()
    }

    /// "LBA 0 – 2 138 879 · 1 cell = 1 188 sectors" ("· zoom ×64").
    pub fn scale_text(&self, map: &SectorMap) -> String {
        let r = self.range(map);
        if r.start >= r.end {
            return String::new();
        }
        let mut s = format!(
            "LBA {} – {} · 1 cell = {}",
            human::count(r.start),
            human::count(r.end - 1),
            human::plural(self.per, "sector", "sectors")
        );
        let full = map.len().max(1);
        let shown = (r.end - r.start).max(1);
        if shown < full {
            s.push_str(&format!(" · zoom ×{}", full / shown));
        }
        s
    }

    /// What cell `i` holds, for the status line under the map.
    pub fn describe(&self, map: &SectorMap, i: usize) -> String {
        let Some(r) = self.cell_range(i) else {
            return String::new();
        };
        let r = r.start..r.end.min(map.range().end);
        if r.start >= r.end {
            return String::new();
        }
        let counts = map.counts_in(r.clone());
        let mut parts = Vec::new();
        for c in [
            Cell::Bad,
            Cell::Pending,
            Cell::Recovered,
            Cell::Good,
            Cell::Untried,
            Cell::Gap,
        ] {
            let n = counts[c.index()];
            if n > 0 {
                parts.push(format!("{} {}", human::count(n), c.label().to_lowercase()));
            }
        }
        let span = if r.end - r.start == 1 {
            format!("LBA {}", human::count(r.start))
        } else {
            format!(
                "LBA {} – {}",
                human::count(r.start),
                human::count(r.end - 1)
            )
        };
        let bytes = human::bytes(r.start * map.unit_bytes);
        format!("{span} · at {bytes} · {}", parts.join(", "))
    }

    /// Legend entries with counts (states that never occur on discs without
    /// sessions are left out unless present).
    pub fn legend(map: &SectorMap) -> Vec<(Cell, String, String)> {
        let c = map.counts();
        Cell::ALL
            .iter()
            .filter(|cell| **cell != Cell::Gap || c[cell.index()] > 0)
            .map(|cell| {
                (
                    *cell,
                    cell.label().to_owned(),
                    human::count(c[cell.index()]),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> SectorMap {
        let mut m = SectorMap::new(0..100_000, 2048);
        m.set(0..50_000, Cell::Good);
        m.set(40_000..40_010, Cell::Bad);
        m
    }

    #[test]
    fn renders_zooms_and_describes() {
        let m = map();
        let mut v = MapView::default();
        assert!(v.set_geometry(50, 20));
        assert!(!v.set_geometry(50, 20));
        v.render(&m);
        assert_eq!(v.cells.len(), 1000);
        assert_eq!(v.per, 100);
        assert_eq!(v.cells[400], Cell::Bad);
        assert_eq!(v.cell_of(40_005), Some(400));
        assert!(v.describe(&m, 400).contains("10 unreadable"));
        assert!(v.scale_text(&m).starts_with("LBA 0 – 99"));
        assert!(v.zoom_in(&m, 400));
        v.render(&m);
        assert_eq!(
            v.view.clone().unwrap().end - v.view.clone().unwrap().start,
            12_500
        );
        assert!(v.scale_text(&m).contains("zoom ×8"));
        let bad = v.cell_of(40_005).unwrap();
        assert_eq!(v.cells[bad], Cell::Bad);
        // Zooming stops at one sector per cell.
        while v.zoom_in(&m, bad.min(v.cells.len() - 1)) {
            v.render(&m);
        }
        v.render(&m);
        assert_eq!(v.per, 1);
        assert!(v.zoom_out(&m));
        while v.zoom_out(&m) {}
        assert!(v.view.is_none());
        assert!(!v.reset());
        // Out-of-range cells describe nothing.
        assert_eq!(v.describe(&m, 99_999), "");
        assert_eq!(MapView::legend(&m).len(), 5);
    }

    #[test]
    fn zoom_near_the_edges_stays_inside() {
        let m = map();
        let mut v = MapView::default();
        v.set_geometry(10, 10);
        v.render(&m);
        assert!(v.zoom_in(&m, 99));
        let r = v.view.clone().unwrap();
        assert_eq!(r.end, 100_000);
        v.render(&m);
        assert!(v.zoom_in(&m, 0));
        v.render(&m);
        assert!(v.view.clone().unwrap().start >= r.start);
    }
}
