// SPDX-License-Identifier: GPL-3.0-or-later
//! Merging a whole LBA range: sample sources, output sinks, the merged image, the
//! GNU ddrescue mapfile, the per-LBA JSONL report and summary statistics.
//!
//! # Provenance
//!
//! Mapfile semantics from the public GNU ddrescue manual, version 1.30, chapter 8
//! (via `drivesalvage-image`). Everything else is our own design.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use drivesalvage_image::{Block, BlockStatus, CurrentStatus, Mapfile, Phase};
use serde::Serialize;

use crate::check::SectorCheck;
use crate::merge::{Class, Merger, SectorResult, SectorStatus};
use crate::sample::{ReadOutcome, ReadSample, SourceId};
use crate::store::{SampleStore, StoreError};

/// Anything that can hand out the samples of an LBA.
pub trait SampleSource {
    /// Sector size of the data samples.
    fn sector_size(&self) -> usize;
    /// LBAs with at least one sample, ascending, without duplicates.
    fn lbas(&self) -> Vec<i64>;
    /// All samples of `lba` (empty if none).
    fn samples_at(&mut self, lba: i64) -> Result<Vec<ReadSample>, StoreError>;
}

impl SampleSource for SampleStore {
    fn sector_size(&self) -> usize {
        SampleStore::sector_size(self)
    }
    fn lbas(&self) -> Vec<i64> {
        SampleStore::lbas(self)
    }
    fn samples_at(&mut self, lba: i64) -> Result<Vec<ReadSample>, StoreError> {
        self.samples(lba)
    }
}

/// Several stores (e.g. from different drives or days) viewed as one, without
/// copying. Samples of an LBA come store by store, in the order given.
#[derive(Debug)]
pub struct StoreSet {
    stores: Vec<SampleStore>,
}

impl StoreSet {
    /// Combines stores; all must have the same sector size.
    pub fn new(stores: Vec<SampleStore>) -> Result<Self, StoreError> {
        if let Some(first) = stores.first() {
            let ss = first.sector_size();
            if let Some(other) = stores.iter().find(|s| s.sector_size() != ss) {
                return Err(StoreError::SectorSizeMismatch {
                    expected: ss,
                    found: other.sector_size(),
                });
            }
        }
        Ok(StoreSet { stores })
    }

    /// The stores back.
    pub fn into_inner(self) -> Vec<SampleStore> {
        self.stores
    }
}

impl SampleSource for StoreSet {
    fn sector_size(&self) -> usize {
        self.stores.first().map_or(0, SampleStore::sector_size)
    }
    fn lbas(&self) -> Vec<i64> {
        let set: BTreeSet<i64> = self.stores.iter().flat_map(|s| s.lbas()).collect();
        set.into_iter().collect()
    }
    fn samples_at(&mut self, lba: i64) -> Result<Vec<ReadSample>, StoreError> {
        let mut out = Vec::new();
        for s in &mut self.stores {
            out.extend(s.samples(lba)?);
        }
        Ok(out)
    }
}

/// Samples held in memory (tests, or a reader that merges as it goes).
#[derive(Debug, Clone, Default)]
pub struct MemSamples {
    sector_size: usize,
    map: BTreeMap<i64, Vec<ReadSample>>,
}

impl MemSamples {
    /// An empty set for `sector_size`-byte sectors.
    pub fn new(sector_size: usize) -> Self {
        MemSamples {
            sector_size,
            map: BTreeMap::new(),
        }
    }

    /// Adds a sample.
    pub fn push(&mut self, sample: ReadSample) {
        self.map.entry(sample.lba).or_default().push(sample);
    }

    /// A copy keeping only samples that satisfy `keep`.
    pub fn filtered(&self, mut keep: impl FnMut(&ReadSample) -> bool) -> MemSamples {
        let mut out = MemSamples::new(self.sector_size);
        for s in self.map.values().flatten() {
            if keep(s) {
                out.push(s.clone());
            }
        }
        out
    }
}

