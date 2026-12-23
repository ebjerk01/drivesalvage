// SPDX-License-Identifier: GPL-3.0-or-later
//! A made-up disc library and batch for the Disc library page's
//! screenshots, gallery and tests: a catalogue with check results, presets,
//! batch reports, and the events of a two-drive batch, which go through
//! appcore's own `library::BatchView`. Nothing is opened or written.
//!
//! Provenance: original code and made-up data.
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage::archive::BatchEvent;
use drivesalvage::optical::Event;
use drivesalvage_appcore::library::{QueueRow, ReportView};
use drivesalvage_archive::batch::Outcome;
use drivesalvage_archive::{Entry, State};
use serde_json::json;

use crate::library::LibraryData;

/// The made-up user's library.
pub const DEMO_LIBRARY: &str = "/home/user/Archive";

#[allow(clippy::too_many_arguments)]
fn entry(
    id: &str,
    label: &str,
    title: Option<&str>,
    profile: &str,
    files: u64,
    bytes: u64,
    day: u32,
    state: &str,
    verdict: &str,
) -> Entry {
    let when = format!("2026-11-{day:02}T19:30:00+01:00");
    serde_json::from_value(json!({
        "format": 1, "id": id,
        "fingerprint": {"key": format!("demo-{id}"), "layout": "demo"},
        "label": label, "title": title,
        "medium": if profile.starts_with("CD") { "cd" } else { "dvd" },
        "profile": profile, "content": "data",
        "sectors": bytes / 2048, "sector_size": 2048, "size_bytes": bytes,
        "archived": when, "updated": when, "state": state, "verdict": verdict,
        "runs": if state == "complete" { 1 } else { 2 },
        "folder": format!("discs/{id}-{label}"),
        "file_count": files, "total_bytes": bytes,
        "first_date": "2019-06-14", "last_date": "2019-06-16",
    }))
    .expect("a demo entry")
}

fn file(path: &str, size: u64, status: &str, copied: bool, sha: &str) -> serde_json::Value {
    json!({
        "path": path, "size": size, "mtime": "2019-06-15T14:02:11",
        "sha256": sha, "status": status,
        "kind": drivesalvage_archive::model::Kind::of(path),
        "copy": copied.then(|| format!("files{path}")),
    })
}

