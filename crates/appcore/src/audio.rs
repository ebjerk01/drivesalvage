// SPDX-License-Identifier: GPL-3.0-or-later
//! Audio CDs (docs/AUDIO.md): the disc's tracks and metadata, a secure rip
//! with live per-track status, and verification of a finished rip. Uses the
//! `audio` commands of the CLI library; the AccurateRip lookup (online: the
//! request carries the disc ID) only when the user turns it on.
//!
//! Provenance: original code over the CLI library's `audio` commands.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage::Done;
use drivesalvage_transport::Transport;
use serde_json::{json, Value};

use crate::{Result, Update};

/// One track as `audio info` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub number: u8,
    pub audio: bool,
    pub start: i64,
    pub end: i64,
    /// Pregap length in sectors (index 00 to index 01).
    pub pregap: i64,
    pub isrc: Option<String>,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub pre_emphasis: bool,
}

impl Track {
    pub fn sectors(&self) -> i64 {
        (self.end - self.start).max(0)
    }
}

/// The disc and drive as `audio info` reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disc {
    pub drive: String,
    pub c2: bool,
    pub tracks: Vec<Track>,
    pub sessions: u8,
    pub mcn: Option<String>,
    pub title: Option<String>,
    pub performer: Option<String>,
    /// Hidden track one audio before track 1, in sectors.
    pub htoa: i64,
    pub accuraterip_id: String,
    /// The drive database's read offset: (samples, drive name).
    pub db_offset: Option<(i32, String)>,
    pub notes: Vec<String>,
}

/// `m:ss` of a sector count (75 sectors a second).
pub fn duration(sectors: i64) -> String {
    let s = sectors.max(0) / 75;
    format!("{}:{:02}", s / 60, s % 60)
}

fn st(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// `audio info --json` output.
pub fn parse_info(text: &str) -> Result<Disc> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("not a disc report: {e}"))?;
    let d = &v["disc"];
    let tracks = d["tracks"]
        .as_array()
        .ok_or("not a disc report: no tracks")?
        .iter()
        .map(|t| {
            let start = t["start"].as_i64().unwrap_or_default();
            Track {
                number: t["number"].as_u64().unwrap_or_default() as u8,
                audio: t["audio"].as_bool().unwrap_or(false),
                start,
                end: t["end"].as_i64().unwrap_or(start),
                pregap: t["pregap_start"].as_i64().map_or(0, |p| (start - p).max(0)),
                isrc: st(&t["isrc"]),
                title: st(&t["title"]),
                performer: st(&t["performer"]),
                pre_emphasis: t["pre_emphasis"].as_bool().unwrap_or(false),
            }
        })
        .collect();
    let dr = &v["drive"];
    let info = drivesalvage_audio::disc::DriveInfo {
        vendor: dr["vendor"].as_str().unwrap_or_default().into(),
        product: dr["product"].as_str().unwrap_or_default().into(),
        revision: dr["revision"].as_str().unwrap_or_default().into(),
        c2: dr["c2"].as_bool().unwrap_or(false),
        accurate_stream: dr["accurate_stream"].as_bool(),
        ..Default::default()
    };
    let id = &d["accuraterip"];
    Ok(Disc {
        drive: info.name(),
        c2: info.c2,
        tracks,
        sessions: d["sessions"].as_u64().unwrap_or(1) as u8,
        mcn: st(&d["mcn"]),
        title: st(&d["title"]),
        performer: st(&d["performer"]),
        htoa: d["htoa_sectors"].as_i64().unwrap_or_default(),
        accuraterip_id: format!(
            "{:03}-{:08x}-{:08x}-{:08x}",
            id["tracks"].as_u64().unwrap_or_default(),
            id["id1"].as_u64().unwrap_or_default(),
            id["id2"].as_u64().unwrap_or_default(),
            id["cddb"].as_u64().unwrap_or_default()
        ),
        db_offset: drivesalvage::audio::db_offset(&info),
        notes: d["notes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(st)
            .collect(),
    })
}