impl SampleSource for MemSamples {
    fn sector_size(&self) -> usize {
        self.sector_size
    }
    fn lbas(&self) -> Vec<i64> {
        self.map.keys().copied().collect()
    }
    fn samples_at(&mut self, lba: i64) -> Result<Vec<ReadSample>, StoreError> {
        Ok(self.map.get(&lba).cloned().unwrap_or_default())
    }
}

/// Receives every merged sector of a range, in LBA order.
pub trait MergeSink {
    /// One sector. `rescued_by_pass` is the lowest pass number whose samples (with
    /// all lower passes) already recover the sector, when computed.
    fn sector(
        &mut self,
        result: &SectorResult,
        rescued_by_pass: Option<u32>,
        samples: &[ReadSample],
    ) -> io::Result<()>;

    /// Called once after the last sector.
    fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes the merged image sequentially: one sector per LBA of the range; NoData
/// sectors are zero-filled. BestGuess sectors are written too (the mapfile marks
/// them bad).
#[derive(Debug)]
pub struct ImageSink<W: Write> {
    w: W,
    sector_size: usize,
}

impl<W: Write> ImageSink<W> {
    /// A sink writing `sector_size`-byte sectors to `w`, starting at the range's
    /// first LBA.
    pub fn new(w: W, sector_size: usize) -> Self {
        ImageSink { w, sector_size }
    }

    /// The writer back.
    pub fn into_inner(self) -> W {
        self.w
    }
}

impl<W: Write> MergeSink for ImageSink<W> {
    fn sector(&mut self, r: &SectorResult, _: Option<u32>, _: &[ReadSample]) -> io::Result<()> {
        match &r.data {
            Some(d) => self.w.write_all(d),
            None => self.w.write_all(&vec![0u8; self.sector_size]),
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

/// The mapfile status of a merged sector.
pub fn mapfile_status(status: &SectorStatus, samples: usize) -> BlockStatus {
    if status.is_recovered() {
        BlockStatus::Finished
    } else if samples == 0 {
        BlockStatus::NonTried
    } else {
        BlockStatus::BadSector
    }
}

#[derive(Serialize)]
struct ContributorOut<'a> {
    pass: u32,
    drive: &'a str,
    speed_kbps: u32,
    method: &'a str,
}

#[derive(Serialize)]
struct ReportLine<'a> {
    lba: i64,
    #[serde(flatten)]
    status: &'a SectorStatus,
    mapfile: char,
    samples: usize,
    data_samples: usize,
    #[serde(skip_serializing_if = "is_zero")]
    malformed_samples: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    rescued_by_pass: Option<u32>,
    #[serde(skip_serializing_if = "is_zero_u64")]
    candidates_tried: u64,
    #[serde(skip_serializing_if = "is_zero_u32")]
    repairs_rejected: u32,
    contributors: Vec<ContributorOut<'a>>,
    /// BestGuess only: `[first byte, byte count]` runs of low-confidence bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    low_confidence_runs: Option<Vec<[usize; 2]>>,
}

fn is_zero(v: &usize) -> bool {
    *v == 0
}
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}
fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Byte runs whose confidence is below `threshold` (0..=255 scale).
fn low_runs(conf: &[u8], threshold: u8, max_runs: usize) -> Vec<[usize; 2]> {
    let mut runs: Vec<[usize; 2]> = Vec::new();
    for (i, &c) in conf.iter().enumerate() {
        if c < threshold {
            match runs.last_mut() {
                Some(r) if r[0] + r[1] == i => r[1] += 1,
                _ => {
                    if runs.len() == max_runs {
                        break;
                    }
                    runs.push([i, 1]);
                }
            }
        }
    }
    runs
}

/// Writes one JSON object per sector (JSON Lines).
#[derive(Debug)]
pub struct ReportSink<W: Write> {
    w: W,
    low_threshold: u8,
}

impl<W: Write> ReportSink<W> {
    /// A sink writing to `w`. `min_confidence` is the merge configuration's
    /// threshold, used to list low-confidence byte runs of BestGuess sectors.
    pub fn new(w: W, min_confidence: f32) -> Self {
        ReportSink {
            w,
            low_threshold: (min_confidence.clamp(0.0, 1.0) * 255.0).round() as u8,
        }
    }

