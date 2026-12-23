// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage backup`: versioned, deduplicating, verifiable file backups
//! (docs/FBACKUP.md).
//!
//! Provenance: original code over `drivesalvage-fbackup`; the command
//! grammar and texts are our own.

use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use drivesalvage_fbackup::backup::{self, Hooks, Parent};
use drivesalvage_fbackup::browse;
use drivesalvage_fbackup::glob::Filter;
use drivesalvage_fbackup::job::{self, Job, VerifyAfter};
use drivesalvage_fbackup::pack::Compression;
use drivesalvage_fbackup::prune::{self, Policy};
use drivesalvage_fbackup::repo::{InitOptions, Repo};
use drivesalvage_fbackup::restore;
use drivesalvage_fbackup::source::LocalFs;
use drivesalvage_fbackup::verify;
use drivesalvage_fbackup::{human_bytes as hb, Error, Id};
use serde_json::{json, Value};

use crate::args::ProgressMode;
use crate::{to_json, Done, TOOL, VERSION};

pub const HELP: &str = "\
drivesalvage backup: versioned, deduplicating, verifiable file backups

    drivesalvage backup init REPO [--parity none|low|normal|high|N%]
                       [--compression lz4|deflate|none] [--chunk-size SIZE]
    drivesalvage backup run REPO PATH... [--exclude GLOB]... [--include GLOB]...
                       [--one-file-system] [--skip-unreadable] [--tag TAG]...
                       [--no-parent] [--no-scan] [--wait]
    drivesalvage backup list REPO [--job NAME]
    drivesalvage backup info REPO
    drivesalvage backup ls REPO SNAPSHOT [PATH] [-r|--recursive] [-l|--long]
    drivesalvage backup cat REPO SNAPSHOT PATH        (the file to standard output)
    drivesalvage backup restore REPO SNAPSHOT -o DIR [--path PATH]... [--force]
                       [--no-metadata]
    drivesalvage backup diff REPO SNAPSHOT SNAPSHOT
    drivesalvage backup verify REPO [--full] [--repair]
    drivesalvage backup prune REPO [--keep-last N] [--keep-hourly N] [--keep-daily N]
                       [--keep-weekly N] [--keep-monthly N] [--keep-yearly N]
                       [--keep-within DAYS] [--job NAME] [--dry-run] [--wait]
    drivesalvage backup job add NAME --repo REPO PATH... [run options]
                       [--schedule CALENDAR] [--keep-* N] [--verify none|quick|full]
                       [--no-skip-unreadable] [--replace]
    drivesalvage backup job list | show NAME | remove NAME
    drivesalvage backup job run NAME [--alert] [--wait]
    drivesalvage backup schedule install NAME [--calendar CALENDAR] [--enable]
    drivesalvage backup schedule enable|disable|remove NAME
    drivesalvage backup schedule list | check [--alert]

Every command takes --json; long ones take --progress text|jsonl|none.

A repository is a folder, best on another disk. Files are cut into chunks
by their content and every chunk is stored once, so each backup after the
first only stores what changed; unchanged files are not even read again.
Every object is named by its SHA-256 and `verify --full` reads all of it
back. With --parity, every pack gets Reed-Solomon parity (as `ecc`) and
`verify --full --repair` repairs bit rot.

SNAPSHOT is an id (at least 4 hex digits), `latest` or `latest:JOB`.

    --exclude GLOB      skip matching files and folders (`*.tmp`, `cache`,
                        `/home/me/Videos/**`; without '/' it matches names)
    --include GLOB      back up only matching files (folders are searched)
    --one-file-system   do not go into other file systems (mount points)
    --skip-unreadable   a file that cannot be read completely (a failing
                        disk) is stored with zeros where it failed, and the
                        snapshot records which bytes; without it the run
                        stops at the first read error
    --no-parent         read every file (do not trust unchanged size/times)
    --wait              wait for another backup or prune of the repository
    --keep-*            prune: keep the newest N snapshots, and the newest one
                        of each of the last N hours/days/weeks/months/years

A job saves a backup's settings (in ~/.config/drivesalvage/backup-jobs);
`schedule install` writes a systemd user timer for it, which stays off
until `schedule enable` (or --enable). `job run --alert` sends a
`backup-failed` alert when a run fails or is incomplete and
`backup-missed` for scheduled jobs that are overdue (see
`drivesalvage alert`).

Ctrl-C stops a run cleanly: no snapshot is written, earlier snapshots are
untouched, and what was stored is reused by the next run. Restores go into
a new folder and never overwrite without --force. Exit code: 0 when all
went well, 1 on failure or when something is damaged, incomplete or
unreadable, 2 for usage errors.";

