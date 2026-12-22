// SPDX-License-Identifier: GPL-3.0-or-later
//! Merge algorithm tests on simulated damaged discs.
//!
//! Provenance: our own tests.

mod common;

use common::*;
use drivesalvage_merge::{
    c2_len, c2_set, merge_range, CheckResult, Class, MemSamples, MergeConfig, Merger, NoCheck,
    ReadSample, RepairMethod, RepairResult, RunOptions, SampleSource, SectorCheck, SectorStatus,
};

fn merger() -> Merger<MockCheck> {
    Merger::new(SS, MockCheck::new(), MergeConfig::default())
}

/// A smaller search budget for tests that merge the same disc many times (the
/// mock code is slow in debug builds).
fn fast_merger() -> Merger<MockCheck> {
    let cfg = MergeConfig {
        search_budget: 256,
        ..MergeConfig::default()
    };
    Merger::new(SS, MockCheck::new(), cfg)
}

/// Every recovered sector must be byte-identical to the original.
fn assert_no_false_positive(disc: &Disc, lba: i64, status: &SectorStatus, data: &Option<Vec<u8>>) {
    if status.is_recovered() {
        assert_eq!(
            data.as_deref(),
            Some(disc.original(lba)),
            "LBA {lba}: {status:?} but data differs from the original"
        );
    }
}

#[test]
fn clean_reads_verify_and_report_the_sample() {
    let disc = Disc::new(1, 0, 8, |_, _| None);
    let mut rng = Rng::new(2);
    let mut mem = MemSamples::new(SS);
    disc.read_passes(&mut mem, 1, 2, &drive("A"), &ReadModel::default(), &mut rng);
    let m = merger();
    for i in 0..8 {
        let lba = disc.lba(i);
        let samples = mem.samples_at(lba).unwrap();
        let r = m.merge_sector(lba, &samples);
        assert_eq!(r.status, SectorStatus::Verified);
        assert_eq!(r.contributors.len(), 1);
        assert_eq!(r.data.as_deref(), Some(disc.original(lba)));
    }
}

#[test]
fn single_sample_with_few_c2_erasures_is_repaired() {
    let disc = Disc::new(3, 100, 1, |_, _| None);
    let lba = disc.lba(0);
    let mut bytes = disc.original(lba).to_vec();
    let mut c2 = vec![0u8; c2_len(SS)];
    // One erasure in each of 10 different parity groups.
    for k in 0..10 {
        let pos = 200 + k * 17;
        bytes[pos] ^= 0x5A;
        c2_set(&mut c2, pos, true);
    }
    let s = ReadSample::data(lba, 1, drive("A"), bytes, Some(c2));
    let r = merger().merge_sector(lba, &[s]);
    assert_eq!(
        r.status,
        SectorStatus::Repaired {
            method: RepairMethod::SampleEcc
        }
    );
    assert_eq!(r.data.as_deref(), Some(disc.original(lba)));
}

#[test]
fn merging_recovers_sectors_no_single_read_can() {
    let n = 40;
    let disc = Disc::new(11, 0, n, |_, rng| Some(heavy(rng, 300, 0.3)));
    let mut rng = Rng::new(12);
    let mut mem = MemSamples::new(SS);
    disc.read_passes(&mut mem, 1, 6, &drive("A"), &ReadModel::default(), &mut rng);
    let m = merger();
    let mut single_recoverable = 0;
    let mut merged_only = 0;
    let mut by_class = std::collections::BTreeMap::new();
    for i in 0..n {
        let lba = disc.lba(i);
        let samples = mem.samples_at(lba).unwrap();
        let single = samples.iter().any(|s| {
            m.merge_sector(lba, std::slice::from_ref(s))
                .status
                .is_recovered()
        });
        let r = m.merge_sector(lba, &samples);
        assert_no_false_positive(&disc, lba, &r.status, &r.data);
        *by_class.entry(r.status.class()).or_insert(0) += 1;
        if single {
            single_recoverable += 1;
        } else if r.status.is_recovered() {
            merged_only += 1;
        }
    }
    eprintln!("single={single_recoverable} merged_only={merged_only} classes={by_class:?}");
    assert_eq!(
        single_recoverable, 0,
        "damage model should defeat single reads"
    );
    assert!(merged_only >= 34, "merge rescued only {merged_only} of {n}");
}

