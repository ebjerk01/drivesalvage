// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-sector merge of many read samples into one best sector.
//!
//! Steps, cheapest first (see the crate documentation for the reasoning):
//!
//! 1. any sample that checks [`CheckResult::Valid`] → Verified;
//! 2. [`SectorCheck::repair`] on each sample with its own C2 erasures → Repaired;
//! 3. byte-wise weighted vote; check the vote, then repair it with the vote's
//!    low-confidence bytes as erasures, then with growing sets of the least
//!    reliable bytes erased (GMD) → Repaired;
//! 4. best-first search over the values the samples disagree on → Searched;
//! 5. otherwise the vote as BestGuess, or NoData.
//!
//! A sector the checker cannot check at all (`Unknown` for every sample, as
//! for CD audio, which has no EDC) is [`SectorStatus::Agreed`] instead when
//! [`MergeConfig::agree_reads`] or more reads without C2 errors are byte for
//! byte identical and no other clean read differs: the agreement rule of
//! secure audio rippers (test and copy).
//!
//! Only `Valid` from the checker ever promotes a sector; `Unknown` never does.
//!
//! # Provenance
//!
//! Our own design. Weighting by erasure flags follows the general idea of
//! erasure-and-error decoding (S. Lin and D. J. Costello, *Error Control Coding*,
//! 2nd ed., 2004, chapter 7) and generalized minimum distance decoding (G. D.
//! Forney, IEEE Trans. Inf. Theory 12(2), 1966); the best-first enumeration of combinations in order of
//! summed cost is the textbook lazy k-best expansion over sorted per-position
//! choices.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};

use serde::Serialize;

use crate::check::{CheckResult, RepairResult, SectorCheck};
use crate::sample::{c2_count, c2_flagged, c2_to_erasures, ReadSample};

/// Tuning knobs for [`Merger`].
#[derive(Debug, Clone, PartialEq)]
pub struct MergeConfig {
    /// Vote weight of a byte whose C2 bit is clear.
    pub clean_weight: u32,
    /// Vote weight of a byte whose C2 bit is set.
    pub flagged_weight: u32,
    /// Vote weight of a byte from a sample read without C2 pointers.
    pub no_c2_weight: u32,
    /// A voted byte is low-confidence (an erasure) if the winner's share of the
    /// total weight at that position is below this.
    pub min_confidence: f32,
    /// A voted byte is also low-confidence if the winner's weight is below this
    /// (e.g. supported only by C2-flagged bytes). Values with at least this
    /// weight are "plausible"; the search only tries plausible values.
    pub min_support: u32,
    /// Most candidates the search may check per sector (0 disables the search).
    pub search_budget: u64,
    /// Most byte positions the search varies; the most uncertain are chosen.
    pub max_search_positions: usize,
    /// Most distinct values tried per position, by weight.
    pub max_values_per_position: usize,
    /// Also run [`SectorCheck::repair`] on each search candidate that fails the
    /// check, with the remaining low-confidence bytes as erasures (and, if that
    /// fails, with only the bytes no value is plausible for).
    pub search_with_repair: bool,
    /// Generalized-minimum-distance steps for the vote: after repairing with the
    /// low-confidence bytes as erasures fails, retry with the 1, 2, 4, ... least
    /// reliable bytes erased, up to this many (0 disables).
    pub gmd_max_erasures: usize,
    /// Skip the search when the checker answered `Unknown` for every sample (it
    /// cannot check this sector, so no candidate can become `Valid`).
    pub skip_search_when_unchecked: bool,
    /// Cross-source voting: when the data samples of a sector come from two or
    /// more sources (drive, speed, method), each source's samples share one
    /// source's worth of weight, so a drive that read a sector ten times does
    /// not outvote another drive that read it once (a drive that repeats the
    /// same wrong byte is common). With a single source nothing changes.
    pub balance_sources: bool,
    /// Uncheckable sectors (audio): this many identical reads without C2
    /// errors, and no clean read that differs, make the sector
    /// [`SectorStatus::Agreed`]. 0 turns the rule off.
    pub agree_reads: u32,
}

/// Identical clean reads that confirm an uncheckable sector, by default
/// (reads and merges of `optical read` and `.dsr` projects).
pub const DEFAULT_AGREE_READS: u32 = 2;