/// `job show` for people.
fn job_text(
    j: &Job,
    st: &job::Status,
    sched: &job::ScheduleState,
    state: &str,
    message: &str,
    v: &Value,
) -> String {
    use drivesalvage_fbackup::format::local_time;
    let mut o = String::new();
    let _ = writeln!(o, "Job {}: {state} ({message})", j.name);
    let _ = writeln!(o, "  repository   {}", j.repo.display());
    for p in &j.paths {
        let _ = writeln!(o, "  backs up     {}", p.display());
    }
    for (label, list) in [("excludes", &j.exclude), ("includes", &j.include)] {
        if !list.is_empty() {
            let _ = writeln!(o, "  {label:<12} {}", list.join("  "));
        }
    }
    let mut opts = Vec::new();
    if j.one_file_system {
        opts.push("one file system");
    }
    opts.push(if j.skip_unreadable {
        "records unreadable files"
    } else {
        "stops at read errors"
    });
    let _ = writeln!(o, "  options      {}", opts.join(", "));
    let sched_text = match &j.schedule {
        None => "none".to_string(),
        Some(c) if !sched.installed => format!("{c} (timer not installed)"),
        Some(c) => match sched.next_run {
            Some(n) if sched.on() => format!("{c}, on, next {}", local_time(n * 1_000_000_000)),
            _ => format!("{c}, {}", sched.enabled),
        },
    };
    let _ = writeln!(o, "  schedule     {sched_text}");
    if let Some(k) = v["job"]["keep"].as_object() {
        let keep: Vec<String> = k
            .iter()
            .filter(|(_, n)| n.as_u64().is_some_and(|n| n > 0))
            .map(|(w, n)| format!("{w} {n}"))
            .collect();
        let _ = writeln!(o, "  keeps        {}", keep.join(", "));
    }
    let _ = writeln!(
        o,
        "  verify after {}",
        v["job"]["verify"].as_str().unwrap_or("?")
    );
    match (st.last_end_ns, &st.last_result) {
        (Some(t), Some(r)) => {
            let _ = writeln!(o, "  last run     {} ({r})", local_time(t));
        }
        _ => {
            let _ = writeln!(o, "  last run     never");
        }
    }
    if let Some(e) = &st.last_error {
        let _ = writeln!(o, "  last error   {e}");
    }
    if let Some(s) = &st.last_snapshot {
        let _ = writeln!(o, "  snapshot     {}", &s[..s.len().min(8)]);
    }
    o.trim_end().to_string()
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

fn fail(e: Error) -> Done {
    Done::fail(e.to_string())
}

fn envelope(command: &str, result: Value) -> String {
    to_json(&json!({
        "tool": TOOL,
        "version": VERSION,
        "command": format!("backup {command}"),
        "result": result,
    }))
}

/// Parsed words of a subcommand: positionals and options.
#[derive(Debug, Default)]
struct Words {
    pos: Vec<String>,
    json: bool,
    progress: ProgressMode,
    flags: Vec<String>,
    vals: Vec<(String, String)>,
}

impl Words {
    fn has(&self, f: &str) -> bool {
        self.flags.iter().any(|x| x == f)
    }

    fn all(&self, k: &str) -> Vec<String> {
        self.vals
            .iter()
            .filter(|(x, _)| x == k)
            .map(|(_, v)| v.clone())
            .collect()
    }

    fn one(&self, k: &str) -> Option<String> {
        self.vals
            .iter()
            .rev()
            .find(|(x, _)| x == k)
            .map(|(_, v)| v.clone())
    }

    fn num(&self, k: &str) -> Result<u32, String> {
        match self.one(k) {
            None => Ok(0),
            Some(v) => v.parse().map_err(|_| format!("{k}: '{v}' is not a number")),
        }
    }
}

/// Splits `args`; `flags` take no value, `valued` take one.
fn words(args: &[String], flags: &[&str], valued: &[&str]) -> Result<Words, String> {
    let mut w = Words::default();
    let mut it = args.iter();
    let mut only_pos = false;
    while let Some(a) = it.next() {
        if only_pos || !a.starts_with('-') || a == "-" {
            w.pos.push(a.clone());
            continue;
        }
        if a == "--" {
            only_pos = true;
            continue;
        }
        let (k, inline) = match a.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k.to_owned(), Some(v.to_owned())),
            _ => (a.clone(), None),
        };
        let k = match k.as_str() {
            "-r" => "--recursive".to_owned(),
            "-l" => "--long".to_owned(),
            "-o" => "--output".to_owned(),
            _ => k,
        };
        match k.as_str() {
            "--json" => w.json = true,
            "--progress" => {
                let v = match inline {
                    Some(v) => v,
                    None => it.next().cloned().ok_or("--progress needs a value")?,
                };
                w.progress = match v.as_str() {
                    "text" => ProgressMode::Text,
                    "jsonl" => ProgressMode::Jsonl,
                    "none" => ProgressMode::None,
                    _ => return Err(format!("--progress: '{v}' (text, jsonl or none)")),
                };
            }
            f if flags.contains(&f) => w.flags.push(k),
            f if valued.contains(&f) => {
                let v = match inline {
                    Some(v) => v,
                    None => it
                        .next()
                        .cloned()
                        .ok_or_else(|| format!("{k} needs a value"))?,
                };
                w.vals.push((k, v));
            }
            _ => return Err(format!("unknown option {k}")),
        }
    }
    Ok(w)
}

const KEEP: [&str; 7] = [
    "--keep-last",
    "--keep-hourly",
    "--keep-daily",
    "--keep-weekly",
    "--keep-monthly",
    "--keep-yearly",
    "--keep-within",
];

fn policy(w: &Words) -> Result<Policy, String> {
    Ok(Policy {
        last: w.num("--keep-last")?,
        hourly: w.num("--keep-hourly")?,
        daily: w.num("--keep-daily")?,
        weekly: w.num("--keep-weekly")?,
        monthly: w.num("--keep-monthly")?,
        yearly: w.num("--keep-yearly")?,
        within_days: match w.one("--keep-within") {
            None => None,
            Some(v) => Some(
                v.trim_end_matches('d')
                    .parse()
                    .map_err(|_| format!("--keep-within: '{v}' is not a number of days"))?,
            ),
        },
    })
}

/// Parses `--parity`: none, low, normal, high or N%.
fn parity(s: &str) -> Result<Option<u16>, String> {
    match s {
        "none" | "off" => Ok(None),
        s => drivesalvage_ecc::parse_redundancy(s).map(Some),
    }
}

fn size(s: &str) -> Result<u32, String> {
    let t = s.trim().to_ascii_lowercase();
    let (num, mul) = if let Some(n) = t.strip_suffix("mib").or(t.strip_suffix('m')) {
        (n, 1u64 << 20)
    } else if let Some(n) = t.strip_suffix("kib").or(t.strip_suffix('k')) {
        (n, 1 << 10)
    } else {
        (t.as_str(), 1)
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| u32::try_from(n * mul).ok())
        .ok_or_else(|| format!("size '{s}': like 1M, 512K or 65536"))
}

/// Progress printer shared by the long commands.
struct Live<'a> {
    mode: ProgressMode,
    out: &'a mut dyn Write,
    last: Instant,
}

impl Live<'_> {
    fn new(mode: ProgressMode, out: &mut dyn Write) -> Live<'_> {
        Live {
            mode,
            out,
            last: Instant::now() - std::time::Duration::from_secs(10),
        }
    }

    fn send(&mut self, v: Value, text: impl FnOnce() -> String) {
        match self.mode {
            ProgressMode::Jsonl => {
                let _ = writeln!(self.out, "{}", json!({"type": "progress", "progress": v}));
            }
            ProgressMode::Text if self.last.elapsed().as_millis() >= 1000 => {
                self.last = Instant::now();
                let _ = writeln!(self.out, "{}", text());
            }
            _ => {}
        }
    }
}