    /// The writer back.
    pub fn into_inner(self) -> W {
        self.w
    }
}

impl<W: Write> MergeSink for ReportSink<W> {
    fn sector(
        &mut self,
        r: &SectorResult,
        rescued_by_pass: Option<u32>,
        samples: &[ReadSample],
    ) -> io::Result<()> {
        let line = ReportLine {
            lba: r.lba,
            status: &r.status,
            mapfile: mapfile_status(&r.status, r.samples).as_char(),
            samples: r.samples,
            data_samples: r.data_samples,
            malformed_samples: r.malformed_samples,
            rescued_by_pass,
            candidates_tried: r.candidates_tried,
            repairs_rejected: r.repairs_rejected,
            contributors: r
                .contributors
                .iter()
                .filter_map(|&i| samples.get(i))
                .map(|s| ContributorOut {
                    pass: s.pass,
                    drive: &s.source.drive,
                    speed_kbps: s.source.speed_kbps,
                    method: &s.source.method,
                })
                .collect(),
            low_confidence_runs: r
                .confidence
                .as_ref()
                .map(|c| low_runs(c, self.low_threshold, 64)),
        };
        serde_json::to_writer(&mut self.w, &line).map_err(io::Error::other)?;
        self.w.write_all(b"\n")
    }

    fn finish(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

/// A sample that contributed to a sector: its pass and an index into
/// [`MergeRun::sources`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Contributor {
    /// Pass number.
    pub pass: u32,
    /// Index into [`MergeRun::sources`].
    pub source: u32,
}

/// What is kept per sector after a run (no sector data).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SectorSummary {
    /// LBA.
    pub lba: i64,
    /// Outcome.
    pub status: SectorStatus,
    /// Samples recorded for the LBA (0 = never read).
    pub samples: u32,
    /// Samples with data.
    pub data_samples: u32,
    /// Contributing samples.
    pub contributors: Vec<Contributor>,
    /// Lowest pass whose samples (with all lower passes) recover the sector.
    pub rescued_by_pass: Option<u32>,
    /// Candidates the search checked.
    pub candidates_tried: u64,
}

/// Per-pass statistics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PassStats {
    /// Pass number.
    pub pass: u32,
    /// Samples with this pass number.
    pub samples: u64,
    /// Of which carried data.
    pub data_samples: u64,
    /// Of which failed.
    pub failed_samples: u64,
    /// Sectors first recovered once this pass was added to all lower passes.
    pub rescued: u64,
}

/// Per-source statistics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceStats {
    /// The source.
    pub source: SourceId,
    /// Samples from it.
    pub samples: u64,
    /// Of which carried data.
    pub data_samples: u64,
    /// Of which failed.
    pub failed_samples: u64,
    /// Sectors it contributed to.
    pub contributed_sectors: u64,
}

/// Per-drive statistics ([`MergeRun::drive_stats`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DriveStats {
    /// Drive identity ([`SourceId::drive`]).
    pub drive: String,
    /// Samples from it.
    pub samples: u64,
    /// Of which carried data.
    pub data_samples: u64,
    /// Of which failed.
    pub failed_samples: u64,
    /// Recovered sectors with a contributing sample from this drive.
    pub contributed_sectors: u64,
    /// Recovered sectors whose contributing samples all came from this drive.
    pub sole_sectors: u64,
}

