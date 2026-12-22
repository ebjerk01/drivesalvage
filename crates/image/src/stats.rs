// SPDX-License-Identifier: GPL-3.0-or-later
//! Statistics over a ddrescue mapfile: totals per status, bad areas, error clusters
//! and a compact text heat map.
//!
//! # Provenance
//!
//! Written from the public GNU ddrescue manual, version 1.30 (1 January 2026):
//! - chapter 5, "Meaning of ddrescue's screen output": the definitions of
//!   non-tried, rescued, pct rescued, tried (non-trimmed + non-scraped +
//!   bad-sector), non-trimmed, non-scraped, bad-sector and bad areas ("number of
//!   separate bad-sector blocks"; non-trimmed and non-scraped blocks are not bad
//!   areas);
//! - chapter 8, "Mapfile structure": the block status characters, reused as the
//!   heat map symbols;
//! - chapter 4, "Algorithm": the order in which a sector moves through the states,
//!   which sets the "worst status" order (see [`BlockStatus::severity`]).
//!
//! Error clusters and the heat map are drivesalvage's own summaries; ddrescue does
//! not define them.

use std::fmt::Write as _;

use serde::Serialize;

use crate::mapfile::{BlockStatus, CurrentStatus, Mapfile};

/// Bytes and block count for one status.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusTotal {
    /// The status.
    pub status: BlockStatus,
    /// Its mapfile character.
    pub symbol: char,
    /// Total bytes in blocks with this status.
    pub bytes: u64,
    /// Number of blocks with this status.
    pub blocks: u64,
    /// Share of the domain, 0 to 100.
    pub percent: f64,
}

/// Totals over a mapfile, named after the fields of ddrescue's screen output.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MapStats {
    /// Start of the first block.
    pub domain_start: u64,
    /// End of the last block.
    pub domain_end: u64,
    /// Bytes covered by the block list.
    pub domain_size: u64,
    /// The mapfile's status line.
    pub current: CurrentStatus,
    /// Bytes in finished blocks (`rescued`).
    pub rescued: u64,
    /// Bytes in non-tried blocks.
    pub non_tried: u64,
    /// Bytes in non-trimmed blocks.
    pub non_trimmed: u64,
    /// Bytes in non-scraped blocks.
    pub non_scraped: u64,
    /// Bytes in bad-sector blocks (total error size).
    pub bad_sector: u64,
    /// Tried but not rescued: non-trimmed + non-scraped + bad-sector.
    pub tried: u64,
    /// `rescued` as a share of the domain, 0 to 100.
    pub rescued_percent: f64,
    /// Number of separate bad-sector areas. Adjacent bad-sector blocks count once.
    pub bad_areas: u64,
    /// Number of blocks in the mapfile.
    pub blocks: u64,
    /// Per-status totals, best status first.
    pub by_status: Vec<StatusTotal>,
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

impl MapStats {
    /// Compute totals in one pass over the blocks.
    pub fn compute(map: &Mapfile) -> Self {
        let mut bytes = [0u64; 5];
        let mut counts = [0u64; 5];
        let mut bad_areas = 0;
        let mut prev_bad = false;
        for b in &map.blocks {
            let i = usize::from(b.status.severity());
            bytes[i] += b.size;
            counts[i] += 1;
            let bad = b.status == BlockStatus::BadSector;
            if bad && !prev_bad {
                bad_areas += 1;
            }
            prev_bad = bad;
        }
        let domain_size = map.domain_size();
        let get = |s: BlockStatus| bytes[usize::from(s.severity())];
        let by_status = BlockStatus::ALL
            .iter()
            .map(|&s| StatusTotal {
                status: s,
                symbol: s.as_char(),
                bytes: get(s),
                blocks: counts[usize::from(s.severity())],
                percent: percent(get(s), domain_size),
            })
            .collect();
        let rescued = get(BlockStatus::Finished);
        let (non_trimmed, non_scraped, bad_sector) = (
            get(BlockStatus::NonTrimmed),
            get(BlockStatus::NonScraped),
            get(BlockStatus::BadSector),
        );
        MapStats {
            domain_start: map.domain_start(),
            domain_end: map.domain_end(),
            domain_size,
            current: map.current,
            rescued,
            non_tried: get(BlockStatus::NonTried),
            non_trimmed,
            non_scraped,
            bad_sector,
            tried: non_trimmed + non_scraped + bad_sector,
            rescued_percent: percent(rescued, domain_size),
            bad_areas,
            blocks: map.blocks.len() as u64,
            by_status,
        }
    }
}