fn backup_progress(p: &backup::Progress) -> String {
    if p.phase == "scan" {
        return "backup: counting files...".into();
    }
    let total = if p.bytes_total > 0 {
        format!(
            "{}/{} files, {} of {}",
            p.files,
            p.files_total,
            hb(p.bytes),
            hb(p.bytes_total)
        )
    } else {
        format!("{} files, {}", p.files, hb(p.bytes))
    };
    format!("backup: {total} (new {})", hb(p.bytes_new))
}

/// From the command line: Ctrl-C stops cleanly.
pub fn run(args: &[String]) -> Done {
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let cancel = || stop.load(std::sync::atomic::Ordering::Relaxed);
    let jsonl = args
        .windows(2)
        .any(|w| w[0] == "--progress" && w[1] == "jsonl")
        || args.iter().any(|a| a == "--progress=jsonl");
    // `cat` writes the file to standard output.
    if args.first().map(String::as_str) == Some("cat") {
        return cat(&args[1..], &mut std::io::stdout().lock());
    }
    if jsonl {
        run_with(args, &cancel, &mut std::io::stdout())
    } else {
        run_with(args, &cancel, &mut std::io::stderr())
    }
}

/// In process: `stop` ends a long command cleanly; `live` receives
/// progress (`--progress text|jsonl`).
pub fn run_with(args: &[String], stop: &(dyn Fn() -> bool + Sync), live: &mut dyn Write) -> Done {
    let rest = args.get(1..).unwrap_or(&[]);
    match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => Done::ok(HELP.into()),
        Some("init") => init(rest),
        Some("run") => run_backup(rest, stop, live),
        Some("list" | "snapshots") => list(rest),
        Some("info") => info(rest),
        Some("ls") => ls(rest),
        Some("cat") => cat(rest, live),
        Some("restore") => restore_cmd(rest, stop, live),
        Some("diff") => diff(rest),
        Some("verify" | "check") => verify_cmd(rest, stop, live),
        Some("prune") => prune_cmd(rest, stop, live),
        Some("job") => job_cmd(rest, stop, live),
        Some("schedule") => schedule_cmd(rest),
        Some(other) => usage(format!("backup: unknown command '{other}'")),
    }
}

fn one_repo(w: &Words, cmd: &str) -> Result<PathBuf, Done> {
    w.pos
        .first()
        .map(PathBuf::from)
        .ok_or_else(|| usage(format!("backup {cmd}: give the repository folder")))
}

fn open(p: &std::path::Path) -> Result<Repo, Done> {
    Repo::open(p).map_err(fail)
}

fn init(args: &[String]) -> Done {
    let w = match words(args, &[], &["--parity", "--compression", "--chunk-size"]) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    let root = match one_repo(&w, "init") {
        Ok(r) => r,
        Err(d) => return d,
    };
    if w.pos.len() > 1 {
        return usage("backup init: one repository folder");
    }
    let mut o = InitOptions::default();
    if let Some(c) = w.one("--compression") {
        match Compression::parse(&c) {
            Some(c) => o.compression = c,
            None => return usage(format!("--compression: '{c}' (lz4, deflate or none)")),
        }
    }
    if let Some(p) = w.one("--parity") {
        match parity(&p) {
            Ok(r) => o.parity_roots = r,
            Err(e) => return usage(format!("--parity: {e}")),
        }
    }
    if let Some(c) = w.one("--chunk-size") {
        match size(&c) {
            Ok(n) => o.chunk_avg = Some(n),
            Err(e) => return usage(e),
        }
    }
    let repo = match Repo::init(&root, &o) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let c = &repo.config;
    if w.json {
        return Done::ok(envelope("init", json!({"repository": root, "config": c})));
    }
    Done::ok(format!(
        "Created the backup repository {}\n  compression {}, chunks {} on average, parity {}\n\
         Back up with: drivesalvage backup run {} FOLDER...",
        root.display(),
        c.compression.name(),
        hb(u64::from(c.chunker.avg)),
        match c.parity {
            Some(p) => format!(
                "{} layers ({:.1} %)",
                p.roots,
                f64::from(p.roots) * 100.0 / (255.0 - f64::from(p.roots))
            ),
            None => "off".into(),
        },
        root.display()
    ))
}

const RUN_FLAGS: [&str; 6] = [
    "--one-file-system",
    "--skip-unreadable",
    "--no-parent",
    "--no-scan",
    "--wait",
    "--no-skip-unreadable",
];
const RUN_VALS: [&str; 4] = ["--exclude", "--include", "--tag", "--parent"];

