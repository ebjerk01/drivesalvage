// SPDX-License-Identifier: GPL-3.0-or-later
//! Faithful replay: the virtual drive answers reads with evidence captured from a
//! real disc instead of the image's clean sectors. Off unless a replay is attached
//! to the [`Medium`](crate::Medium).
//!
//! Two kinds of evidence:
//!
//! - a merge [`SampleStore`]: every LBA with samples answers with one of them. A
//!   failed sample fails the read with its captured sense (or MEDIUM ERROR,
//!   UNRECOVERED READ ERROR); a data sample returns its bytes, and for raw
//!   (2352-byte) samples its C2 pointers. Which sample, when an LBA has several,
//!   follows [`SampleChoice`] and how often the LBA was read before, so a run is
//!   repeatable.
//! - a ddrescue mapfile over the image: blocks not marked finished (`+`) fail with
//!   MEDIUM ERROR, UNRECOVERED READ ERROR; the rest reads from the image.
//!
//! Guard rails: replay only returns what was captured. It does not invent errors
//! or patterns, has no protection-specific behaviour, and changes nothing about how
//! the drive identifies itself.
//!
//! Provenance: original code over the drivesalvage sample store and mapfile
//! models; sense codes from MMC-6 Annex F.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::ops::Range;
use std::path::Path;

use drivesalvage_cdsector::synth::Rng;
use drivesalvage_formats::{DiscLayout, ExtentData};
use drivesalvage_image::{BlockStatus, Mapfile};
use drivesalvage_merge::store::MAGIC;
use drivesalvage_merge::{ReadOutcome, SampleStore};

use crate::medium::C2_LEN;
use crate::sense::{Sense, HARDWARE_ERROR};
use crate::Error;

/// Which sample answers a read of an LBA that has several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SampleChoice {
    /// The n-th read of an LBA returns sample `n mod count` (store order).
    #[default]
    Rotate,
    /// Always sample `i` (the last one when there are fewer).
    Fixed(usize),
    /// A sample drawn from a generator seeded with this value, the LBA and the
    /// read count: the same seed gives the same sequence.
    Seeded(u64),
}

impl SampleChoice {
    /// From `rotate`, a sample index, or `seed:N`.
    pub fn parse(s: &str) -> Option<SampleChoice> {
        if s == "rotate" {
            return Some(SampleChoice::Rotate);
        }
        if let Some(n) = s.strip_prefix("seed:") {
            return n.parse().ok().map(SampleChoice::Seeded);
        }
        s.parse().ok().map(SampleChoice::Fixed)
    }

    /// The form [`SampleChoice::parse`] reads.
    pub fn describe(self) -> String {
        match self {
            SampleChoice::Rotate => "rotate".into(),
            SampleChoice::Fixed(i) => i.to_string(),
            SampleChoice::Seeded(s) => format!("seed:{s}"),
        }
    }
}

/// What the evidence says about one read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replayed {
    /// Nothing captured: read the image.
    Image,
    /// The read fails with this sense.
    Fail(Sense),
    /// A captured raw sector and its C2 pointers (MSB first), if captured.
    Raw {
        data: Box<[u8; 2352]>,
        c2: Option<Box<[u8; C2_LEN]>>,
    },
    /// Captured 2048 bytes of user data.
    Cooked(Vec<u8>),
}

enum Evidence {
    Store(SampleStore),
    Bad(Vec<(i64, i64)>),
}

/// Captured evidence attached to a medium.
pub struct Replay {
    evidence: Evidence,
    choice: SampleChoice,
    reads: HashMap<i64, u64>,
    label: String,
}

impl std::fmt::Debug for Replay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary())
    }
}

/// Sense for a failed sample: the captured MEDIUM ERROR, HARDWARE ERROR or
/// ILLEGAL REQUEST, else UNRECOVERED READ ERROR (a captured NOT READY or UNIT
/// ATTENTION describes the drive at the time, not the sector).
fn failed_sense(captured: Option<(u8, u8, u8)>) -> Sense {
    match captured {
        Some((k @ 3..=5, asc, ascq)) => Sense::new(k, asc, ascq),
        _ => Sense::UNRECOVERED_READ,
    }
}

