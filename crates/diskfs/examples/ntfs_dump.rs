// SPDX-License-Identifier: GPL-3.0-or-later
//! Developer tool: list (and optionally extract) an NTFS volume image through
//! the library API.
//!
//! `ntfs_dump IMAGE [MAPFILE|-] [--deleted] [--extract DIR] [--sha]`
//!
//! Provenance: original code.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use drivesalvage_discfs::{extract_entries, BadRanges, DiscImage, ExtractOptions};
use drivesalvage_diskfs::{ntfs, FsOptions};
use drivesalvage_image::mapfile::Mapfile;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let img_path = args
        .first()
        .expect("usage: ntfs_dump IMAGE [MAPFILE|-] [--deleted] [--extract DIR]");
    let bad = match args.get(1).filter(|a| !a.starts_with("--") && *a != "-") {
        Some(m) => {
            let text = std::fs::read_to_string(m).expect("read mapfile");
            BadRanges::from_mapfile(&Mapfile::parse(&text).expect("parse mapfile"), 0)
        }
        None => BadRanges::new(),
    };
    let deleted = args.iter().any(|a| a == "--deleted");
    let f = BufReader::new(File::open(img_path).expect("open image"));
    let mut img = DiscImage::new(f, 0, bad).expect("image");
    println!("probe: {}", ntfs::probe(&mut img));
    let rep = ntfs::analyze(&mut img, FsOptions { deleted });
    println!(
        "label={:?} id={:?} size={} cluster={}",
        rep.label, rep.id, rep.size_bytes, rep.cluster_bytes
    );
    for (k, v) in &rep.details {
        println!("  {k} = {v}");
    }
    for i in &rep.issues {
        println!(
            "ISSUE {:?} sector={:?}: {}",
            i.severity, i.sector, i.message
        );
    }
    for (tag, list) in [("", &rep.entries), ("DEL ", &rep.deleted)] {
        for e in list {
            println!(
                "{tag}{:?} {} size={:?} {} {}{}{:?} mtime={:?} notes={:?}",
                e.kind,
                e.path,
                e.size,
                e.status.label(),
                if e.reconstructed {
                    "reconstructed "
                } else {
                    ""
                },
                if e.deleted { "deleted " } else { "" },
                e.recovery,
                e.mtime,
                e.notes
            );
        }
    }
    println!("summary: {:?}", rep.summary);
    if let Some(i) = args.iter().position(|a| a == "--extract") {
        let dir = Path::new(args.get(i + 1).expect("--extract DIR"));
        let opts = ExtractOptions {
            include_damaged: true,
            ..ExtractOptions::default()
        };
        let r = extract_entries(&mut img, &rep.entries, dir, opts, None).expect("extract");
        println!(
            "extracted {} files, {} bytes, errors {:?}",
            r.written.len(),
            r.bytes_written,
            r.errors
        );
        if deleted {
            let r = extract_entries(&mut img, &rep.deleted, &dir.join("_deleted"), opts, None)
                .expect("extract");
            println!(
                "extracted {} deleted files, errors {:?}",
                r.written.len(),
                r.errors
            );
        }
    }
}
