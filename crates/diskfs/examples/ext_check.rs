// SPDX-License-Identifier: GPL-3.0-or-later
//! Read an ext2/3/4 volume image through the library API and print what was
//! found (a test and debugging aid; the `drivesalvage disk` command is the
//! user-facing front end).
//!
//! Usage: `ext_check IMAGE [--map MAPFILE] [--offset BYTES] [--deleted]
//! [--json] [--extract DIR] [--include-damaged]`
//!
//! Provenance: original code over this crate's API.

use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;

use drivesalvage_discfs::{extract_entries, BadRanges, DiscImage, ExtractOptions};
use drivesalvage_diskfs::{ext, FsOptions};
use drivesalvage_image::mapfile::Mapfile;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut image = None;
    let mut map = None;
    let mut offset = 0u64;
    let mut deleted = false;
    let mut json = false;
    let mut extract: Option<PathBuf> = None;
    let mut include_damaged = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--map" => map = args.next(),
            "--offset" => offset = args.next().and_then(|s| s.parse().ok()).unwrap_or(0),
            "--deleted" => deleted = true,
            "--json" => json = true,
            "--extract" => extract = args.next().map(PathBuf::from),
            "--include-damaged" => include_damaged = true,
            _ => image = Some(a),
        }
    }
    let Some(image) = image else {
        eprintln!("usage: ext_check IMAGE [--map MAPFILE] [--offset BYTES] [--deleted] [--json] [--extract DIR] [--include-damaged]");
        std::process::exit(2);
    };
    let bad = match &map {
        Some(m) => {
            let mf = Mapfile::load(m.as_ref()).unwrap_or_else(|e| {
                eprintln!("{m}: {e}");
                std::process::exit(1)
            });
            BadRanges::from_mapfile(&mf, offset)
        }
        None => BadRanges::new(),
    };
    let f = BufReader::new(File::open(&image).expect("open image"));
    let mut img = DiscImage::new(f, offset, bad).expect("image");
    if !ext::probe(&mut img) {
        eprintln!("no ext2/3/4 file system found");
        std::process::exit(1);
    }
    let rep = ext::analyze(&mut img, FsOptions { deleted });
    if json {
        println!("{}", serde_json::to_string_pretty(&rep).expect("json"));
    } else {
        println!(
            "{} label={:?} id={:?} size={} block={}",
            rep.kind.name(),
            rep.label,
            rep.id,
            rep.size_bytes,
            rep.cluster_bytes
        );
        for (k, v) in &rep.details {
            println!("  {k}: {v}");
        }
        for i in &rep.issues {
            println!("ISSUE {:?}: {}", i.severity, i.message);
        }
        for e in rep.entries.iter().chain(&rep.deleted) {
            println!(
                "{:<8} {:<10} {:>12} {}{}{} [{}]",
                format!("{:?}", e.kind),
                e.status.label(),
                e.size.map_or("-".into(), |s| s.to_string()),
                e.path,
                if e.deleted { " (deleted)" } else { "" },
                e.recovery
                    .map_or(String::new(), |r| format!(" recovery={r:?}")),
                e.notes.join("; ")
            );
        }
        println!("summary: {:?}", rep.summary);
    }
    if let Some(dir) = extract {
        let all: Vec<_> = rep.entries.iter().chain(&rep.deleted).cloned().collect();
        let opts = ExtractOptions {
            include_damaged,
            ..ExtractOptions::default()
        };
        let r = extract_entries(&mut img, &all, &dir, opts, None).expect("extract");
        eprintln!(
            "extracted {} files ({} bytes), {} skipped, {} errors",
            r.written.len(),
            r.bytes_written,
            r.skipped.len(),
            r.errors.len()
        );
        for e in &r.errors {
            eprintln!("error: {}: {}", e.path, e.reason);
        }
    }
}
