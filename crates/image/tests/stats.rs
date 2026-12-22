// SPDX-License-Identifier: GPL-3.0-or-later
//! Map statistics, error clusters and heat map tests.
//!
//! Provenance: our own tests.

mod common;

use drivesalvage_image::stats::{human_bytes, StatusTotal};
use drivesalvage_image::{
    BlockStatus, ClusterOptions, ClusterReport, HeatMap, MapReport, MapStats, Mapfile,
};

fn map(text: &str) -> Mapfile {
    Mapfile::parse(text).unwrap()
}

#[test]
fn sample_totals() {
    let s = MapStats::compute(&map(common::SAMPLE));
    assert_eq!(s.domain_size, 0x2000_0000);
    assert_eq!(s.rescued, 0x0400_0000 + 0x05FE_C000);
    assert_eq!(s.non_trimmed, 0x1_0000);
    assert_eq!(s.bad_sector, 0x400);
    assert_eq!(s.non_scraped, 0x3C00);
    assert_eq!(s.non_tried, 0x1600_0000);
    assert_eq!(s.tried, 0x1_0000 + 0x400 + 0x3C00);
    assert_eq!(s.rescued + s.tried + s.non_tried, s.domain_size);
    assert_eq!(s.bad_areas, 1);
    assert_eq!(s.blocks, 6);
    let expect_pct = (0x0400_0000 + 0x05FE_C000) as f64 * 100.0 / 0x2000_0000 as f64;
    assert!((s.rescued_percent - expect_pct).abs() < 1e-9);
    let sum: f64 = s.by_status.iter().map(|t| t.percent).sum();
    assert!((sum - 100.0).abs() < 1e-9);
    let finished: &StatusTotal = &s.by_status[0];
    assert_eq!(
        (finished.status, finished.symbol, finished.blocks),
        (BlockStatus::Finished, '+', 2)
    );
}

#[test]
fn bad_areas_count_separate_runs() {
    // Two adjacent bad-sector blocks are one area; a finished block splits areas;
    // non-trimmed and non-scraped blocks are not bad areas.
    let s = MapStats::compute(&map(
        "0 - 1\n0 1 -\n1 1 -\n2 1 +\n3 1 -\n4 1 *\n5 1 /\n6 1 -\n",
    ));
    assert_eq!(s.bad_areas, 3);
    assert_eq!(s.bad_sector, 4);
}

#[test]
fn empty_block_list() {
    let m = map("0 ? 1\n");
    let s = MapStats::compute(&m);
    assert_eq!((s.domain_size, s.rescued_percent, s.bad_areas), (0, 0.0, 0));
    let h = HeatMap::compute(&m, 40);
    assert!(h.is_empty());
    assert!(h.render(10).contains("legend:"));
    assert_eq!(
        ClusterReport::compute(&m, &ClusterOptions::default()).total_clusters,
        0
    );
}

const MIB: u64 = 1 << 20;

fn clustered_map() -> Mapfile {
    // Problem areas: A at 10 MiB (4 KiB bad), B 512 KiB after A (8 KiB non-scraped),
    // C at 50 MiB (64 KiB non-trimmed), D at 90 MiB (1 KiB bad).
    let blocks = [
        (0, 10 * MIB, '+'),
        (10 * MIB, 4096, '-'),
        (10 * MIB + 4096, 512 * 1024, '+'),
        (10 * MIB + 4096 + 512 * 1024, 8192, '/'),
        (
            10 * MIB + 12288 + 512 * 1024,
            50 * MIB - (10 * MIB + 12288 + 512 * 1024),
            '+',
        ),
        (50 * MIB, 65536, '*'),
        (50 * MIB + 65536, 40 * MIB - 65536, '+'),
        (90 * MIB, 1024, '-'),
        (90 * MIB + 1024, 10 * MIB - 1024, '+'),
    ];
    let mut text = String::from("0 + 1\n");
    for (p, s, c) in blocks {
        text.push_str(&format!("{p} {s} {c}\n"));
    }
    map(&text)
}

