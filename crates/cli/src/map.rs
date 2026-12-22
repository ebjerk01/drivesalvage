// SPDX-License-Identifier: GPL-3.0-or-later
//! `map stats` and `map check`: GNU ddrescue mapfile summaries and validation.
//!
//! Provenance: original code over `drivesalvage-image`, which is written from the
//! public GNU ddrescue manual (chapters 5 and 8 for the statuses and the mapfile
//! structure). The mapfile is read only after `stat` shows a regular file.

use std::fmt::Write as _;
use std::path::Path;

use serde::Serialize;

use drivesalvage_image::mapfile::BlockStatus;
use drivesalvage_image::stats::human_bytes;
use drivesalvage_image::{ClusterOptions, MapReport, Mapfile, Phase};

use crate::args::MapStatsArgs;
use crate::files::read_regular_text;
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

/// Largest mapfile read (a mapfile is text; even a badly damaged 20 TB disk's
/// stays far below this).
const MAX_MAPFILE: u64 = 1 << 30;

/// Heat map cells per rendered row.
const HEATMAP_WIDTH: usize = 64;

/// Read and validate a mapfile. Errors name the file and, for format errors, the
/// line.
pub fn load(path: &Path) -> Result<Mapfile, String> {
    let text = read_regular_text("mapfile", path, MAX_MAPFILE)?;
    Mapfile::parse(&text).map_err(|e| format!("{}: invalid mapfile: {e}", path.display()))
}

fn phase_name(p: Phase) -> &'static str {
    match p {
        Phase::Copying => "copying",
        Phase::Trimming => "trimming",
        Phase::Sweeping => "sweeping",
        Phase::Scraping => "scraping",
        Phase::Retrying => "retrying",
        Phase::Filling => "filling",
        Phase::Generating => "generating",
        Phase::Finished => "finished",
    }
}

#[derive(Serialize)]
struct StatsOutput<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    mapfile: String,
    report: &'a MapReport,
}

/// `map stats`.
pub fn stats(a: &MapStatsArgs) -> Done {
    let map = match load(&a.mapfile) {
        Ok(m) => m,
        Err(e) => return Done::fail(e),
    };
    let clusters = ClusterOptions {
        max_gap: a.gap,
        ..ClusterOptions::default()
    };
    let report = MapReport::build(&map, &clusters, a.buckets);
    if a.json {
        return Done::ok(to_json(&StatsOutput {
            tool: TOOL,
            version: VERSION,
            command: "map stats",
            mapfile: a.mapfile.display().to_string(),
            report: &report,
        }));
    }
    Done::ok(render_stats(&a.mapfile, &report))
}

fn amount(bytes: u64, domain: u64) -> String {
    let pct = if domain == 0 {
        0.0
    } else {
        bytes as f64 * 100.0 / domain as f64
    };
    format!("{} ({bytes} bytes, {pct:.2}%)", human_bytes(bytes))
}

fn render_stats(path: &Path, r: &MapReport) -> String {
    let s = &r.stats;
    let mut o = String::new();
    line(&mut o, "Mapfile", path.display());
    line(
        &mut o,
        "Domain",
        format!(
            "0x{:X} - 0x{:X}, {} in {} blocks",
            s.domain_start,
            s.domain_end,
            human_bytes(s.domain_size),
            s.blocks
        ),
    );
    line(
        &mut o,
        "Current",
        format!(
            "{} at 0x{:X}{}",
            phase_name(s.current.phase),
            s.current.pos,
            s.current
                .pass
                .map_or(String::new(), |p| format!(", pass {p}"))
        ),
    );
    let d = s.domain_size;
    line(&mut o, "Rescued", amount(s.rescued, d));
    line(&mut o, "Non-tried", amount(s.non_tried, d));
    line(&mut o, "Non-trimmed", amount(s.non_trimmed, d));
    line(&mut o, "Non-scraped", amount(s.non_scraped, d));
    line(
        &mut o,
        "Bad sector",
        format!("{} in {} bad area(s)", amount(s.bad_sector, d), s.bad_areas),
    );

    let c = &r.clusters;
    let _ = writeln!(
        o,
        "\nError clusters: {} (problem areas at most {} apart merged)",
        c.total_clusters,
        human_bytes(c.options.max_gap)
    );
    if !c.largest.is_empty() {
        let _ = writeln!(
            o,
            "  {:>3}  {:<18} {:<18} {:>10} {:>10} {:>10}  worst",
            "#", "start", "end", "span", "problem", "bad"
        );
        for (i, e) in c.largest.iter().enumerate() {
            let _ = writeln!(
                o,
                "  {:>3}  0x{:<16X} 0x{:<16X} {:>10} {:>10} {:>10}  {}",
                i + 1,
                e.start,
                e.end,
                human_bytes(e.span()),
                human_bytes(e.problem_bytes),
                human_bytes(e.bad_sector_bytes),
                e.worst.description()
            );
        }
    }

    let _ = writeln!(
        o,
        "\nHeat map ({} cells, worst status per cell):",
        r.heatmap.len()
    );
    o.push_str(&r.heatmap.render(HEATMAP_WIDTH));
    o
}

/// Most errors listed by `map check` (the total is always given).
const MAX_LISTED_ERRORS: usize = 200;

