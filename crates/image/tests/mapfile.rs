// SPDX-License-Identifier: GPL-3.0-or-later
//! Mapfile parsing and writing tests. Inputs are hand-written to match the
//! "Mapfile structure" chapter of the GNU ddrescue manual.
//!
//! Provenance: our own tests, written from the GNU ddrescue manual.

mod common;

use std::time::{Duration, Instant};

use drivesalvage_image::mapfile::{parse_number, ErrorKind};
use drivesalvage_image::{Block, BlockStatus, CurrentStatus, LoadError, Mapfile, Phase};

#[test]
fn sample_round_trips_byte_for_byte() {
    let map = Mapfile::parse(common::SAMPLE).unwrap();
    assert_eq!(
        map.comments.len(),
        5,
        "column headers are not kept as comments"
    );
    assert_eq!(
        map.current,
        CurrentStatus {
            pos: 0x0A00_0000,
            phase: Phase::Trimming,
            pass: Some(1)
        }
    );
    assert_eq!(map.blocks.len(), 6);
    assert_eq!(
        map.blocks[2],
        Block {
            pos: 0x0401_0000,
            size: 0x400,
            status: BlockStatus::BadSector
        }
    );
    assert_eq!(map.domain_start(), 0);
    assert_eq!(map.domain_end(), 0x2000_0000);
    assert_eq!(map.to_canonical_string(), common::SAMPLE);
    assert_eq!(map.to_string(), common::SAMPLE);
}

#[test]
fn decimal_octal_comments_and_crlf() {
    let text = "# heading\r\n\
                \r\n\
                1024 / 2  # scraping, pass 2\r\n\
                # a comment after the status line is dropped\r\n\
                0 512 +\r\n\
                512\t01000\t- #bad\r\n\
                0x400 0X400 ?\r\n";
    let map = Mapfile::parse(text).unwrap();
    assert_eq!(map.comments, vec!["# heading".to_string()]);
    assert_eq!(
        map.current,
        CurrentStatus {
            pos: 1024,
            phase: Phase::Scraping,
            pass: Some(2)
        }
    );
    assert_eq!(
        map.blocks,
        vec![
            Block {
                pos: 0,
                size: 512,
                status: BlockStatus::Finished
            },
            Block {
                pos: 512,
                size: 512,
                status: BlockStatus::BadSector
            },
            Block {
                pos: 1024,
                size: 1024,
                status: BlockStatus::NonTried
            },
        ]
    );
    let expected = "# heading\n\
                    # current_pos  current_status  current_pass\n\
                    0x00000400     /               2\n\
                    #      pos        size  status\n\
                    0x00000000  0x00000200  +\n\
                    0x00000200  0x00000200  -\n\
                    0x00000400  0x00000400  ?\n";
    assert_eq!(map.to_canonical_string(), expected);
    assert_eq!(Mapfile::parse(expected).unwrap(), map);
}

#[test]
fn status_line_without_pass() {
    let text = "0 + \n0 100 +\n";
    let map = Mapfile::parse(text).unwrap();
    assert_eq!(map.current.pass, None);
    let out = map.to_canonical_string();
    assert!(
        out.contains("# current_pos  current_status\n0x00000000     +\n"),
        "{out}"
    );
    assert_eq!(Mapfile::parse(&out).unwrap(), map);
}

#[test]
fn every_status_line_character() {
    for (c, phase) in [
        ('?', Phase::Copying),
        ('*', Phase::Trimming),
        ('%', Phase::Sweeping),
        ('/', Phase::Scraping),
        ('-', Phase::Retrying),
        ('F', Phase::Filling),
        ('G', Phase::Generating),
        ('+', Phase::Finished),
    ] {
        let map = Mapfile::parse(&format!("0 {c} 1\n")).unwrap();
        assert_eq!(map.current.phase, phase);
        assert_eq!(phase.as_char(), c);
        assert!(map.blocks.is_empty());
    }
}