impl Default for MergeConfig {
    fn default() -> Self {
        MergeConfig {
            clean_weight: 16,
            flagged_weight: 1,
            no_c2_weight: 8,
            min_confidence: 0.75,
            min_support: 4,
            search_budget: 1 << 12,
            max_search_positions: 24,
            max_values_per_position: 3,
            search_with_repair: true,
            gmd_max_erasures: 64,
            skip_search_when_unchecked: true,
            balance_sources: false,
            agree_reads: 0,
        }
    }
}

/// How a Repaired sector was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairMethod {
    /// One sample, repaired with its own C2 erasures.
    SampleEcc,
    /// The byte-wise vote checked valid as it was.
    Vote,
    /// The vote, repaired with its low-confidence bytes as erasures.
    VoteEcc,
}

/// Outcome class of one merged sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum SectorStatus {
    /// One sample checked valid as read.
    Verified,
    /// Valid after repair or voting.
    Repaired {
        /// How.
        method: RepairMethod,
    },
    /// Valid after trying combinations of the values the samples disagree on.
    Searched {
        /// Candidates checked, including the accepted one.
        candidates_tried: u64,
        /// Whether the accepted candidate needed a repair on top.
        with_repair: bool,
    },
    /// Not checkable (no EDC, as CD audio), but `reads` reads without C2
    /// errors returned the same bytes and no clean read differed.
    Agreed {
        /// Identical clean reads.
        reads: u32,
    },
    /// Not verifiable: the vote result, with this many low-confidence bytes.
    BestGuess {
        /// Bytes below the confidence threshold.
        low_confidence_bytes: usize,
    },
    /// No sample carried data.
    NoData,
}

/// Status without details, for counting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// [`SectorStatus::Verified`].
    Verified,
    /// [`SectorStatus::Repaired`].
    Repaired,
    /// [`SectorStatus::Searched`].
    Searched,
    /// [`SectorStatus::Agreed`].
    Agreed,
    /// [`SectorStatus::BestGuess`].
    BestGuess,
    /// [`SectorStatus::NoData`].
    NoData,
}

impl SectorStatus {
    /// The class of this status.
    pub fn class(&self) -> Class {
        match self {
            SectorStatus::Verified => Class::Verified,
            SectorStatus::Repaired { .. } => Class::Repaired,
            SectorStatus::Searched { .. } => Class::Searched,
            SectorStatus::Agreed { .. } => Class::Agreed,
            SectorStatus::BestGuess { .. } => Class::BestGuess,
            SectorStatus::NoData => Class::NoData,
        }
    }

    /// Whether the result is accepted: the checker accepted it (Verified,
    /// Repaired or Searched), or, uncheckable, enough clean reads agreed.
    pub fn is_recovered(&self) -> bool {
        matches!(
            self,
            SectorStatus::Verified
                | SectorStatus::Repaired { .. }
                | SectorStatus::Searched { .. }
                | SectorStatus::Agreed { .. }
        )
    }
}

/// Result of merging the samples of one LBA.
#[derive(Debug, Clone, PartialEq)]
pub struct SectorResult {
    /// The LBA.
    pub lba: i64,
    /// Outcome.
    pub status: SectorStatus,
    /// The merged sector; `None` only for NoData.
    pub data: Option<Vec<u8>>,
    /// For BestGuess: per-byte confidence, 0 (none) to 255 (unanimous).
    pub confidence: Option<Vec<u8>>,
    /// Indices (into the samples given to [`Merger::merge_sector`]) of the samples
    /// the result was built from: the one verified or repaired sample, or every
    /// data sample that took part in the vote.
    pub contributors: Vec<usize>,
    /// Samples given.
    pub samples: usize,
    /// Samples with well-formed data.
    pub data_samples: usize,
    /// Data samples ignored for a wrong length.
    pub malformed_samples: usize,
    /// Candidates checked by the search (also when it failed).
    pub candidates_tried: u64,
    /// Repairs the checker reported as Repaired but whose result did not check
    /// Valid; they were discarded.
    pub repairs_rejected: u32,
}

/// Merges samples into sectors with a given checker and configuration.
#[derive(Debug, Clone)]
pub struct Merger<C> {
    sector_size: usize,
    checker: C,
    config: MergeConfig,
}