/// A checker that cannot repair: only the vote and the search can help.
#[test]
fn search_finds_the_right_combination() {
    let disc = Disc::new(21, 7, 1, |_, _| None);
    let lba = disc.lba(0);
    let orig = disc.original(lba).to_vec();
    // Two reads with unflagged errors at different places: the vote ties at six
    // positions and picks one read's (wrong) value at some of them.
    let mut a = orig.clone();
    let mut b = orig.clone();
    for &p in &[100usize, 700, 1300] {
        a[p] ^= 0x11;
    }
    for &p in &[400usize, 1000, 1600] {
        b[p] ^= 0x22;
    }
    let clean = Some(vec![0u8; c2_len(SS)]);
    let samples = vec![
        ReadSample::data(lba, 1, drive("A"), a, clean.clone()),
        ReadSample::data(lba, 2, drive("A"), b, clean),
    ];
    let m = Merger::new(SS, MockCheck::without_repair(), MergeConfig::default());
    let r = m.merge_sector(lba, &samples);
    match r.status {
        SectorStatus::Searched {
            candidates_tried,
            with_repair,
        } => {
            assert!(!with_repair);
            assert!((1..64).contains(&candidates_tried), "{candidates_tried}");
        }
        other => panic!("expected Searched, got {other:?}"),
    }
    assert_eq!(r.data.as_deref(), Some(orig.as_slice()));
    assert_eq!(r.contributors, vec![0, 1]);

    // Without a search budget the same samples stay a best guess with the six
    // disputed bytes marked.
    let cfg = MergeConfig {
        search_budget: 0,
        ..MergeConfig::default()
    };
    let m = Merger::new(SS, MockCheck::without_repair(), cfg);
    let r = m.merge_sector(lba, &samples);
    assert_eq!(
        r.status,
        SectorStatus::BestGuess {
            low_confidence_bytes: 6
        }
    );
    let conf = r.confidence.unwrap();
    assert_eq!(conf[100], 128);
    assert_eq!(conf[0], 255);
}

#[test]
fn search_with_repair_fixes_disagreement_plus_erasures() {
    let disc = Disc::new(22, 0, 1, |_, _| None);
    let lba = 0;
    let orig = disc.original(lba).to_vec();
    let mut a = orig.clone();
    let mut b = orig.clone();
    a[300] ^= 0x01; // unflagged, disputed
    b[900] ^= 0x02; // unflagged, disputed
    let mut c2a = vec![0u8; c2_len(SS)];
    let mut c2b = vec![0u8; c2_len(SS)];
    // Both reads garble byte 316 and flag it: an erasure the search cannot vary,
    // in the same parity group as 300, so repairing the plain vote fails.
    a[316] ^= 0x40;
    b[316] ^= 0x41;
    c2_set(&mut c2a, 316, true);
    c2_set(&mut c2b, 316, true);
    let samples = vec![
        ReadSample::data(lba, 1, drive("A"), a, Some(c2a)),
        ReadSample::data(lba, 2, drive("B"), b, Some(c2b)),
    ];
    let r = merger().merge_sector(lba, &samples);
    assert!(
        matches!(
            r.status,
            SectorStatus::Searched {
                with_repair: true,
                ..
            }
        ),
        "{:?}",
        r.status
    );
    assert_eq!(r.data.as_deref(), Some(orig.as_slice()));
}

