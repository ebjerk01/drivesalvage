// SPDX-License-Identifier: GPL-3.0-or-later
//! The sector map model behind the live map widget: which parts of a medium
//! are read, unreadable, waiting for a retry or not tried yet.
//!
//! Provenance: original code. The model is deliberately independent of where
//! its data comes from: a GNU ddrescue mapfile ([`SectorMap::from_mapfile`],
//! status characters as in the GNU ddrescue manual, chapter 8), the optical
//! reader's events ([`OpticalFeed`]), or compact map deltas from a progress
//! stream ([`Delta`], applied with [`SectorMap::apply`]).

use std::collections::BTreeMap;
use std::ops::Range;

use drivesalvage::optical::Event;
use drivesalvage_image::{BlockStatus, Mapfile};

/// The state of one unit (sector or byte) of the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Cell {
    /// Read on the first try.
    Good,
    /// Failed at first, read by a later attempt.
    Recovered,
    /// Not read yet.
    Untried,
    /// Failed; more attempts are planned (ddrescue non-trimmed / non-scraped,
    /// an optical sector with passes left).
    Pending,
    /// Failed every attempt so far.
    Bad,
    /// Between two sessions of a multi-session CD (lead-out, lead-in,
    /// pregap): no data, never read.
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

    /// The legend text.
    pub fn label(self) -> &'static str {
        match self {
            Cell::Good => "Read",
            Cell::Recovered => "Read on retry",
            Cell::Untried => "Not tried yet",
            Cell::Pending => "Failed, retry pending",
            Cell::Bad => "Unreadable",
            Cell::Gap => "Between sessions (no data)",
        }
    }

    /// RGB colour (0..1), readable on light and dark backgrounds.
    pub fn rgb(self) -> (f64, f64, f64) {
        match self {
            Cell::Good => (0.20, 0.65, 0.38),
            Cell::Recovered => (0.38, 0.78, 0.86),
            Cell::Untried => (0.55, 0.55, 0.58),
            Cell::Pending => (0.93, 0.66, 0.10),
            Cell::Bad => (0.86, 0.17, 0.20),
            Cell::Gap => (0.66, 0.62, 0.82),
        }
    }

    /// The state of a ddrescue block status.
    pub fn from_block(s: BlockStatus) -> Cell {
        match s {
            BlockStatus::Finished => Cell::Good,
            BlockStatus::NonTried => Cell::Untried,
            BlockStatus::NonTrimmed | BlockStatus::NonScraped => Cell::Pending,
            BlockStatus::BadSector => Cell::Bad,
        }
    }

    fn index(self) -> usize {
        Cell::ALL.iter().position(|c| *c == self).unwrap_or(0)
    }
}

/// What one line of the engine's map feed (docs/PROGRESS.md) changes.
#[derive(Debug, Clone, PartialEq)]
pub enum FeedChange {
    /// A full snapshot: replace the map.
    Reset(SectorMap),
    /// Changes to the current map.
    Deltas(Vec<Delta>),
}

/// Reads `{"type":"map"}` lines of `--progress jsonl` into sector-map
/// changes, shown in `sector`-byte units for `unit: byte` feeds.
#[derive(Debug, Clone)]
pub struct FeedReader {
    sector: u64,
    /// Bytes per map unit of the current stream (1 for byte feeds).
    div: u64,
    started: bool,
}

impl FeedReader {
    pub fn new(sector: u64) -> FeedReader {
        FeedReader {
            sector: sector.max(1),
            div: 1,
            started: false,
        }
    }

    /// Whether a full snapshot has arrived (the feed is live).
    pub fn live(&self) -> bool {
        self.started
    }

    fn cell(c: char) -> Option<Cell> {
        Some(match c {
            '+' => Cell::Good,
            '?' => Cell::Untried,
            '-' => Cell::Bad,
            '*' | '/' | 'M' => Cell::Pending,
            _ => return None,
        })
    }

    fn units(&self, start: i64, count: i64, cell: Cell) -> Option<Delta> {
        let (s, e) = (start.max(0) as u64, (start.max(0) + count.max(0)) as u64);
        let d = self.div;
        let (s, e) = if cell == Cell::Good && d > 1 {
            (s.div_ceil(d), e / d)
        } else {
            (s / d, e.div_ceil(d))
        };
        (s < e).then_some(Delta {
            start: s,
            end: e,
            cell,
        })
    }