#[test]
fn clusters_merge_within_gap_and_sort_by_size() {
    let m = clustered_map();
    let r = ClusterReport::compute(&m, &ClusterOptions::default());
    assert_eq!(r.total_clusters, 3);
    let c = &r.largest;
    assert_eq!(c[0].start, 50 * MIB);
    assert_eq!(c[0].problem_bytes, 65536);
    assert_eq!(c[0].worst, BlockStatus::NonTrimmed);
    // A and B merged across the 512 KiB gap.
    assert_eq!(c[1].start, 10 * MIB);
    assert_eq!(c[1].end, 10 * MIB + 12288 + 512 * 1024);
    assert_eq!(c[1].span(), 12288 + 512 * 1024);
    assert_eq!(
        (c[1].problem_bytes, c[1].bad_sector_bytes, c[1].blocks),
        (12288, 4096, 2)
    );
    assert_eq!(c[1].worst, BlockStatus::BadSector);
    assert_eq!((c[2].start, c[2].problem_bytes), (90 * MIB, 1024));
}

#[test]
fn cluster_options_gap_top_and_statuses() {
    let m = clustered_map();
    let tight = ClusterOptions {
        max_gap: 1024,
        ..ClusterOptions::default()
    };
    assert_eq!(ClusterReport::compute(&m, &tight).total_clusters, 4);
    let wide = ClusterOptions {
        max_gap: 100 * MIB,
        top: 1,
        ..ClusterOptions::default()
    };
    let r = ClusterReport::compute(&m, &wide);
    assert_eq!((r.total_clusters, r.largest.len()), (1, 1));
    assert_eq!(r.largest[0].problem_bytes, 4096 + 8192 + 65536 + 1024);
    let bad_only = ClusterOptions {
        statuses: vec![BlockStatus::BadSector],
        ..ClusterOptions::default()
    };
    let r = ClusterReport::compute(&m, &bad_only);
    assert_eq!(r.total_clusters, 2);
    assert_eq!(r.largest[0].problem_bytes, 4096);
}

#[test]
fn heat_map_worst_status_per_bucket() {
    let m = map(common::SAMPLE);
    let h = HeatMap::compute(&m, 8);
    assert_eq!(h.cells, "+-??????");
    assert_eq!(h.cell_range(1), (0x0400_0000, 0x0800_0000));
    let h = HeatMap::compute(&m, 16);
    assert_eq!(h.cells, "++-++???????????");
    let text = h.render(8);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "0x000000000000 |++-++???|");
    assert_eq!(lines[1], "0x000010000000 |????????|");
    assert!(
        lines[2].starts_with("1 cell = about 33.6 MB"),
        "{}",
        lines[2]
    );
    assert!(
        lines[3].starts_with("legend:  + finished  ? non-tried"),
        "{}",
        lines[3]
    );
    assert!(lines[3].contains("- failed, bad sector(s)"));
}

#[test]
fn heat_map_small_domain_and_unaligned_buckets() {
    let m = map("0 ? 1\n0 3 +\n3 1 -\n4 3 ?\n");
    let h = HeatMap::compute(&m, 100);
    assert_eq!(
        h.cells, "+++-???",
        "one cell per byte when the domain is small"
    );
    let h = HeatMap::compute(&m, 3);
    // Buckets [0,2) [2,4) [4,7).
    assert_eq!(h.cells, "+-?");
}

#[test]
fn heat_map_of_large_map() {
    let m = map(&common::synthetic_map(100_000));
    let h = HeatMap::compute(&m, 80);
    assert_eq!(h.len(), 80);
    assert!(
        h.cells.chars().all(|c| c == '-'),
        "every bucket holds a bad block"
    );
    let s = MapStats::compute(&m);
    assert_eq!(s.bad_areas, 12_500);
    assert_eq!(s.rescued, 50_000 * 4096);
}

#[test]
fn report_serialises_to_json() {
    let m = map(common::SAMPLE);
    let r = MapReport::build(&m, &ClusterOptions::default(), 16);
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(v["stats"]["bad_areas"], 1);
    assert_eq!(v["stats"]["current"]["phase"], "trimming");
    assert_eq!(v["stats"]["by_status"][4]["status"], "bad-sector");
    assert_eq!(v["stats"]["by_status"][4]["symbol"], "-");
    // The failed run around 64 MiB, and the non-tried tail.
    assert_eq!(v["clusters"]["total_clusters"], 2);
    assert_eq!(v["clusters"]["largest"][1]["worst"], "bad-sector");
    assert_eq!(v["heatmap"]["cells"], "++-++???????????");
    assert_eq!(v["heatmap"]["legend"][0]["symbol"], "+");
}

#[test]
fn human_sizes() {
    assert_eq!(human_bytes(0), "0 B");
    assert_eq!(human_bytes(33_554_432), "33.6 MB");
}