#[test]
fn persistent_damage_stays_best_guess_never_wrong_verified() {
    let n = 30;
    let disc = Disc::new(31, 0, n, |i, rng| {
        let mut d = heavy(rng, 400, 0.4);
        // Every third sector has 40 bytes garbled on every read: no read ever
        // carries their true value.
        if i % 3 == 0 {
            d.persistent = d.region.clone().step_by(10).collect();
        }
        Some(d)
    });
    let mut rng = Rng::new(32);
    let mut mem = MemSamples::new(SS);
    let model = ReadModel {
        c2_detect: 0.8,
        c2_false_positive: 0.01,
        fail: 0.2,
        with_c2: true,
    };
    disc.read_passes(&mut mem, 1, 5, &drive("A"), &model, &mut rng);
    let m = merger();
    let mut best_guess = 0;
    for i in 0..n {
        let lba = disc.lba(i);
        let samples = mem.samples_at(lba).unwrap();
        let r = m.merge_sector(lba, &samples);
        assert_no_false_positive(&disc, lba, &r.status, &r.data);
        if i % 3 == 0 {
            assert!(
                !r.status.is_recovered(),
                "LBA {lba} cannot be recovered but got {:?}",
                r.status
            );
            if let SectorStatus::BestGuess {
                low_confidence_bytes,
            } = r.status
            {
                assert!(low_confidence_bytes > 0);
                best_guess += 1;
            }
        }
    }
    assert!(best_guess >= 8);
}

#[test]
fn no_check_never_promotes() {
    let disc = Disc::new(41, 0, 10, |i, rng| {
        (i % 2 == 0).then(|| heavy(rng, 200, 0.2))
    });
    let mut rng = Rng::new(42);
    let mut mem = MemSamples::new(SS);
    disc.read_passes(&mut mem, 1, 4, &drive("A"), &ReadModel::default(), &mut rng);
    let m = Merger::new(SS, NoCheck, MergeConfig::default());
    for i in 0..10 {
        let lba = disc.lba(i);
        let samples = mem.samples_at(lba).unwrap();
        let r = m.merge_sector(lba, &samples);
        assert!(
            matches!(r.status.class(), Class::BestGuess | Class::NoData),
            "{:?}",
            r.status
        );
        assert_eq!(
            r.candidates_tried, 0,
            "search must be skipped when unchecked"
        );
        if i % 2 == 1 {
            // Undamaged: the vote is exact even though it cannot be verified.
            assert_eq!(
                r.status,
                SectorStatus::BestGuess {
                    low_confidence_bytes: 0
                }
            );
            assert_eq!(r.data.as_deref(), Some(disc.original(lba)));
        }
    }
}

/// Claims every repair succeeded without changing anything, and cannot check.
struct LyingChecker {
    verdict: CheckResult,
}

impl SectorCheck for LyingChecker {
    fn check(&self, _: i64, _: &[u8]) -> CheckResult {
        self.verdict
    }
    fn repair(&self, _: i64, _: &mut [u8], _: &[bool]) -> RepairResult {
        RepairResult::Repaired
    }
}

#[test]
fn repair_claims_are_rechecked() {
    let disc = Disc::new(51, 0, 1, |_, rng| Some(heavy(rng, 100, 0.5)));
    let mut rng = Rng::new(52);
    let mut mem = MemSamples::new(SS);
    disc.read_passes(&mut mem, 1, 3, &drive("A"), &ReadModel::default(), &mut rng);
    let samples = mem.samples_at(0).unwrap();
    for verdict in [CheckResult::Unknown, CheckResult::Invalid] {
        let m = Merger::new(SS, LyingChecker { verdict }, MergeConfig::default());
        let r = m.merge_sector(0, &samples);
        assert!(!r.status.is_recovered(), "{verdict:?}: {:?}", r.status);
        assert!(r.repairs_rejected > 0);
    }
}

#[test]
fn samples_without_c2_still_vote() {
    let n = 20;
    let disc = Disc::new(61, 0, n, |_, rng| Some(heavy(rng, 60, 0.15)));
    let mut rng = Rng::new(62);
    let mut mem = MemSamples::new(SS);
    let model = ReadModel {
        with_c2: false,
        fail: 0.0,
        ..ReadModel::default()
    };
    disc.read_passes(&mut mem, 1, 7, &drive("A"), &model, &mut rng);
    let m = merger();
    let mut recovered = 0;
    for i in 0..n {
        let lba = disc.lba(i);
        let r = m.merge_sector(lba, &mem.samples_at(lba).unwrap());
        assert_no_false_positive(&disc, lba, &r.status, &r.data);
        recovered += usize::from(r.status.is_recovered());
    }
    eprintln!("no-C2 recovered {recovered}/{n}");
    assert!(recovered >= 15, "{recovered}");
}

