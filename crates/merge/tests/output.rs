// SPDX-License-Identifier: GPL-3.0-or-later
//! Output tests: merged image, ddrescue mapfile, JSONL report, summary, retry plan.
//!
//! Provenance: our own tests.

mod common;

use std::fs;

use common::*;
use drivesalvage_image::{BlockStatus, Mapfile};
use drivesalvage_merge::{
    merge_to_files, plan_retries, retry_lbas, Class, Contributor, MemSamples, MergeConfig,
    MergeError, Merger, OutputPaths, ReadSample, RepairMethod, RetryOptions, RunOptions,
    SectorStatus, SectorSummary,
};

fn paths(dir: &TempDir) -> OutputPaths {
    OutputPaths {
        image: dir.join("merged.raw"),
        mapfile: dir.join("merged.map"),
        report: dir.join("report.jsonl"),
        summary: dir.join("summary.json"),
    }
}

#[test]
fn files_are_consistent_and_mapfile_parses() {
    let dir = TempDir::new("out");
    let n = 32;
    // LBAs -150..-118: clean, heavy, hopeless, and some never read.
    let disc = Disc::new(101, -150, n, |i, rng| match i % 4 {
        0 => None,
        1 => Some(heavy(rng, 200, 0.2)),
        2 => {
            let mut d = heavy(rng, 300, 0.3);
            d.persistent = d.region.clone().step_by(7).collect();
            Some(d)
        }
        _ => None,
    });
    let mut rng = Rng::new(102);
    let mut mem = MemSamples::new(SS);
    disc.read_passes(&mut mem, 1, 4, &drive("A"), &ReadModel::default(), &mut rng);
    // Sectors 27..32 were never read; sector 26 only ever failed.
    let mut mem = mem.filtered(|s| s.lba < disc.lba(26));
    mem.push(ReadSample::failed(disc.lba(26), 1, drive("A"), None));
    let range = disc.lba(0)..disc.lba(n - 1) + 1;
    let merger = Merger::new(SS, MockCheck::new(), MergeConfig::default());
    let opts = RunOptions {
        range: Some(range.clone()),
        rescue_stats: true,
    };
    let p = paths(&dir);
    let run = merge_to_files(&mut mem, &merger, &opts, &p, false).unwrap();

    // Image: one sector per LBA.
    let image = fs::read(&p.image).unwrap();
    assert_eq!(image.len(), n * SS);
    for (i, s) in run.sectors.iter().enumerate() {
        assert_eq!(s.lba, disc.lba(i));
        let got = &image[i * SS..(i + 1) * SS];
        match s.status.class() {
            Class::Verified | Class::Repaired | Class::Searched | Class::Agreed => {
                assert_eq!(got, disc.original(s.lba))
            }
            Class::NoData => assert!(got.iter().all(|&b| b == 0)),
            Class::BestGuess => assert_ne!(got, disc.original(s.lba)),
        }
    }
    assert_eq!(run.sectors[26].status, SectorStatus::NoData);
    assert_eq!(run.sectors[26].samples, 1);
    assert_eq!(run.sectors[30].samples, 0);

    // Mapfile: parses with the image crate and matches the per-sector classes.
    let map = Mapfile::load(&p.mapfile).unwrap();
    assert_eq!(map.domain_start(), 0);
    assert_eq!(map.domain_size(), (n * SS) as u64);
    for (i, s) in run.sectors.iter().enumerate() {
        let pos = (i * SS) as u64;
        let b = map
            .blocks
            .iter()
            .find(|b| b.pos <= pos && pos < b.end())
            .unwrap();
        let want = if s.status.is_recovered() {
            BlockStatus::Finished
        } else if s.samples == 0 {
            BlockStatus::NonTried
        } else {
            BlockStatus::BadSector
        };
        assert_eq!(b.status, want, "LBA {}", s.lba);
        assert_eq!(b.size % SS as u64, 0);
    }
    assert_eq!(map, run.mapfile());
    assert!(map.comments.iter().any(|c| c.contains("LBA -150")));

    // Report: one JSON object per LBA, in order.
    let report = fs::read_to_string(&p.report).unwrap();
    let lines: Vec<serde_json::Value> = report
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), n);
    for (line, s) in lines.iter().zip(&run.sectors) {
        assert_eq!(line["lba"], s.lba);
        let class = line["class"].as_str().unwrap();
        let want = serde_json::to_value(s.status.class()).unwrap();
        assert_eq!(class, want.as_str().unwrap());
        assert_eq!(line["samples"], s.samples);
        assert_eq!(
            line["contributors"].as_array().unwrap().len(),
            s.contributors.len()
        );
        if class == "best_guess" {
            assert!(!line["low_confidence_runs"].as_array().unwrap().is_empty());
        }
        if s.status.is_recovered() {
            assert_eq!(line["mapfile"], "+");
            assert!(line["rescued_by_pass"].as_u64().is_some());
        }
    }
    let first = &lines[0];
    assert_eq!(first["class"], "verified");
    assert_eq!(first["contributors"][0]["drive"], "A");
    assert_eq!(first["contributors"][0]["method"], "read-cd-raw-c2");

    // Summary.
    let summary: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&p.summary).unwrap()).unwrap();
    let sm = &run.summary;
    assert_eq!(summary["sectors"], n as u64);
    assert_eq!(
        sm.verified + sm.repaired + sm.searched + sm.best_guess + sm.no_data + sm.untried,
        n as u64
    );
    assert_eq!(sm.untried, 5);
    assert_eq!(sm.no_data, 1);
    assert!(sm.verified >= 13, "{sm:?}");
    assert!(sm.best_guess >= 6, "{sm:?}");
    assert_eq!(summary["first_lba"], -150);
    assert_eq!(summary["passes"].as_array().unwrap().len(), 4);
    assert_eq!(sm.samples, sm.data_samples + sm.failed_samples);

    // Outputs are not overwritten unless asked; then they are.
    let mut again = mem.clone();
    let err = merge_to_files(&mut again, &merger, &opts, &p, false).unwrap_err();
    assert!(matches!(err, MergeError::Output(..)), "{err}");
    let run2 = merge_to_files(&mut again, &merger, &opts, &p, true).unwrap();
    assert_eq!(run2.sectors, run.sectors);
    assert_eq!(fs::read(&p.image).unwrap().len(), n * SS);
}