    /// One line of the feed; `None` for other lines (and hostile input).
    pub fn line(&mut self, line: &str) -> Option<FeedChange> {
        let (full, runs) = drivesalvage::mapfeed::parse_line(line)?;
        let deltas = |me: &FeedReader| -> Vec<Delta> {
            runs.iter()
                .filter_map(|&(s, n, c)| me.units(s, n, FeedReader::cell(c)?))
                .collect()
        };
        if full {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            let byte = v["unit"] == "byte";
            self.div = if byte { self.sector } else { 1 };
            let unit_bytes = if byte {
                self.sector
            } else {
                v["sector_size"].as_u64().unwrap_or(2048)
            };
            let first = v["first"].as_i64()?.max(0) as u64 / self.div;
            let end = (v["end"].as_i64()?.max(0) as u64).div_ceil(self.div);
            let mut map = SectorMap::new(first..end, unit_bytes, "sector");
            map.apply(&deltas(self));
            self.started = true;
            Some(FeedChange::Reset(map))
        } else if self.started {
            Some(FeedChange::Deltas(deltas(self)))
        } else {
            None
        }
    }
}

/// One change to the map: units `[start, end)` are now `cell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    pub start: u64,
    pub end: u64,
    pub cell: Cell,
}

/// One cell of the drawn grid: the units it covers and what they hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bucket {
    pub range: Range<u64>,
    /// Units per state, in [`Cell::ALL`] order.
    pub counts: [u64; 6],
}

impl Bucket {
    /// The state shown: the worst one present, so a single unreadable sector
    /// among thousands stays visible.
    pub fn shown(&self) -> Cell {
        [
            Cell::Bad,
            Cell::Pending,
            Cell::Untried,
            Cell::Recovered,
            Cell::Good,
            Cell::Gap,
        ]
        .into_iter()
        .find(|c| self.counts[c.index()] > 0)
        .unwrap_or(Cell::Untried)
    }
}

/// A map of `[start, end)` in some unit (sectors for discs, bytes for disk
/// images), as runs of equal state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectorMap {
    start: u64,
    end: u64,
    /// Bytes per unit, for display (2048 or 2352 for disc sectors, 1 for a
    /// ddrescue mapfile).
    pub unit_bytes: u64,
    /// What a unit is called in tooltips ("sector", "byte").
    pub unit_name: &'static str,
    /// Run start -> (run end, state). Covers `[start, end)` without gaps.
    runs: BTreeMap<u64, (u64, Cell)>,
    /// Where the reader is (for the position marker), when known.
    pub position: Option<u64>,
}

impl SectorMap {
    /// A map of `range`, all untried.
    pub fn new(range: Range<u64>, unit_bytes: u64, unit_name: &'static str) -> Self {
        let mut runs = BTreeMap::new();
        if range.start < range.end {
            runs.insert(range.start, (range.end, Cell::Untried));
        }
        SectorMap {
            start: range.start,
            end: range.end.max(range.start),
            unit_bytes,
            unit_name,
            runs,
            position: None,
        }
    }

    /// From a ddrescue mapfile (positions in bytes). Shown in `sector`-byte
    /// sectors when `sector` is given, else in bytes.
    pub fn from_mapfile(m: &Mapfile, sector: Option<u64>) -> Self {
        let div = sector.filter(|s| *s > 0).unwrap_or(1);
        let (unit_bytes, name) = if div > 1 {
            (div, "sector")
        } else {
            (1, "byte")
        };
        let start = m.blocks.first().map_or(0, |b| b.pos / div);
        let end = m.blocks.last().map_or(0, |b| b.end().div_ceil(div));
        let mut map = SectorMap::new(start..end, unit_bytes, name);
        for b in &m.blocks {
            // Round outwards so a partial bad sector shows as bad.
            let s = b.pos / div;
            let e = b.end().div_ceil(div);
            let cell = Cell::from_block(b.status);
            if cell == Cell::Good && div > 1 {
                // Only whole sectors count as read.
                let s = b.pos.div_ceil(div);
                let e = b.end() / div;
                if s < e {
                    map.set(s..e, cell);
                }
            } else {
                map.set(s..e, cell);
            }
        }
        // Where the reader is, unless the mapfile says it has finished or
        // nothing is left to read (a final map of a backup).
        let open = map.count(Cell::Untried) + map.count(Cell::Pending) > 0;
        map.position = (open && m.current.phase != drivesalvage_image::Phase::Finished)
            .then_some(m.current.pos / div);
        map
    }