fn checked_info(d: Done) -> Result<Disc> {
    if d.code == 0 {
        parse_info(&d.out)
    } else {
        Err(crate::human::error(if d.err.trim().is_empty() {
            "the disc could not be read"
        } else {
            &d.err
        }))
    }
}

/// `audio info DEVICE`: TOC, CD-TEXT and Q sub-channel only.
pub fn info(device: &Path) -> Result<Disc> {
    checked_info(drivesalvage::api::run(&[
        "audio".into(),
        "info".into(),
        device.display().to_string(),
        "--json".into(),
    ]))
}

/// `audio info` on an open transport (tests, the in-process virtual drive).
pub fn info_on<T: Transport + ?Sized>(dev: &mut T) -> Result<Disc> {
    let a = vec!["info".into(), "/dev/sr-virtual".into(), "--json".into()];
    match drivesalvage::audio::parse(&a) {
        Ok(Some(drivesalvage::audio::AudioCmd::Info(a))) => {
            checked_info(drivesalvage::audio::info_with(dev, &a))
        }
        _ => Err("audio info: bad arguments".into()),
    }
}

/// Rip modes: (argument, title, explanation).
pub const MODES: [(&str, &str, &str); 3] = [
    (
        "paranoid",
        "Secure (recommended)",
        "Two reads compared, then re-reads of every doubtful sector until reads agree; \
         what stays uncertain is reported with its time. On a clean disc as fast as test & copy.",
    ),
    (
        "test-copy",
        "Test & copy",
        "Two complete reads; a track whose checksums differ is marked.",
    ),
    (
        "burst",
        "Burst",
        "One read of every sector: fastest; errors are reported, not fixed.",
    ),
];

/// Where the read offset comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offset {
    /// The drive database's value (refused when the drive is not listed).
    Database,
    Manual(i32),
}

/// What to rip, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RipOptions {
    pub device: PathBuf,
    pub dir: PathBuf,
    pub name: String,
    pub mode: String,
    pub flac: bool,
    pub offset: Offset,
    /// Look the disc up in AccurateRip (online; sends the disc ID).
    pub accuraterip: bool,
    /// Look the names up in MusicBrainz after the rip (online; sends the
    /// disc ID and track offsets).
    pub names: bool,
}

impl RipOptions {
    /// The `audio rip` arguments (the words after `audio`).
    pub fn args(&self) -> Vec<String> {
        let mut a = vec![
            "rip".to_owned(),
            self.device.display().to_string(),
            "-o".into(),
            self.dir.display().to_string(),
            "--name".into(),
            self.name.clone(),
            "--mode".into(),
            self.mode.clone(),
            "--format".into(),
            if self.flac { "flac" } else { "wav" }.into(),
            "--offset".into(),
            match self.offset {
                Offset::Database => "auto".into(),
                Offset::Manual(n) => format!("{n:+}"),
            },
            "--progress".into(),
            "jsonl".into(),
        ];
        if self.accuraterip {
            a.push("--accuraterip".into());
        }
        if self.names {
            a.push("--names".into());
        }
        a
    }
}

/// A track's state during and after a rip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackLive {
    pub number: u8,
    pub start: i64,
    pub end: i64,
    /// Plain words: waiting, reading, read, re-reading, ok, suspicious…
    pub status: String,
    /// Suspicious positions (`m:ss.mmm – m:ss.mmm: reason`).
    pub suspicious: Vec<String>,
}

/// The live state of a rip, sent to the window as it changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Live {
    pub pass: String,
    pub tracks: Vec<TrackLive>,
    pub read_errors: u64,
    pub notes: Vec<String>,
    /// For a sector map: the sector of the last progress line (the read
    /// head), sectors that failed to read and sectors read again in a
    /// re-read round (each at most [`MAP_MARKS`], in order), and the
    /// suspicious sector ranges `[from, to)` of the finished result. The
    /// engine reports C2 errors as counts, not per sector, so they show
    /// as the re-reads they cause.
    pub at: Option<i64>,
    pub failed: Vec<i64>,
    pub reread: Vec<i64>,
    pub suspect: Vec<(i64, i64)>,
}

/// A track's status after `pass` read it.
fn pass_done(pass: &str) -> String {
    match pass {
        "test" => "tested".into(),
        "copy" => "copied".into(),
        p => format!("{p} done"),
    }
}

