// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end: the merge engine with the real CD-ROM checker (`CdCheck`) on
//! synthetic Mode 1 sectors damaged differently on each read.
//!
//! Provenance: our own tests; generated sectors only.

use drivesalvage_cdsector::synth::{c2_for, corrupt_burst, corrupt_random, random_sector, Rng};
use drivesalvage_cdsector::{Mode, SECTOR_SIZE};
use drivesalvage_merge::{
    CdCheck, CheckResult, MergeConfig, Merger, ReadOutcome, ReadSample, SectorCheck, SectorStatus,
    SourceId,
};

const SECTORS: i64 = 24;
const READS: u32 = 5;

fn config() -> MergeConfig {
    MergeConfig {
        // CdCheck repair is far slower than the mock in debug builds.
        search_budget: 64,
        ..MergeConfig::default()
    }
}

/// One damaged read: a long scratch burst (too long for one read's ECC) plus a few
/// scattered errors; C2 flags most garbled bytes, misses a few, adds false flags.
fn damaged_read(original: &[u8; SECTOR_SIZE], rng: &mut Rng) -> (Vec<u8>, Vec<u8>) {
    let mut s = *original;
    let start = rng.in_range(16..SECTOR_SIZE - 400);
    let len = rng.in_range(250..400);
    let mut bad = corrupt_burst(&mut s, rng, start, len);
    bad.extend(corrupt_random(&mut s, rng, 6, 16..SECTOR_SIZE));
    // The drive misses about 1 in 20 garbled bytes.
    let flagged: Vec<usize> = bad.iter().copied().filter(|_| rng.below(20) != 0).collect();
    let c2 = c2_for(&flagged, rng, 30);
    (s.to_vec(), c2.to_mmc().to_vec())
}

fn sample(lba: i64, pass: u32, bytes: Vec<u8>, c2: Vec<u8>) -> ReadSample {
    ReadSample {
        lba,
        pass,
        source: SourceId::new("synthetic drive", 0, "read-cd-raw-c2"),
        outcome: ReadOutcome::Data {
            bytes,
            c2: Some(c2),
        },
    }
}

#[test]
fn merging_reads_recovers_cd_sectors_no_single_read_can() {
    let mut rng = Rng::new(0x5eed_cd01);
    let merger = Merger::new(SECTOR_SIZE, CdCheck::new(), config());
    let mut merged_ok = 0;
    let mut best_single = 0;
    for lba in 0..SECTORS {
        let original = random_sector(&mut rng, Mode::Mode1, lba as i32);
        let reads: Vec<ReadSample> = (0..READS)
            .map(|pass| {
                let (bytes, c2) = damaged_read(&original, &mut rng);
                sample(lba, pass, bytes, c2)
            })
            .collect();
        let singles = reads
            .iter()
            .filter(|r| {
                merger
                    .merge_sector(lba, std::slice::from_ref(r))
                    .status
                    .is_recovered()
            })
            .count();
        best_single += usize::from(singles > 0);
        let result = merger.merge_sector(lba, &reads);
        if result.status.is_recovered() {
            assert_eq!(
                result.data.as_deref(),
                Some(&original[..]),
                "lba {lba}: recovered data differs from the original"
            );
            merged_ok += 1;
        }
    }
    eprintln!(
        "cd merge: {merged_ok}/{SECTORS} recovered by merging; {best_single} by a single read"
    );
    assert!(
        merged_ok >= 20,
        "merged recovered only {merged_ok}/{SECTORS} (single reads: {best_single})"
    );
    assert!(
        merged_ok > best_single,
        "merging gained nothing over single reads"
    );
}

#[test]
fn a_valid_sector_at_the_wrong_lba_is_not_accepted() {
    let mut rng = Rng::new(7);
    let sector = random_sector(&mut rng, Mode::Mode1, 100);
    let check = CdCheck::new();
    assert_eq!(check.check(100, &sector), CheckResult::Valid);
    assert_eq!(check.check(101, &sector), CheckResult::Invalid);
    assert_eq!(
        CdCheck::without_address_check().check(101, &sector),
        CheckResult::Valid
    );
    let merger = Merger::new(SECTOR_SIZE, CdCheck::new(), config());
    let c2 = vec![0u8; SECTOR_SIZE / 8];
    let result = merger.merge_sector(101, &[sample(101, 0, sector.to_vec(), c2)]);
    assert!(
        !result.status.is_recovered(),
        "misplaced sector accepted: {:?}",
        result.status
    );
}

#[test]
fn audio_like_sectors_are_never_promoted() {
    let mut rng = Rng::new(9);
    let mut audio = vec![0u8; SECTOR_SIZE];
    rng.fill(&mut audio);
    let check = CdCheck::new();
    assert_eq!(check.check(0, &audio), CheckResult::Unknown);
    let merger = Merger::new(SECTOR_SIZE, CdCheck::new(), config());
    let c2 = vec![0u8; SECTOR_SIZE / 8];
    let reads: Vec<ReadSample> = (0..3)
        .map(|p| sample(0, p, audio.clone(), c2.clone()))
        .collect();
    let result = merger.merge_sector(0, &reads);
    assert!(
        matches!(result.status, SectorStatus::BestGuess { .. }),
        "{:?}",
        result.status
    );
}

#[test]
fn wrong_sized_samples_are_unknown() {
    assert_eq!(CdCheck::new().check(0, &[0u8; 2048]), CheckResult::Unknown);
}
