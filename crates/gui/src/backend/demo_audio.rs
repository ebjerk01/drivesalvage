// SPDX-License-Identifier: GPL-3.0-or-later
//! A made-up audio CD and a simulated secure rip for the Audio CD page's
//! screenshots, gallery and tests: the rip's progress lines go through
//! appcore's own `audio::Live`, so the page sees what a real rip sends. No
//! device is opened and nothing is written.
//!
//! Provenance: original code and made-up data.
#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage_appcore::audio::{rip_verdict, Disc, Live, RipOptions, Ripped, Track};
use drivesalvage_appcore::audio_names::Found;
use drivesalvage_appcore::Update;
use serde_json::{json, Value};

/// Track lengths in seconds and titles of the made-up album.
const TRACKS: [(i64, &str); 8] = [
    (221, "Opening Night"),
    (254, "Paper Lanterns"),
    (198, "Slow River"),
    (305, "Northern Lights"),
    (87, "Interlude"),
    (263, "Glass Harbour"),
    (240, "The Long Way Home"),
    (412, "Coda"),
];

/// The demo drive whose disc is unreadable (the error state).
pub const DEMO_EMPTY_DRIVE: &str = "/dev/sr2";

/// The made-up album: eight tracks with CD-TEXT, a drive database offset.
pub fn demo_audio_disc() -> Disc {
    let mut at = 0;
    let tracks = TRACKS
        .iter()
        .enumerate()
        .map(|(i, (secs, title))| {
            let start = at;
            at += secs * 75;
            Track {
                number: i as u8 + 1,
                audio: true,
                start,
                end: at,
                pregap: if i == 4 { 150 } else { 0 },
                isrc: (i == 0).then(|| "XXDEM2600001".to_owned()),
                title: Some((*title).to_owned()),
                performer: None,
                pre_emphasis: false,
            }
        })
        .collect();
    Disc {
        drive: "DSTEST Virtual BD-RE 1.00".into(),
        c2: true,
        tracks,
        sessions: 1,
        mcn: None,
        title: Some("Demo Album".into()),
        performer: Some("The Demo Band".into()),
        htoa: 0,
        accuraterip_id: "008-0012d4f1-00a1c9e2-6e0b8a08".into(),
        db_offset: Some((6, "DSTEST Virtual BD-RE".into())),
        notes: Vec::new(),
    }
}

/// What a made-up MusicBrainz lookup finds.
pub fn demo_found() -> Found {
    Found {
        status: "named".into(),
        disc_id: "DEMOdiscIDnotReal000000000-".into(),
        album: "Demo Album (Remastered)".into(),
        artist: "The Demo Band".into(),
        detail: "2026, XW".into(),
        tracks: TRACKS
            .iter()
            .enumerate()
            .map(|(i, (_, t))| (i as u8 + 1, (*t).to_owned(), "The Demo Band".into()))
            .collect(),
        candidates: Vec::new(),
    }
}

/// The made-up lookup with several matches: the CD-TEXT names stay until
/// one is chosen.
pub fn demo_found_many() -> Found {
    Found {
        status: "needs-a-name".into(),
        disc_id: "DEMOdiscIDnotReal000000000-".into(),
        candidates: vec![
            "The Demo Band: Demo Album (Remastered) · 2026 XW · 8 tracks".into(),
            "The Demo Band: Demo Album · 1999 XE · 8 tracks".into(),
            "Various: Demo Hits 1999 · 1999 XE · CD stub".into(),
        ],
        ..Found::default()
    }
}

/// The made-up match `release` (1 to 3) of [`demo_found_many`].
pub fn demo_found_release(release: &str) -> Result<Found, String> {
    let mut f = demo_found();
    match release {
        "1" => {}
        "2" => {
            f.album = "Demo Album".into();
            f.detail = "1999, XE".into();
        }
        "3" => {
            f.album = "Demo Hits 1999".into();
            f.artist = "Various".into();
            f.detail = "1999, XE, CD stub".into();
        }
        r => return Err(format!("no match {r}")),
    }
    Ok(f)
}

/// The track whose middle reads badly in the demo rip.
const BAD_TRACK: usize = 3;

fn bad_sectors(d: &Disc) -> Vec<i64> {
    let t = &d.tracks[BAD_TRACK];
    let mid = t.start + (t.end - t.start) * 2 / 5;
    (0..12).map(|i| mid + i * 3).collect()
}

fn ev(kind: &str, pass: &str, lba: i64, done: u64, total: u64) -> Value {
    json!({"type": "event", "event": {"kind": kind, "pass": pass, "lba": lba,
        "done": done, "total": total, "sectors": total}})
}