/// `map check`: validate a mapfile and report every error, not just the first.
pub fn check(path: &Path) -> Done {
    let text = match read_regular_text("mapfile", path, MAX_MAPFILE) {
        Ok(t) => t,
        Err(e) => return Done::fail(e),
    };
    let errors = Mapfile::check_all(&text);
    if !errors.is_empty() {
        let mut msg = String::new();
        for e in errors.iter().take(MAX_LISTED_ERRORS) {
            let _ = writeln!(msg, "{}: invalid mapfile: {e}", path.display());
        }
        if errors.len() > MAX_LISTED_ERRORS {
            let _ = writeln!(
                msg,
                "... {} more not shown",
                errors.len() - MAX_LISTED_ERRORS
            );
        }
        let _ = write!(msg, "{} error(s) in {}", errors.len(), path.display());
        return Done::fail(msg);
    }
    match Mapfile::parse(&text).map_err(|e| format!("{}: invalid mapfile: {e}", path.display())) {
        Ok(map) => {
            let bad = map
                .blocks
                .iter()
                .filter(|b| b.status == BlockStatus::BadSector)
                .count();
            Done::ok(format!(
                "{}: valid mapfile: {} blocks covering 0x{:X} - 0x{:X} ({}), {} bad-sector \
                 block(s), current phase {}",
                path.display(),
                map.blocks.len(),
                map.domain_start(),
                map.domain_end(),
                human_bytes(map.domain_size()),
                bad,
                phase_name(map.current.phase)
            ))
        }
        Err(e) => Done::fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{DEFAULT_BUCKETS, DEFAULT_GAP};
    use crate::testutil::TempDir;

    const SAMPLE: &str = include_str!("../../image/tests/fixtures/sample_map.txt");

    fn args(path: &Path, json: bool) -> MapStatsArgs {
        MapStatsArgs {
            mapfile: path.to_path_buf(),
            json,
            buckets: DEFAULT_BUCKETS,
            gap: DEFAULT_GAP,
        }
    }

    #[test]
    fn stats_human_has_totals_clusters_and_heatmap() {
        let tmp = TempDir::new("map-stats");
        let p = tmp.join("disk.map");
        std::fs::write(&p, SAMPLE).unwrap();
        let d = stats(&args(&p, false));
        assert_eq!(d.code, 0, "{}", d.err);
        let o = &d.out;
        assert!(o.contains("trimming at 0xA000000, pass 1"), "{o}");
        assert!(o.contains("Bad sector:"), "{o}");
        assert!(o.contains("in 1 bad area(s)"), "{o}");
        // The trimmed/bad/scraped run near 64 MiB, and the non-tried tail.
        assert!(o.contains("Error clusters: 2"), "{o}");
        assert!(o.contains("Heat map (128 cells"), "{o}");
        assert!(o.contains("legend:"), "{o}");
        // 128 cells in rows of 64.
        assert_eq!(o.lines().filter(|l| l.starts_with("0x0")).count(), 2, "{o}");
    }

    #[test]
    fn stats_json_and_options() {
        let tmp = TempDir::new("map-json");
        let p = tmp.join("disk.map");
        std::fs::write(&p, SAMPLE).unwrap();
        let a = MapStatsArgs {
            buckets: 16,
            gap: 0,
            ..args(&p, true)
        };
        let d = stats(&a);
        assert_eq!(d.code, 0);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["command"], "map stats");
        let r = &v["report"];
        assert_eq!(r["stats"]["bad_sector"], 0x400);
        assert_eq!(r["stats"]["bad_areas"], 1);
        assert_eq!(r["heatmap"]["cells"].as_str().unwrap().len(), 16);
        assert_eq!(r["clusters"]["options"]["max_gap"], 0);
        // With no gap allowed, the three adjacent problem blocks still merge (they
        // touch), and the non-tried tail is separate.
        assert_eq!(r["clusters"]["total_clusters"], 2);
    }

    #[test]
    fn check_reports_line_numbers() {
        let tmp = TempDir::new("map-check");
        let good = tmp.join("good.map");
        std::fs::write(&good, SAMPLE).unwrap();
        let d = check(&good);
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(d.out.contains("valid mapfile: 6 blocks"), "{}", d.out);

        // Line 11 of the sample overlaps after editing its position.
        let bad = tmp.join("bad.map");
        let text = SAMPLE.replace("0x04010000  0x00000400  -", "0x04000000  0x00000400  -");
        std::fs::write(&bad, text).unwrap();
        let d = check(&bad);
        assert_eq!(d.code, 1);
        assert!(d.out.is_empty());
        assert!(
            d.err.contains("invalid mapfile: line 11: overlap"),
            "{}",
            d.err
        );

        std::fs::write(&bad, "0 ? 1\n0 0x200 x\n").unwrap();
        let d = check(&bad);
        assert!(d.err.contains("line 2: invalid status"), "{}", d.err);

        // Every error is reported, each with its line, plus a total.
        std::fs::write(
            &bad,
            "0 ? 1\n0 0x200 +\n0x100 0x100 -\n0x300 0 +\n0x300 0x100 x\n0x400 0x100\n\
             0x600 0x100 +\n",
        )
        .unwrap();
        let d = check(&bad);
        assert_eq!(d.code, 1);
        for want in [
            "line 3: overlap",
            "line 4: block has size zero",
            "line 5: invalid status",
            "line 6: expected 3 fields",
            "line 7: gap",
            "5 error(s) in",
        ] {
            assert!(d.err.contains(want), "{want}: {}", d.err);
        }
        // stats stops at the first error.
        let d = stats(&args(&bad, false));
        assert_eq!(d.code, 1);
        assert!(d.err.contains("line 3: overlap"), "{}", d.err);
        assert!(!d.err.contains("line 4"), "{}", d.err);
    }

    #[test]
    fn non_regular_mapfile_is_not_opened() {
        let tmp = TempDir::new("map-dir");
        let d = check(tmp.path());
        assert_eq!(d.code, 1);
        assert!(d.err.contains("not a regular file"), "{}", d.err);
        let d = check(&tmp.join("missing.map"));
        assert_eq!(d.code, 1);
        assert!(d.err.contains("cannot stat"), "{}", d.err);
    }
}