/// The bytes all clean reads (no C2 flag) agree on, their count and sample
/// indices; `None` when clean reads differ or there are none.
fn agreement<'a>(data: &[DataSample<'a>]) -> Option<(&'a [u8], u32, Vec<usize>)> {
    let mut clean = data.iter().filter(|d| d.flagged == 0);
    let first = clean.next()?;
    let mut idx = vec![first.index];
    for d in clean {
        if d.bytes != first.bytes {
            return None;
        }
        idx.push(d.index);
    }
    idx.sort_unstable();
    Some((first.bytes, idx.len() as u32, idx))
}

/// Weight scale of balanced voting: divisible by every source sample count up
/// to 12, so the per-source shares stay integers in the common cases.
const BALANCE_SCALE: u64 = 27_720;

#[derive(Clone, Copy)]
struct DataSample<'a> {
    index: usize,
    /// Multiplier of this sample's byte weights (balanced voting), else 1.
    scale: u64,
    bytes: &'a [u8],
    c2: Option<&'a [u8]>,
    flagged: usize,
}

/// The byte-wise vote over all data samples.
#[derive(Debug, Clone)]
struct Vote {
    bytes: Vec<u8>,
    confidence: Vec<f32>,
    low: Vec<bool>,
    /// No value has `min_support` weight: the true value may be absent.
    unsupported: Vec<bool>,
    /// Positions that are not unanimous, least reliable first.
    unreliable: Vec<usize>,
    /// Positions with at least two plausible values: `(position, top probability,
    /// values with costs ascending)`; the first value is the vote's.
    alts: Vec<Alt>,
}

/// A position the search may vary.
#[derive(Debug, Clone)]
struct Alt {
    pos: usize,
    /// Probability of the vote's value.
    top_p: f64,
    /// Plausible values with their costs (-ln p), ascending; the first is the vote's.
    opts: Vec<(u8, f64)>,
}

struct Node {
    cost: f64,
    seq: u64,
    choice: Vec<u8>,
    last: usize,
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Node {}
impl PartialOrd for Node {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Node {
    // BinaryHeap is a max-heap: the lowest cost (then the oldest) must compare greatest.
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .cost
            .total_cmp(&self.cost)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

enum SearchOutcome {
    Found { data: Vec<u8>, with_repair: bool },
    NotFound,
}

impl<C: SectorCheck> Merger<C> {
    /// A merger for sectors of `sector_size` bytes.
    pub fn new(sector_size: usize, checker: C, config: MergeConfig) -> Self {
        Merger {
            sector_size,
            checker,
            config,
        }
    }

    /// Sector size.
    pub fn sector_size(&self) -> usize {
        self.sector_size
    }

    /// The configuration.
    pub fn config(&self) -> &MergeConfig {
        &self.config
    }

    /// The checker.
    pub fn checker(&self) -> &C {
        &self.checker
    }

    /// Merges all samples of one LBA. Samples for other LBAs must not be passed.
    pub fn merge_sector(&self, lba: i64, samples: &[ReadSample]) -> SectorResult {
        let refs: Vec<&ReadSample> = samples.iter().collect();
        self.merge_refs(lba, &refs)
    }