/// Totals of a run.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Summary {
    /// Sector size in bytes.
    pub sector_size: usize,
    /// First LBA of the range.
    pub first_lba: i64,
    /// End of the range (exclusive).
    pub end_lba: i64,
    /// Sectors in the range.
    pub sectors: u64,
    /// Verified sectors.
    pub verified: u64,
    /// Repaired sectors.
    pub repaired: u64,
    /// Searched sectors.
    pub searched: u64,
    /// Uncheckable sectors confirmed by identical clean reads.
    pub agreed: u64,
    /// BestGuess sectors.
    pub best_guess: u64,
    /// NoData sectors that were read but returned no data.
    pub no_data: u64,
    /// NoData sectors that were never read.
    pub untried: u64,
    /// Samples in the range.
    pub samples: u64,
    /// Of which carried data.
    pub data_samples: u64,
    /// Of which failed.
    pub failed_samples: u64,
    /// Data samples ignored for a wrong length.
    pub malformed_samples: u64,
    /// Candidates checked by the search, over all sectors.
    pub candidates_tried: u64,
    /// Repairs discarded because the result did not check valid.
    pub repairs_rejected: u64,
    /// Per pass, ascending.
    pub passes: Vec<PassStats>,
    /// Per source.
    pub sources: Vec<SourceStats>,
}

impl Summary {
    /// Verified + Repaired + Searched.
    pub fn recovered(&self) -> u64 {
        self.verified + self.repaired + self.searched + self.agreed
    }
}

/// The result of [`merge_range`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MergeRun {
    /// Sector size.
    pub sector_size: usize,
    /// First LBA (image offset 0).
    pub first_lba: i64,
    /// End LBA (exclusive).
    pub end_lba: i64,
    /// Sources seen, indexed by [`Contributor::source`].
    pub sources: Vec<SourceId>,
    /// One entry per LBA of the range, ascending.
    pub sectors: Vec<SectorSummary>,
    /// Totals.
    pub summary: Summary,
}

impl MergeRun {
    /// The GNU ddrescue mapfile of the merged image: Verified/Repaired/Searched
    /// `+`, BestGuess and read-but-NoData `-`, never-read `?`. Position 0 is
    /// [`MergeRun::first_lba`].
    pub fn mapfile(&self) -> Mapfile {
        let ss = self.sector_size as u64;
        let mut blocks: Vec<Block> = Vec::new();
        for (i, s) in self.sectors.iter().enumerate() {
            let status = mapfile_status(&s.status, s.samples as usize);
            match blocks.last_mut() {
                Some(b) if b.status == status => b.size += ss,
                _ => blocks.push(Block {
                    pos: i as u64 * ss,
                    size: ss,
                    status,
                }),
            }
        }
        let all_done = blocks.iter().all(|b| b.status == BlockStatus::Finished);
        let current = CurrentStatus {
            pos: 0,
            phase: if all_done {
                Phase::Finished
            } else {
                Phase::Retrying
            },
            pass: None,
        };
        let mut map =
            Mapfile::from_blocks(current, blocks).expect("blocks are contiguous by construction");
        map.comments = vec![
            "# Mapfile. Created by drivesalvage-merge (multi-pass optical merge)".into(),
            format!(
                "# sector size {} bytes; position 0 = LBA {}",
                self.sector_size, self.first_lba
            ),
            "# + verified/repaired/searched, - best guess or no data, ? never read".into(),
        ];
        map
    }

    /// Per drive (all its speeds and methods together), in order of first
    /// appearance: what it read and which recovered sectors it contributed to.
    pub fn drive_stats(&self) -> Vec<DriveStats> {
        let mut out: Vec<DriveStats> = Vec::new();
        let mut idx_of_source = Vec::with_capacity(self.sources.len());
        for s in &self.sources {
            let i = match out.iter().position(|d| d.drive == s.drive) {
                Some(i) => i,
                None => {
                    out.push(DriveStats {
                        drive: s.drive.clone(),
                        ..DriveStats::default()
                    });
                    out.len() - 1
                }
            };
            idx_of_source.push(i);
        }
        for st in &self.summary.sources {
            if let Some(i) = self.sources.iter().position(|s| *s == st.source) {
                let d = &mut out[idx_of_source[i]];
                d.samples += st.samples;
                d.data_samples += st.data_samples;
                d.failed_samples += st.failed_samples;
            }
        }
        let mut drives: Vec<usize> = Vec::new();
        for sec in &self.sectors {
            if !sec.status.is_recovered() {
                continue;
            }
            drives.clear();
            for c in &sec.contributors {
                if let Some(&i) = idx_of_source.get(c.source as usize) {
                    if !drives.contains(&i) {
                        drives.push(i);
                    }
                }
            }
            for &i in &drives {
                out[i].contributed_sectors += 1;
                if drives.len() == 1 {
                    out[i].sole_sectors += 1;
                }
            }
        }
        out
    }