/// The most failed and re-read sectors a [`Live`] keeps.
pub const MAP_MARKS: usize = 20_000;

fn mark(v: &mut Vec<i64>, lba: i64) {
    if v.len() < MAP_MARKS && v.last() != Some(&lba) {
        v.push(lba);
    }
}

impl Live {
    pub fn new(disc: &Disc) -> Live {
        Live {
            tracks: disc
                .tracks
                .iter()
                .filter(|t| t.audio)
                .map(|t| TrackLive {
                    number: t.number,
                    start: t.start,
                    end: t.end,
                    status: "waiting".into(),
                    suspicious: Vec::new(),
                })
                .collect(),
            ..Live::default()
        }
    }

    fn track_at(&mut self, lba: i64) -> Option<&mut TrackLive> {
        self.tracks
            .iter_mut()
            .find(|t| lba >= t.start && lba < t.end)
    }

    /// Apply one JSON line of `--progress jsonl`; returns the fraction of the
    /// current pass when the line was progress.
    pub fn apply(&mut self, line: &Value) -> Option<f64> {
        let ev = match line["type"].as_str() {
            Some("progress") => &line["progress"],
            Some("event") => &line["event"],
            _ => return None,
        };
        let pass = ev["pass"].as_str().unwrap_or_default();
        match ev["kind"].as_str() {
            Some("pass-start") => {
                // The last track read in the pass before is done with it.
                let before = std::mem::replace(&mut self.pass, pass.to_owned());
                if !before.is_empty() && !before.starts_with("re-read") {
                    for t in self.tracks.iter_mut().filter(|t| t.status == "reading") {
                        t.status = pass_done(&before);
                    }
                }
                None
            }
            Some("progress") => {
                let lba = ev["lba"].as_i64().unwrap_or_default();
                self.at = Some(lba);
                if pass.starts_with("re-read") {
                    mark(&mut self.reread, lba);
                }
                let reading = if pass.starts_with("re-read") {
                    "re-reading"
                } else {
                    "reading"
                };
                for t in &mut self.tracks {
                    if t.status == "read errors" {
                        continue;
                    }
                    if t.end <= lba && !pass.starts_with("re-read") {
                        t.status = pass_done(pass);
                    } else if lba >= t.start && lba < t.end {
                        t.status = reading.into();
                    }
                }
                let total = ev["total"].as_u64().unwrap_or_default();
                (total > 0).then(|| ev["done"].as_u64().unwrap_or_default() as f64 / total as f64)
            }
            Some("read-failed") => {
                self.read_errors += 1;
                let lba = ev["lba"].as_i64().unwrap_or_default();
                mark(&mut self.failed, lba);
                if let Some(t) = self.track_at(lba) {
                    t.status = "read errors".into();
                }
                None
            }
            Some("note") => {
                if let Some(m) = ev["message"].as_str() {
                    self.notes.push(m.to_owned());
                }
                None
            }
            _ => None,
        }
    }

    /// Final statuses from the result.
    pub fn finish(&mut self, result: &Value) {
        self.at = None;
        self.suspect = result["read"]["suspects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let (a, b) = (s["start"].as_i64()?, s["end"].as_i64()?);
                // True sample positions to sectors (588 samples a sector).
                let from = a.div_euclid(588);
                Some((from, b.saturating_add(587).div_euclid(588).max(from + 1)))
            })
            .take(MAP_MARKS)
            .collect();
        for t in result["tracks"].as_array().into_iter().flatten() {
            let n = t["number"].as_u64().unwrap_or_default() as u8;
            let Some(l) = self.tracks.iter_mut().find(|l| l.number == n) else {
                continue;
            };
            l.status = track_status(t);
            l.suspicious = t["suspicious"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| {
                    format!(
                        "{} – {}: {}",
                        s["from"].as_str().unwrap_or("?"),
                        s["to"].as_str().unwrap_or("?"),
                        s["reason"].as_str().unwrap_or("uncertain")
                    )
                })
                .collect();
        }
    }
}