fn recovered_with_passes(disc: &Disc, all: &MemSamples, max_pass: u32) -> u64 {
    let mut subset = all.filtered(|s| s.pass <= max_pass);
    let opts = RunOptions {
        range: Some(disc.first_lba..disc.first_lba + disc.sectors.len() as i64),
        rescue_stats: false,
    };
    let run = merge_range(&mut subset, &fast_merger(), &opts, &mut []).unwrap();
    run.summary.recovered()
}

#[test]
fn rescue_curve_is_non_decreasing() {
    let n = 48;
    let disc = Disc::new(71, -150, n, |i, rng| match i % 4 {
        0 => None,
        1 => Some(heavy(rng, 120, 0.15)),
        2 => Some(heavy(rng, 300, 0.3)),
        _ => Some(heavy(rng, 500, 0.45)),
    });
    let mut rng = Rng::new(72);
    let mut all = MemSamples::new(SS);
    disc.read_passes(&mut all, 1, 8, &drive("A"), &ReadModel::default(), &mut rng);

    let curve: Vec<u64> = (1..=8)
        .map(|p| recovered_with_passes(&disc, &all, p))
        .collect();
    eprintln!("rescue curve {curve:?}");
    for w in curve.windows(2) {
        assert!(w[1] >= w[0], "curve decreased: {curve:?}");
    }
    assert!(curve[7] > curve[0] + 10, "{curve:?}");

    // The run's own per-pass rescue statistics agree with the final count and are
    // cumulative by construction.
    let opts = RunOptions {
        range: None,
        rescue_stats: true,
    };
    let mut src = all.clone();
    let run = merge_range(&mut src, &fast_merger(), &opts, &mut []).unwrap();
    let rc = run.rescue_curve();
    assert_eq!(rc.len(), 8);
    assert_eq!(rc.last().unwrap().1, run.summary.recovered());
    assert_eq!(run.summary.recovered(), curve[7]);
    for w in rc.windows(2) {
        assert!(w[1].1 >= w[0].1);
    }
    // Clean sectors are all rescued by pass 1.
    assert!(rc[0].1 >= (n / 4) as u64);
    for s in &run.sectors {
        assert_eq!(s.rescued_by_pass.is_some(), s.status.is_recovered());
    }
}

#[test]
fn two_drives_together_beat_each_alone() {
    let n = 40;
    let disc = Disc::new(81, 0, n, |_, rng| Some(heavy(rng, 300, 0.3)));
    let mut rng = Rng::new(82);
    let model = ReadModel::default();
    let mut a = MemSamples::new(SS);
    let mut b = MemSamples::new(SS);
    disc.read_passes(&mut a, 1, 3, &drive("A"), &model, &mut rng);
    disc.read_passes(&mut b, 1, 3, &drive("B"), &model, &mut rng);
    let mut both = a.clone();
    for lba in b.lbas() {
        for s in b.samples_at(lba).unwrap() {
            both.push(s);
        }
    }
    let opts = RunOptions::default();
    let m = fast_merger();
    let ra = merge_range(&mut a, &m, &opts, &mut []).unwrap();
    let rb = merge_range(&mut b, &m, &opts, &mut []).unwrap();
    let rab = merge_range(&mut both, &m, &opts, &mut []).unwrap();
    let (na, nb, nab) = (
        ra.summary.recovered(),
        rb.summary.recovered(),
        rab.summary.recovered(),
    );
    eprintln!("drive A {na}, drive B {nb}, both {nab}");
    assert!(nab > na.max(nb) + 5, "A {na} B {nb} both {nab}");
    assert_eq!(rab.summary.sources.len(), 2);
    assert!(rab
        .summary
        .sources
        .iter()
        .all(|s| s.contributed_sectors > 0));
}