    /// The mapped range.
    pub fn range(&self) -> Range<u64> {
        self.start..self.end
    }

    /// Whether the map covers nothing.
    pub fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    /// The state of one unit (`None` outside the map).
    pub fn get(&self, unit: u64) -> Option<Cell> {
        let (_, &(end, cell)) = self.runs.range(..=unit).next_back()?;
        (unit < end).then_some(cell)
    }

    /// Set `range` (clipped to the map) to `cell`.
    pub fn set(&mut self, range: Range<u64>, cell: Cell) {
        let s = range.start.max(self.start);
        let e = range.end.min(self.end);
        if s >= e {
            return;
        }
        self.split(s);
        self.split(e);
        let inside: Vec<u64> = self.runs.range(s..e).map(|(k, _)| *k).collect();
        for k in inside {
            self.runs.remove(&k);
        }
        self.runs.insert(s, (e, cell));
        // Merge with equal neighbours.
        let mut first = s;
        if let Some((&ps, &(pe, pc))) = self.runs.range(..s).next_back() {
            if pe == s && pc == cell {
                self.runs.remove(&s);
                self.runs.insert(ps, (e, cell));
                first = ps;
            }
        }
        if let Some(&(ne, nc)) = self.runs.get(&e) {
            if nc == cell {
                self.runs.remove(&e);
                if let Some(r) = self.runs.get_mut(&first) {
                    r.0 = ne;
                }
            }
        }
    }

    /// Make `at` a run boundary.
    fn split(&mut self, at: u64) {
        if let Some((&s, &(e, c))) = self.runs.range(..at).next_back() {
            if at < e {
                self.runs.insert(s, (at, c));
                self.runs.insert(at, (e, c));
            }
        }
    }

    /// Apply changes in order.
    pub fn apply(&mut self, deltas: &[Delta]) {
        for d in deltas {
            self.set(d.start..d.end, d.cell);
        }
    }

    /// Units per state, in [`Cell::ALL`] order.
    pub fn counts(&self) -> [u64; 6] {
        let mut c = [0; 6];
        for (s, (e, cell)) in &self.runs {
            c[cell.index()] += e - s;
        }
        c
    }

    /// Units in state `cell`.
    pub fn count(&self, cell: Cell) -> u64 {
        self.counts()[cell.index()]
    }

    /// Number of runs (for tests and diagnostics).
    pub fn runs(&self) -> usize {
        self.runs.len()
    }

    /// The runs of one state, as ranges.
    pub fn ranges(&self, cell: Cell) -> Vec<Range<u64>> {
        self.runs
            .iter()
            .filter(|(_, (_, c))| *c == cell)
            .map(|(s, (e, _))| *s..*e)
            .collect()
    }

    /// Split the map into `n` equal buckets for drawing.
    pub fn buckets(&self, n: usize) -> Vec<Bucket> {
        let len = self.end - self.start;
        if n == 0 || len == 0 {
            return Vec::new();
        }
        let n = (n as u64).min(len);
        let edge = |i: u64| self.start + (u128::from(len) * u128::from(i) / u128::from(n)) as u64;
        let mut out: Vec<Bucket> = (0..n)
            .map(|i| Bucket {
                range: edge(i)..edge(i + 1),
                counts: [0; 6],
            })
            .collect();
        for (&s, &(e, cell)) in &self.runs {
            // First bucket that holds `s`.
            let mut i = ((u128::from(s - self.start) * u128::from(n)) / u128::from(len)) as usize;
            while i < out.len() && out[i].range.start < e {
                let b = &mut out[i];
                let lo = b.range.start.max(s);
                let hi = b.range.end.min(e);
                if lo < hi {
                    b.counts[cell.index()] += hi - lo;
                }
                i += 1;
            }
        }
        out
    }