#[test]
fn big_values_and_numbers() {
    let text = "0x5752_0000 ? 1\n";
    assert!(
        Mapfile::parse(text).is_err(),
        "digit separators are not C++ integer constants"
    );
    let size = 6_001_175_126_016u64; // a 6 TB disk
    let text = format!("0 + 1\n0 {size} +\n");
    let map = Mapfile::parse(&text).unwrap();
    assert_eq!(map.domain_size(), size);
    assert!(map
        .to_canonical_string()
        .contains("0x00000000  0x57541E96000  +"));
    assert_eq!(parse_number("0x57541E96000"), Some(size));
}

fn err_of(text: &str) -> (Option<usize>, ErrorKind) {
    let e = Mapfile::parse(text).unwrap_err();
    // `check_all` reports the same first error.
    let all = Mapfile::check_all(text);
    assert_eq!(all.first(), Some(&e), "check_all disagrees on {text:?}");
    (e.line, e.kind)
}

#[test]
fn check_all_reports_every_error() {
    use ErrorKind::*;
    assert!(Mapfile::check_all(common::SAMPLE).is_empty());
    let text = "# head\n\
                0 X 0x1\n\
                0 10 +\n\
                5 10 -\n\
                15 0 ?\n\
                15 zz ?\n\
                40 10 +\n\
                50 10 q\n\
                60 1\n\
                0xFFFFFFFFFFFFFFFF 2 +\n";
    let got: Vec<(Option<usize>, ErrorKind)> = Mapfile::check_all(text)
        .into_iter()
        .map(|e| (e.line, e.kind))
        .collect();
    assert_eq!(
        got,
        [
            (Some(2), InvalidStatus("X".into())),
            (Some(2), InvalidPass("0x1".into())),
            (
                Some(4),
                Overlap {
                    expected: 10,
                    found: 5
                }
            ),
            (Some(5), ZeroSize),
            (Some(6), InvalidNumber("zz".into())),
            (Some(8), InvalidStatus("q".into())),
            (
                Some(9),
                FieldCount {
                    expected: "3",
                    found: 2
                }
            ),
            (Some(10), Overflow),
        ]
    );
    // Line 7 (40 10 +) is fine: checking resynchronised after the bad number on
    // line 6.
    assert_eq!(Mapfile::check_all("# nothing\n").len(), 1);
}

#[test]
fn malformed_inputs() {
    use ErrorKind::*;
    assert_eq!(err_of(""), (None, MissingStatusLine));
    assert_eq!(err_of("# only comments\n\n"), (None, MissingStatusLine));
    assert_eq!(err_of("# c\n0 X 1\n"), (Some(2), InvalidStatus("X".into())));
    assert_eq!(err_of("0 ?? 1\n"), (Some(1), InvalidStatus("??".into())));
    assert_eq!(err_of("0 ? 0x1\n"), (Some(1), InvalidPass("0x1".into())));
    assert_eq!(err_of("0 ? -1\n"), (Some(1), InvalidPass("-1".into())));
    assert_eq!(
        err_of("0\n"),
        (
            Some(1),
            FieldCount {
                expected: "2 or 3",
                found: 1
            }
        )
    );
    assert_eq!(
        err_of("0 ? 1 9\n"),
        (
            Some(1),
            FieldCount {
                expected: "2 or 3",
                found: 4
            }
        )
    );
    assert_eq!(
        err_of("0 ? 1\n0 10\n"),
        (
            Some(2),
            FieldCount {
                expected: "3",
                found: 2
            }
        )
    );
    assert_eq!(
        err_of("0 ? 1\n0 10 + x\n"),
        (
            Some(2),
            FieldCount {
                expected: "3",
                found: 4
            }
        )
    );
    assert_eq!(
        err_of("0 ? 1\n0 12z +\n"),
        (Some(2), InvalidNumber("12z".into()))
    );
    assert_eq!(
        err_of("0 ? 1\n0 019 +\n"),
        (Some(2), InvalidNumber("019".into()))
    );
    assert_eq!(err_of("zz ? 1\n"), (Some(1), InvalidNumber("zz".into())));
    assert_eq!(
        err_of("0 ? 1\n0 0x10#c +\n"),
        (Some(2), InvalidNumber("0x10#c".into()))
    );
    assert_eq!(
        err_of("0 ? 1\n0 10 %\n"),
        (Some(2), InvalidStatus("%".into()))
    );
    assert_eq!(
        err_of("0 ? 1\n0 10 F\n"),
        (Some(2), InvalidStatus("F".into()))
    );
    assert_eq!(err_of("0 ? 1\n0 0 +\n"), (Some(2), ZeroSize));
    assert_eq!(
        err_of("0 ? 1\n# x\n0 10 +\n\n11 5 ?\n"),
        (
            Some(5),
            Gap {
                expected: 10,
                found: 11
            }
        )
    );
    assert_eq!(
        err_of("0 ? 1\n0 10 +\n9 5 ?\n"),
        (
            Some(3),
            Overlap {
                expected: 10,
                found: 9
            }
        )
    );
    assert_eq!(
        err_of("0 ? 1\n0 10 +\n0 10 +\n"),
        (
            Some(3),
            Overlap {
                expected: 10,
                found: 0
            }
        )
    );
    assert_eq!(
        err_of("0 ? 1\n0xFFFFFFFFFFFFFFFF 2 +\n"),
        (Some(2), Overflow)
    );
}