    pub(crate) fn merge_refs(&self, lba: i64, samples: &[&ReadSample]) -> SectorResult {
        let ss = self.sector_size;
        let mut malformed = 0;
        let mut data: Vec<DataSample<'_>> = Vec::new();
        for (index, s) in samples.iter().enumerate() {
            if let Some(bytes) = s.bytes() {
                let c2 = s.c2();
                if bytes.len() != ss || c2.is_some_and(|c| c.len() * 8 < ss) {
                    malformed += 1;
                    continue;
                }
                data.push(DataSample {
                    index,
                    scale: 1,
                    bytes,
                    c2,
                    flagged: c2.map_or(0, |c| c2_count(c, ss)),
                });
            }
        }
        let mut res = SectorResult {
            lba,
            status: SectorStatus::NoData,
            data: None,
            confidence: None,
            contributors: Vec::new(),
            samples: samples.len(),
            data_samples: data.len(),
            malformed_samples: malformed,
            candidates_tried: 0,
            repairs_rejected: 0,
        };
        if data.is_empty() {
            return res;
        }
        if self.config.balance_sources {
            let mut per: Vec<(&crate::sample::SourceId, u64)> = Vec::new();
            for d in &data {
                let src = &samples[d.index].source;
                match per.iter_mut().find(|(s, _)| *s == src) {
                    Some(e) => e.1 += 1,
                    None => per.push((src, 1)),
                }
            }
            if per.len() > 1 {
                for d in &mut data {
                    let src = &samples[d.index].source;
                    let n = per.iter().find(|(s, _)| *s == src).map_or(1, |e| e.1);
                    d.scale = (BALANCE_SCALE / n).max(1);
                }
            }
        }
        // Cleanest first: fewer C2 flags, then samples with C2 info before
        // those without, then input order.
        data.sort_by_key(|d| (d.flagged, d.c2.is_none(), d.index));

        // 1. A sample that checks valid as read.
        let mut checked: HashSet<&[u8]> = HashSet::new();
        let mut any_checkable = false;
        for d in &data {
            if !checked.insert(d.bytes) {
                continue;
            }
            match self.checker.check(lba, d.bytes) {
                CheckResult::Valid => {
                    res.status = SectorStatus::Verified;
                    res.data = Some(d.bytes.to_vec());
                    res.contributors = vec![d.index];
                    return res;
                }
                CheckResult::Invalid => any_checkable = true,
                CheckResult::Unknown => {}
            }
        }

        // 1b. Uncheckable: identical clean reads.
        if !any_checkable && self.config.agree_reads > 0 {
            if let Some((bytes, reads, idx)) = agreement(&data) {
                if reads >= self.config.agree_reads {
                    res.status = SectorStatus::Agreed { reads };
                    res.data = Some(bytes.to_vec());
                    res.contributors = idx;
                    return res;
                }
            }
        }

        // 2. Repair each sample with its own C2 erasures.
        let mut repair_supported = true;
        let mut tried: HashSet<(&[u8], Option<&[u8]>)> = HashSet::new();
        for d in &data {
            if !tried.insert((d.bytes, d.c2)) {
                continue;
            }
            let mut buf = d.bytes.to_vec();
            let erasures = c2_to_erasures(d.c2, ss);
            match self.repair_checked(lba, &mut buf, &erasures, &mut res) {
                Some(true) => {
                    res.status = SectorStatus::Repaired {
                        method: RepairMethod::SampleEcc,
                    };
                    res.data = Some(buf);
                    res.contributors = vec![d.index];
                    return res;
                }
                Some(false) => {}
                None => {
                    repair_supported = false;
                    break;
                }
            }
        }

        // 3. Weighted vote.
        let vote = self.vote(&data);
        let mut all: Vec<usize> = data.iter().map(|d| d.index).collect();
        all.sort_unstable();
        res.contributors = all;
        if !checked.contains(vote.bytes.as_slice()) {
            match self.checker.check(lba, &vote.bytes) {
                CheckResult::Valid => {
                    res.status = SectorStatus::Repaired {
                        method: RepairMethod::Vote,
                    };
                    res.data = Some(vote.bytes);
                    return res;
                }
                CheckResult::Invalid => any_checkable = true,
                CheckResult::Unknown => {}
            }
        }
        if repair_supported {
            for erasures in self.gmd_ladder(&vote) {
                let mut buf = vote.bytes.clone();
                match self.repair_checked(lba, &mut buf, &erasures, &mut res) {
                    Some(true) => {
                        res.status = SectorStatus::Repaired {
                            method: RepairMethod::VoteEcc,
                        };
                        res.data = Some(buf);
                        return res;
                    }
                    Some(false) => {}
                    None => {
                        repair_supported = false;
                        break;
                    }
                }
            }
        }

        // 4. Bounded candidate search.
        let skip = self.config.skip_search_when_unchecked && !any_checkable;
        if !skip && self.config.search_budget > 0 && !vote.alts.is_empty() {
            if let SearchOutcome::Found { data, with_repair } =
                self.search(lba, &vote, repair_supported, &mut res)
            {
                res.status = SectorStatus::Searched {
                    candidates_tried: res.candidates_tried,
                    with_repair,
                };
                res.data = Some(data);
                return res;
            }
        }

        // 5. Best guess.
        res.status = SectorStatus::BestGuess {
            low_confidence_bytes: vote.low.iter().filter(|&&l| l).count(),
        };
        res.confidence = Some(
            vote.confidence
                .iter()
                .map(|&c| (c.clamp(0.0, 1.0) * 255.0).round() as u8)
                .collect(),
        );
        res.data = Some(vote.bytes);
        res
    }