/// Settings for [`ClusterReport::compute`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClusterOptions {
    /// Areas separated by at most this many bytes of other statuses are merged.
    pub max_gap: u64,
    /// How many of the largest clusters to report.
    pub top: usize,
    /// Statuses that count as "problem" areas.
    pub statuses: Vec<BlockStatus>,
}

impl Default for ClusterOptions {
    /// Merge every unfinished status across gaps of up to 1 MiB and report the ten
    /// largest clusters. 1 MiB is 16 of ddrescue's default 64 KiB clusters (manual
    /// chapter 6, `--cluster-size`): errors that close together usually share a
    /// cause, such as a scratch or a weak head zone.
    fn default() -> Self {
        ClusterOptions {
            max_gap: 1 << 20,
            top: 10,
            statuses: vec![
                BlockStatus::NonTried,
                BlockStatus::NonTrimmed,
                BlockStatus::NonScraped,
                BlockStatus::BadSector,
            ],
        }
    }
}

/// A run of problem areas merged across small gaps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorCluster {
    /// Start of the first problem block.
    pub start: u64,
    /// End of the last problem block.
    pub end: u64,
    /// Bytes in problem blocks inside the cluster (gaps excluded).
    pub problem_bytes: u64,
    /// Bytes in bad-sector blocks inside the cluster.
    pub bad_sector_bytes: u64,
    /// Number of problem blocks merged.
    pub blocks: u64,
    /// Worst status inside the cluster.
    pub worst: BlockStatus,
}

impl ErrorCluster {
    /// Span from start to end, gaps included.
    pub fn span(&self) -> u64 {
        self.end - self.start
    }
}

/// Error clusters, largest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClusterReport {
    /// The options used.
    pub options: ClusterOptions,
    /// Number of clusters found.
    pub total_clusters: u64,
    /// The largest clusters by `problem_bytes` (ties: lower start first).
    pub largest: Vec<ErrorCluster>,
}

impl ClusterReport {
    /// Merge problem blocks that lie within `max_gap` bytes of each other.
    pub fn compute(map: &Mapfile, options: &ClusterOptions) -> Self {
        let mut clusters: Vec<ErrorCluster> = Vec::new();
        for b in map
            .blocks
            .iter()
            .filter(|b| options.statuses.contains(&b.status))
        {
            let bad = if b.status == BlockStatus::BadSector {
                b.size
            } else {
                0
            };
            match clusters.last_mut() {
                Some(c) if b.pos.saturating_sub(c.end) <= options.max_gap => {
                    c.end = b.end();
                    c.problem_bytes += b.size;
                    c.bad_sector_bytes += bad;
                    c.blocks += 1;
                    if b.status.severity() > c.worst.severity() {
                        c.worst = b.status;
                    }
                }
                _ => clusters.push(ErrorCluster {
                    start: b.pos,
                    end: b.end(),
                    problem_bytes: b.size,
                    bad_sector_bytes: bad,
                    blocks: 1,
                    worst: b.status,
                }),
            }
        }
        let total_clusters = clusters.len() as u64;
        clusters.sort_by(|a, b| {
            b.problem_bytes
                .cmp(&a.problem_bytes)
                .then(a.start.cmp(&b.start))
        });
        clusters.truncate(options.top);
        ClusterReport {
            options: options.clone(),
            total_clusters,
            largest: clusters,
        }
    }
}

/// One legend entry of the heat map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LegendEntry {
    /// Symbol drawn.
    pub symbol: char,
    /// What it means.
    pub meaning: &'static str,
}

/// A text heat map: the domain split into equal buckets, one character each,
/// showing the worst status found in the bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeatMap {
    /// Start of the domain.
    pub domain_start: u64,
    /// End of the domain.
    pub domain_end: u64,
    /// One symbol per bucket, using the mapfile status characters.
    pub cells: String,
    /// Symbols used, best first.
    pub legend: Vec<LegendEntry>,
}

