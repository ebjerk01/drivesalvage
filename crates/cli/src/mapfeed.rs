// SPDX-License-Identifier: GPL-3.0-or-later
//! The live sector-map feed of `--progress jsonl` (docs/PROGRESS.md).
//!
//! A [`MapFeed`] collects state changes of address ranges and writes them as
//! compact JSON lines, at most every `interval` (500 ms by default) and at
//! [`MapFeed::flush`]:
//!
//! ```text
//! {"type":"map","v":1,"seq":0,"unit":"lba","first":0,"end":1000,"sector_size":2048,
//!  "full":true,"runs":[[0,1000,"?"]]}
//! {"type":"map","v":1,"seq":1,"unit":"lba","first":0,"end":1000,"sector_size":2048,
//!  "full":false,"runs":[[0,32,"+"],[32,1,"-"]]}
//! ```
//!
//! Each run is `[start, count, state]`; later lines override earlier ones for
//! the addresses they cover. The first line (`seq` 0) is a full snapshot of
//! `[first, end)`. Within one line runs are sorted and do not overlap.
//!
//! Provenance: original code and format.

use std::collections::BTreeMap;
use std::io::Write;
use std::time::{Duration, Instant};

use crate::optical::{MapObserver, SectorMark};

/// Default time between map lines.
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(500);
/// Most runs in one line; more pending changes are sent in several lines.
pub const MAX_RUNS_PER_LINE: usize = 4096;

/// Paints `[s, e)` with `c` into a map of disjoint intervals `start -> (end, c)`.
pub fn paint(map: &mut BTreeMap<i64, (i64, char)>, s: i64, e: i64, c: char) {
    if e <= s {
        return;
    }
    // A run starting before `s` that reaches into it: cut it (and keep its tail
    // past `e`).
    if let Some((&ps, &(pe, pc))) = map.range(..s).next_back() {
        if pe > s {
            map.insert(ps, (s, pc));
            if pe > e {
                map.insert(e, (pe, pc));
            }
        }
    }
    let inside: Vec<i64> = map.range(s..e).map(|(&k, _)| k).collect();
    for k in inside {
        let (ke, kc) = map.remove(&k).expect("key present");
        if ke > e {
            map.insert(e, (ke, kc));
        }
    }
    // Join equal neighbours.
    let mut start = s;
    let mut end = e;
    if let Some((&ps, &(pe, pc))) = map.range(..s).next_back() {
        if pe == s && pc == c {
            map.remove(&ps);
            start = ps;
        }
    }
    if let Some(&(ne, nc)) = map.get(&e) {
        if nc == c {
            map.remove(&e);
            end = ne;
        }
    }
    map.insert(start, (end, c));
}

/// Writes map lines for one address range.
pub struct MapFeed<W: Write> {
    out: W,
    unit: &'static str,
    first: i64,
    end: i64,
    sector_size: u64,
    pending: BTreeMap<i64, (i64, char)>,
    seq: u64,
    interval: Duration,
    last: Option<Instant>,
}

impl<W: Write> MapFeed<W> {
    /// A feed for `[first, end)` in `unit` (`"lba"` or `"byte"`).
    pub fn new(out: W, unit: &'static str, first: i64, end: i64, sector_size: u64) -> Self {
        MapFeed {
            out,
            unit,
            first,
            end,
            sector_size,
            pending: BTreeMap::new(),
            seq: 0,
            interval: DEFAULT_INTERVAL,
            last: None,
        }
    }

    /// Changes the time between lines (zero: a line per change).
    pub fn with_interval(mut self, d: Duration) -> Self {
        self.interval = d;
        self
    }

    /// Records that `[start, end)` is now in state `c`; writes a line when the
    /// interval has passed (the first line at once).
    pub fn change(&mut self, start: i64, end: i64, c: char) {
        let (s, e) = (start.max(self.first), end.min(self.end));
        paint(&mut self.pending, s, e, c);
        if self.last.is_none_or(|t| t.elapsed() >= self.interval) {
            self.flush();
        }
    }

    /// Writes what is pending. Write errors are ignored: the map is advisory.
    pub fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.last = Some(Instant::now());
        let all: Vec<(i64, (i64, char))> = std::mem::take(&mut self.pending).into_iter().collect();
        for part in all.chunks(MAX_RUNS_PER_LINE) {
            let runs: Vec<serde_json::Value> = part
                .iter()
                .map(|&(s, (e, c))| serde_json::json!([s, e - s, c.to_string()]))
                .collect();
            let line = serde_json::json!({
                "type": "map",
                "v": 1,
                "seq": self.seq,
                "unit": self.unit,
                "first": self.first,
                "end": self.end,
                "sector_size": self.sector_size,
                "full": self.seq == 0,
                "runs": runs,
            });
            self.seq += 1;
            let _ = writeln!(self.out, "{line}");
        }
        let _ = self.out.flush();
    }

    /// Lines written so far.
    pub fn lines(&self) -> u64 {
        self.seq
    }

    /// The writer.
    pub fn into_inner(mut self) -> W {
        self.flush();
        // `self` has a Drop-free layout: move the writer out.
        let MapFeed { out, .. } = self;
        out
    }
}

impl MapFeed<Vec<u8>> {
    /// The lines written to the buffer since the last call.
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }
}

impl<W: Write> MapObserver for MapFeed<W> {
    fn range(&mut self, first: i64, end: i64, sector_size: usize) {
        // A new range: send what is pending, then start over with a full line.
        self.flush();
        self.first = first;
        self.end = end;
        self.sector_size = sector_size as u64;
        self.seq = 0;
        self.last = None;
    }