/// File lists, thumbnails, an audio disc and a file on two discs, for the
/// catalogue's contents, kind filter, thumbnails and duplicates.
fn enrich(entries: &mut [Entry]) {
    let set = |e: &mut Entry, files: Vec<serde_json::Value>, thumbs: Vec<(&str, &str)>| {
        e.files = serde_json::from_value(json!(files)).expect("demo files");
        e.thumbnails = serde_json::from_value(json!(thumbs
            .iter()
            .map(|(f, i)| json!({"file": f, "image": i}))
            .collect::<Vec<_>>()))
        .expect("demo thumbnails");
    };
    let sha = |n: u32| format!("{n:064x}");
    for e in entries.iter_mut() {
        match e.record.id.as_str() {
            "d0001" => {
                let mut files: Vec<_> = (1..=12)
                    .map(|i| {
                        file(
                            &format!("/DCIM/100CANON/IMG_{i:04}.JPG"),
                            3_400_000 + u64::from(i) * 1_000,
                            "intact",
                            true,
                            &sha(i),
                        )
                    })
                    .collect();
                files.push(file(
                    "/VIDEO/CEREMONY.MP4",
                    912_000_000,
                    "intact",
                    true,
                    &sha(100),
                ));
                files.push(file("/README.TXT", 1_200, "intact", true, &sha(101)));
                set(
                    e,
                    files,
                    vec![
                        ("/DCIM/100CANON/IMG_0001.JPG", "thumbs/d0001/a.png"),
                        ("/DCIM/100CANON/IMG_0003.JPG", "thumbs/d0001/b.png"),
                        ("/DCIM/100CANON/IMG_0005.JPG", "thumbs/d0001/c.png"),
                        ("/DCIM/100CANON/IMG_0007.JPG", "thumbs/d0001/d.png"),
                        ("/DCIM/100CANON/IMG_0009.JPG", "thumbs/d0001/e.png"),
                        ("/DCIM/100CANON/IMG_0011.JPG", "thumbs/d0001/f.png"),
                    ],
                );
            }
            "d0002" => {
                let mut files: Vec<_> = (1..=8)
                    .map(|i| {
                        file(
                            &format!("/DCIM/101_PANA/P10{i:05}.JPG"),
                            2_100_000,
                            if i <= 3 { "damaged" } else { "intact" },
                            i > 3,
                            &sha(200 + i),
                        )
                    })
                    .collect();
                // The same photo as on the first disc.
                files.push(file(
                    "/BEST/IMG_0001.JPG",
                    3_401_000,
                    "intact",
                    true,
                    &sha(1),
                ));
                files.push(file("/NOTES.PDF", 88_000, "intact", true, &sha(300)));
                set(
                    e,
                    files,
                    vec![
                        ("/DCIM/101_PANA/P1000004.JPG", "thumbs/d0002/a.png"),
                        ("/DCIM/101_PANA/P1000006.JPG", "thumbs/d0002/b.png"),
                    ],
                );
            }
            "d0003" => {
                let files = (1..=5)
                    .map(|i| {
                        file(
                            &format!("/2008/SUMMER/DSC{i:05}.JPG"),
                            1_600_000,
                            "intact",
                            true,
                            &sha(400 + i),
                        )
                    })
                    .collect();
                set(
                    e,
                    files,
                    vec![("/2008/SUMMER/DSC00001.JPG", "thumbs/d0003/a.png")],
                );
            }
            "d0006" => {
                e.record.content = "audio".into();
                e.audio_tracks = serde_json::from_value(json!((1..=14)
                    .map(|n| json!({"number": n, "start": (n - 1) * 15_000, "sectors": 15_000 - n * 300}))
                    .collect::<Vec<_>>()))
                .expect("demo tracks");
            }
            "d0007" => {
                let files = vec![
                    file("/THESIS_V1.DOC", 1_400_000, "intact", true, &sha(500)),
                    file("/THESIS_FINAL.PDF", 3_100_000, "intact", true, &sha(501)),
                    file("/DATA/RESULTS.CSV", 40_000, "intact", true, &sha(502)),
                ];
                set(e, files, Vec::new());
            }
            _ => {}
        }
    }
}

/// A made-up thumbnail: a 160 x 120 PNG with a soft gradient (the hue from
/// its name), for the demo catalogue.
pub fn demo_thumb(name: &str) -> Vec<u8> {
    demo_picture(name, 160, 120, None)
}

/// A made-up `w`×`h` photo; rows below `grey` (a fraction of the height)
/// are the grey of rows a salvage could not decode.
pub fn demo_picture(name: &str, w: u32, h: u32, grey: Option<f32>) -> Vec<u8> {
    let seed = name
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(u32::from(b)));
    let cut = grey.map_or(h, |g| (h as f32 * g) as u32);
    let base = [
        (seed % 140 + 60) as u8,
        ((seed >> 8) % 140 + 60) as u8,
        ((seed >> 16) % 140 + 60) as u8,
    ];
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let f = 0.55 + 0.45 * (x + y) as f32 / (w + h) as f32;
            let sun = ((x as i32 - (w * 11 / 16) as i32).pow(2)
                + (y as i32 - (h * 7 / 24) as i32).pow(2))
                < (w * w / 100) as i32;
            for c in base {
                px.push(if y >= cut {
                    128
                } else if sun {
                    245
                } else {
                    (f32::from(c) * f) as u8
                });
            }
            px.push(255);
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        if let Ok(mut wr) = enc.write_header() {
            let _ = wr.write_image_data(&px);
        }
    }
    out
}

fn check(day: u32, files: u64, changed: u64) -> drivesalvage_archive::check::LastCheck {
    serde_json::from_value(json!({
        "format": 1, "time": format!("2026-12-{day:02}T03:00:00+01:00"),
        "ok": changed == 0, "files": files, "bytes": files * 2_000_000,
        "changed": changed, "missing": 0, "unreadable": 0,
    }))
    .expect("a demo check")
}