    /// Cumulative recovered sectors after each pass: `(pass, recovered so far)`.
    /// Needs `rescue_stats` (see [`merge_range`]).
    pub fn rescue_curve(&self) -> Vec<(u32, u64)> {
        let mut acc = 0;
        self.summary
            .passes
            .iter()
            .map(|p| {
                acc += p.rescued;
                (p.pass, acc)
            })
            .collect()
    }
}

/// Errors from a merge run.
#[derive(Debug)]
pub enum MergeError {
    /// Reading samples failed.
    Store(StoreError),
    /// Writing an output failed.
    Io(io::Error),
    /// The source's sector size differs from the merger's.
    SectorSize {
        /// Merger's sector size.
        merger: usize,
        /// Source's sector size.
        source: usize,
    },
    /// An output path exists and is not a regular file, or exists and overwriting
    /// was not allowed.
    Output(PathBuf, String),
}

impl fmt::Display for MergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MergeError::Store(e) => write!(f, "{e}"),
            MergeError::Io(e) => write!(f, "output I/O error: {e}"),
            MergeError::SectorSize { merger, source } => {
                write!(f, "sector size mismatch: merger {merger}, samples {source}")
            }
            MergeError::Output(p, why) => write!(f, "{}: {why}", p.display()),
        }
    }
}

impl std::error::Error for MergeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MergeError::Store(e) => Some(e),
            MergeError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<StoreError> for MergeError {
    fn from(e: StoreError) -> Self {
        MergeError::Store(e)
    }
}

impl From<io::Error> for MergeError {
    fn from(e: io::Error) -> Self {
        MergeError::Io(e)
    }
}

/// Options for [`merge_range`].
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// LBAs to merge; `None` = from the lowest to the highest LBA with samples.
    pub range: Option<Range<i64>>,
    /// Compute which pass rescued each sector (re-merges recovered sectors that
    /// have samples from several passes with growing pass prefixes).
    pub rescue_stats: bool,
}

fn intern(sources: &mut Vec<SourceId>, ids: &mut HashMap<SourceId, u32>, s: &SourceId) -> u32 {
    if let Some(&i) = ids.get(s) {
        return i;
    }
    let i = sources.len() as u32;
    sources.push(s.clone());
    ids.insert(s.clone(), i);
    i
}