    /// One-line summary for screen readers and the status line.
    pub fn summary(&self) -> String {
        let c = self.counts();
        let total = (self.end - self.start).max(1) as f64;
        Cell::ALL
            .iter()
            .zip(c)
            .filter(|(_, n)| *n > 0)
            .map(|(cell, n)| format!("{}: {:.1}%", cell.label(), n as f64 * 100.0 / total))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Turns the optical reader's events into map changes. Sectors that fail are
/// [`Cell::Pending`] while passes remain and [`Cell::Bad`] in the last pass
/// (and at [`OpticalFeed::finish`]); a sector that failed before and reads
/// now is [`Cell::Recovered`].
#[derive(Debug, Clone)]
pub struct OpticalFeed {
    passes: u32,
    chunk: i64,
    start: i64,
    pass: u32,
    last: Option<i64>,
    failed: Vec<i64>,
    /// Sectors that failed in an earlier pass and are not read yet.
    pending: std::collections::BTreeSet<i64>,
}

impl OpticalFeed {
    /// For a read of `passes` passes in chunks of `chunk` sectors (forward
    /// chunks end at multiples of it) of a range starting at `start`.
    pub fn new(passes: u32, chunk: u32, start: i64) -> Self {
        OpticalFeed {
            passes: passes.max(1),
            chunk: i64::from(chunk.max(1)),
            start,
            pass: 1,
            last: None,
            failed: Vec::new(),
            pending: Default::default(),
        }
    }

    /// Start from a map of an earlier read: its unread sectors are pending.
    pub fn seed(&mut self, map: &SectorMap) {
        for c in [Cell::Pending, Cell::Bad] {
            for r in map.ranges(c) {
                self.pending.extend(r.start as i64..r.end as i64);
            }
        }
    }

    /// The changes one event makes (positions are LBAs; negative LBAs are
    /// outside every map and dropped).
    pub fn event(&mut self, e: &Event) -> Vec<Delta> {
        match e {
            Event::PassStart { pass, .. } => {
                self.pass = *pass;
                self.last = None;
                self.failed.clear();
                Vec::new()
            }
            Event::Failed { lba, .. } => {
                self.failed.push(*lba);
                Vec::new()
            }
            Event::Progress { lba, .. } => {
                let lba = *lba;
                // A retry reads one sector that failed before; a forward
                // chunk ends at `lba` and starts at the chunk boundary (or
                // after the previous chunk, or at the range start).
                let first = if self.pending.contains(&lba) {
                    lba
                } else {
                    let mut f = lba - lba.rem_euclid(self.chunk);
                    if let Some(p) = self.last.filter(|p| *p < lba) {
                        f = f.max(p + 1);
                    }
                    f.max(self.start).min(lba)
                };
                self.last = Some(lba);
                let fail_cell = if self.pass >= self.passes {
                    Cell::Bad
                } else {
                    Cell::Pending
                };
                let mut out = Vec::new();
                let mut run: Option<(i64, Cell)> = None;
                let push = |out: &mut Vec<Delta>, s: i64, e: i64, c: Cell| {
                    if e > 0 {
                        out.push(Delta {
                            start: s.max(0) as u64,
                            end: e as u64,
                            cell: c,
                        });
                    }
                };
                for l in first..=lba {
                    let cell = if self.failed.contains(&l) {
                        self.pending.insert(l);
                        fail_cell
                    } else if self.pending.remove(&l) {
                        Cell::Recovered
                    } else {
                        Cell::Good
                    };
                    match run {
                        Some((_, c)) if c == cell => {}
                        Some((s, c)) => {
                            push(&mut out, s, l, c);
                            run = Some((l, cell));
                        }
                        None => run = Some((l, cell)),
                    }
                }
                if let Some((s, c)) = run {
                    push(&mut out, s, lba + 1, c);
                }
                self.failed.retain(|f| *f > lba);
                out
            }
            Event::PassEnd(_) => Vec::new(),
        }
    }

    /// The read ended: what is still unread is unreadable.
    pub fn finish(&mut self) -> Vec<Delta> {
        let mut out: Vec<Delta> = Vec::new();
        for &l in &self.pending {
            if l < 0 {
                continue;
            }
            let l = l as u64;
            match out.last_mut() {
                Some(d) if d.end == l => d.end = l + 1,
                _ => out.push(Delta {
                    start: l,
                    end: l + 1,
                    cell: Cell::Bad,
                }),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_engine_map_feed_drives_the_map() {
        let mut f = FeedReader::new(512);
        assert!(f.line(r#"{"type":"progress"}"#).is_none());
        // Deltas before a snapshot are ignored.
        assert!(f
            .line(r#"{"type":"map","v":1,"seq":1,"unit":"byte","first":0,"end":8192,"sector_size":512,"full":false,"runs":[[0,512,"+"]]}"#)
            .is_none());
        let Some(FeedChange::Reset(mut m)) = f.line(
            r#"{"type":"map","v":1,"seq":0,"unit":"byte","first":0,"end":8192,"sector_size":512,"full":true,"runs":[[0,8192,"?"]]}"#,
        ) else {
            panic!("no reset")
        };
        assert!(f.live());
        assert_eq!(m.range(), 0..16);
        assert_eq!(m.count(Cell::Untried), 16);
        let Some(FeedChange::Deltas(d)) = f.line(
            r#"{"type":"map","v":1,"seq":1,"unit":"byte","first":0,"end":8192,"sector_size":512,"full":false,"runs":[[0,1000,"+"],[1000,600,"-"],[4096,512,"*"]]}"#,
        ) else {
            panic!("no deltas")
        };
        m.apply(&d);
        // 0..1000 bytes: one whole good sector; the bad run spans sectors 1..4.
        assert_eq!(m.get(0), Some(Cell::Good));
        assert_eq!(m.get(1), Some(Cell::Bad));
        assert_eq!(m.get(3), Some(Cell::Bad));
        assert_eq!(m.get(8), Some(Cell::Pending));
        assert_eq!(m.get(9), Some(Cell::Untried));
        // Optical feeds are in sectors already.
        let mut o = FeedReader::new(512);
        let Some(FeedChange::Reset(m)) = o.line(
            r#"{"type":"map","v":1,"seq":0,"unit":"lba","first":10,"end":20,"sector_size":2048,"full":true,"runs":[[10,10,"M"]]}"#,
        ) else {
            panic!()
        };
        assert_eq!((m.range(), m.unit_bytes), (10..20, 2048));
        assert!(o.line("{not json").is_none());
    }

    #[test]
    fn set_splits_and_merges() {
        let mut m = SectorMap::new(0..100, 2048, "sector");
        m.set(10..20, Cell::Good);
        m.set(20..30, Cell::Good);
        assert_eq!(m.runs(), 3);
        assert_eq!(m.get(15), Some(Cell::Good));
        assert_eq!(m.get(30), Some(Cell::Untried));
        m.set(15..16, Cell::Bad);
        assert_eq!(m.runs(), 5);
        m.set(15..16, Cell::Good);
        assert_eq!(m.runs(), 3);
        m.set(0..100, Cell::Good);
        assert_eq!(m.runs(), 1);
        m.set(90..200, Cell::Bad);
        assert_eq!(m.count(Cell::Bad), 10);
        assert_eq!(m.get(100), None);
        assert_eq!(m.counts().iter().sum::<u64>(), 100);
    }

    #[test]
    fn gaps_between_sessions_are_their_own_state() {
        // Two sessions (0..2138, 13538..15676) and the gap between them.
        let mut m = SectorMap::new(0..15676, 2352, "sector");
        m.set(0..2138, Cell::Good);
        m.set(13538..15676, Cell::Good);
        for g in crate::session_gaps(&[(0, 2138), (13538, 15676)]) {
            m.set(g, Cell::Gap);
        }
        assert_eq!(m.count(Cell::Untried), 0);
        assert_eq!(m.count(Cell::Gap), 11400);
        assert!(
            m.summary().contains("Between sessions (no data): 72.7%"),
            "{}",
            m.summary()
        );
        // A drawn cell that holds read sectors and gap shows Read.
        let b = m.buckets(2);
        assert_eq!(b[0].shown(), Cell::Good);
        assert_eq!(b[1].shown(), Cell::Good);
        assert!(crate::session_gaps(&[(0, 100)]).is_empty());
        assert!(crate::session_gaps(&[(0, 100), (50, 200)]).is_empty());
    }

    #[test]
    fn random_sets_keep_the_map_consistent() {
        let mut m = SectorMap::new(0..1000, 1, "byte");
        let mut model = [Cell::Untried; 1000];
        let mut x = 12345u64;
        for _ in 0..2000 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let s = (x >> 33) % 1000;
            let l = (x >> 20) % 50;
            let c = Cell::ALL[((x >> 8) % 5) as usize];
            m.set(s..s + l, c);
            for v in model.iter_mut().skip(s as usize).take(l as usize) {
                *v = c;
            }
        }
        for (i, c) in model.iter().enumerate() {
            assert_eq!(m.get(i as u64), Some(*c), "unit {i}");
        }
        // Adjacent runs always differ.
        let r: Vec<_> = m.runs.values().map(|(_, c)| *c).collect();
        assert!(r.windows(2).all(|w| w[0] != w[1]));
        assert_eq!(m.counts().iter().sum::<u64>(), 1000);
    }

    #[test]
    fn buckets_show_the_worst_state() {
        let mut m = SectorMap::new(0..1000, 2048, "sector");
        m.set(0..1000, Cell::Good);
        m.set(505..506, Cell::Bad);
        let b = m.buckets(10);
        assert_eq!(b.len(), 10);
        assert_eq!(b[5].shown(), Cell::Bad);
        assert_eq!(b[4].shown(), Cell::Good);
        assert_eq!(
            b.iter().map(|b| b.counts.iter().sum::<u64>()).sum::<u64>(),
            1000
        );
        // More buckets than units.
        assert_eq!(SectorMap::new(0..3, 1, "byte").buckets(100).len(), 3);
        assert!(SectorMap::new(5..5, 1, "byte").buckets(10).is_empty());
    }

    #[test]
    fn mapfile_states() {
        let text = "# test\n0x400 ?\n0x0 0x400 +\n0x400 0x200 -\n0x600 0x200 *\n0x800 0x800 ?\n";
        let m = Mapfile::parse(text).unwrap();
        let s = SectorMap::from_mapfile(&m, Some(512));
        assert_eq!(s.range(), 0..8);
        assert_eq!(s.count(Cell::Good), 2);
        assert_eq!(s.count(Cell::Bad), 1);
        assert_eq!(s.count(Cell::Pending), 1);
        assert_eq!(s.count(Cell::Untried), 4);
        assert_eq!(s.position, Some(2));
        let b = SectorMap::from_mapfile(&m, None);
        assert_eq!(b.range(), 0..0x1000);
        assert_eq!(b.unit_name, "byte");
        assert!(s.summary().contains("Unreadable: 12.5%"));
        // Nothing left to read: no position marker.
        let done = Mapfile::parse("0x0 ?\n0x0 0x400 +\n0x400 0x200 -\n").unwrap();
        assert_eq!(SectorMap::from_mapfile(&done, Some(512)).position, None);
    }

    #[test]
    fn optical_events_become_cells() {
        let mut map = SectorMap::new(0..64, 2048, "sector");
        let mut f = OpticalFeed::new(2, 32, 0);
        let ev = |e: Event, f: &mut OpticalFeed, m: &mut SectorMap| m.apply(&f.event(&e));
        ev(
            Event::PassStart {
                pass: 1,
                forward: 64,
                retries: 0,
            },
            &mut f,
            &mut map,
        );
        let progress = |lba| Event::Progress {
            pass: 1,
            lba,
            done: 0,
            total: 64,
            failed: 0,
        };
        ev(progress(31), &mut f, &mut map);
        ev(
            Event::Failed {
                pass: 1,
                lba: 40,
                sense: None,
            },
            &mut f,
            &mut map,
        );
        ev(progress(63), &mut f, &mut map);
        assert_eq!(map.count(Cell::Good), 63);
        assert_eq!(map.get(40), Some(Cell::Pending));
        ev(
            Event::PassStart {
                pass: 2,
                forward: 0,
                retries: 1,
            },
            &mut f,
            &mut map,
        );
        ev(
            Event::Progress {
                pass: 2,
                lba: 40,
                done: 1,
                total: 1,
                failed: 0,
            },
            &mut f,
            &mut map,
        );
        assert_eq!(map.get(40), Some(Cell::Recovered));
        assert!(f.finish().is_empty());
    }

    #[test]
    fn last_pass_failures_are_bad_and_finish_marks_leftovers() {
        let mut map = SectorMap::new(0..10, 2048, "sector");
        let mut f = OpticalFeed::new(1, 32, 5);
        map.apply(&f.event(&Event::Failed {
            pass: 1,
            lba: 7,
            sense: None,
        }));
        map.apply(&f.event(&Event::Progress {
            pass: 1,
            lba: 9,
            done: 10,
            total: 10,
            failed: 1,
        }));
        // The chunk starts at the range start (5), not at its boundary (0).
        assert_eq!(map.get(9), Some(Cell::Good));
        assert_eq!(map.get(4), Some(Cell::Untried));
        assert_eq!(map.get(7), Some(Cell::Bad));
        assert_eq!(map.count(Cell::Good), 4);
        let mut seeded = OpticalFeed::new(3, 32, 0);
        let mut old = SectorMap::new(0..10, 2048, "sector");
        old.set(2..4, Cell::Bad);
        seeded.seed(&old);
        let d = seeded.finish();
        assert_eq!(
            d,
            vec![Delta {
                start: 2,
                end: 4,
                cell: Cell::Bad
            }]
        );
    }
}
