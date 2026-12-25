// SPDX-License-Identifier: GPL-3.0-or-later
//! Disk rescue jobs: image a failing HDD, SSD or USB disk (or an image file)
//! with the native `image` engine, with its mapfile, case log and work log in
//! one job folder, resumable, and a live map from the mapfile.
//!
//! Provenance: original code. Every safety gate is the CLI's own: this module
//! only builds the `image` arguments, so a run the command line would refuse
//! is refused here too (docs/SAFETY.md).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::sectormap::SectorMap;
use crate::{Result, Update};

/// What to rescue, where, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// A block device (`/dev/sdb`) or an image file.
    pub source: PathBuf,
    /// The job folder: image, mapfile, case log and work log go here. An
    /// existing folder with a mapfile resumes.
    pub folder: PathBuf,
    /// File name stem of the image and mapfile.
    pub name: String,
    /// `--allow-device-source`: reading a block device needs this explicit
    /// approval.
    pub allow_device: bool,
    pub allow_zfs_member: bool,
    pub allow_unverified_placement: bool,
    /// `--wait-reconnect=S`.
    pub wait_reconnect: Option<u64>,
    /// `--read-timeout S`.
    pub read_timeout: Option<u32>,
    /// `--retry-passes N` (-1: until stopped).
    pub retry_passes: Option<i32>,
    pub reverse: bool,
    pub no_scrape: bool,
    pub idirect: bool,
    /// Seconds between mapfile saves (the live map is drawn from it).
    pub mapfile_interval: u64,
}

impl Options {
    pub fn new(source: &Path, folder: &Path, name: &str) -> Options {
        Options {
            source: source.to_owned(),
            folder: folder.to_owned(),
            name: crate::safe_label(name),
            allow_device: false,
            allow_zfs_member: false,
            allow_unverified_placement: false,
            wait_reconnect: None,
            read_timeout: None,
            retry_passes: None,
            reverse: false,
            no_scrape: false,
            idirect: false,
            mapfile_interval: 5,
        }
    }

    pub fn image(&self) -> PathBuf {
        self.folder.join(format!("{}.img", self.name))
    }

    pub fn mapfile(&self) -> PathBuf {
        self.folder.join(format!("{}.map", self.name))
    }

    pub fn case_log(&self) -> PathBuf {
        self.folder.join("case-log.jsonl")
    }

    /// The `image` arguments (without the command name).
    pub fn args(&self, dry_run: bool) -> Vec<String> {
        let p = |p: PathBuf| p.to_string_lossy().into_owned();
        let mut a = vec![p(self.source.clone()), p(self.image()), p(self.mapfile())];
        let mut flag = |set: bool, f: &str| {
            if set {
                a.push(f.to_owned());
            }
        };
        flag(dry_run, "--dry-run");
        flag(self.allow_device, "--allow-device-source");
        flag(self.allow_zfs_member, "--allow-zfs-member");
        flag(
            self.allow_unverified_placement,
            "--allow-unverified-placement",
        );
        flag(self.reverse, "--reverse");
        flag(self.no_scrape, "--no-scrape");
        flag(self.idirect, "--idirect");
        if let Some(s) = self.wait_reconnect {
            a.push(format!("--wait-reconnect={s}"));
        }
        if let Some(s) = self.read_timeout {
            a.extend(["--read-timeout".to_owned(), s.to_string()]);
        }
        if let Some(n) = self.retry_passes {
            a.extend(["--retry-passes".to_owned(), n.to_string()]);
        }
        if dry_run {
            a.push("--json".into());
        } else {
            a.extend([
                "--mapfile-interval".to_owned(),
                self.mapfile_interval.max(1).to_string(),
                "--case-log".to_owned(),
                p(self.case_log()),
                "--progress".to_owned(),
                "jsonl".to_owned(),
            ]);
        }
        a
    }
}

/// One pre-check, as the CLI reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRow {
    pub name: String,
    /// "pass", "warn" or "refuse".
    pub outcome: String,
    pub detail: String,
}