/// The progress lines of the demo rip, in order (`--progress jsonl`).
pub fn demo_rip_lines(d: &Disc, mode: &str, steps: u64) -> Vec<Value> {
    let start = d.tracks.first().map_or(0, |t| t.start);
    let end = d.tracks.last().map_or(0, |t| t.end);
    let total = (end - start).max(1) as u64;
    let steps = steps.clamp(4, 400);
    let bad = bad_sectors(d);
    let mut v = Vec::new();
    let passes: &[&str] = if mode == "burst" {
        &["copy"]
    } else {
        &["test", "copy"]
    };
    for (p, pass) in passes.iter().enumerate() {
        v.push(ev("pass-start", pass, start, 0, total));
        for i in 1..=steps {
            let done = total * i / steps;
            let lba = start + done as i64;
            let before = start + (total * (i - 1) / steps) as i64;
            if p == 0 {
                for &b in bad.iter().filter(|&&b| b >= before && b < lba) {
                    v.push(ev("read-failed", pass, b, done, total));
                }
            }
            v.push(ev("progress", pass, lba.min(end - 1), done, total));
        }
    }
    if mode == "paranoid" {
        for round in 1..=3 {
            let pass = format!("re-read {round}");
            let n = bad.len() as u64;
            v.push(ev("pass-start", &pass, bad[0], 0, n));
            for (i, &b) in bad.iter().enumerate() {
                v.push(ev("progress", &pass, b, i as u64 + 1, n));
            }
        }
    }
    v
}

/// The result of the demo rip: one track has a position the re-reads
/// could not settle.
pub fn demo_rip_result(d: &Disc, o: &RipOptions) -> Value {
    let bad = bad_sectors(d);
    let t4 = &d.tracks[BAD_TRACK];
    let at = |lba: i64| {
        let ms = (lba - t4.start) * 1000 / 75;
        format!("{}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000)
    };
    let burst = o.mode == "burst";
    let reason = if burst {
        "read errors (Burst does not read again)"
    } else {
        "re-reads did not agree"
    };
    let tracks: Vec<Value> = d
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let crc = format!("{:08X}", 0x3C5A_0000u32 + i as u32 * 0x1111);
            let bad_one = i == BAD_TRACK;
            let mut v = json!({
                "number": t.number, "start": t.start, "end": t.end,
                "pregap_sectors": t.pregap,
                "file": format!("{:02} - {}.{}", t.number, t.title.as_deref().unwrap_or(""),
                    if o.flac { "flac" } else { "wav" }),
                "copy_crc": crc,
                "peak_percent": 97.5, "silent": false,
                "status": if bad_one { "suspicious" } else { "ok" },
                "suspicious": if bad_one { json!([{
                    "from": at(bad[5]), "to": at(bad[5] + 1), "samples": 588,
                    "reason": reason}]) } else { json!([]) },
            });
            if o.mode != "burst" {
                v["test_crc"] = json!(crc);
            }
            if o.accuraterip && !bad_one {
                v["accuraterip"] = json!({"v1": 12, "v2": 27});
            }
            v
        })
        .collect();
    let ok = burst;
    json!({
        "status": "suspicious",
        "read": {
            "mode": o.mode, "c2_used": true, "c2_sectors": 37,
            "mismatched_sectors": if ok { 0 } else { 4 },
            "failed_sectors": if ok { 12 } else { 0 },
            "settled_sectors": if ok { 0 } else { 33 }, "voted_sectors": 0,
            "rounds": if o.mode == "paranoid" { 3 } else { 0 },
            "seconds": 412.0,
            "suspects": [{
                "start": bad[5] * 588, "end": (bad[5] + 1) * 588,
                "reason": reason}],
        },
        "tracks": tracks,
        "accuraterip": {"looked_up": o.accuraterip, "found": o.accuraterip},
    })
}

fn pass_title(pass: &str) -> String {
    match pass {
        "test" => "Test read".into(),
        "copy" => "Copy read".into(),
        p => p.replace("re-read", "Re-reading doubtful sectors, round"),
    }
}

/// The demo rip: the lines through appcore's `Live`, `pause` between
/// progress lines.
pub fn demo_rip(
    o: &RipOptions,
    d: &Disc,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
    pause: std::time::Duration,
) -> Result<Ripped, String> {
    if o.device == Path::new(DEMO_EMPTY_DRIVE) {
        return Err("The drive reports no medium (the tray is empty)".into());
    }
    let mut live = Live::new(d);
    for line in demo_rip_lines(d, &o.mode, 60) {
        if stop.load(Ordering::Relaxed) {
            return Err("Cancelled; nothing was kept".into());
        }
        if let Some(f) = live.apply(&line) {
            update(Update::Fraction(Some(f), pass_title(&live.pass)));
            update(Update::Audio(Box::new(live.clone())));
            if !pause.is_zero() {
                std::thread::sleep(pause);
            }
        }
    }
    let r = demo_rip_result(d, o);
    live.finish(&r);
    update(Update::Audio(Box::new(live.clone())));
    Ok(Ripped {
        ok: true,
        verdict: rip_verdict(&r),
        dir: o.dir.join(&o.name),
        live,
        result: r,
    })
}

/// A live state part way through the demo rip (screenshots).
pub fn demo_live_at(d: &Disc, mode: &str, fraction: f64) -> (Live, String, f64) {
    let lines = demo_rip_lines(d, mode, 60);
    let upto = ((lines.len() as f64) * fraction.clamp(0.0, 1.0)) as usize;
    let mut live = Live::new(d);
    let mut f = 0.0;
    for l in &lines[..upto] {
        if let Some(x) = live.apply(l) {
            f = x;
        }
    }
    let pass = pass_title(&live.pass);
    (live, pass, f)
}