#[cfg(unix)]
#[test]
fn refuses_non_regular_outputs() {
    let dir = TempDir::new("dev");
    let mut p = paths(&dir);
    p.image = "/dev/null".into();
    let merger = Merger::new(SS, MockCheck::new(), MergeConfig::default());
    let mut mem = MemSamples::new(SS);
    let err = merge_to_files(&mut mem, &merger, &RunOptions::default(), &p, true).unwrap_err();
    assert!(matches!(err, MergeError::Output(..)), "{err}");
}

fn summary(lba: i64, status: SectorStatus, samples: u32) -> SectorSummary {
    SectorSummary {
        lba,
        status,
        samples,
        data_samples: samples,
        contributors: vec![Contributor { pass: 1, source: 0 }],
        rescued_by_pass: None,
        candidates_tried: 0,
    }
}

#[test]
fn retry_plan_groups_ranges() {
    use SectorStatus as S;
    let v = S::Verified;
    let bg = S::BestGuess {
        low_confidence_bytes: 3,
    };
    let rep = S::Repaired {
        method: RepairMethod::VoteEcc,
    };
    let secs = vec![
        summary(10, v, 1),
        summary(11, bg, 2),
        summary(12, S::NoData, 0),
        summary(13, v, 1),
        summary(14, rep, 3),
        summary(15, v, 1),
        summary(16, v, 1),
        summary(17, S::NoData, 9),
        summary(18, bg, 2),
    ];
    let r = plan_retries(&secs, &RetryOptions::default());
    let spans: Vec<(i64, i64)> = r.iter().map(|r| (r.start, r.end)).collect();
    assert_eq!(spans, vec![(11, 13), (14, 15), (17, 19)]);
    assert_eq!((r[0].best_guess, r[0].untried, r[0].min_samples), (1, 1, 0));
    assert_eq!(r[1].recovered_unverified, 1);
    assert_eq!((r[2].no_data, r[2].best_guess), (1, 1));
    assert_eq!(retry_lbas(&r).collect::<Vec<_>>(), vec![11, 12, 14, 17, 18]);

    let opts = RetryOptions {
        skip_recovered: true,
        max_samples: Some(5),
        join_gap: 0,
    };
    let r = plan_retries(&secs, &opts);
    let spans: Vec<(i64, i64)> = r.iter().map(|r| (r.start, r.end)).collect();
    assert_eq!(spans, vec![(11, 13), (18, 19)]);

    let opts = RetryOptions {
        join_gap: 2,
        ..RetryOptions::default()
    };
    let r = plan_retries(&secs, &opts);
    let spans: Vec<(i64, i64)> = r.iter().map(|r| (r.start, r.end)).collect();
    assert_eq!(spans, vec![(11, 19)]);
    assert_eq!(r[0].filler, 3);
    assert_eq!(r[0].len(), 8);

    // A hole in the input (LBA 100 follows 18) is never joined across.
    let mut holes = secs.clone();
    holes.push(summary(100, bg, 1));
    let r = plan_retries(
        &holes,
        &RetryOptions {
            join_gap: 1000,
            ..RetryOptions::default()
        },
    );
    let spans: Vec<(i64, i64)> = r.iter().map(|r| (r.start, r.end)).collect();
    assert_eq!(spans, vec![(11, 19), (100, 101)]);
}