#[test]
fn error_messages_name_the_line() {
    let e = Mapfile::parse("0 ? 1\n0 10 +\n20 5 ?\n").unwrap_err();
    let msg = e.to_string();
    assert!(msg.starts_with("line 3: gap"), "{msg}");
    assert!(msg.contains("0xa") && msg.contains("0x14"), "{msg}");
}

#[test]
fn blocks_may_start_after_zero() {
    // A rescue limited with --input-position may list blocks from a later offset.
    let map = Mapfile::parse("4096 ? 1\n4096 512 +\n4608 512 ?\n").unwrap();
    assert_eq!((map.domain_start(), map.domain_size()), (4096, 1024));
}

#[test]
fn from_blocks_validates() {
    let cur = CurrentStatus {
        pos: 0,
        phase: Phase::Copying,
        pass: Some(1),
    };
    let ok = vec![
        Block {
            pos: 0,
            size: 10,
            status: BlockStatus::Finished,
        },
        Block {
            pos: 10,
            size: 5,
            status: BlockStatus::NonTried,
        },
    ];
    assert!(Mapfile::from_blocks(cur, ok).is_ok());
    let bad = vec![
        Block {
            pos: 0,
            size: 10,
            status: BlockStatus::Finished,
        },
        Block {
            pos: 12,
            size: 5,
            status: BlockStatus::NonTried,
        },
    ];
    let e = Mapfile::from_blocks(cur, bad).unwrap_err();
    assert_eq!((e.line, e.block), (None, Some(1)));
    assert!(e.to_string().starts_with("block 1: gap"));
}

#[test]
fn load_from_file() {
    let dir = common::TempDir::new("load");
    let p = dir.join("disk.map");
    std::fs::write(&p, common::SAMPLE).unwrap();
    assert_eq!(Mapfile::load(&p).unwrap().blocks.len(), 6);
    assert!(matches!(
        Mapfile::load(&dir.join("missing")),
        Err(LoadError::Io(_))
    ));
    std::fs::write(&p, "0 ? 1\n0 0 +\n").unwrap();
    assert!(matches!(Mapfile::load(&p), Err(LoadError::Parse(_))));
}

#[test]
fn large_map_100k_blocks() {
    let text = common::synthetic_map(100_000);
    let t0 = Instant::now();
    let map = Mapfile::parse(&text).unwrap();
    let parsed = t0.elapsed();
    assert_eq!(map.blocks.len(), 100_000);
    assert_eq!(map.domain_size(), 100_000 * 4096);
    let t1 = Instant::now();
    let out = map.to_canonical_string();
    let written = t1.elapsed();
    assert_eq!(Mapfile::parse(&out).unwrap().blocks, map.blocks);
    // Generous limits so slow debug builds pass; real timings are milliseconds.
    assert!(parsed < Duration::from_secs(5), "parse took {parsed:?}");
    assert!(written < Duration::from_secs(5), "write took {written:?}");
}