/// The dry run's verdict.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Preflight {
    pub checks: Vec<CheckRow>,
    pub refused: bool,
    /// Image and mapfile exist and match: the run resumes.
    pub resume: bool,
    pub source_size: Option<u64>,
    /// The source is a block device and reading it is not approved yet.
    pub device_gate: bool,
    pub notes: Vec<String>,
}

/// Parse `image --dry-run --json` output.
pub fn parse_preflight(v: &Value) -> Preflight {
    let p = &v["preflight"];
    Preflight {
        checks: p["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| CheckRow {
                name: c["name"].as_str().unwrap_or("?").to_owned(),
                outcome: c["outcome"].as_str().unwrap_or("?").to_owned(),
                detail: c["detail"].as_str().unwrap_or_default().to_owned(),
            })
            .collect(),
        refused: v["refused"].as_bool().unwrap_or(true),
        resume: p["resume"].as_bool().unwrap_or(false),
        source_size: p["source_size"].as_u64(),
        device_gate: false,
        notes: v["run_notes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| n.as_str().map(str::to_owned))
            .collect(),
    }
}

fn is_block_device(p: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(p).is_ok_and(|m| m.file_type().is_block_device())
}

/// Run the pre-checks only (nothing is read or written: a job folder that
/// does not exist yet is created for the checks and removed again). Runs on
/// a worker.
pub fn preflight(o: &Options) -> Result<Preflight> {
    let created = !o.folder.exists();
    std::fs::create_dir_all(&o.folder).map_err(|e| crate::human::error(&e.to_string()))?;
    let mut a = vec!["image".to_owned()];
    a.extend(o.args(true));
    let d = drivesalvage::api::run(&a);
    if created {
        // Only removes it if it is still empty.
        let _ = std::fs::remove_dir(&o.folder);
    }
    let v: Value = serde_json::from_str(&d.out).map_err(|_| {
        let e = if d.err.is_empty() { d.out } else { d.err };
        crate::human::error(&e)
    })?;
    let mut p = parse_preflight(&v);
    p.device_gate = is_block_device(&o.source) && !o.allow_device;
    Ok(p)
}

/// The rescue's progress, from one `--progress jsonl` line.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub phase: String,
    pub pass: u64,
    pub pos: u64,
    pub domain: u64,
    pub rescued: u64,
    pub bad: u64,
    pub bad_areas: u64,
    pub read_errors: u64,
    pub rate: f64,
    pub remaining: Option<f64>,
    pub reconnects: u64,
}

impl Progress {
    pub fn fraction(&self) -> f64 {
        if self.domain == 0 {
            0.0
        } else {
            self.rescued as f64 / self.domain as f64
        }
    }

    pub fn text(&self) -> String {
        let mut s = format!(
            "{} (pass {}) · {} of {} rescued · {} unreadable in {} areas · {}/s",
            self.phase,
            self.pass,
            crate::human::bytes(self.rescued),
            crate::human::bytes(self.domain),
            crate::human::bytes(self.bad),
            self.bad_areas,
            crate::human::bytes(self.rate as u64),
        );
        if let Some(r) = self.remaining {
            s.push_str(&format!(" · about {} left", crate::human::duration(r)));
        }
        if self.reconnects > 0 {
            s.push_str(&format!(" · {} reconnects", self.reconnects));
        }
        s
    }
}

/// Parse a `{"type":"progress"}` or `{"type":"event"}` line.
pub fn parse_line(line: &str) -> Option<(Option<Progress>, Option<String>)> {
    let v: Value = serde_json::from_str(line).ok()?;
    let (p, msg) = match v["type"].as_str()? {
        "progress" => (&v["progress"], None),
        "event" => (
            &v["event"]["progress"],
            v["event"]["message"].as_str().map(str::to_owned),
        ),
        _ => return None,
    };
    let n = |k: &str| p[k].as_u64().unwrap_or(0);
    let phase = p["phase"].as_str().unwrap_or("working");
    let mut chars = phase.chars();
    let phase = chars
        .next()
        .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
        .unwrap_or_default();
    let progress = p.is_object().then(|| Progress {
        phase,
        pass: n("pass"),
        pos: n("pos"),
        domain: n("domain_size"),
        rescued: n("rescued"),
        bad: n("bad_sector"),
        bad_areas: n("bad_areas"),
        read_errors: n("read_errors"),
        rate: p["average_rate"].as_f64().unwrap_or(0.0),
        remaining: p["remaining_s"].as_f64(),
        reconnects: n("reconnects"),
    });
    Some((progress, msg))
}