/// A finished track in plain words, with AccurateRip when it was looked up.
pub fn track_status(t: &Value) -> String {
    let base = match t["status"].as_str().unwrap_or_default() {
        "ok" => "ok".to_owned(),
        "suspicious" => {
            let n = t["suspicious"].as_array().map_or(0, Vec::len);
            format!("suspicious ({n} position{})", if n == 1 { "" } else { "s" })
        }
        "test-copy-mismatch" => "test and copy differ".to_owned(),
        o => o.to_owned(),
    };
    let ar = &t["accuraterip"];
    if ar.is_object() {
        let best = [&ar["v1"], &ar["v2"]]
            .iter()
            .filter_map(|v| v.as_u64())
            .max();
        match best {
            Some(c) => format!("{base} · accurate (confidence {c})"),
            None => format!("{base} · not in AccurateRip"),
        }
    } else {
        base
    }
}

/// The result of a rip.
#[derive(Debug, Clone)]
pub struct Ripped {
    pub ok: bool,
    pub verdict: String,
    pub dir: PathBuf,
    pub live: Live,
    /// The `result` object of `audio rip`'s JSON.
    pub result: Value,
}

/// The verdict of a rip result.
pub fn rip_verdict(r: &Value) -> String {
    let tracks = r["tracks"].as_array().cloned().unwrap_or_default();
    let n = tracks.len();
    let bad = tracks.iter().filter(|t| t["status"] != "ok").count();
    let ar = &r["accuraterip"];
    let accurate = tracks
        .iter()
        .filter(|t| t["accuraterip"]["v1"].is_u64() || t["accuraterip"]["v2"].is_u64())
        .count();
    let mut v = match (r["status"].as_str(), bad) {
        (Some("stopped"), _) => "Stopped".to_owned(),
        (_, 0) => format!("All {n} tracks ripped; every sector confirmed"),
        (_, b) => format!("{b} of {n} tracks have positions that could not be confirmed"),
    };
    if ar["looked_up"] == true {
        if ar["found"] == true {
            v.push_str(&format!(
                " · {accurate} of {n} accurately ripped (AccurateRip)"
            ));
        } else if let Some(e) = ar["error"].as_str() {
            v.push_str(&format!(" · AccurateRip lookup failed: {e}"));
        } else {
            v.push_str(" · disc not in AccurateRip");
        }
    }
    v
}

/// A `Write` that hands each complete line to a callback.
struct Lines<'a> {
    buf: Vec<u8>,
    each: &'a mut dyn FnMut(&str),
}

impl Write for Lines<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(b);
        while let Some(i) = self.buf.iter().position(|&c| c == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            (self.each)(String::from_utf8_lossy(&line).trim());
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Run a rip through `go` (the CLI on a device, or a transport in tests) as
/// a job with a work log; `disc` gives the track layout for live status.
fn rip_job(
    o: &RipOptions,
    disc: &Disc,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
    go: impl FnOnce(&[String], &AtomicBool, &mut dyn Write) -> Done,
) -> Result<Ripped> {
    let folder = crate::jobs::state_job_folder("audio-rip")?;
    crate::jobs::run(
        "audio-rip",
        &o.name,
        &folder,
        json!({"device": o.device, "dir": o.dir, "mode": o.mode, "accuraterip": o.accuraterip}),
        stop,
        update,
        |c| {
            let argv = o.args();
            let mut full = vec!["audio".to_owned()];
            full.extend(argv.iter().cloned());
            let t = c.step("Rip", &full)?;
            let mut live = Live::new(disc);
            let mut result: Option<Value> = None;
            let done = {
                let update = &mut *c.update;
                let mut each = |line: &str| {
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        return;
                    };
                    if v["type"] == "result" {
                        result = Some(v);
                        return;
                    }
                    if let Some(f) = live.apply(&v) {
                        let pass = match live.pass.as_str() {
                            "test" => "Test read".to_owned(),
                            "copy" => "Copy read".to_owned(),
                            p => p.replace("re-read", "Re-reading doubtful sectors, round"),
                        };
                        update(Update::Fraction(Some(f), pass));
                        update(Update::Audio(Box::new(live.clone())));
                    }
                };
                let mut w = Lines {
                    buf: Vec::new(),
                    each: &mut each,
                };
                let d = go(&argv, stop, &mut w);
                let _ = w.flush();
                d
            };
            if stop.load(Ordering::Relaxed) {
                let _ = c.end("Rip", t, &json!({"code": done.code, "cancelled": true}));
                return Err("Cancelled; nothing was kept".into());
            }
            // The result line comes back as the Done's output.
            let r = match result {
                Some(r) => r,
                None => serde_json::from_str::<Value>(&done.out).map_err(|_| {
                    let e = if done.err.trim().is_empty() {
                        "the rip failed".to_owned()
                    } else {
                        crate::human::error(&done.err)
                    };
                    let _ = c.log("error", json!({"step": "Rip", "error": e}));
                    e
                })?,
            };
            c.end("Rip", t, &json!({"code": done.code, "output": r}))?;
            let dir = PathBuf::from(r["dir"].as_str().unwrap_or_default());
            let r = r["result"].clone();
            if r["status"] == "stopped" {
                return Err("Cancelled; nothing was kept".into());
            }
            live.finish(&r);
            (c.update)(Update::Audio(Box::new(live.clone())));
            Ok(Ripped {
                ok: done.code == 0,
                verdict: rip_verdict(&r),
                dir,
                live,
                result: r,
            })
        },
        |r: &Ripped| r.verdict.clone(),
    )
}