impl HeatMap {
    /// Build a heat map with up to `buckets` cells. Fewer cells are produced when the
    /// domain has fewer bytes than `buckets`, so every cell covers at least one byte.
    pub fn compute(map: &Mapfile, buckets: usize) -> Self {
        let start = map.domain_start();
        let size = map.domain_size();
        let n = (buckets as u64).min(size);
        let mut cells = String::with_capacity(n as usize);
        let mut j = 0;
        for i in 0..n {
            let (b0, b1) = bucket_bounds(start, size, n, i);
            while j < map.blocks.len() && map.blocks[j].end() <= b0 {
                j += 1;
            }
            let mut worst = BlockStatus::Finished;
            for b in map.blocks[j..].iter().take_while(|b| b.pos < b1) {
                if b.status.severity() > worst.severity() {
                    worst = b.status;
                }
            }
            cells.push(worst.as_char());
        }
        HeatMap {
            domain_start: start,
            domain_end: map.domain_end(),
            cells,
            legend: BlockStatus::ALL
                .iter()
                .map(|s| LegendEntry {
                    symbol: s.as_char(),
                    meaning: s.description(),
                })
                .collect(),
        }
    }

    /// Number of cells.
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// Whether the map has no cells (empty domain).
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Byte range `[start, end)` covered by cell `i`.
    pub fn cell_range(&self, i: usize) -> (u64, u64) {
        let size = self.domain_end - self.domain_start;
        bucket_bounds(self.domain_start, size, self.cells.len() as u64, i as u64)
    }

    /// Render as rows of `width` cells, each prefixed with its starting offset, then
    /// a scale line and the legend.
    pub fn render(&self, width: usize) -> String {
        let width = width.max(1);
        let mut out = String::new();
        let chars: Vec<char> = self.cells.chars().collect();
        for (row, chunk) in chars.chunks(width).enumerate() {
            let (offset, _) = self.cell_range(row * width);
            let line: String = chunk.iter().collect();
            let _ = writeln!(out, "0x{offset:012X} |{line}|");
        }
        if !self.is_empty() {
            let size = self.domain_end - self.domain_start;
            let per = size / self.cells.len() as u64;
            let _ = writeln!(out, "1 cell = about {} ({per} bytes)", human_bytes(per));
        }
        out.push_str("legend:");
        for e in &self.legend {
            let _ = write!(out, "  {} {}", e.symbol, e.meaning);
        }
        out.push('\n');
        out
    }
}

/// `[start, end)` of bucket `i` when `size` bytes are split into `n` buckets.
fn bucket_bounds(start: u64, size: u64, n: u64, i: u64) -> (u64, u64) {
    if n == 0 {
        return (start, start);
    }
    let at = |k: u64| start + (u128::from(size) * u128::from(k) / u128::from(n)) as u64;
    (at(i), at(i + 1))
}

/// Format a byte count with SI prefixes, as ddrescue does by default (manual
/// chapter 6, `--binary-prefixes`).
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 7] = ["B", "kB", "MB", "GB", "TB", "PB", "EB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u + 1 < UNITS.len() {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Everything `map stats` reports, in one serialisable value.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MapReport {
    /// Totals.
    pub stats: MapStats,
    /// Error clusters.
    pub clusters: ClusterReport,
    /// Heat map.
    pub heatmap: HeatMap,
}

impl MapReport {
    /// Compute all three summaries.
    pub fn build(map: &Mapfile, clusters: &ClusterOptions, heatmap_buckets: usize) -> Self {
        MapReport {
            stats: MapStats::compute(map),
            clusters: ClusterReport::compute(map, clusters),
            heatmap: HeatMap::compute(map, heatmap_buckets),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_cover_domain_exactly() {
        for (size, n) in [(10u64, 3u64), (7, 7), (1 << 40, 80), (u64::MAX, 64)] {
            let mut prev = 5;
            for i in 0..n {
                let (a, b) = bucket_bounds(5, size.min(u64::MAX - 5), n, i);
                assert_eq!(a, prev);
                assert!(b > a);
                prev = b;
            }
            assert_eq!(prev, 5 + size.min(u64::MAX - 5));
        }
    }

    #[test]
    fn human() {
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1500), "1.5 kB");
        assert_eq!(human_bytes(6_001_175_126_016), "6.0 TB");
    }
}