/// Feeds the engine's JSON Lines to a channel, line by line.
struct LineSink {
    buf: Vec<u8>,
    tx: mpsc::Sender<String>,
}

impl Write for LineSink {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(b);
        while let Some(i) = self.buf.iter().position(|c| *c == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            let _ = self
                .tx
                .send(String::from_utf8_lossy(&line).trim().to_owned());
        }
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// How a rescue ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// "finished", "interrupted" or "failed".
    pub end: String,
    pub verdict: String,
    pub rescued: u64,
    pub domain: u64,
    pub bad: u64,
    pub notes: Vec<String>,
    pub image: PathBuf,
    pub mapfile: PathBuf,
}

/// The sector map of a mapfile, in `sector`-byte sectors.
pub fn load_map(mapfile: &Path, sector: u64) -> Option<SectorMap> {
    let m = drivesalvage_image::Mapfile::load(mapfile).ok()?;
    Some(SectorMap::from_mapfile(&m, Some(sector)))
}

/// Run the rescue as a logged job. `update` gets progress, events and a fresh
/// map whenever the mapfile changes. Cancelling saves the mapfile; running
/// the same options again resumes.
pub fn run(o: &Options, stop: &AtomicBool, update: &mut dyn FnMut(Update)) -> Result<Outcome> {
    std::fs::create_dir_all(&o.folder).map_err(|e| crate::human::error(&e.to_string()))?;
    let start = json!({
        "source": o.source,
        "image": o.image(),
        "mapfile": o.mapfile(),
        "resume": o.mapfile().exists(),
        "options": o.args(false),
    });
    crate::jobs::run(
        "disk-rescue",
        &o.name,
        &o.folder,
        start,
        stop,
        update,
        |ctx| {
            let argv = o.args(false);
            let t = ctx.step("Rescue", &{
                let mut a = vec!["image".to_owned()];
                a.extend(argv.iter().cloned());
                a
            })?;
            let sector = 512u64;
            let (tx, rx) = mpsc::channel::<String>();
            let done = AtomicBool::new(false);
            let mapfile = o.mapfile();
            let (d, events) = std::thread::scope(|s| {
                let runner = s.spawn(|| {
                    let mut sink = LineSink {
                        buf: Vec::new(),
                        tx,
                    };
                    let d = drivesalvage::api::image(&argv, stop, &mut sink);
                    done.store(true, Ordering::Relaxed);
                    d
                });
                // On this thread: progress lines and the live map feed; the
                // mapfile is read only when the engine sends no map lines.
                let mut feed = crate::sectormap::FeedReader::new(sector);
                let mut seen: Option<SystemTime> = None;
                let mut last_map = Instant::now() - Duration::from_secs(10);
                let mut events = Vec::new();
                loop {
                    let finished = done.load(Ordering::Relaxed);
                    while let Ok(line) = rx.try_recv() {
                        match feed.line(&line) {
                            Some(crate::sectormap::FeedChange::Reset(m)) => {
                                (ctx.update)(Update::MapReset(Box::new(m)));
                                continue;
                            }
                            Some(crate::sectormap::FeedChange::Deltas(d)) => {
                                if !d.is_empty() {
                                    (ctx.update)(Update::Map(d));
                                }
                                continue;
                            }
                            None => {}
                        }
                        if let Some((p, msg)) = parse_line(&line) {
                            if let Some(m) = msg {
                                (ctx.update)(Update::Step(m.clone()));
                                events.push(m);
                            }
                            if let Some(p) = p {
                                (ctx.update)(Update::Fraction(Some(p.fraction()), p.text()));
                            }
                        }
                    }
                    if finished || (!feed.live() && last_map.elapsed() >= Duration::from_secs(1)) {
                        last_map = Instant::now();
                        let m = std::fs::metadata(&mapfile).and_then(|m| m.modified()).ok();
                        if m.is_some() && m != seen {
                            seen = m;
                            if let Some(map) = load_map(&mapfile, sector) {
                                (ctx.update)(Update::MapReset(Box::new(map)));
                            }
                        }
                    }
                    if finished {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                (
                    runner
                        .join()
                        .unwrap_or_else(|_| drivesalvage::Done::fail("engine panicked")),
                    events,
                )
            });
            for e in &events {
                ctx.log("engine-event", json!(e))?;
            }
            if !d.err.is_empty() {
                ctx.log("message", json!(d.err))?;
            }
            let v: Value = match serde_json::from_str(&d.out) {
                Ok(v) => v,
                Err(_) => {
                    let e = if d.err.is_empty() { d.out } else { d.err };
                    return Err(crate::human::error(&e));
                }
            };
            ctx.end("Rescue", t, &v)?;
            let pre = parse_preflight(&v);
            if pre.refused {
                let why: Vec<String> = pre
                    .checks
                    .iter()
                    .filter(|c| c.outcome == "refuse")
                    .map(|c| format!("{}: {}", c.name, c.detail))
                    .collect();
                return Err(format!("refused by the safety checks: {}", why.join("; ")));
            }
            let r = &v["result"];
            if let Some(e) = r["error"].as_str() {
                return Err(crate::human::error(e));
            }
            let s = &r["map_stats"];
            let n = |k: &str| s[k].as_u64().unwrap_or(0);
            let end = r["end"].as_str().unwrap_or("failed").to_owned();
            let (rescued, domain, bad) = (n("rescued"), n("domain_size"), n("bad_sector"));
            let pending = n("non_tried") + n("non_trimmed") + n("non_scraped");
            let verdict = match end.as_str() {
                "finished" if bad == 0 && pending == 0 => {
                    format!("Everything rescued ({})", crate::human::bytes(rescued))
                }
                "finished" => format!(
                    "{} of {} rescued; {} unreadable in {} areas",
                    crate::human::bytes(rescued),
                    crate::human::bytes(domain),
                    crate::human::bytes(bad + pending),
                    n("bad_areas")
                ),
                "interrupted" => format!(
                    "Stopped: {} of {} rescued so far. Start again to resume.",
                    crate::human::bytes(rescued),
                    crate::human::bytes(domain)
                ),
                _ => "The rescue failed; see the work log".to_owned(),
            };
            let notes = v["notes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| n.as_str().map(str::to_owned))
                .collect();
            if end == "interrupted" && ctx.cancelled() {
                ctx.log(
                    "cancelled",
                    json!({"mapfile": o.mapfile(), "resumable": true}),
                )?;
            }
            Ok(Outcome {
                end,
                verdict,
                rescued,
                domain,
                bad,
                notes,
                image: o.image(),
                mapfile: o.mapfile(),
            })
        },
        |r: &Outcome| (r.verdict.clone(), r.bad > 0),
    )
}

/// A file-name-safe job name.
pub fn job_name(s: &str) -> String {
    let s = crate::safe_label(s.trim());
    let s = s.trim_matches('_').to_owned();
    if s.is_empty() {
        "disk".into()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_carry_every_gate_and_option() {
        let mut o = Options::new(Path::new("/dev/sdz"), Path::new("/r/job"), "My disk!");
        assert_eq!(o.name, "My_disk_");
        let a = o.args(true);
        assert_eq!(
            a[..3],
            ["/dev/sdz", "/r/job/My_disk_.img", "/r/job/My_disk_.map"]
        );
        assert!(a.contains(&"--dry-run".to_owned()));
        assert!(!a.contains(&"--allow-device-source".to_owned()));
        o.allow_device = true;
        o.wait_reconnect = Some(600);
        o.read_timeout = Some(10);
        o.retry_passes = Some(2);
        let a = o.args(false).join(" ");
        assert!(a.contains("--allow-device-source"));
        assert!(a.contains("--wait-reconnect=600"));
        assert!(a.contains("--read-timeout 10"));
        assert!(a.contains("--retry-passes 2"));
        assert!(a.contains("--progress jsonl"));
        assert!(a.contains("--case-log /r/job/case-log.jsonl"));
        assert!(!a.contains("--dry-run"));
    }

    #[test]
    fn progress_lines() {
        let l = r#"{"type":"progress","progress":{"phase":"copying","pass":1,"pos":4096,"domain_size":10000,"rescued":5000,"bad_sector":512,"bad_areas":1,"average_rate":1000000.0,"remaining_s":5.0}}"#;
        let (p, m) = parse_line(l).unwrap();
        let p = p.unwrap();
        assert_eq!(p.phase, "Copying");
        assert!((p.fraction() - 0.5).abs() < 1e-9);
        assert!(p.text().contains("about 5 s left"));
        assert!(m.is_none());
        let e = r#"{"type":"event","event":{"kind":"pass-started","message":"Trimming failed blocks...","progress":{"phase":"trimming"}}}"#;
        let (_, m) = parse_line(e).unwrap();
        assert_eq!(m.as_deref(), Some("Trimming failed blocks..."));
        assert!(parse_line("{\"type\":\"result\"}").is_none());
        assert!(parse_line("nonsense").is_none());
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ds-ui-rescue-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rescues_an_image_file_with_a_live_map_and_resumes_after_cancel() {
        let dir = tmp("run");
        let src = dir.join("source.img");
        let data: Vec<u8> = (0..(8u32 << 20)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &data).unwrap();
        let mut o = Options::new(&src, &dir.join("job"), "disk");
        // A temp dir's disk cannot always be resolved (ZFS, overlay).
        o.allow_unverified_placement = true;
        o.mapfile_interval = 1;
        let pre = preflight(&o).unwrap();
        assert!(!pre.refused, "{pre:?}");
        assert!(!o.folder.exists(), "the checks leave no folder behind");
        assert!(!pre.device_gate);
        assert_eq!(pre.source_size, Some(8 << 20));
        // Cancel at the first progress report.
        let stop = AtomicBool::new(false);
        let mut first = true;
        let r = run(&o, &stop, &mut |u| {
            if matches!(u, Update::Fraction(..)) && first {
                first = false;
                stop.store(true, Ordering::Relaxed);
            }
        });
        // Either it was quick enough to finish, or it stopped resumably.
        match &r {
            Ok(out) => assert!(out.end == "interrupted" || out.end == "finished", "{out:?}"),
            Err(e) => panic!("{e}"),
        }
        let stop = AtomicBool::new(false);
        let mut maps = Vec::new();
        let out = run(&o, &stop, &mut |u| {
            if let Update::MapReset(m) = u {
                maps.push(*m)
            }
        })
        .unwrap();
        assert_eq!(out.end, "finished");
        assert_eq!(out.rescued, 8 << 20);
        assert!(
            out.verdict.starts_with("Everything rescued"),
            "{}",
            out.verdict
        );
        assert_eq!(std::fs::read(o.image()).unwrap(), data);
        assert!(maps.len() >= 2, "the live feed and the final mapfile");
        let last = maps.last().expect("a map from the mapfile");
        assert_eq!(last.count(crate::sectormap::Cell::Good), (8 << 20) / 512);
        let log = crate::worklog::load_worklog(&o.folder);
        assert_eq!(log.iter().filter(|l| l.event == "job-end").count(), 2);
        assert!(o.case_log().exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_source_is_a_human_error() {
        let dir = tmp("missing");
        let mut o = Options::new(&dir.join("nope.img"), &dir.join("job"), "x");
        o.allow_unverified_placement = true;
        let r = run(&o, &AtomicBool::new(false), &mut |_| {});
        let e = r.unwrap_err();
        assert!(!e.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn job_names_are_file_name_safe() {
        assert_eq!(job_name("  My USB stick! "), "My_USB_stick");
        assert_eq!(job_name("___"), "disk");
        // An empty label is named by safe_label, as before the move.
        assert_eq!(job_name(""), "disc");
        assert_eq!(job_name("a/b"), "a_b");
    }
}