fn run_backup(args: &[String], stop: &(dyn Fn() -> bool + Sync), live: &mut dyn Write) -> Done {
    let w = match words(args, &RUN_FLAGS, &RUN_VALS) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    if w.pos.len() < 2 {
        return usage("backup run: give the repository and the folders or files to back up");
    }
    let repo = match open(std::path::Path::new(&w.pos[0])) {
        Ok(r) => r,
        Err(d) => return d,
    };
    let filter = match Filter::new(&w.all("--include"), &w.all("--exclude")) {
        Ok(f) => f,
        Err(e) => return usage(e),
    };
    let parent = if w.has("--no-parent") {
        Parent::None
    } else if let Some(p) = w.one("--parent") {
        match repo.find_snapshot(&p) {
            Ok((id, _)) => Parent::Id(id),
            Err(e) => return fail(e),
        }
    } else {
        Parent::Auto
    };
    let o = backup::Options {
        paths: w.pos[1..].iter().map(PathBuf::from).collect(),
        filter,
        one_file_system: w.has("--one-file-system"),
        skip_unreadable: w.has("--skip-unreadable"),
        tags: w.all("--tag"),
        job: None,
        parent,
        scan: !w.has("--no-scan"),
    };
    let mut l = Live::new(w.progress, live);
    let mut progress = |p: &backup::Progress| {
        l.send(serde_json::to_value(p).unwrap_or_default(), || {
            backup_progress(p)
        })
    };
    let r = backup::run(
        &repo,
        &o,
        &mut Hooks {
            stop,
            progress: &mut progress,
            source: &LocalFs,
        },
        w.has("--wait"),
    );
    let r = match r {
        Ok(r) => r,
        Err(Error::Cancelled) => {
            return Done::fail(
                "stopped: no snapshot was written; earlier snapshots are untouched and the \
                 next run reuses what was stored",
            )
        }
        Err(e) => return fail(e),
    };
    let code = u8::from(!r.complete);
    let out = if w.json {
        envelope("run", serde_json::to_value(&r).unwrap_or_default())
    } else {
        human_run(&r)
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

/// A backup report in plain words.
pub fn human_run(r: &backup::Report) -> String {
    let s = &r.stats;
    let mut o = String::new();
    let _ = writeln!(
        o,
        "{} snapshot {}: {} files, {} folders, {}",
        if r.complete {
            "Saved"
        } else {
            "Saved INCOMPLETE"
        },
        r.short_id,
        s.files,
        s.dirs,
        hb(s.bytes)
    );
    let _ = writeln!(
        o,
        "  files: {} new, {} changed, {} unchanged (not read again)",
        s.files_new, s.files_changed, s.files_unchanged
    );
    if s.files_linked > 0 {
        let _ = writeln!(
            o,
            "  {} more name(s) of hard-linked files (recorded as links, not read again)",
            s.files_linked
        );
    }
    let _ = writeln!(
        o,
        "  read {} in {:.1} s ({:.0} MB/s); stored {} new ({} after compression), \
         {} chunks already in the repository",
        hb(s.bytes_read),
        s.seconds,
        r.mb_per_s,
        hb(s.bytes_new),
        hb(s.bytes_stored),
        s.blobs_known
    );
    if s.excluded + s.mounts_skipped + s.vanished > 0 {
        let _ = writeln!(
            o,
            "  skipped: {} excluded, {} other file systems, {} vanished while reading",
            s.excluded, s.mounts_skipped, s.vanished
        );
    }
    if r.errors_total > 0 {
        let _ = writeln!(
            o,
            "\n{} problem(s); {} could not be read (stored as zeros, recorded per file):",
            r.errors_total,
            hb(s.bytes_unreadable)
        );
        for e in r.errors.iter().take(30) {
            let _ = writeln!(o, "  {}: {}", e.path, e.error);
        }
        if r.errors.len() > 30 {
            let _ = writeln!(o, "  ... see --json");
        }
    }
    o
}

fn list(args: &[String]) -> Done {
    let w = match words(args, &[], &["--job"]) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    let repo = match one_repo(&w, "list").and_then(|p| open(&p)) {
        Ok(r) => r,
        Err(d) => return d,
    };
    let (mut l, problems) = match browse::list(&repo) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    if let Some(j) = w.one("--job") {
        l.retain(|s| s.job.as_deref() == Some(j.as_str()));
    }
    let code = u8::from(!problems.is_empty());
    let out = if w.json {
        envelope("list", json!({"snapshots": l, "problems": problems}))
    } else {
        let mut o = String::new();
        let _ = writeln!(
            o,
            "{:<9} {:<16} {:>9} {:>10} {:>10}  SOURCES",
            "ID", "TIME", "FILES", "SIZE", "ADDED"
        );
        for s in &l {
            let _ = writeln!(
                o,
                "{:<9} {:<16} {:>9} {:>10} {:>10}  {}{}{}",
                s.short_id,
                s.time_local,
                s.files,
                hb(s.bytes),
                hb(s.bytes_stored),
                s.job
                    .as_ref()
                    .map(|j| format!("[{j}] "))
                    .unwrap_or_default(),
                s.paths.join(", "),
                if s.complete {
                    String::new()
                } else {
                    format!(" (incomplete: {} problem(s))", s.errors_total)
                }
            );
        }
        let _ = writeln!(o, "{} snapshot(s)", l.len());
        for p in &problems {
            let _ = writeln!(o, "DAMAGED: {p}");
        }
        o
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

fn info(args: &[String]) -> Done {
    let w = match words(args, &[], &[]) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    let repo = match one_repo(&w, "info").and_then(|p| open(&p)) {
        Ok(r) => r,
        Err(d) => return d,
    };
    let i = match browse::info(&repo) {
        Ok(i) => i,
        Err(e) => return fail(e),
    };
    if w.json {
        return Done::ok(envelope(
            "info",
            serde_json::to_value(&i).unwrap_or_default(),
        ));
    }
    Done::ok(format!(
        "Repository {}\n  {} snapshot(s), newest {}\n  {} chunks and listings in {} pack(s): {} \
         ({} on disk with index{})\n  backed-up data, all snapshots: {}; stored once: {} \
         (deduplication and compression save {:.1}x)\n  compression {}, chunks {} on average, parity {}",
        repo.root.display(),
        i.snapshots,
        i.newest.as_deref().unwrap_or("-"),
        i.blobs,
        i.packs,
        hb(i.pack_bytes),
        hb(i.disk_bytes),
        if i.parity_bytes > 0 {
            format!(", parity {}", hb(i.parity_bytes))
        } else {
            String::new()
        },
        hb(i.logical_bytes),
        hb(i.blob_raw_bytes),
        i.ratio,
        repo.config.compression.name(),
        hb(u64::from(repo.config.chunker.avg)),
        repo.config
            .parity
            .map_or("off".into(), |p| format!("{} layers", p.roots)),
    ))
}

fn snapshot(
    repo: &Repo,
    spec: &str,
) -> Result<(Id, drivesalvage_fbackup::snapshot::Snapshot), Done> {
    repo.find_snapshot(spec).map_err(fail)
}

fn mode_string(kind: drivesalvage_fbackup::tree::NodeKind, mode: u32) -> String {
    use drivesalvage_fbackup::tree::NodeKind as K;
    let t = match kind {
        K::File => '-',
        K::Dir => 'd',
        K::Symlink => 'l',
        K::Fifo => 'p',
        K::Socket => 's',
        K::Chardev => 'c',
        K::Blockdev => 'b',
    };
    let mut s = String::from(t);
    for (i, c) in "rwxrwxrwx".chars().enumerate() {
        s.push(if mode & (1 << (8 - i)) != 0 { c } else { '-' });
    }
    s
}

fn ls(args: &[String]) -> Done {
    let w = match words(args, &["--recursive", "--long"], &[]) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    if w.pos.len() < 2 || w.pos.len() > 3 {
        return usage("backup ls: REPO SNAPSHOT [PATH]");
    }
    let repo = match open(std::path::Path::new(&w.pos[0])) {
        Ok(r) => r,
        Err(d) => return d,
    };
    let (_, s) = match snapshot(&repo, &w.pos[1]) {
        Ok(x) => x,
        Err(d) => return d,
    };
    let long = w.has("--long");
    let mut entries = Vec::new();
    let mut text = String::new();
    let r = browse::ls(
        &repo,
        &s,
        w.pos.get(2).map(String::as_str),
        w.has("--recursive"),
        &mut |e| {
            if w.json {
                entries.push(serde_json::to_value(e).unwrap_or_default());
                return;
            }
            let mut flag = if e.unreadable_bytes > 0 {
                format!("  [{} unreadable at backup]", hb(e.unreadable_bytes))
            } else {
                String::new()
            };
            if let Some(g) = &e.link_group {
                let _ = write!(
                    flag,
                    "  [hard link group {g}, {} names]",
                    e.nlink.unwrap_or(0)
                );
            }
            let link = e
                .target
                .as_ref()
                .map(|t| format!(" -> {t}"))
                .unwrap_or_default();
            if long {
                let _ = writeln!(
                    text,
                    "{} {:>5} {:>5} {:>12} {}  {}{link}{flag}",
                    mode_string(e.kind, e.mode),
                    e.uid,
                    e.gid,
                    e.size,
                    e.mtime,
                    e.path
                );
            } else {
                let slash = if e.kind == drivesalvage_fbackup::tree::NodeKind::Dir {
                    "/"
                } else {
                    ""
                };
                let _ = writeln!(text, "{}{slash}{link}{flag}", e.path);
            }
        },
    );
    if let Err(e) = r {
        return fail(e);
    }
    if w.json {
        Done::ok(envelope("ls", json!({"entries": entries})))
    } else {
        Done::ok(text)
    }
}

fn cat(args: &[String], out: &mut dyn Write) -> Done {
    let w = match words(args, &[], &[]) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    if w.pos.len() != 3 {
        return usage("backup cat: REPO SNAPSHOT PATH");
    }
    let repo = match open(std::path::Path::new(&w.pos[0])) {
        Ok(r) => r,
        Err(d) => return d,
    };
    let (_, s) = match snapshot(&repo, &w.pos[1]) {
        Ok(x) => x,
        Err(d) => return d,
    };
    match browse::cat(&repo, &s, &w.pos[2], out) {
        Ok(_) => Done::default(),
        Err(e) => fail(e),
    }
}

fn restore_cmd(args: &[String], stop: &(dyn Fn() -> bool + Sync), live: &mut dyn Write) -> Done {
    let w = match words(args, &["--force", "--no-metadata"], &["--output", "--path"]) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    if w.pos.len() != 2 {
        return usage("backup restore: REPO SNAPSHOT -o DIR");
    }
    let Some(target) = w.one("--output") else {
        return usage("backup restore: give the new folder to restore into with -o DIR");
    };
    let repo = match open(std::path::Path::new(&w.pos[0])) {
        Ok(r) => r,
        Err(d) => return d,
    };
    let (id, s) = match snapshot(&repo, &w.pos[1]) {
        Ok(x) => x,
        Err(d) => return d,
    };
    let o = restore::Options {
        paths: w.all("--path"),
        force: w.has("--force"),
        no_metadata: w.has("--no-metadata"),
    };
    let mut l = Live::new(w.progress, live);
    let mut progress = |p: &restore::Progress| {
        l.send(serde_json::to_value(p).unwrap_or_default(), || {
            format!(
                "restore: {} files, {} of {}",
                p.files,
                hb(p.bytes),
                hb(p.bytes_total)
            )
        })
    };
    let r = match restore::restore(
        &repo,
        &s,
        std::path::Path::new(&target),
        &o,
        stop,
        &mut progress,
    ) {
        Ok(r) => r,
        Err(Error::Cancelled) => return Done::fail("stopped; the files restored so far stay"),
        Err(e) => return fail(e),
    };
    let code = u8::from(!r.ok());
    let out = if w.json {
        envelope("restore", json!({"snapshot": id, "report": r}))
    } else {
        let mut o = String::new();
        let _ = writeln!(
            o,
            "Restored snapshot {} into {}: {} files ({} intact), {} folders, {} links, {}",
            id.short(),
            r.target,
            r.files,
            r.files_intact,
            r.dirs,
            r.symlinks,
            hb(r.bytes)
        );
        if r.hard_links > 0 {
            let _ = writeln!(
                o,
                "  {} file(s) restored as hard links to another name of the same file",
                r.hard_links
            );
        }
        for d in r.damaged.iter().take(50) {
            let _ = writeln!(
                o,
                "  DAMAGED ({}): {}: {} as zeros in {} range(s){}",
                if d.cause == "source" {
                    "unreadable when backed up"
                } else {
                    "damaged in the repository"
                },
                d.path,
                hb(d.bytes),
                d.ranges.len(),
                d.error
                    .as_deref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            );
        }
        if r.damaged.iter().any(|d| d.cause == "repository") {
            let _ = writeln!(
                o,
                "Run `drivesalvage backup verify --full --repair {}`; parity may repair it, or an \
                 older snapshot may have an intact copy.",
                w.pos[0]
            );
        }
        for s in r.skipped.iter().take(20) {
            let _ = writeln!(o, "  not created: {s}");
        }
        if !r.warnings.is_empty() {
            let _ = writeln!(
                o,
                "{} warning(s), first: {}",
                r.warnings.len(),
                r.warnings[0]
            );
        }
        o
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

fn diff(args: &[String]) -> Done {
    let w = match words(args, &[], &[]) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    if w.pos.len() != 3 {
        return usage("backup diff: REPO SNAPSHOT SNAPSHOT");
    }
    let repo = match open(std::path::Path::new(&w.pos[0])) {
        Ok(r) => r,
        Err(d) => return d,
    };
    let (ia, a) = match snapshot(&repo, &w.pos[1]) {
        Ok(x) => x,
        Err(d) => return d,
    };
    let (ib, b) = match snapshot(&repo, &w.pos[2]) {
        Ok(x) => x,
        Err(d) => return d,
    };
    let r = match browse::diff(&repo, &a, &b) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    if w.json {
        return Done::ok(envelope("diff", json!({"from": ia, "to": ib, "diff": r})));
    }
    let mut o = String::new();
    for c in r.changes.iter().take(2000) {
        let m = match c.change {
            "added" => "+",
            "removed" => "-",
            "modified" => "M",
            "metadata" => "U",
            _ => "T",
        };
        let _ = writeln!(o, "{m}  {}", c.path);
    }
    if r.changes.len() > 2000 || r.truncated {
        let _ = writeln!(o, "... (see --json)");
    }
    let _ = writeln!(
        o,
        "{} -> {}: {} added, {} removed, {} modified, {} metadata only; +{} -{}",
        ia.short(),
        ib.short(),
        r.added,
        r.removed,
        r.modified,
        r.metadata,
        hb(r.bytes_added),
        hb(r.bytes_removed)
    );
    Done::ok(o)
}

fn verify_cmd(args: &[String], stop: &(dyn Fn() -> bool + Sync), live: &mut dyn Write) -> Done {
    let w = match words(args, &["--full", "--repair"], &[]) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    let repo = match one_repo(&w, "verify").and_then(|p| open(&p)) {
        Ok(r) => r,
        Err(d) => return d,
    };
    let o = verify::Options {
        full: w.has("--full"),
        repair: w.has("--repair"),
    };
    let mut l = Live::new(w.progress, live);
    let mut progress = |p: &verify::Progress| {
        l.send(serde_json::to_value(p).unwrap_or_default(), || {
            format!("verify: {} {}/{}", p.phase, p.done, p.total)
        })
    };
    let r = match verify::verify(&repo, o, stop, &mut progress) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let code = u8::from(!r.ok());
    let out = if w.json {
        envelope("verify", serde_json::to_value(&r).unwrap_or_default())
    } else {
        human_verify(&r, &w.pos[0])
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

/// A verify report in plain words.
pub fn human_verify(r: &verify::Report, repo: &str) -> String {
    let mut o = String::new();
    let _ = writeln!(
        o,
        "{}: {} snapshot(s), {} index file(s), {} pack(s), {} blob(s){}",
        if r.ok() {
            "Repository OK"
        } else {
            "PROBLEMS FOUND"
        },
        r.snapshots,
        r.index_files,
        r.packs,
        r.blobs,
        if r.full {
            format!(", {} read back in {:.1} s", hb(r.bytes_read), r.seconds)
        } else {
            " (quick check; --full reads everything back)".into()
        }
    );
    for p in r.problems.iter().take(50) {
        let _ = writeln!(
            o,
            "  {}{} {}: {}",
            if p.repaired { "REPAIRED " } else { "" },
            p.what,
            p.object,
            p.detail
        );
    }
    if r.affected_total > 0 {
        let _ = writeln!(o, "{} backed-up file(s) affected:", r.affected_total);
        for a in r.affected.iter().take(30) {
            let _ = writeln!(
                o,
                "  snapshot {}: {} ({} damaged)",
                a.snapshot,
                a.path,
                hb(a.bytes)
            );
        }
    }
    if r.unindexed_packs > 0 {
        let _ = writeln!(
            o,
            "{} pack(s) from an interrupted run are not indexed (prune removes them; \
             verify --repair indexes them)",
            r.unindexed_packs
        );
    }
    if r.packs_without_parity > 0 {
        let _ = writeln!(
            o,
            "{} pack(s) have no parity{}",
            r.packs_without_parity,
            if r.parity_created > 0 {
                format!("; created for {}", r.parity_created)
            } else {
                " (verify --repair creates it)".into()
            }
        );
    }
    if r.repaired_packs > 0 {
        let _ = writeln!(o, "{} pack(s) repaired from parity", r.repaired_packs);
    }
    if r.index_rebuilt {
        let _ = writeln!(o, "index rebuilt from the packs");
    }
    if !r.ok() {
        let _ = writeln!(
            o,
            "Try `drivesalvage backup verify --full --repair {repo}`."
        );
    }
    o
}

fn prune_cmd(args: &[String], stop: &(dyn Fn() -> bool + Sync), live: &mut dyn Write) -> Done {
    let mut vals = KEEP.to_vec();
    vals.extend(["--job", "--repack-threshold"]);
    let w = match words(args, &["--dry-run", "--wait"], &vals) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    let repo = match one_repo(&w, "prune").and_then(|p| open(&p)) {
        Ok(r) => r,
        Err(d) => return d,
    };
    let policy = match policy(&w) {
        Ok(p) => p,
        Err(e) => return usage(e),
    };
    if policy.is_empty() {
        return usage("backup prune: give at least one --keep-* rule");
    }
    let threshold = match w
        .one("--repack-threshold")
        .map(|v| v.trim_end_matches('%').parse::<f64>())
    {
        None => None,
        Some(Ok(v)) => Some(v / 100.0),
        Some(Err(_)) => return usage("--repack-threshold: a percentage"),
    };
    let o = prune::Options {
        policy,
        job: w.one("--job"),
        dry_run: w.has("--dry-run"),
        repack_threshold: threshold,
    };
    let mut l = Live::new(w.progress, live);
    let mut progress = |p: &prune::Progress| {
        l.send(serde_json::to_value(p).unwrap_or_default(), || {
            format!("prune: {} {}/{}", p.phase, p.done, p.total)
        })
    };
    let r = match prune::prune(&repo, &o, w.has("--wait"), stop, &mut progress) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    if w.json {
        return Done::ok(envelope(
            "prune",
            serde_json::to_value(&r).unwrap_or_default(),
        ));
    }
    let mut out = String::new();
    let mut group = String::new();
    for d in &r.decisions {
        if d.group != group {
            group = d.group.clone();
            let _ = writeln!(out, "{group}:");
        }
        let _ = writeln!(
            out,
            "  {} {} {}  {}",
            if d.keep { "keep  " } else { "remove" },
            d.short_id,
            d.time_local,
            d.reasons.join(", ")
        );
    }
    let verb = if r.dry_run { "would " } else { "" };
    let _ = writeln!(
        out,
        "{}{} snapshot(s) kept, {} {}removed; {} pack(s) {}deleted, {} {}rewritten; {} {}freed",
        if r.dry_run { "Dry run: " } else { "" },
        r.snapshots_kept,
        r.snapshots_removed,
        if r.dry_run { "would be " } else { "" },
        r.packs_deleted + r.packs_unindexed_deleted,
        if r.dry_run { "would be " } else { "" },
        r.packs_repacked,
        if r.dry_run { "would be " } else { "" },
        hb(r.bytes_freed),
        verb
    );
    for wn in &r.warnings {
        let _ = writeln!(out, "warning: {wn}");
    }
    Done::ok(out)
}

fn job_cmd(args: &[String], stop: &(dyn Fn() -> bool + Sync), live: &mut dyn Write) -> Done {
    let dir = job::jobs_dir();
    let rest = args.get(1..).unwrap_or(&[]);
    match args.first().map(String::as_str) {
        Some("add") => job_add(&dir, rest),
        Some("list") => job_list(&dir, rest),
        Some("show") => {
            let w = match words(rest, &[], &[]) {
                Ok(w) => w,
                Err(e) => return usage(e),
            };
            let Some(name) = w.pos.first() else {
                return usage("backup job show NAME");
            };
            match Job::load(&dir, name) {
                Ok(j) => {
                    let st = job::load_status(&dir, name);
                    let sched = job::schedule_state(name);
                    let h = job::health(&j, &st, &sched, drivesalvage_fbackup::format::now_ns());
                    let v = json!({"job": j, "status": st, "schedule": sched, "health": h});
                    if w.json {
                        Done::ok(envelope("job show", v))
                    } else {
                        Done::ok(job_text(&j, &st, &sched, h.state, &h.message, &v))
                    }
                }
                Err(e) => fail(e),
            }
        }
        Some("remove") => {
            let Some(name) = rest.first() else {
                return usage("backup job remove NAME");
            };
            let _ = job::uninstall(name);
            match job::remove(&dir, name) {
                Ok(()) => Done::ok(format!(
                    "Removed job '{name}' and its schedule (the repository and its snapshots stay)"
                )),
                Err(e) => fail(e),
            }
        }
        Some("run") => {
            let w = match words(rest, &["--alert", "--wait"], &[]) {
                Ok(w) => w,
                Err(e) => return usage(e),
            };
            let Some(name) = w.pos.first() else {
                return usage("backup job run NAME");
            };
            let j = match Job::load(&dir, name) {
                Ok(j) => j,
                Err(e) => return fail(e),
            };
            let mut l = Live::new(w.progress, live);
            let mut progress = |p: &backup::Progress| {
                l.send(serde_json::to_value(p).unwrap_or_default(), || {
                    backup_progress(p)
                })
            };
            let r = job::run_job(
                &dir,
                &j,
                w.has("--alert"),
                w.has("--wait"),
                stop,
                &mut progress,
            );
            let code = u8::from(r.result != "ok");
            let out = if w.json {
                envelope("job run", serde_json::to_value(&r).unwrap_or_default())
            } else {
                let mut o = format!("Job '{}': {}\n", r.job, r.result);
                if let Some(b) = &r.backup {
                    o.push_str(&human_run(b));
                }
                if let Some(p) = &r.prune {
                    let _ = writeln!(
                        o,
                        "prune: {} snapshot(s) removed, {} freed",
                        p.snapshots_removed,
                        hb(p.bytes_freed)
                    );
                }
                if let Some(v) = &r.verify {
                    let _ = writeln!(o, "check: {}", if v.ok() { "OK" } else { "PROBLEMS" });
                }
                if let Some(e) = &r.error {
                    let _ = writeln!(o, "error: {e}");
                }
                for a in &r.alerts {
                    let _ = writeln!(
                        o,
                        "alert {}: {}",
                        a.sink.name(),
                        if a.ok { "sent" } else { a.detail.as_str() }
                    );
                }
                o
            };
            Done {
                out,
                err: String::new(),
                code,
            }
        }
        None | Some("-h" | "--help") => Done::ok(HELP.into()),
        Some(o) => usage(format!("backup job: unknown command '{o}'")),
    }
}

fn job_add(dir: &std::path::Path, args: &[String]) -> Done {
    let mut vals = RUN_VALS.to_vec();
    vals.extend(KEEP);
    vals.extend(["--repo", "--schedule", "--verify"]);
    let mut flags = RUN_FLAGS.to_vec();
    flags.push("--replace");
    let w = match words(args, &flags, &vals) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    if w.pos.len() < 2 {
        return usage("backup job add NAME --repo REPO PATH...");
    }
    let Some(repo) = w.one("--repo") else {
        return usage("backup job add: give the repository with --repo");
    };
    let abs = |p: &str| std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p));
    let keep = match policy(&w) {
        Ok(p) => (!p.is_empty()).then_some(p),
        Err(e) => return usage(e),
    };
    let verify = match w.one("--verify").as_deref() {
        None | Some("quick") => VerifyAfter::Quick,
        Some("none") => VerifyAfter::None,
        Some("full") => VerifyAfter::Full,
        Some(v) => return usage(format!("--verify: '{v}' (none, quick or full)")),
    };
    let j = Job {
        name: w.pos[0].clone(),
        repo: abs(&repo),
        paths: w.pos[1..].iter().map(|p| abs(p)).collect(),
        exclude: w.all("--exclude"),
        include: w.all("--include"),
        one_file_system: w.has("--one-file-system"),
        skip_unreadable: !w.has("--no-skip-unreadable"),
        schedule: w.one("--schedule"),
        keep,
        verify,
        tags: w.all("--tag"),
        created_ns: drivesalvage_fbackup::format::now_ns(),
    };
    if let Err(e) = j.save(dir, w.has("--replace")) {
        return fail(e);
    }
    if w.json {
        return Done::ok(envelope("job add", json!({"job": j})));
    }
    Done::ok(format!(
        "Saved job '{}' (backs up {} into {}).\nRun it now: drivesalvage backup job run {}\n\
         Schedule it: drivesalvage backup schedule install {} --enable",
        j.name,
        j.paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
        j.repo.display(),
        j.name,
        j.name
    ))
}

fn job_list(dir: &std::path::Path, args: &[String]) -> Done {
    let w = match words(args, &[], &[]) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    let now = drivesalvage_fbackup::format::now_ns();
    let rows: Vec<Value> = job::list(dir)
        .into_iter()
        .map(|j| {
            let st = job::load_status(dir, &j.name);
            let sched = job::schedule_state(&j.name);
            let h = job::health(&j, &st, &sched, now);
            json!({"job": j, "status": st, "schedule": sched, "health": h})
        })
        .collect();
    if w.json {
        return Done::ok(envelope("job list", json!({"jobs": rows})));
    }
    let mut o = String::new();
    for r in &rows {
        let _ = writeln!(
            o,
            "{:<16} {:<8} {:<10} {}  -> {}",
            r["job"]["name"].as_str().unwrap_or(""),
            r["health"]["state"].as_str().unwrap_or(""),
            if r["schedule"]["enabled"] == "enabled" {
                r["job"]["schedule"].as_str().unwrap_or("daily")
            } else {
                "manual"
            },
            r["health"]["message"].as_str().unwrap_or(""),
            r["job"]["repo"].as_str().unwrap_or("")
        );
    }
    if rows.is_empty() {
        o.push_str("No backup jobs; add one with `drivesalvage backup job add`.\n");
    }
    Done::ok(o)
}

fn schedule_cmd(args: &[String]) -> Done {
    let dir = job::jobs_dir();
    let w = match words(
        args.get(1..).unwrap_or(&[]),
        &["--enable", "--alert"],
        &["--calendar"],
    ) {
        Ok(w) => w,
        Err(e) => return usage(e),
    };
    let name = w.pos.first().cloned();
    let need = |cmd: &str| usage(format!("backup schedule {cmd} NAME"));
    match args.first().map(String::as_str) {
        Some("install") => {
            let Some(name) = name else {
                return need("install");
            };
            let mut j = match Job::load(&dir, &name) {
                Ok(j) => j,
                Err(e) => return fail(e),
            };
            if let Some(c) = w.one("--calendar") {
                j.schedule = Some(c);
                if let Err(e) = j.save(&dir, true) {
                    return fail(e);
                }
            }
            let exe = std::env::current_exe()
                .and_then(std::fs::canonicalize)
                .unwrap_or_else(|_| PathBuf::from("drivesalvage"));
            match job::install(&j, &exe, w.has("--enable")) {
                Ok(p) => {
                    let st = job::schedule_state(&name);
                    if w.json {
                        return Done::ok(envelope(
                            "schedule install",
                            json!({"timer": p, "state": st}),
                        ));
                    }
                    Done::ok(format!(
                        "Installed {} ({}), {}.",
                        p.display(),
                        j.schedule.as_deref().unwrap_or("daily"),
                        if st.on() {
                            "switched on".to_owned()
                        } else {
                            format!("off until: drivesalvage backup schedule enable {name}")
                        }
                    ))
                }
                Err(e) => fail(e),
            }
        }
        Some(v @ ("enable" | "disable")) => {
            let Some(name) = name else { return need(v) };
            match job::set_enabled(&name, v == "enable") {
                Ok(()) => Done::ok(format!("Schedule of job '{name}' {v}d")),
                Err(e) => fail(e),
            }
        }
        Some("remove") => {
            let Some(name) = name else {
                return need("remove");
            };
            match job::uninstall(&name) {
                Ok(true) => Done::ok(format!("Removed the schedule of job '{name}'")),
                Ok(false) => Done::ok(format!("Job '{name}' had no schedule")),
                Err(e) => fail(e),
            }
        }
        Some("list") => {
            let rows: Vec<Value> = job::list(&dir)
                .into_iter()
                .map(|j| json!({"job": j.name, "calendar": j.schedule, "state": job::schedule_state(&j.name)}))
                .collect();
            if w.json {
                return Done::ok(envelope("schedule list", json!({"schedules": rows})));
            }
            let mut o = String::new();
            for r in &rows {
                let st = &r["state"];
                let next = st["next_run"]
                    .as_i64()
                    .map(|s| drivesalvage_fbackup::format::local_time(s * 1_000_000_000))
                    .unwrap_or_else(|| "-".into());
                let _ = writeln!(
                    o,
                    "{:<16} {:<22} {:<10} next {}",
                    r["job"].as_str().unwrap_or(""),
                    r["calendar"].as_str().unwrap_or("daily"),
                    if st["installed"] == true {
                        st["enabled"].as_str().unwrap_or("")
                    } else {
                        "not installed"
                    },
                    next
                );
            }
            Done::ok(o)
        }
        Some("check") => {
            let sent = job::check_missed(
                &dir,
                drivesalvage_fbackup::format::now_ns(),
                w.has("--alert"),
            );
            let now = drivesalvage_fbackup::format::now_ns();
            let missed: Vec<String> = job::list(&dir)
                .into_iter()
                .filter(|j| {
                    job::health(
                        j,
                        &job::load_status(&dir, &j.name),
                        &job::schedule_state(&j.name),
                        now,
                    )
                    .state
                        == "missed"
                })
                .map(|j| j.name)
                .collect();
            let code = u8::from(!missed.is_empty());
            let out = if w.json {
                envelope("schedule check", json!({"missed": missed, "alerts": sent}))
            } else if missed.is_empty() {
                "No scheduled backup is overdue".into()
            } else {
                format!("Overdue: {}", missed.join(", "))
            };
            Done {
                out,
                err: String::new(),
                code,
            }
        }
        _ => usage("backup schedule install|enable|disable|remove|list|check"),
    }
}

#[cfg(test)]
mod tests;