fn merge_ranges(mut r: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    r.retain(|&(a, b)| a < b);
    r.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::with_capacity(r.len());
    for (a, b) in r {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

impl Replay {
    /// Opens a sample store (recognised by its magic) or a ddrescue mapfile over
    /// the image `layout` describes. Opening is read-only, and only a regular
    /// file is accepted: a device path is refused before it is opened.
    pub fn open(path: &Path, layout: &DiscLayout, choice: SampleChoice) -> Result<Replay, Error> {
        drivesalvage_formats::fsio::regular_input(path)?;
        let label = path.display().to_string();
        let mut magic = [0u8; 8];
        let mut f = File::open(path).map_err(|e| Error::Io(format!("cannot open {label}: {e}")))?;
        let mut got = 0;
        while got < magic.len() {
            match f.read(&mut magic[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Io(format!("cannot read {label}: {e}"))),
            }
        }
        drop(f);
        if got == magic.len() && magic == MAGIC {
            let (store, _) = SampleStore::open_read_only(path)?;
            return Replay::from_store(store, choice, label);
        }
        let map = Mapfile::load(path).map_err(|e| Error::Mapfile(format!("{label}: {e}")))?;
        Ok(Replay::from_mapfile(&map, layout, label))
    }

    /// Replays a sample store of 2352-byte (raw CD) or 2048-byte samples.
    pub fn from_store(
        store: SampleStore,
        choice: SampleChoice,
        label: impl Into<String>,
    ) -> Result<Replay, Error> {
        if !matches!(store.sector_size(), 2352 | 2048) {
            return Err(Error::Invalid(format!(
                "sample store has {}-byte sectors; replay needs 2352 or 2048",
                store.sector_size()
            )));
        }
        Ok(Replay {
            evidence: Evidence::Store(store),
            choice,
            reads: HashMap::new(),
            label: label.into(),
        })
    }

    /// Fails reads of the LBAs in `ranges`.
    pub fn from_bad_ranges(ranges: Vec<Range<i64>>, label: impl Into<String>) -> Replay {
        let r = ranges.into_iter().map(|r| (r.start, r.end)).collect();
        Replay {
            evidence: Evidence::Bad(merge_ranges(r)),
            choice: SampleChoice::Rotate,
            reads: HashMap::new(),
            label: label.into(),
        }
    }

    /// Fails reads of every sector that overlaps a mapfile block not marked
    /// finished. Mapfile positions are byte offsets in the image's first file,
    /// mapped to LBAs through the layout; sectors in other files read normally.
    pub fn from_mapfile(map: &Mapfile, layout: &DiscLayout, label: impl Into<String>) -> Replay {
        let bad: Vec<(u64, u64)> = map
            .blocks
            .iter()
            .filter(|b| b.status != BlockStatus::Finished)
            .map(|b| (b.pos, b.end()))
            .collect();
        let mut ranges = Vec::new();
        for e in &layout.extents {
            let ExtentData::Stored { file: 0, offset } = e.data else {
                continue;
            };
            let size = layout.tracks[e.track].format.size();
            let end = offset + e.sectors * size;
            for &(b0, b1) in &bad {
                let lo = b0.max(offset);
                let hi = b1.min(end);
                if lo >= hi {
                    continue;
                }
                let first = e.start + ((lo - offset) / size) as i64;
                let last = e.start + (hi - offset).div_ceil(size) as i64;
                ranges.push((first, last));
            }
        }
        Replay {
            evidence: Evidence::Bad(merge_ranges(ranges)),
            choice: SampleChoice::Rotate,
            reads: HashMap::new(),
            label: label.into(),
        }
    }

    /// The store's sector size; `None` for a mapfile replay.
    pub fn sector_size(&self) -> Option<usize> {
        match &self.evidence {
            Evidence::Store(s) => Some(s.sector_size()),
            Evidence::Bad(_) => None,
        }
    }

    /// The ranges of LBAs a mapfile replay fails (empty for a store).
    pub fn bad_ranges(&self) -> Vec<Range<i64>> {
        match &self.evidence {
            Evidence::Store(_) => Vec::new(),
            Evidence::Bad(r) => r.iter().map(|&(a, b)| a..b).collect(),
        }
    }

    pub fn choice(&self) -> SampleChoice {
        self.choice
    }

    /// Where the evidence came from.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// One line describing the evidence.
    pub fn summary(&self) -> String {
        match &self.evidence {
            Evidence::Store(s) => format!(
                "sample store {}: {} samples of {} LBAs, {}-byte sectors, sample choice {}",
                self.label,
                s.len(),
                s.lbas().len(),
                s.sector_size(),
                self.choice.describe()
            ),
            Evidence::Bad(r) => format!(
                "mapfile {}: {} unreadable sectors in {} ranges",
                self.label,
                r.iter().map(|(a, b)| b - a).sum::<i64>(),
                r.len()
            ),
        }
    }

    /// Forgets how often each LBA was read: the next reads start the sample
    /// sequence again.
    pub fn rewind(&mut self) {
        self.reads.clear();
    }

    /// The evidence for one read of `lba` (counts as a read).
    pub fn lookup(&mut self, lba: i64) -> Replayed {
        match &mut self.evidence {
            Evidence::Bad(r) => {
                let i = r.partition_point(|&(_, b)| b <= lba);
                match r.get(i) {
                    Some(&(a, _)) if a <= lba => Replayed::Fail(Sense::UNRECOVERED_READ.at(lba)),
                    _ => Replayed::Image,
                }
            }
            Evidence::Store(store) => {
                let samples = match store.samples(lba) {
                    Ok(s) => s,
                    Err(_) => return Replayed::Fail(Sense::new(HARDWARE_ERROR, 0x44, 0).at(lba)),
                };
                if samples.is_empty() {
                    return Replayed::Image;
                }
                let n = samples.len();
                let k = self.reads.entry(lba).or_insert(0);
                let i = match self.choice {
                    SampleChoice::Rotate => (*k % n as u64) as usize,
                    SampleChoice::Fixed(i) => i.min(n - 1),
                    SampleChoice::Seeded(seed) => Rng::new(
                        seed ^ (lba as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
                            ^ k.wrapping_mul(0xD1B5_4A32_D192_ED03),
                    )
                    .below(n),
                };
                *k += 1;
                match &samples[i].outcome {
                    ReadOutcome::Failed { sense } => Replayed::Fail(failed_sense(*sense).at(lba)),
                    ReadOutcome::Data { bytes, c2 } => match <[u8; 2352]>::try_from(&bytes[..]) {
                        Ok(raw) => Replayed::Raw {
                            data: Box::new(raw),
                            c2: c2
                                .as_ref()
                                .and_then(|c| <[u8; C2_LEN]>::try_from(&c[..]).ok())
                                .map(Box::new),
                        },
                        Err(_) => Replayed::Cooked(bytes.clone()),
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_merge_and_lookup() {
        let mut r = Replay::from_bad_ranges(vec![5..7, 1..3, 2..4, 10..10], "t");
        assert_eq!(r.bad_ranges(), vec![1..4, 5..7]);
        let fails: Vec<i64> = (0..8)
            .filter(|&l| matches!(r.lookup(l), Replayed::Fail(_)))
            .collect();
        assert_eq!(fails, vec![1, 2, 3, 5, 6]);
        assert_eq!(r.lookup(3), Replayed::Fail(Sense::UNRECOVERED_READ.at(3)));
    }

    #[test]
    fn choice_parse() {
        assert_eq!(SampleChoice::parse("rotate"), Some(SampleChoice::Rotate));
        assert_eq!(SampleChoice::parse("2"), Some(SampleChoice::Fixed(2)));
        assert_eq!(
            SampleChoice::parse("seed:42"),
            Some(SampleChoice::Seeded(42))
        );
        assert_eq!(SampleChoice::parse("x"), None);
        for c in [
            SampleChoice::Rotate,
            SampleChoice::Fixed(3),
            SampleChoice::Seeded(9),
        ] {
            assert_eq!(SampleChoice::parse(&c.describe()), Some(c));
        }
    }

    #[test]
    fn captured_sense_policy() {
        assert_eq!(failed_sense(Some((3, 0x11, 5))), Sense::new(3, 0x11, 5));
        assert_eq!(failed_sense(Some((2, 0x3a, 0))), Sense::UNRECOVERED_READ);
        assert_eq!(failed_sense(Some((6, 0x28, 0))), Sense::UNRECOVERED_READ);
        assert_eq!(failed_sense(None), Sense::UNRECOVERED_READ);
    }
}