/// Merges every LBA of a range, feeding each result to `sinks` in LBA order, and
/// returns the per-sector summaries and totals.
pub fn merge_range<C: SectorCheck>(
    source: &mut dyn SampleSource,
    merger: &Merger<C>,
    opts: &RunOptions,
    sinks: &mut [&mut dyn MergeSink],
) -> Result<MergeRun, MergeError> {
    let ss = merger.sector_size();
    if source.sector_size() != ss {
        return Err(MergeError::SectorSize {
            merger: ss,
            source: source.sector_size(),
        });
    }
    let range = match &opts.range {
        Some(r) => r.clone(),
        None => {
            let lbas = source.lbas();
            match (lbas.first(), lbas.last()) {
                (Some(&a), Some(&b)) => a..b + 1,
                _ => 0..0,
            }
        }
    };
    let mut sources: Vec<SourceId> = Vec::new();
    let mut ids: HashMap<SourceId, u32> = HashMap::new();
    let mut sectors = Vec::with_capacity(range.end.saturating_sub(range.start).max(0) as usize);
    let mut sum = Summary {
        sector_size: ss,
        first_lba: range.start,
        end_lba: range.end.max(range.start),
        ..Summary::default()
    };
    let mut passes: BTreeMap<u32, PassStats> = BTreeMap::new();
    let mut src_stats: BTreeMap<u32, SourceStats> = BTreeMap::new();

    for lba in range.clone() {
        let samples = source.samples_at(lba)?;
        let result = merger.merge_sector(lba, &samples);
        let rescued_by_pass = if opts.rescue_stats && result.status.is_recovered() {
            rescue_pass(merger, lba, &samples)
        } else {
            None
        };
        for sink in sinks.iter_mut() {
            sink.sector(&result, rescued_by_pass, &samples)?;
        }

        // Statistics.
        sum.sectors += 1;
        match result.status.class() {
            Class::Verified => sum.verified += 1,
            Class::Repaired => sum.repaired += 1,
            Class::Searched => sum.searched += 1,
            Class::Agreed => sum.agreed += 1,
            Class::BestGuess => sum.best_guess += 1,
            Class::NoData if samples.is_empty() => sum.untried += 1,
            Class::NoData => sum.no_data += 1,
        }
        sum.candidates_tried += result.candidates_tried;
        sum.repairs_rejected += u64::from(result.repairs_rejected);
        sum.malformed_samples += result.malformed_samples as u64;
        let mut source_idx = Vec::with_capacity(samples.len());
        for s in &samples {
            let si = intern(&mut sources, &mut ids, &s.source);
            source_idx.push(si);
            let is_data = matches!(s.outcome, ReadOutcome::Data { .. });
            sum.samples += 1;
            let p = passes.entry(s.pass).or_insert_with(|| PassStats {
                pass: s.pass,
                ..PassStats::default()
            });
            p.samples += 1;
            let st = src_stats.entry(si).or_insert_with(|| SourceStats {
                source: s.source.clone(),
                samples: 0,
                data_samples: 0,
                failed_samples: 0,
                contributed_sectors: 0,
            });
            st.samples += 1;
            if is_data {
                sum.data_samples += 1;
                p.data_samples += 1;
                st.data_samples += 1;
            } else {
                sum.failed_samples += 1;
                p.failed_samples += 1;
                st.failed_samples += 1;
            }
        }
        if let Some(p) = rescued_by_pass {
            if let Some(ps) = passes.get_mut(&p) {
                ps.rescued += 1;
            }
        }
        let contributors: Vec<Contributor> = result
            .contributors
            .iter()
            .map(|&i| Contributor {
                pass: samples[i].pass,
                source: source_idx[i],
            })
            .collect();
        let contributing: BTreeSet<u32> = contributors.iter().map(|c| c.source).collect();
        for si in contributing {
            if let Some(st) = src_stats.get_mut(&si) {
                st.contributed_sectors += 1;
            }
        }
        sectors.push(SectorSummary {
            lba,
            status: result.status,
            samples: samples.len() as u32,
            data_samples: result.data_samples as u32,
            contributors,
            rescued_by_pass,
            candidates_tried: result.candidates_tried,
        });
    }
    for sink in sinks.iter_mut() {
        sink.finish()?;
    }
    sum.passes = passes.into_values().collect();
    sum.sources = src_stats.into_values().collect();
    Ok(MergeRun {
        sector_size: ss,
        first_lba: sum.first_lba,
        end_lba: sum.end_lba,
        sources,
        sectors,
        summary: sum,
    })
}

