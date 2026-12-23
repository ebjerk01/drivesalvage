// SPDX-License-Identifier: GPL-3.0-or-later
//! Development aid: list a volume image with `analyze_volume` and, with a
//! directory, extract it and compare it with a source tree.
//!
//! `cargo run -p drivesalvage-diskfs --example fs_dump -- IMAGE [--deleted]
//! [--json] [--offset N] [--compare SRCDIR] [--mirror IMAGE2] [--verify]`
//!
//! Provenance: original code.

use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;

use drivesalvage_discfs::{read_entry_data, BadRanges, DiscImage, EntryKind};
use drivesalvage_diskfs::{analyze_volume, btrfs, FsOptions};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let img_path = PathBuf::from(&args[0]);
    let deleted = args.iter().any(|a| a == "--deleted");
    let json = args.iter().any(|a| a == "--json");
    let verify = args.iter().any(|a| a == "--verify");
    let val = |k: &str| {
        args.iter()
            .position(|a| a == k)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let offset: u64 = val("--offset").map_or(0, |v| v.parse().unwrap());
    let open = |p: &PathBuf| {
        DiscImage::new(
            BufReader::new(File::open(p).unwrap()),
            offset,
            BadRanges::new(),
        )
        .unwrap()
    };
    let mut img = open(&img_path);
    let t = std::time::Instant::now();
    let rep = if val("--mirror").is_some() || verify {
        let mut m: Vec<_> = val("--mirror")
            .map(|p| vec![open(&PathBuf::from(p))])
            .unwrap_or_default();
        btrfs::analyze_devices(
            &mut img,
            m.iter_mut().collect(),
            btrfs::BtrfsOptions {
                deleted,
                verify_data: verify,
                no_metadata_scan: false,
            },
        )
    } else {
        analyze_volume(&mut img, FsOptions { deleted }).expect("no file system")
    };
    eprintln!("analysed in {:?}", t.elapsed());
    if json {
        println!("{}", serde_json::to_string_pretty(&rep).unwrap());
    } else {
        println!(
            "{:?} label={:?} id={:?} size={}",
            rep.kind, rep.label, rep.id, rep.size_bytes
        );
        for (k, v) in &rep.details {
            println!("  {k}: {v}");
        }
        for i in &rep.issues {
            println!("ISSUE {:?}: {}", i.severity, i.message);
        }
        for e in rep.entries.iter().chain(rep.deleted.iter()) {
            println!(
                "{:<9} {:>10} {:<8} {}{} {}",
                format!("{:?}", e.kind),
                e.size.map_or(String::new(), |s| s.to_string()),
                e.status.label(),
                e.path,
                if e.deleted {
                    format!(" [deleted {:?}]", e.recovery)
                } else {
                    String::new()
                },
                e.notes.join("; ")
            );
        }
        println!("{:?}", rep.summary);
    }
    for (flag, list) in [
        ("--compare", &rep.entries),
        ("--compare-deleted", &rep.deleted),
    ] {
        let Some(src) = val(flag) else { continue };
        let src = PathBuf::from(src);
        let (mut ok, mut bad, mut missing) = (0, 0, 0);
        for e in list {
            if e.kind != EntryKind::File {
                continue;
            }
            let p = src.join(e.path.trim_start_matches('/'));
            let Ok(want) = std::fs::read(&p) else {
                missing += 1;
                eprintln!("not in source: {}", e.path);
                continue;
            };
            match read_entry_data(&mut img, e, 1 << 32) {
                Ok(got) if got == want => ok += 1,
                Ok(got) => {
                    bad += 1;
                    let first = got.iter().zip(&want).position(|(a, b)| a != b);
                    eprintln!(
                        "DIFFERS: {} (len {} vs {}, first diff {first:?})",
                        e.path,
                        got.len(),
                        want.len()
                    );
                }
                Err(err) => {
                    bad += 1;
                    eprintln!("ERROR: {}: {err}", e.path);
                }
            }
        }
        println!("{flag}: {ok} identical, {bad} different, {missing} not in source");
    }
}