/// The made-up library: eight discs, their last checks, two presets and
/// three batch reports.
pub fn demo_library() -> LibraryData {
    let entries = vec![
        entry(
            "d0001",
            "WEDDING_2019",
            Some("Wedding, June 2019"),
            "DVD-R",
            412,
            3_900_000_000,
            2,
            "complete",
            "All 412 files intact",
        ),
        entry(
            "d0002",
            "HOLIDAY_2024",
            None,
            "DVD+R",
            1204,
            4_100_000_000,
            3,
            "damaged",
            "3 files damaged (412 kB missing)",
        ),
        entry(
            "d0003",
            "PHOTOS_2008",
            Some("Photos 2008"),
            "CD-R",
            388,
            640_000_000,
            3,
            "complete",
            "All 388 files intact",
        ),
        entry(
            "d0004",
            "SCANS_1998",
            Some("Scanned letters"),
            "CD-R",
            96,
            210_000_000,
            5,
            "complete",
            "All 96 files intact",
        ),
        entry(
            "d0005",
            "BACKUP_2011",
            None,
            "DVD-R",
            2210,
            4_300_000_000,
            8,
            "interrupted",
            "Stopped at the time budget; resumes next pass",
        ),
        entry(
            "d0006",
            "MIXTAPE",
            Some("Mixtape"),
            "CD-R",
            14,
            700_000_000,
            9,
            "complete",
            "All 14 files intact",
        ),
        entry(
            "d0007",
            "THESIS",
            Some("Thesis drafts"),
            "CD-RW",
            51,
            120_000_000,
            12,
            "complete",
            "All 51 files intact",
        ),
        entry(
            "d0008",
            "GAMES_2003",
            None,
            "CD-ROM",
            640,
            690_000_000,
            14,
            "complete",
            "All 640 files intact",
        ),
    ];
    let mut entries = entries;
    enrich(&mut entries);
    let checks = [
        ("d0001", check(20, 412, 2)),
        ("d0003", check(20, 388, 0)),
        ("d0004", check(20, 96, 0)),
        ("d0006", check(2, 14, 0)),
        ("d0007", check(20, 51, 0)),
    ]
    .into_iter()
    .map(|(id, c)| (id.to_owned(), c))
    .collect();
    let presets = vec![
        serde_json::from_value(json!({"name": "Careful",
            "description": "5 passes with reverse retries, 30 minutes a disc, re-read damaged copies",
            "passes": 5, "minutes": 30.0, "duplicates": "auto"}))
        .expect("a demo preset"),
        serde_json::from_value(json!({"name": "Quick intake",
            "description": "One pass, 8 minutes a disc, skip discs already in the library",
            "passes": 1, "minutes": 8.0, "duplicates": "skip"}))
        .expect("a demo preset"),
    ];
    LibraryData {
        entries,
        checks,
        reports: vec![
            (
                "20261214-193000".into(),
                "Box 3".into(),
                "2026-12-14 19:30 · 3 archived · 1 needs another pass · 1 failed · a drive needed attention".into(),
            ),
            (
                "20261209-201500".into(),
                "Box 2".into(),
                "2026-12-09 20:15 · 2 archived · 1 already in the library".into(),
            ),
            (
                "20261102-180000".into(),
                "Batch 20261102-180000".into(),
                "2026-11-02 18:00 · 3 archived".into(),
            ),
        ],
        presets,
        unfinished: None,
    }
}