/// The lowest pass `p` such that the samples with pass <= `p` already recover the
/// sector. Assumes the full set recovers it.
fn rescue_pass<C: SectorCheck>(
    merger: &Merger<C>,
    lba: i64,
    samples: &[ReadSample],
) -> Option<u32> {
    let passes: BTreeSet<u32> = samples.iter().map(|s| s.pass).collect();
    let last = *passes.last()?;
    for &p in passes.iter().take(passes.len() - 1) {
        let subset: Vec<&ReadSample> = samples.iter().filter(|s| s.pass <= p).collect();
        if merger.merge_refs(lba, &subset).status.is_recovered() {
            return Some(p);
        }
    }
    Some(last)
}

/// Where [`merge_to_files`] writes.
#[derive(Debug, Clone)]
pub struct OutputPaths {
    /// Merged raw image (sector size of the store, from the range's first LBA).
    pub image: PathBuf,
    /// GNU ddrescue mapfile.
    pub mapfile: PathBuf,
    /// Per-LBA JSON Lines report.
    pub report: PathBuf,
    /// Summary JSON.
    pub summary: PathBuf,
}

/// Refuses `path` if it exists and is not a regular file, or exists and
/// `overwrite` is false.
fn check_output(path: &Path, overwrite: bool) -> Result<(), MergeError> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_file() => Err(MergeError::Output(
            path.to_path_buf(),
            "exists and is not a regular file; refusing to write to it".into(),
        )),
        Ok(_) if !overwrite => Err(MergeError::Output(
            path.to_path_buf(),
            "exists; overwriting not allowed".into(),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn create_output(path: &Path, overwrite: bool) -> Result<File, MergeError> {
    check_output(path, overwrite)?;
    let mut o = OpenOptions::new();
    o.write(true);
    if overwrite {
        o.create(true).truncate(true);
    } else {
        o.create_new(true);
    }
    Ok(o.open(path)?)
}

/// Writes `bytes` to `path` through a temporary file and a rename.
fn write_atomic(path: &Path, bytes: &[u8], overwrite: bool) -> Result<(), MergeError> {
    check_output(path, overwrite)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut f = create_output(&tmp, true)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Merges a range and writes the image, mapfile, JSONL report and summary JSON.
/// Outputs must be regular files or not exist; existing files are replaced only
/// with `overwrite`. Device nodes are always refused.
pub fn merge_to_files<C: SectorCheck>(
    source: &mut dyn SampleSource,
    merger: &Merger<C>,
    opts: &RunOptions,
    paths: &OutputPaths,
    overwrite: bool,
) -> Result<MergeRun, MergeError> {
    for p in [&paths.image, &paths.mapfile, &paths.report, &paths.summary] {
        check_output(p, overwrite)?;
    }
    let image = create_output(&paths.image, overwrite)?;
    let report = create_output(&paths.report, overwrite)?;
    let mut image_sink = ImageSink::new(BufWriter::new(image), merger.sector_size());
    let mut report_sink = ReportSink::new(BufWriter::new(report), merger.config().min_confidence);
    let run = merge_range(
        source,
        merger,
        opts,
        &mut [&mut image_sink, &mut report_sink],
    )?;
    let image = image_sink
        .into_inner()
        .into_inner()
        .map_err(|e| MergeError::Io(e.into_error()))?;
    image.sync_all()?;
    let report = report_sink
        .into_inner()
        .into_inner()
        .map_err(|e| MergeError::Io(e.into_error()))?;
    report.sync_all()?;
    write_atomic(
        &paths.mapfile,
        run.mapfile().to_canonical_string().as_bytes(),
        overwrite,
    )?;
    let mut summary = serde_json::to_vec_pretty(&run.summary).map_err(io::Error::other)?;
    summary.push(b'\n');
    write_atomic(&paths.summary, &summary, overwrite)?;
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_confidence_runs() {
        let conf = [255, 10, 10, 255, 0, 255, 255, 1];
        assert_eq!(low_runs(&conf, 191, 64), vec![[1, 2], [4, 1], [7, 1]]);
        assert_eq!(low_runs(&conf, 191, 2), vec![[1, 2], [4, 1]]);
        assert!(low_runs(&conf, 0, 64).is_empty());
    }
}