    fn marks(&mut self, first: i64, marks: &[SectorMark]) {
        let mut i = 0;
        while i < marks.len() {
            let c = marks[i];
            let j = marks[i..]
                .iter()
                .position(|&m| m != c)
                .map_or(marks.len(), |k| i + k);
            self.change(first + i as i64, first + j as i64, c.as_char());
            i = j;
        }
    }
}

/// Runs of a map line: `(start, count, state)`.
pub type MapRuns = Vec<(i64, i64, char)>;

/// Parses one map line back (for consumers and tests): `(full, runs)` with runs
/// as `(start, count, state)`. `None` for anything else, including hostile input.
pub fn parse_line(line: &str) -> Option<(bool, MapRuns)> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v.get("type")?.as_str()? != "map" || v.get("v")?.as_u64()? != 1 {
        return None;
    }
    let full = v.get("full")?.as_bool()?;
    let mut runs = Vec::new();
    for r in v.get("runs")?.as_array()? {
        let r = r.as_array()?;
        let [s, n, c] = r.as_slice() else {
            return None;
        };
        let mut cs = c.as_str()?.chars();
        let ch = cs.next()?;
        if cs.next().is_some() {
            return None;
        }
        runs.push((s.as_i64()?, n.as_i64().filter(|&n| n > 0)?, ch));
    }
    Some((full, runs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(m: &BTreeMap<i64, (i64, char)>) -> Vec<(i64, i64, char)> {
        m.iter().map(|(&s, &(e, c))| (s, e, c)).collect()
    }

    #[test]
    fn paint_overrides_and_joins() {
        let mut m = BTreeMap::new();
        paint(&mut m, 0, 100, '?');
        paint(&mut m, 10, 20, '+');
        assert_eq!(
            collect(&m),
            vec![(0, 10, '?'), (10, 20, '+'), (20, 100, '?')]
        );
        paint(&mut m, 20, 30, '+');
        assert_eq!(
            collect(&m),
            vec![(0, 10, '?'), (10, 30, '+'), (30, 100, '?')]
        );
        paint(&mut m, 5, 95, '-');
        assert_eq!(collect(&m), vec![(0, 5, '?'), (5, 95, '-'), (95, 100, '?')]);
        paint(&mut m, 0, 100, '+');
        assert_eq!(collect(&m), vec![(0, 100, '+')]);
        paint(&mut m, 50, 50, '-');
        assert_eq!(collect(&m), vec![(0, 100, '+')]);
    }

    #[test]
    fn paint_matches_a_cell_model() {
        // Random paints against a per-cell array.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut m = BTreeMap::new();
        let mut cells = vec![' '; 200];
        for _ in 0..2000 {
            let s = (next() % 200) as i64;
            let e = (s + (next() % 40) as i64).min(200);
            let c = ['+', '-', '?', 'M'][(next() % 4) as usize];
            paint(&mut m, s, e, c);
            for i in s..e {
                cells[i as usize] = c;
            }
            let mut back = vec![' '; 200];
            let mut prev: Option<(i64, char)> = None;
            for (&s, &(e, c)) in &m {
                assert!(e > s);
                if let Some((pe, pc)) = prev {
                    assert!(pe <= s);
                    assert!(!(pe == s && pc == c), "neighbours not joined");
                }
                for i in s..e {
                    back[i as usize] = c;
                }
                prev = Some((e, c));
            }
            assert_eq!(back, cells);
        }
    }

    #[test]
    fn feed_writes_full_then_deltas() {
        let mut f =
            MapFeed::new(Vec::new(), "lba", 0, 100, 2048).with_interval(Duration::from_secs(3600));
        f.marks(0, &[SectorMark::Untried; 100]);
        f.marks(
            10,
            &[
                SectorMark::Recovered,
                SectorMark::Recovered,
                SectorMark::Bad,
            ],
        );
        f.marks(50, &[SectorMark::WrongMode]);
        assert_eq!(f.lines(), 1, "held back until the interval");
        let out = String::from_utf8(f.into_inner()).unwrap();
        let lines: Vec<_> = out.lines().map(|l| parse_line(l).unwrap()).collect();
        assert_eq!(lines[0], (true, vec![(0, 100, '?')]));
        assert_eq!(
            lines[1],
            (false, vec![(10, 2, '+'), (12, 1, '-'), (50, 1, 'M')])
        );
    }

    #[test]
    fn hostile_lines_are_refused() {
        let good = r#"{"type":"map","v":1,"full":false,"runs":[[1,2,"+"]]}"#;
        assert!(parse_line(good).is_some());
        for bad in [
            "",
            "{",
            r#"{"type":"map","v":2,"full":false,"runs":[]}"#,
            r#"{"type":"map","v":1,"full":false,"runs":[[1,0,"+"]]}"#,
            r#"{"type":"map","v":1,"full":false,"runs":[[1,2,"++"]]}"#,
            r#"{"type":"map","v":1,"full":false,"runs":[[1,2]]}"#,
            r#"{"type":"progress"}"#,
        ] {
            assert!(parse_line(bad).is_none(), "{bad}");
        }
        // Truncations and bit flips of a valid line never panic.
        let bytes = good.as_bytes();
        for n in 0..bytes.len() {
            let _ = parse_line(&String::from_utf8_lossy(&bytes[..n]));
            for bit in 0..8 {
                let mut b = bytes.to_vec();
                b[n] ^= 1 << bit;
                let _ = parse_line(&String::from_utf8_lossy(&b));
            }
        }
    }
}