    /// Repairs and re-checks. `Some(true)` = valid after repair, `Some(false)` =
    /// not, `None` = repair unsupported.
    fn repair_checked(
        &self,
        lba: i64,
        buf: &mut [u8],
        erasures: &[bool],
        res: &mut SectorResult,
    ) -> Option<bool> {
        match self.checker.repair(lba, buf, erasures) {
            RepairResult::Repaired => {
                if self.checker.check(lba, buf) == CheckResult::Valid {
                    Some(true)
                } else {
                    res.repairs_rejected += 1;
                    Some(false)
                }
            }
            RepairResult::Failed => Some(false),
            RepairResult::Unsupported => None,
        }
    }

    /// Erasure maps to try on the vote: the low-confidence bytes, then the k least
    /// reliable bytes for k = 1, 2, 4, ... up to `gmd_max_erasures` (G. D. Forney,
    /// "Generalized minimum distance decoding", IEEE Trans. Inf. Theory 12(2),
    /// 1966). Duplicates are skipped.
    fn gmd_ladder(&self, vote: &Vote) -> Vec<Vec<bool>> {
        let ss = self.sector_size;
        let mut out = vec![vote.low.clone()];
        let max = self.config.gmd_max_erasures.min(vote.unreliable.len());
        let mut k = 1;
        while k <= max {
            let mut e = vec![false; ss];
            for &p in &vote.unreliable[..k] {
                e[p] = true;
            }
            if !out.contains(&e) {
                out.push(e);
            }
            if k == max {
                break;
            }
            k = (k * 2).min(max);
        }
        out
    }

    fn weight(&self, d: &DataSample<'_>, pos: usize) -> u32 {
        match d.c2 {
            Some(c2) if c2_flagged(c2, pos) => self.config.flagged_weight,
            Some(_) => self.config.clean_weight,
            None => self.config.no_c2_weight,
        }
    }