/// A made-up batch report.
pub fn demo_report(id: &str) -> ReportView {
    let row = |o: Outcome, t: &str, s: &str| QueueRow {
        outcome: o,
        title: t.into(),
        subtitle: s.into(),
        folder: None,
    };
    ReportView {
        title: "Box 3".into(),
        headline: "3 archived · 1 needs another pass · 1 failed".into(),
        properties: vec![
            ("Batch".into(), id.into()),
            (
                "Time".into(),
                "2026-12-14T19:30:00+01:00 to 2026-12-14T21:02:41+01:00".into(),
            ),
            ("Ended".into(), "no new disc arrived".into()),
            ("Preset".into(), "Careful".into()),
            ("Needs another pass".into(), "HOLIDAY_2024".into()),
            ("Software".into(), "drivesalvage 1.0.0-rc2".into()),
        ],
        drives: vec![
            (
                "/dev/sr1 · DSTEST Virtual BD-RE".into(),
                "3 disc(s) · firmware 1.00".into(),
                false,
            ),
            (
                "/dev/sr2 · DSTEST Virtual DVD-RW".into(),
                "2 disc(s) · firmware 1.00\nNeeds attention: 3 failed reads in a row".into(),
                true,
            ),
        ],
        discs: vec![
            row(
                Outcome::Done,
                "WEDDING_2019",
                "complete · All 412 files intact · /dev/sr1",
            ),
            row(
                Outcome::Done,
                "PHOTOS_2008",
                "complete · All 388 files intact · /dev/sr1",
            ),
            row(
                Outcome::NeedsAnotherPass,
                "HOLIDAY_2024",
                "needs another pass · 3 files damaged · /dev/sr2",
            ),
            row(
                Outcome::Done,
                "SCANS_1998",
                "complete · All 96 files intact · /dev/sr1",
            ),
            row(
                Outcome::Failed,
                "SCRATCHED",
                "failed · the disc could not be read past sector 12 000 · /dev/sr2",
            ),
        ],
    }
}

/// The events of a made-up batch on `drives` (two or more): discs archived,
/// one already in the library, one failed, one being read.
pub fn demo_batch_events(drives: &[PathBuf]) -> Vec<(Option<usize>, BatchEvent)> {
    let found = |label: &str, profile: &str, sectors: u64| BatchEvent::Found {
        label: label.into(),
        medium: if profile.starts_with("CD") {
            "cd"
        } else {
            "dvd"
        }
        .into(),
        profile: Some(profile.into()),
        bytes: sectors * 2048,
        sectors,
        sessions: vec![(0, sectors as i64)],
        passes: 3,
    };
    let step = |id: &str| BatchEvent::Step {
        id: id.into(),
        step: "Read disc".into(),
    };
    let second = usize::from(drives.len() > 1);
    let mut v = vec![
        (
            None,
            BatchEvent::BatchStarted {
                batch: "20261223-101500".into(),
                name: Some("Box 4".into()),
                kind: "run",
                drives: drives.to_vec(),
            },
        ),
        (
            Some(0),
            BatchEvent::Waiting {
                state: "tray open".into(),
            },
        ),
        (Some(0), found("FAMILY_2015", "DVD-R", 2_000_000)),
        (Some(0), step("d0009")),
        (
            Some(0),
            BatchEvent::Done {
                id: "d0009".into(),
                label: "FAMILY_2015".into(),
                folder: "discs/d0009-FAMILY_2015".into(),
                state: State::Complete,
                verdict: "All 830 files intact".into(),
                files: 830,
            },
        ),
        (
            Some(0),
            BatchEvent::Ejected {
                how: Ok("tray opened".into()),
            },
        ),
        (
            Some(second),
            BatchEvent::Waiting {
                state: "tray open".into(),
            },
        ),
        (Some(second), found("PHOTOS_2008", "CD-R", 312_500)),
        (
            Some(second),
            BatchEvent::Skipped {
                label: "PHOTOS_2008".into(),
                matched: Some("d0003".into()),
                reason: "already in the library (complete)".into(),
                outcome: Outcome::Duplicate,
            },
        ),
        (Some(second), found("SCRATCHED", "DVD-R", 2_100_000)),
        (Some(second), step("d0010")),
        (
            Some(second),
            BatchEvent::Failed {
                label: "SCRATCHED".into(),
                error: "The disc could not be read past sector 12 000".into(),
            },
        ),
        (
            Some(second),
            BatchEvent::Waiting {
                state: "tray open".into(),
            },
        ),
        (Some(0), found("TRAVEL_2017", "DVD+R", 2_200_000)),
        (Some(0), step("d0011")),
        (
            Some(0),
            BatchEvent::Read {
                id: "d0011".into(),
                event: Event::Progress {
                    pass: 1,
                    lba: 1_408_000,
                    done: 1_408_000,
                    total: 2_200_000,
                    failed: 0,
                },
            },
        ),
        (
            Some(0),
            BatchEvent::Done {
                id: "d0011".into(),
                label: "TRAVEL_2017".into(),
                folder: "discs/d0011-TRAVEL_2017".into(),
                state: State::Complete,
                verdict: "All 1 412 files intact".into(),
                files: 1412,
            },
        ),
        (
            Some(0),
            BatchEvent::Ejected {
                how: Ok("tray opened".into()),
            },
        ),
        (
            Some(0),
            BatchEvent::DriveDone {
                reason: "no new disc arrived".into(),
                attention: false,
            },
        ),
        (
            Some(second),
            BatchEvent::DriveDone {
                reason: "no new disc arrived".into(),
                attention: false,
            },
        ),
    ];
    if drives.len() == 1 {
        v.retain(|(d, _)| *d != Some(1));
    }
    v
}