/// Rip the disc in `o.device`.
pub fn rip(
    o: &RipOptions,
    disc: &Disc,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Ripped> {
    // A damaged disc can keep the system's own probe (udev, blkid) reading
    // for minutes: say so and wait for it instead of competing with it.
    let waited = drivesalvage::desktop::wait_for_probe(
        &o.device,
        &mut |m| update(Update::Fraction(None, crate::human::capitalised(m))),
        &|| stop.load(Ordering::Relaxed),
    );
    if waited == drivesalvage::desktop::ProbeWaited::Stopped {
        return Err("Cancelled; nothing was kept".into());
    }
    rip_job(o, disc, stop, update, |argv, stop, live| {
        drivesalvage::api::audio(argv, stop, live)
    })
}

/// Rip from an open transport (tests, the in-process virtual drive).
pub fn rip_on<T: Transport + ?Sized>(
    dev: &mut T,
    o: &RipOptions,
    disc: &Disc,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Ripped> {
    rip_job(
        o,
        disc,
        stop,
        update,
        |argv, stop, live| match drivesalvage::audio::parse(argv) {
            Ok(Some(drivesalvage::audio::AudioCmd::Rip(a))) => {
                drivesalvage::audio::rip_with(dev, &a, &|| stop.load(Ordering::Relaxed), None, live)
            }
            Ok(_) => Done::fail("not a rip"),
            Err(e) => Done::fail(e),
        },
    )
}

/// `audio verify REPORT [--accuraterip]`: (all good, text).
pub fn verify(report: &Path, accuraterip: bool) -> Result<(bool, String)> {
    let mut a = vec![
        "audio".to_owned(),
        "verify".into(),
        report.display().to_string(),
    ];
    if accuraterip {
        a.push("--accuraterip".into());
    }
    let d = drivesalvage::api::run(&a);
    if d.out.trim().is_empty() {
        return Err(crate::human::error(&d.err));
    }
    Ok((d.code == 0, d.out))
}

/// A safe default rip name: the album title, else "disc".
pub fn default_name(d: &Disc) -> String {
    match (&d.performer, &d.title) {
        (Some(p), Some(t)) => crate::safe_label(&format!("{p} - {t}")),
        (None, Some(t)) => crate::safe_label(t),
        _ => "disc".into(),
    }
}

/// One line about an audio CD: tracks, length, hidden track, catalogue
/// number, AccurateRip ID.
pub fn disc_text(d: &Disc) -> String {
    let audio: Vec<_> = d.tracks.iter().filter(|t| t.audio).collect();
    let length: i64 = audio.iter().map(|t| t.sectors()).sum();
    let mut parts = vec![format!(
        "{} audio track{}, {}",
        audio.len(),
        if audio.len() == 1 { "" } else { "s" },
        duration(length)
    )];
    if d.tracks.len() > audio.len() {
        parts.push(format!("{} data track(s)", d.tracks.len() - audio.len()));
    }
    if d.htoa > 0 {
        parts.push(format!("hidden track one audio {}", duration(d.htoa)));
    }
    if let Some(m) = &d.mcn {
        parts.push(format!("catalog {m}"));
    }
    parts.push(format!("AccurateRip ID {}", d.accuraterip_id));
    parts.join(" · ")
}

/// One line about a track: length, pregap, ISRC, pre-emphasis.
pub fn track_subtitle(t: &Track) -> String {
    let mut p = vec![duration(t.sectors())];
    if t.pregap > 0 {
        p.push(format!("pregap {}", duration(t.pregap)));
    }
    if let Some(i) = &t.isrc {
        p.push(format!("ISRC {i}"));
    }
    if t.pre_emphasis {
        p.push("pre-emphasis".into());
    }
    if !t.audio {
        p.push("data track (not ripped)".into());
    }
    p.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_transport::mock::MockTransport;
    use drivesalvage_vdrive::audio::{AudioCdSpec, AudioDrive};

    fn drive(spec: &AudioCdSpec) -> MockTransport {
        MockTransport::new().with_mmc(AudioDrive::with_medium(spec.medium().unwrap()))
    }

    #[test]
    fn info_and_a_secure_rip_with_live_track_status() {
        let spec = AudioCdSpec::simple(3, 200, 7);
        let mut t = drive(&spec);
        let disc = info_on(&mut t).unwrap();
        assert_eq!(disc.tracks.len(), 3);
        assert!(disc.tracks.iter().all(|t| t.audio && t.sectors() > 0));
        assert_eq!(duration(75 * 61), "1:01");
        let dir = std::env::temp_dir().join(format!("ds-ui-audio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let o = RipOptions {
            device: "/dev/sr-virtual".into(),
            dir: dir.clone(),
            name: default_name(&disc),
            mode: "paranoid".into(),
            flac: true,
            offset: Offset::Manual(0),
            accuraterip: false,
            names: false,
        };
        assert!(o.args().contains(&"--progress".to_owned()));
        assert!(!o.args().contains(&"--accuraterip".to_owned()));
        assert!(!o.args().contains(&"--names".to_owned()));
        let stop = AtomicBool::new(false);
        let mut lives = Vec::new();
        let mut fractions = 0;
        let r = rip_on(&mut t, &o, &disc, &stop, &mut |u| match u {
            Update::Audio(l) => lives.push(*l),
            Update::Fraction(Some(_), _) => fractions += 1,
            _ => {}
        })
        .unwrap();
        assert!(r.ok, "{}", r.verdict);
        assert_eq!(r.verdict, "All 3 tracks ripped; every sector confirmed");
        assert!(fractions > 0 && lives.len() > 1);
        assert!(lives
            .iter()
            .any(|l| l.tracks.iter().any(|t| t.status == "reading")));
        assert!(
            r.live.tracks.iter().all(|t| t.status == "ok"),
            "{:?}",
            r.live
        );
        let report = dir.join(format!("{}.json", o.name));
        assert!(report.exists());
        let (ok, text) = verify(&report, false).unwrap();
        assert!(ok, "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_rip_keeps_nothing() {
        let spec = AudioCdSpec::simple(2, 150, 3);
        let mut t = drive(&spec);
        let disc = info_on(&mut t).unwrap();
        let dir = std::env::temp_dir().join(format!("ds-ui-audio-c-{}", std::process::id()));
        let o = RipOptions {
            device: "/dev/sr-virtual".into(),
            dir: dir.clone(),
            name: "disc".into(),
            mode: "burst".into(),
            flac: false,
            offset: Offset::Manual(6),
            accuraterip: false,
            names: false,
        };
        let stop = AtomicBool::new(true);
        let e = rip_on(&mut t, &o, &disc, &stop, &mut |_| {}).unwrap_err();
        assert!(e.contains("Cancelled"), "{e}");
        assert!(!dir.join("disc.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostile_reports_and_statuses() {
        assert!(parse_info("").is_err());
        assert!(parse_info("{\"disc\": {}}").is_err());
        let d =
            parse_info(r#"{"drive":{},"disc":{"tracks":[{"number":300,"start":-5}]}}"#).unwrap();
        assert_eq!(d.tracks[0].sectors(), 0);
        assert_eq!(
            track_status(
                &json!({"status":"suspicious","suspicious":[{}],"accuraterip":{"v1":null,"v2":4}})
            ),
            "suspicious (1 position) · accurate (confidence 4)"
        );
        assert_eq!(
            rip_verdict(
                &json!({"status":"suspicious","tracks":[{"status":"ok"},{"status":"suspicious"}],
                "accuraterip":{"looked_up":true,"found":false}})
            ),
            "1 of 2 tracks have positions that could not be confirmed · disc not in AccurateRip"
        );
        let mut l = Live::default();
        assert_eq!(
            l.apply(&json!({"type":"progress","progress":{"kind":"progress","done":1,"total":0}})),
            None
        );
        assert_eq!(l.apply(&json!("x")), None);
    }

    #[test]
    fn disc_and_track_lines() {
        let t = |n: u8, audio: bool, start: i64, end: i64| Track {
            number: n,
            audio,
            start,
            end,
            pregap: 0,
            isrc: None,
            title: None,
            performer: None,
            pre_emphasis: false,
        };
        let mut first = t(1, true, 0, 75 * 61);
        first.pregap = 150;
        first.isrc = Some("XXABC2400001".into());
        let d = Disc {
            drive: "DSTEST".into(),
            c2: false,
            tracks: vec![first.clone(), t(2, false, 75 * 61, 75 * 70)],
            sessions: 2,
            mcn: Some("0000000000000".into()),
            title: None,
            performer: None,
            htoa: 75,
            accuraterip_id: "001-0000abcd-0000ef01-12345678".into(),
            db_offset: None,
            notes: vec![],
        };
        assert_eq!(
            disc_text(&d),
            format!(
                "1 audio track, {} · 1 data track(s) · hidden track one audio {} · catalog 0000000000000 · \
                 AccurateRip ID 001-0000abcd-0000ef01-12345678",
                duration(75 * 61),
                duration(75)
            )
        );
        assert_eq!(
            track_subtitle(&first),
            format!(
                "{} · pregap {} · ISRC XXABC2400001",
                duration(75 * 61),
                duration(150)
            )
        );
        assert!(track_subtitle(&d.tracks[1]).ends_with("data track (not ripped)"));
    }

    #[test]
    fn live_marks_for_the_sector_map() {
        let spec = AudioCdSpec::simple(2, 100, 3);
        let disc = info_on(&mut drive(&spec)).unwrap();
        let mut l = Live::new(&disc);
        let ev = |kind: &str, pass: &str, lba: i64| {
            json!({"type": "event", "event": {"kind": kind, "pass": pass, "lba": lba,
                "done": 1, "total": 2}})
        };
        l.apply(&ev("progress", "test", 40));
        assert_eq!(l.at, Some(40));
        l.apply(&ev("read-failed", "test", 41));
        l.apply(&ev("read-failed", "test", 41));
        assert_eq!(l.failed, [41]);
        assert_eq!(l.read_errors, 2);
        l.apply(&ev("progress", "re-read 1", 41));
        l.apply(&ev("progress", "re-read 1", 42));
        assert_eq!(l.reread, [41, 42]);
        // A new pass ends the last track of the pass before.
        let mut m = Live::new(&disc);
        m.apply(&ev("pass-start", "test", 0));
        m.apply(&ev("progress", "test", disc.tracks[1].end - 1));
        assert_eq!(m.tracks[1].status, "reading");
        m.apply(&ev("pass-start", "copy", 0));
        assert_eq!(m.tracks[1].status, "tested");
        l.finish(&json!({"read": {"suspects": [
            {"start": 588 * 41 + 10, "end": 588 * 41 + 20, "reason": "x"},
            {"start": "bad", "end": 1}]}}));
        assert_eq!(l.at, None);
        assert_eq!(l.suspect, [(41, 42)]);
    }
}