    fn vote(&self, data: &[DataSample<'_>]) -> Vote {
        let ss = self.sector_size;
        let cfg = &self.config;
        let mut bytes = vec![0u8; ss];
        let mut confidence = vec![0f32; ss];
        let mut low = vec![false; ss];
        let mut unsupported = vec![false; ss];
        let mut support = vec![0u64; ss];
        let mut alts = Vec::new();
        // (value, weight, first sample rank) per distinct value at a position.
        let mut vals: Vec<(u8, u64, usize)> = Vec::with_capacity(data.len());
        // Balanced voting scales every weight; the support threshold follows.
        let unit = if data.iter().any(|d| d.scale != 1) {
            BALANCE_SCALE
        } else {
            1
        };
        let min_support = u64::from(cfg.min_support) * unit;
        for pos in 0..ss {
            vals.clear();
            let mut total = 0u64;
            for (rank, d) in data.iter().enumerate() {
                let v = d.bytes[pos];
                let w = u64::from(self.weight(d, pos)) * d.scale;
                total += w;
                match vals.iter_mut().find(|e| e.0 == v) {
                    Some(e) => e.1 += w,
                    None => vals.push((v, w, rank)),
                }
            }
            // Heaviest first; ties go to the value seen first in the cleanest sample.
            vals.sort_by(|a, b| b.1.cmp(&a.1).then(a.2.cmp(&b.2)));
            let (winner, ww, _) = vals[0];
            bytes[pos] = winner;
            let conf = if total == 0 {
                0.0
            } else {
                ww as f64 / total as f64
            };
            confidence[pos] = conf as f32;
            unsupported[pos] = ww < min_support;
            low[pos] = (conf as f32) < cfg.min_confidence || unsupported[pos];
            support[pos] = ww;
            // Plausible values have at least `min_support` weight (sorted first).
            // Positions with two or more are what the search varies; positions
            // with none are left to repair as erasures.
            let plausible = vals.iter().take_while(|e| e.1 >= min_support).count();
            if plausible >= 2 {
                let k = plausible.min(cfg.max_values_per_position.max(1));
                let denom = total as f64 + 0.5 * vals.len() as f64;
                let opts: Vec<(u8, f64)> = vals[..k]
                    .iter()
                    .map(|&(v, w, _)| (v, -((w as f64 + 0.5) / denom).ln()))
                    .collect();
                let top_p = (ww as f64 + 0.5) / denom;
                alts.push(Alt { pos, top_p, opts });
            }
        }
        let mut unreliable: Vec<usize> = (0..ss)
            .filter(|&p| confidence[p] < 1.0 || unsupported[p])
            .collect();
        unreliable.sort_by(|&a, &b| {
            confidence[a]
                .total_cmp(&confidence[b])
                .then(support[a].cmp(&support[b]))
                .then(a.cmp(&b))
        });
        Vote {
            bytes,
            confidence,
            low,
            unsupported,
            unreliable,
            alts,
        }
    }

    fn search(
        &self,
        lba: i64,
        vote: &Vote,
        repair_supported: bool,
        res: &mut SectorResult,
    ) -> SearchOutcome {
        let cfg = &self.config;
        // The most uncertain positions; ties by position for determinism.
        let mut order: Vec<usize> = (0..vote.alts.len()).collect();
        order.sort_by(|&a, &b| {
            vote.alts[a]
                .top_p
                .total_cmp(&vote.alts[b].top_p)
                .then(vote.alts[a].pos.cmp(&vote.alts[b].pos))
        });
        order.truncate(cfg.max_search_positions);
        if order.is_empty() {
            return SearchOutcome::NotFound;
        }
        let positions: Vec<&Alt> = order.iter().map(|&i| &vote.alts[i]).collect();
        let n = positions.len();
        // Erasures for repair: low-confidence bytes the search does not vary; if
        // that fails, only the bytes without any plausible value.
        let mut erasure_sets = vec![vote.low.clone(), vote.unsupported.clone()];
        for set in &mut erasure_sets {
            for p in &positions {
                set[p.pos] = false;
            }
        }
        if erasure_sets[0] == erasure_sets[1] {
            erasure_sets.pop();
        }
        let use_repair = repair_supported && cfg.search_with_repair;
        let try_repair = |cand: &[u8], res: &mut SectorResult| -> Option<Vec<u8>> {
            for e in &erasure_sets {
                let mut buf = cand.to_vec();
                if self.repair_checked(lba, &mut buf, e, res) == Some(true) {
                    return Some(buf);
                }
            }
            None
        };

        let mut heap = BinaryHeap::new();
        let mut seq = 0u64;
        heap.push(Node {
            cost: 0.0,
            seq,
            choice: vec![0; n],
            last: 0,
        });
        let mut root = true;
        let mut cand = vote.bytes.clone();
        while let Some(node) = heap.pop() {
            if root {
                // The vote itself was checked already; only its repair with the
                // search's (smaller) erasure sets is new. Not counted as a candidate.
                if use_repair {
                    if let Some(data) = try_repair(&vote.bytes, res) {
                        return SearchOutcome::Found {
                            data,
                            with_repair: true,
                        };
                    }
                }
            } else {
                if res.candidates_tried >= cfg.search_budget {
                    break;
                }
                cand.copy_from_slice(&vote.bytes);
                for (i, p) in positions.iter().enumerate() {
                    cand[p.pos] = p.opts[node.choice[i] as usize].0;
                }
                res.candidates_tried += 1;
                match self.checker.check(lba, &cand) {
                    CheckResult::Valid => {
                        return SearchOutcome::Found {
                            data: cand,
                            with_repair: false,
                        }
                    }
                    CheckResult::Invalid if use_repair => {
                        if let Some(data) = try_repair(&cand, res) {
                            return SearchOutcome::Found {
                                data,
                                with_repair: true,
                            };
                        }
                    }
                    _ => {}
                }
            }
            root = false;
            // Children: bump one position at or after the last one bumped, so each
            // combination is generated exactly once; costs never decrease.
            for i in node.last..n {
                let c = node.choice[i] as usize;
                let opts = &positions[i].opts;
                if c + 1 < opts.len() {
                    let mut choice = node.choice.clone();
                    choice[i] += 1;
                    seq += 1;
                    heap.push(Node {
                        cost: node.cost + opts[c + 1].1 - opts[c].1,
                        seq,
                        choice,
                        last: i,
                    });
                }
            }
        }
        SearchOutcome::NotFound
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample::SourceId;

    /// Valid iff the XOR of all bytes is zero; no repair.
    struct Xor0;
    impl SectorCheck for Xor0 {
        fn check(&self, _lba: i64, data: &[u8]) -> CheckResult {
            if data.iter().fold(0u8, |a, &b| a ^ b) == 0 {
                CheckResult::Valid
            } else {
                CheckResult::Invalid
            }
        }
        fn repair(&self, _: i64, _: &mut [u8], _: &[bool]) -> RepairResult {
            RepairResult::Unsupported
        }
    }

    fn s(bytes: Vec<u8>) -> ReadSample {
        ReadSample::data(0, 1, SourceId::new("d", 0, "m"), bytes, None)
    }

    /// Valid only for one exact byte string.
    struct Exactly(Vec<u8>);
    impl SectorCheck for Exactly {
        fn check(&self, _lba: i64, data: &[u8]) -> CheckResult {
            if data == self.0.as_slice() {
                CheckResult::Valid
            } else {
                CheckResult::Invalid
            }
        }
        fn repair(&self, _: i64, _: &mut [u8], _: &[bool]) -> RepairResult {
            RepairResult::Unsupported
        }
    }

    #[test]
    fn enumeration_is_exhaustive_and_unique() {
        // Three positions with three values each (weights 3:2:1): 27 combinations.
        // The target takes the least supported value everywhere, so it is the most expensive
        // combination and must be the 26th non-root candidate: every combination
        // is generated exactly once, the vote (root) is not re-checked.
        let samples = [
            s(vec![1, 2, 3, 8]),
            s(vec![5, 6, 7, 8]),
            s(vec![9, 6, 3, 8]),
            s(vec![1, 10, 11, 8]),
            s(vec![1, 6, 3, 8]),
            s(vec![5, 2, 7, 8]),
        ];
        let want = vec![9u8, 10, 11, 8];
        let m = Merger::new(4, Exactly(want.clone()), MergeConfig::default());
        let r = m.merge_sector(0, &samples);
        assert!(matches!(r.status, SectorStatus::Searched { .. }), "{r:?}");
        assert_eq!(r.data.unwrap(), want);
        assert_eq!(r.candidates_tried, 26);

        // One candidate short of the budget: best guess, never a wrong 'Searched'.
        let cfg = MergeConfig {
            search_budget: 25,
            ..MergeConfig::default()
        };
        let m = Merger::new(4, Exactly(want), cfg);
        let r = m.merge_sector(0, &samples);
        assert!(matches!(r.status, SectorStatus::BestGuess { .. }), "{r:?}");
        assert_eq!(r.candidates_tried, 25);
        assert_eq!(r.data.unwrap(), vec![1, 6, 3, 8]);
    }

    #[test]
    fn xor_checker_accepts_valid_sample() {
        let m = Merger::new(4, Xor0, MergeConfig::default());
        let r = m.merge_sector(0, &[s(vec![1, 2, 3, 1]), s(vec![1, 2, 3, 0])]);
        assert_eq!(r.status, SectorStatus::Verified);
        assert_eq!(r.contributors, vec![1]);
    }

    #[test]
    fn no_data_and_malformed() {
        let m = Merger::new(4, Xor0, MergeConfig::default());
        let src = SourceId::new("d", 0, "m");
        let r = m.merge_sector(
            3,
            &[
                ReadSample::failed(3, 1, src.clone(), Some((3, 0x11, 0))),
                ReadSample::data(3, 1, src, vec![0; 3], None),
            ],
        );
        assert_eq!(r.status, SectorStatus::NoData);
        assert_eq!(r.malformed_samples, 1);
        assert_eq!(r.data, None);
    }

    #[test]
    fn balanced_voting_gives_each_source_one_share() {
        use crate::check::NoCheck;
        let src = |d: &str| SourceId::new(d, 0, "m");
        let sample = |d: &str, b: u8| ReadSample::data(0, 1, src(d), vec![b, 1, 2, 3], None);
        // Drive A repeats a wrong byte three times; B and C read another value
        // once each. No checker: the vote decides.
        let samples = vec![
            sample("A", 0xaa),
            sample("A", 0xaa),
            sample("A", 0xaa),
            sample("B", 0xbb),
            sample("C", 0xbb),
        ];
        let plain = Merger::new(4, NoCheck, MergeConfig::default());
        let r = plain.merge_sector(0, &samples);
        assert_eq!(r.data.as_deref(), Some(&[0xaa, 1, 2, 3][..]));
        let balanced = Merger::new(
            4,
            NoCheck,
            MergeConfig {
                balance_sources: true,
                ..MergeConfig::default()
            },
        );
        let r = balanced.merge_sector(0, &samples);
        assert_eq!(r.data.as_deref(), Some(&[0xbb, 1, 2, 3][..]));
        // Two of three sources agree: confidence 2/3 at byte 0, full elsewhere.
        let c = r.confidence.unwrap();
        assert_eq!((c[0], c[1]), (170, 255));
        // One source: balancing changes nothing.
        let one: Vec<ReadSample> = samples[..3].to_vec();
        let a = plain.merge_sector(0, &one);
        let b = balanced.merge_sector(0, &one);
        assert_eq!((a.status, a.confidence), (b.status, b.confidence));
    }

    #[test]
    fn identical_clean_reads_confirm_an_uncheckable_sector() {
        use crate::check::NoCheck;
        let src = |d: &str| SourceId::new(d, 0, "m");
        let read = |d: &str, b: u8, c2: Option<u8>| {
            ReadSample::data(0, 1, src(d), vec![b, 1, 2, 3], c2.map(|f| vec![f]))
        };
        let agree = |n: u32| {
            Merger::new(
                4,
                NoCheck,
                MergeConfig {
                    agree_reads: n,
                    ..MergeConfig::default()
                },
            )
        };
        // Two identical reads without C2 errors: agreed, with both as
        // contributors.
        let two = [read("A", 7, Some(0)), read("A", 7, Some(0))];
        let r = agree(2).merge_sector(0, &two);
        assert_eq!(r.status, SectorStatus::Agreed { reads: 2 });
        assert!(r.status.is_recovered());
        assert_eq!(r.status.class(), Class::Agreed);
        assert_eq!(r.data.as_deref(), Some(&[7, 1, 2, 3][..]));
        assert_eq!(r.contributors, vec![0, 1]);
        // Off (0) or more reads wanted: still a best guess.
        assert_eq!(
            agree(0).merge_sector(0, &two).status.class(),
            Class::BestGuess
        );
        assert_eq!(
            agree(3).merge_sector(0, &two).status.class(),
            Class::BestGuess
        );
        // N = 1 takes a single clean read; N = 2 does not.
        assert_eq!(
            agree(1).merge_sector(0, &two[..1]).status,
            SectorStatus::Agreed { reads: 1 }
        );
        assert_eq!(
            agree(2).merge_sector(0, &two[..1]).status.class(),
            Class::BestGuess
        );
        // A clean read that differs: no agreement, however many agree.
        let split = [
            read("A", 7, Some(0)),
            read("A", 7, Some(0)),
            read("B", 7, Some(0)),
            read("B", 8, Some(0)),
        ];
        assert_eq!(
            agree(2).merge_sector(0, &split).status.class(),
            Class::BestGuess
        );
        // A read with C2 errors counts neither for nor against.
        let flagged = [
            read("A", 7, Some(0)),
            read("A", 9, Some(0xf0)),
            read("B", 7, None),
        ];
        let r = agree(2).merge_sector(0, &flagged);
        assert_eq!(r.status, SectorStatus::Agreed { reads: 2 });
        assert_eq!(r.contributors, vec![0, 2]);
        let only_flagged = [read("A", 7, Some(0xf0)), read("A", 7, Some(0xf0))];
        assert_eq!(
            agree(2).merge_sector(0, &only_flagged).status.class(),
            Class::BestGuess
        );
    }

    #[test]
    fn agreement_never_overrides_a_checker() {
        // Checkable sectors: identical invalid reads stay unverified.
        let bad = ReadSample::data(0, 1, SourceId::new("d", 0, "m"), vec![1, 0, 0, 0], None);
        let m = Merger::new(
            4,
            Xor0,
            MergeConfig {
                agree_reads: 2,
                ..MergeConfig::default()
            },
        );
        let r = m.merge_sector(0, &[bad.clone(), bad]);
        assert!(!r.status.is_recovered(), "{:?}", r.status);
    }
}