/// The demo batch: its events with `pause` between them, until `stop`.
pub fn demo_batch(
    drives: &[PathBuf],
    stop: &AtomicBool,
    pause: std::time::Duration,
    events: &mut dyn FnMut(Option<usize>, &BatchEvent),
) -> Result<String, String> {
    for (d, e) in demo_batch_events(drives) {
        if stop.load(Ordering::Relaxed) {
            return Ok("Batch ended: stopped".into());
        }
        events(d, &e);
        if !pause.is_zero() {
            std::thread::sleep(pause);
        }
    }
    Ok("Batch ended: no new disc arrived".into())
}

/// The made-up library check's result: (all good, verdict, details).
pub fn demo_check() -> (bool, String, String) {
    (
        false,
        "1 disc has changed files: WEDDING_2019 (2 files)".into(),
        "Checked 5 discs (2 461 files, 5.6 GB)\n\
         WEDDING_2019: 2 files changed\n  \
         VIDEO_TS/VTS_01_3.VOB: checksum differs\n  \
         VIDEO_TS/VTS_01_4.VOB: checksum differs\n\
         No ECC data for WEDDING_2019: copy the disc again if it still reads"
            .into(),
    )
}

/// A made-up background service: watching two drives, a batch on the
/// first, intake on. Only the page's tests and screenshots use it.
pub fn demo_service() -> drivesalvage_appcore::service_client::Status {
    drivesalvage_appcore::service_client::parse_status(&json!({
        "library": DEMO_LIBRARY,
        "intake": "on",
        "drives": [
            {"path": "/dev/sr1", "model": "DSTEST Virtual", "state": "working",
             "disc": "HOLIDAY_2024", "step": "Reading, pass 1", "progress": [812_000, 2_001_000, 12],
             "discs": 3, "last": "PHOTOS_2008: complete"},
            {"path": "/dev/sr2", "model": "DSTEST Virtual", "state": "waiting",
             "step": "Waiting for a disc", "discs": 0},
        ],
        "batch": {"job": "app-demo", "batch": "Box 3", "drives": ["/dev/sr1"], "stopping": false},
        "queue": [],
    }))
}

/// The live map of a made-up one-drive batch: a fresh map of a DVD, then
/// reads in steps with a damaged stretch.
pub fn demo_batch_map() -> Vec<crate::backend::pages_b::JobEvent> {
    use crate::backend::pages_b::JobEvent;
    use crate::map::{Cell, SectorMap};
    let total = 2_001_000u64;
    let mut v = vec![JobEvent::MapReset(SectorMap::new(0..total, 2048))];
    let step = total / 20;
    for i in 0..9u64 {
        let (a, b) = (i * step, (i + 1) * step);
        if i == 6 {
            v.push(JobEvent::Map(vec![
                (a..a + step / 3, Cell::Good),
                (a + step / 3..a + step / 2, Cell::Bad),
                (a + step / 2..b, Cell::Good),
            ]));
        } else {
            v.push(JobEvent::Map(vec![(a..b, Cell::Good)]));
        }
    }
    v
}
