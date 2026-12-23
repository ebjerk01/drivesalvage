// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage archive`: archive a box of discs into a library with a
//! searchable catalogue (docs/ARCHIVE.md).
//!
//! `run` and `retry` drive the batch engine ([`engine`]); the other commands
//! read or maintain the catalogue (`drivesalvage-archive`). Every command has
//! human output and `--json`; `run`/`retry` also `--progress jsonl`.
//!
//! Provenance: original code over this crate's backup commands and the
//! `drivesalvage-archive` library.

pub mod alerts;
pub mod engine;
pub mod protect;
pub mod runner;
#[cfg(test)]
pub(crate) mod tests;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

use drivesalvage_archive::batch;
use drivesalvage_archive::catalogue::{self, Catalogue};
use drivesalvage_archive::export::{self, human};
use drivesalvage_archive::model::{DiscRecord, Kind};
use drivesalvage_archive::preset::{self, Preset};
use drivesalvage_archive::{search, Library};

use crate::args::ProgressMode;
use crate::{to_json, Done, TOOL, VERSION};

pub use engine::{
    BatchControl, BatchEvent, BatchHooks, Drive, Hooks, OnDuplicate, ProtectionPolicy, RunArgs,
    Summary,
};
pub use runner::{run_batch, run_drives, DriveMaker};

/// `drivesalvage archive --help`.
pub const HELP: &str = "\
drivesalvage archive: archive a box of discs into a searchable library

    drivesalvage archive run --drive DEV [--drive DEV2 ...] --library LIB [OPTIONS]
    drivesalvage archive run --drives all [--drive-vendor V] --library LIB [OPTIONS]
    drivesalvage archive retry --drive DEV --library LIB [--disc ID] [OPTIONS]
    drivesalvage archive list LIB [--retry] [--json]
    drivesalvage archive show LIB ID [--json]
    drivesalvage archive search LIB WORDS... [--type photo|video|audio|document|other] [--json]
    drivesalvage archive duplicates LIB [--json]
    drivesalvage archive rebuild LIB [--rehash] [--json]
    drivesalvage archive export LIB --html DIR | --csv FILE [--force] [--json]
    drivesalvage archive note LIB ID [TEXT] [--title TITLE] [--clear] [--json]
    drivesalvage archive batches LIB [--json]
    drivesalvage archive batch show LIB ID [--json]
    drivesalvage archive preset list LIB [--json]
    drivesalvage archive preset show LIB NAME [--json]
    drivesalvage archive preset save LIB NAME [RUN OPTIONS] [--description TEXT] [--force]
    drivesalvage archive preset delete LIB NAME [--json]

run: insert discs one after the other. Each disc is identified, checked
against the library, checked for copy protection, backed up (fast first
pass, then retries of the bad areas), its files extracted and verified,
catalogued, and ejected; then the next disc is awaited. Several drives work
at once (--drive repeated, or --drives all), each on its own discs, into one
library; the same disc in two drives is read once. A disc that is still
damaged when its time budget runs out goes on the \"needs another pass\"
list instead of holding up the queue; `retry` reads those again (in any
drive) and only accepts them. Ctrl-C stops between steps; a disc stopped
mid-read keeps its project and resumes. Every run writes a batch report
into LIB/batches/ (JSON, text and HTML): `batches` lists them.

Run and retry options:
    --drive DEV           a drive (repeat for several)
    --drives all          every optical drive; --drive-vendor V keeps those
                          whose vendor is V
    --release-desktop     ask udisks and gvfs to let go of the drives first
                          (a desktop automount or audio CD view); never
                          kills programs
    --preset NAME         start from a preset of the library (options given
                          here override it)
    --name TEXT, --notes TEXT
                          the batch's name and notes (batch report)
    --passes N            read passes per disc: 1 forward + retries (default 3)
    --minutes N           time budget per disc in minutes (0.5 = 30 s), 0 for none
                          (default 20)
    --duplicates auto|skip|copy
                          a disc already in the library: auto re-reads a copy that
                          needs another pass and skips a complete one (default);
                          skip always skips; copy archives it again separately
    --protection copy|skip
                          a copy-protected disc (CSS, CPRM, AACS; found from the
                          drive's standard information): copy copies its sectors
                          as the drive returns them (default); skip refuses it.
                          drivesalvage never decrypts anything
    --no-extract          keep only the image (no files/ folder)
    --no-eject            do not open the tray after a disc
    --sound               ring the terminal bell when a disc is done or a drive
                          needs attention (text progress)
    --max-discs N         stop after N discs (all drives together)
    --max-failures N      stop a drive after N failed loads or reads in a row; it
                          needs attention, the others go on (default 3, 0: never)
    --wait SECONDS        stop when no new disc arrives for this long
    --alert               send alerts (docs/ALERTS.md): each disc archived, archived
                          with errors or failed, a protected disc refused, a drive
                          that needs attention, every drive idle, little disk space
                          left, the batch completed; the alert settings decide
                          which and where (`drivesalvage alert config`)
    --names               name audio CDs from MusicBrainz after archiving (online,
                          off by default; only the disc ID and track offsets are
                          sent). Several matching releases mark the disc \"needs a
                          name\": `audio names --library LIB --review`
    --loader SPEC         a robot loader feeds the drives (sim, program:PATH;
                          docs/LOADER.md): drive N of the batch is the robot's
                          drive N (or the drive its driver names); failed,
                          protected and damaged discs go to the reject bin
    --timeout S           SCSI command timeout (default 30)
    --progress text|jsonl|none, --json
    optical read options: --reverse-retries --fua-retries --vary-retries
        --retry-budget N --no-raw-fallback --read12 --chunk N
        --allow-drive-state --read-speed S --retry-speed S --drive-retries N
        --sweep-drive-retries N

The library LIB is a folder: one sub-folder per disc (the Disc backup
layout) plus catalogue/ (index.json, discs/ID.json, thumbs/), batches/
(one report per batch) and presets.json. `run` creates it; `rebuild`
recreates the catalogue from the disc folders.";

const READ_SWITCHES: &[&str] = &[
    "--reverse-retries",
    "--fua-retries",
    "--vary-retries",
    "--allow-drive-state",
    "--no-raw-fallback",
    "--read12",
    "--no-c2",
];
const READ_VALUES: &[&str] = &[
    "--retry-budget",
    "--read-speed",
    "--retry-speed",
    "--drive-retries",
    "--sweep-drive-retries",
    "--chunk",
    "--c2-order",
    "--c2-shift",
    "--max-samples",
];

/// A parsed `archive` command.
#[derive(Debug, Clone, PartialEq)]
pub enum ArchiveCmd {
    Run(RunArgs, Output),
    List {
        lib: PathBuf,
        retry: bool,
        json: bool,
    },
    Show {
        lib: PathBuf,
        id: String,
        json: bool,
    },
    Search {
        lib: PathBuf,
        words: Vec<String>,
        kind: Option<Kind>,
        json: bool,
    },
    Duplicates {
        lib: PathBuf,
        json: bool,
    },
    Rebuild {
        lib: PathBuf,
        rehash: bool,
        json: bool,
    },
    Export {
        lib: PathBuf,
        html: Option<PathBuf>,
        csv: Option<PathBuf>,
        force: bool,
        json: bool,
    },
    Note {
        lib: PathBuf,
        id: String,
        text: Option<String>,
        title: Option<String>,
        clear: bool,
        json: bool,
    },
    Batches {
        lib: PathBuf,
        json: bool,
    },
    BatchShow {
        lib: PathBuf,
        id: String,
        json: bool,
    },
    PresetList {
        lib: PathBuf,
        json: bool,
    },
    PresetShow {
        lib: PathBuf,
        name: String,
        json: bool,
    },
    PresetSave {
        lib: PathBuf,
        preset: Preset,
        force: bool,
        json: bool,
    },
    PresetDelete {
        lib: PathBuf,
        name: String,
        json: bool,
    },
}

/// Output settings of `run`/`retry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Output {
    pub json: bool,
    pub progress: ProgressMode,
}

fn num<T: std::str::FromStr>(flag: &str, v: &str) -> Result<T, String> {
    v.parse()
        .map_err(|_| format!("{flag}: '{v}' is not a valid number"))
}

/// Parses the words after `archive`. `None` for help. `run --preset` reads
/// the preset from the library; `--drives all` lists the system's drives.
pub fn parse(args: &[String]) -> Result<Option<ArchiveCmd>, String> {
    let Some(first) = args.first().map(String::as_str) else {
        return Ok(None);
    };
    if matches!(first, "-h" | "--help" | "help") {
        return Ok(None);
    }
    // `batch show` and `preset VERB` are two words.
    let (sub, rest): (String, &[String]) = match first {
        "batch" => {
            let r = &args[1..];
            match r.first().map(String::as_str) {
                Some("show") => ("batch".into(), &r[1..]),
                _ => ("batch".into(), r),
            }
        }
        "preset" => match args.get(1).map(String::as_str) {
            Some(v @ ("list" | "show" | "save" | "delete")) => (format!("preset {v}"), &args[2..]),
            Some("-h" | "--help") | None => return Ok(None),
            Some(o) => {
                return Err(format!(
                    "archive preset: unknown command '{o}' (expected list, show, save or delete)"
                ))
            }
        },
        _ => (first.to_owned(), &args[1..]),
    };
    let sub = sub.as_str();
    let known = [
        "run",
        "retry",
        "list",
        "show",
        "search",
        "duplicates",
        "rebuild",
        "export",
        "note",
        "batches",
        "batch",
        "preset list",
        "preset show",
        "preset save",
        "preset delete",
    ];
    if !known.contains(&sub) {
        return Err(format!("archive: unknown command '{sub}'"));
    }
    let batch = matches!(sub, "run" | "retry");
    // Settings a preset can hold: allowed for run, retry and preset save.
    let settings = batch || sub == "preset save";
    let mut pos: Vec<String> = Vec::new();
    let mut library = None;
    let mut drives: Vec<PathBuf> = Vec::new();
    let mut all_drives = false;
    let mut drive_vendor = None;
    let mut json = false;
    let mut progress = ProgressMode::Text;
    let mut ra = RunArgs::new(PathBuf::new(), PathBuf::new());
    let mut o = Preset::default();
    let mut read_opts: Vec<String> = Vec::new();
    let mut preset_name: Option<String> = None;
    let (mut retry, mut rehash, mut force, mut clear) = (false, false, false, false);
    let (mut kind, mut html, mut csv, mut title, mut disc) = (None, None, None, None, None);
    let mut description = None;
    let mut it = rest.iter();
    while let Some(w) = it.next() {
        let mut value = |flag: &str| -> Result<String, String> {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match w.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => json = true,
            "--library" => library = Some(PathBuf::from(value(w)?)),
            "--drive" if batch => drives.push(PathBuf::from(value(w)?)),
            "--drives" if batch => match value(w)?.as_str() {
                "all" => all_drives = true,
                v => {
                    return Err(format!(
                        "--drives: '{v}' (expected all; give single drives with --drive)"
                    ))
                }
            },
            "--drive-vendor" if batch => drive_vendor = Some(value(w)?),
            "--disc" if sub == "retry" => disc = Some(value(w)?),
            "--preset" if batch => preset_name = Some(value(w)?),
            "--name" if batch => ra.name = Some(value(w)?),
            "--notes" if batch => ra.notes = Some(value(w)?),
            "--description" if sub == "preset save" => description = Some(value(w)?),
            "--passes" if settings => {
                let n: u32 = num(w, &value(w)?)?;
                if !(1..=99).contains(&n) {
                    return Err("--passes must be 1 to 99".into());
                }
                o.passes = Some(n);
            }
            "--minutes" if settings => {
                let m: f64 = num(w, &value(w)?)?;
                if !(0.0..=100_000.0).contains(&m) {
                    return Err("--minutes must be 0 to 100000".into());
                }
                o.minutes = Some(m);
            }
            "--duplicates" if settings => {
                let v = value(w)?;
                OnDuplicate::parse(&v)?;
                o.duplicates = Some(v);
            }
            "--protection" if settings => {
                let v = value(w)?;
                o.protection = Some(ProtectionPolicy::parse(&v)?.name().into());
            }
            "--no-extract" if settings => o.extract = Some(false),
            "--no-eject" if settings => o.eject = Some(false),
            "--sound" if settings => o.sound = Some(true),
            "--no-sound" if settings => o.sound = Some(false),
            "--max-discs" if settings => o.max_discs = Some(num(w, &value(w)?)?),
            "--max-failures" if settings => o.max_failures = Some(num(w, &value(w)?)?),
            "--wait" if settings => o.wait_seconds = Some(num(w, &value(w)?)?),
            "--alert" if batch => ra.alerts = Some(drivesalvage_notify::config::dir()),
            "--names" if batch => ra.names = true,
            "--names-server" if batch => {
                ra.names = true;
                ra.names_server = Some(value(w)?);
            }
            "--loader" if batch => ra.loader = Some(value(w)?),
            "--timeout" if batch => ra.timeout_s = num(w, &value(w)?)?,
            "--poll-ms" if batch => ra.poll_ms = num::<u64>(w, &value(w)?)?.clamp(10, 60_000),
            "--progress" if batch => {
                progress = match value(w)?.as_str() {
                    "text" => ProgressMode::Text,
                    "jsonl" => ProgressMode::Jsonl,
                    "none" => ProgressMode::None,
                    o => return Err(format!("--progress: '{o}' (expected text, jsonl or none)")),
                }
            }
            s if settings && READ_SWITCHES.contains(&s) => read_opts.push(s.into()),
            s if settings && READ_VALUES.contains(&s) => {
                read_opts.push(s.into());
                read_opts.push(value(s)?);
            }
            "--retry" if sub == "list" => retry = true,
            "--rehash" if sub == "rebuild" => rehash = true,
            "--type" if sub == "search" => {
                let v = value(w)?;
                kind = Some(Kind::parse(&v).ok_or_else(|| {
                    format!("--type: '{v}' (expected photo, video, audio, document or other)")
                })?);
            }
            "--html" if sub == "export" => html = Some(PathBuf::from(value(w)?)),
            "--csv" if sub == "export" => csv = Some(PathBuf::from(value(w)?)),
            "--force" if sub == "export" || sub == "preset save" => force = true,
            "--title" if sub == "note" => title = Some(value(w)?),
            "--clear" if sub == "note" => clear = true,
            s if s.starts_with("--") => return Err(format!("archive {sub}: unknown option '{s}'")),
            _ => pos.push(w.clone()),
        }
    }
    if !read_opts.is_empty() {
        o.read_options = Some(read_opts);
    }
    let mut pos = pos.into_iter();
    let lib = match library {
        Some(l) => l,
        None => PathBuf::from(pos.next().ok_or("archive: give the library folder (LIB)")?),
    };
    let mut id = || {
        pos.next()
            .ok_or_else(|| format!("archive {sub}: give the disc id"))
    };
    let cmd = match sub {
        "run" | "retry" => {
            if all_drives {
                if !drives.is_empty() {
                    return Err("archive: give --drive DEV or --drives all, not both".into());
                }
                drives = all_optical_drives(drive_vendor.as_deref())?;
            } else if drive_vendor.is_some() {
                return Err("archive: --drive-vendor goes with --drives all".into());
            }
            if drives.is_empty() {
                return Err(format!(
                    "archive {sub}: --drive DEV (or --drives all) is needed"
                ));
            }
            let mut seen = std::collections::BTreeSet::new();
            for d in &drives {
                if !seen.insert(d.clone()) {
                    return Err(format!("archive {sub}: {} is given twice", d.display()));
                }
            }
            ra.drives = drives;
            ra.library = lib;
            ra.retry_only = sub == "retry";
            ra.only_disc = disc;
            if let Some(name) = &preset_name {
                let l = Library::open(&ra.library, false)
                    .map_err(|e| format!("--preset {name}: {e}"))?;
                let p = preset::get(&l, name)?;
                ra.apply_preset(&p)?;
                ra.preset = Some(p.name);
            }
            o.name = "command line".into();
            ra.apply_preset(&o).map_err(|e| {
                format!(
                    "archive {sub}: {}",
                    e.trim_start_matches("preset command line: ")
                )
            })?;
            ArchiveCmd::Run(ra, Output { json, progress })
        }
        "list" => ArchiveCmd::List { lib, retry, json },
        "show" => ArchiveCmd::Show {
            lib,
            id: id()?,
            json,
        },
        "search" => {
            let words: Vec<String> = pos.collect();
            if words.is_empty() && kind.is_none() {
                return Err("archive search: give words to search for, or --type".into());
            }
            ArchiveCmd::Search {
                lib,
                words,
                kind,
                json,
            }
        }
        "duplicates" => ArchiveCmd::Duplicates { lib, json },
        "rebuild" => ArchiveCmd::Rebuild { lib, rehash, json },
        "export" => {
            if html.is_none() == csv.is_none() {
                return Err("archive export: give one of --html DIR or --csv FILE".into());
            }
            ArchiveCmd::Export {
                lib,
                html,
                csv,
                force,
                json,
            }
        }
        "note" => {
            let id = id()?;
            let rest: Vec<String> = pos.collect();
            let text = (!rest.is_empty()).then(|| rest.join(" "));
            if text.is_none() && title.is_none() && !clear {
                return Err("archive note: give TEXT, --title or --clear".into());
            }
            ArchiveCmd::Note {
                lib,
                id,
                text,
                title,
                clear,
                json,
            }
        }
        "batches" => ArchiveCmd::Batches { lib, json },
        "batch" => ArchiveCmd::BatchShow {
            lib,
            id: pos
                .next()
                .ok_or("archive batch show: give the batch id (archive batches lists them)")?,
            json,
        },
        "preset list" => ArchiveCmd::PresetList { lib, json },
        "preset show" | "preset delete" | "preset save" => {
            let name: Vec<String> = pos.collect();
            if name.is_empty() {
                return Err(format!("archive {sub}: give the preset's name"));
            }
            let name = name.join(" ");
            preset::check_name(&name)?;
            match sub {
                "preset show" => ArchiveCmd::PresetShow { lib, name, json },
                "preset delete" => ArchiveCmd::PresetDelete { lib, name, json },
                _ => {
                    // Check the values the way a run will apply them.
                    o.name = name.clone();
                    RunArgs::new(PathBuf::from("/dev/sr0"), lib.clone()).apply_preset(&o)?;
                    o.description = description;
                    if o.is_empty() {
                        return Err("archive preset save: give the settings to save (--passes, \
                             --protection, --max-discs, ...)"
                            .into());
                    }
                    ArchiveCmd::PresetSave {
                        lib,
                        preset: o,
                        force,
                        json,
                    }
                }
            }
        }
        _ => unreachable!("checked above"),
    };
    Ok(Some(cmd))
}

/// `--drives all`.
fn all_optical_drives(vendor: Option<&str>) -> Result<Vec<PathBuf>, String> {
    #[cfg(target_os = "linux")]
    {
        let v = engine::optical_drives(vendor);
        if v.is_empty() {
            return Err(match vendor {
                Some(x) => format!("--drives all: no optical drive with vendor {x}"),
                None => "--drives all: no optical drive found".into(),
            });
        }
        Ok(v)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = vendor;
        Err("--drives all needs Linux; give each drive with --drive".into())
    }
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

#[derive(Serialize)]
struct Envelope<'a, T: Serialize> {
    tool: &'static str,
    version: &'static str,
    command: String,
    library: &'a Path,
    result: T,
}

fn envelope<T: Serialize>(command: &str, lib: &Path, result: T) -> String {
    to_json(&Envelope {
        tool: TOOL,
        version: VERSION,
        command: format!("archive {command}"),
        library: lib,
        result,
    })
}

/// `archive ...` from the command line: Ctrl-C stops a batch cleanly.
pub fn run(args: &[String]) -> Done {
    // `--release-desktop` (run, retry): ask udisks and gvfs to let go of
    // the drives first; without it, desktop use is reported as a warning.
    let (args, release) = crate::desktop::take_flag(args);
    let args = &args[..];
    if release && !matches!(args.first().map(String::as_str), Some("run" | "retry")) {
        return usage("--release-desktop applies to archive run and retry");
    }
    match parse(args) {
        Ok(None) => Done::ok(HELP.into()),
        #[cfg(target_os = "linux")]
        Ok(Some(ArchiveCmd::Run(a, o))) => {
            crate::desktop::check_devices(&a.drives, release);
            use drivesalvage_transport::linux::{catch_sigint, sigint_received};
            if let Err(e) = catch_sigint() {
                return Done::fail(format!("cannot install the Ctrl-C handler: {e}"));
            }
            run_cli(&a, o, &sigint_received, &mut |a, h| runner::run_linux(a, h))
        }
        Ok(Some(c)) => execute(&c),
        Err(e) => usage(e),
    }
}

/// The JSON line of an event for `--progress jsonl`: the event with the
/// drive's path (`null` for the batch's own lines).
pub fn event_line(a: &RunArgs, drive: Option<usize>, e: &BatchEvent) -> Value {
    let mut v = e.to_json();
    v["drive"] = json!(drive.and_then(|i| a.drives.get(i)));
    v
}

/// Runs a batch (`body`) with the command line's output: progress on stderr
/// (text) or stdout (jsonl), the summary at the end.
pub fn run_cli(
    a: &RunArgs,
    o: Output,
    stop: &dyn Fn() -> bool,
    body: &mut dyn FnMut(&RunArgs, &mut BatchHooks) -> Result<Summary, String>,
) -> Done {
    let multi = a.drives.len() > 1;
    let mut text = crate::optical::stderr_events();
    let name = |i: Option<usize>| -> String {
        match i.and_then(|i| a.drives.get(i)) {
            Some(p) if multi => format!(
                "{}: ",
                p.file_name()
                    .map_or(p.to_string_lossy(), |n| n.to_string_lossy())
            ),
            _ => String::new(),
        }
    };
    let mut on_event = |d: Option<usize>, e: BatchEvent| match o.progress {
        ProgressMode::Jsonl => println!("{}", event_line(a, d, &e)),
        ProgressMode::None => {}
        ProgressMode::Text => {
            let bell =
                a.sound && matches!(e, BatchEvent::Done { .. } | BatchEvent::Attention { .. });
            match e {
                // Read progress of several drives would interleave; only
                // their milestones are shown then.
                BatchEvent::Read { event, .. } if !multi => text(event),
                BatchEvent::Read { .. } => {}
                e => {
                    if let Some(t) = e.text() {
                        eprintln!("{}{t}", name(d));
                    }
                }
            }
            if bell {
                eprint!("\x07");
            }
        }
    };
    let mut log = |f: &Path, ev: &str, d: Value| engine::folder_log(f, ev, d);
    let mut hooks = BatchHooks::new(stop, &mut on_event, &mut log);
    let command = if a.retry_only { "retry" } else { "run" };
    match body(a, &mut hooks) {
        Ok(s) => {
            let out = if o.progress == ProgressMode::Jsonl {
                let mut v = serde_json::to_value(&s).unwrap_or_default();
                v["type"] = "result".into();
                v["drive"] = Value::Null;
                v.to_string()
            } else if o.json {
                envelope(command, &a.library, &s)
            } else {
                render_summary(&s)
            };
            let attention = s.drives.iter().any(|d| d.attention.is_some());
            Done {
                out,
                err: String::new(),
                code: if s.failed.is_empty() && !attention {
                    0
                } else {
                    1
                },
            }
        }
        Err(e) => Done::fail(e),
    }
}

fn render_summary(s: &Summary) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "Library: {}", s.library.display());
    let _ = writeln!(
        o,
        "Archived {} disc(s), skipped {}, refused {}, failed {} ({}).",
        s.archived.len(),
        s.skipped.len(),
        s.refused.len(),
        s.failed.len(),
        s.ended
    );
    for d in &s.archived {
        let _ = writeln!(
            o,
            "  {}  {:<28} {}: {}",
            d.id,
            d.label,
            d.state.describe(),
            d.verdict
        );
    }
    for d in &s.skipped {
        let _ = writeln!(o, "  skipped {}: {}", d.label, d.reason);
    }
    for d in &s.refused {
        let _ = writeln!(o, "  refused {}: {}", d.label, d.reason);
    }
    for d in &s.failed {
        let _ = writeln!(o, "  FAILED {}: {}", d.label, d.reason);
    }
    for d in s.drives.iter().filter(|d| d.attention.is_some()) {
        let _ = writeln!(
            o,
            "  DRIVE {} NEEDS ATTENTION: {}",
            d.path,
            d.attention.as_deref().unwrap_or("")
        );
    }
    if !s.needs_another_pass.is_empty() {
        let _ = writeln!(
            o,
            "Needs another pass ({}): {}. Run `drivesalvage archive retry` with these discs, \
             in another drive if you have one.",
            s.needs_another_pass.len(),
            s.needs_another_pass.join(", ")
        );
    }
    let _ = writeln!(
        o,
        "Batch {}: report {}",
        s.batch,
        s.report.with_extension("html").display()
    );
    o
}

/// Runs a catalogue command (everything but `run`/`retry`).
pub fn execute(c: &ArchiveCmd) -> Done {
    match exec(c) {
        Ok(d) => d,
        Err(e) => Done::fail(e),
    }
}

fn row(e: &drivesalvage_archive::Entry) -> String {
    format!(
        "{:<14} {:<12} {:<4} {:>6} files {:>9}  {}",
        e.record.id,
        e.record.state.name(),
        e.record.medium.to_uppercase(),
        e.file_count,
        human(e.total_bytes),
        e.name()
    )
}

fn exec(c: &ArchiveCmd) -> Result<Done, String> {
    let no = || false;
    match c {
        ArchiveCmd::Run(..) => Err("archive run: use the command line or api::archive".into()),
        ArchiveCmd::List { lib, retry, json } => {
            let l = Library::open(lib, false)?;
            let cat = Catalogue::load(&l)?;
            let entries: Vec<_> = cat
                .entries
                .iter()
                .filter(|e| !retry || e.record.state.needs_pass())
                .collect();
            if *json {
                let rows: Vec<_> = entries
                    .iter()
                    .map(|e| drivesalvage_archive::IndexRow::from(*e))
                    .collect();
                return Ok(Done::ok(envelope("list", lib, rows)));
            }
            let mut o = String::new();
            for e in &entries {
                let _ = writeln!(o, "{}", row(e));
            }
            let _ = write!(
                o,
                "{} disc(s), {} on the \"needs another pass\" list",
                entries.len(),
                cat.retry_list().len()
            );
            Ok(Done::ok(o))
        }
        ArchiveCmd::Show { lib, id, json } => {
            let l = Library::open(lib, false)?;
            let cat = Catalogue::load(&l)?;
            let e = cat
                .get(id)
                .ok_or_else(|| format!("no disc {id} in the catalogue"))?;
            if *json {
                return Ok(Done::ok(envelope("show", lib, e)));
            }
            let r = &e.record;
            let mut o = String::new();
            let mut line = |k: &str, v: &str| {
                if !v.is_empty() {
                    let _ = writeln!(o, "{k:<16}{v}");
                }
            };
            line("Disc", &r.id);
            line("Name", e.name());
            line("Volume label", &r.label);
            line(
                "Medium",
                &format!(
                    "{} ({}), {} sectors, {}",
                    r.profile.clone().unwrap_or_else(|| r.medium.to_uppercase()),
                    r.content,
                    r.sectors,
                    human(r.size_bytes)
                ),
            );
            if let Some(v) = &r.volume {
                line("Volume created", v.created.as_deref().unwrap_or(""));
                line("Application", &v.application);
            }
            line("State", r.state.describe());
            line("Result", &r.verdict);
            line("Archived", &r.archived);
            line("Last read", &r.updated);
            line(
                "Read runs",
                &format!("{} ({:.0} s reading)", r.runs, r.read_seconds),
            );
            line("Drives", &r.drives.join("; "));
            line("Folder", &l.root().join(&e.folder).to_string_lossy());
            line("Image", r.image.as_deref().unwrap_or(""));
            line("Image SHA-256", r.image_sha256.as_deref().unwrap_or(""));
            line("Copy of", r.copy_of.as_deref().unwrap_or(""));
            if let Some(p) = &r.protection {
                line("Protection", &format!("{} ({})", p.line(), p.how));
            }
            line("Notes", r.notes.as_deref().unwrap_or(""));
            line(
                "Files",
                &format!("{} ({})", e.file_count, human(e.total_bytes)),
            );
            for f in &e.files {
                let _ = writeln!(
                    o,
                    "  {:<8} {:>9}  {}  {}",
                    f.status,
                    human(f.size),
                    f.mtime
                        .as_deref()
                        .and_then(|m| m.get(..10))
                        .unwrap_or("          "),
                    f.path
                );
            }
            for t in &e.audio_tracks {
                let s = t.sectors / 75;
                let _ = writeln!(o, "  track {:02}  {}:{:02}", t.number, s / 60, s % 60);
            }
            Ok(Done::ok(o.trim_end().to_owned()))
        }
        ArchiveCmd::Search {
            lib,
            words,
            kind,
            json,
        } => {
            let l = Library::open(lib, false)?;
            let cat = Catalogue::load(&l)?;
            let hits = search::search(&cat.entries, words, *kind);
            if *json {
                return Ok(Done::ok(envelope("search", lib, &hits)));
            }
            let mut o = String::new();
            for h in &hits {
                let _ = writeln!(
                    o,
                    "{}  {}  ({} matching file{}){}",
                    h.id,
                    h.name,
                    h.files.len(),
                    if h.files.len() == 1 { "" } else { "s" },
                    if h.whole_disc { " [disc matches]" } else { "" }
                );
                for f in h.files.iter().take(20) {
                    let _ = writeln!(
                        o,
                        "    {}  {}",
                        f.mtime
                            .as_deref()
                            .and_then(|m| m.get(..10))
                            .unwrap_or("          "),
                        f.path
                    );
                }
                if h.files.len() > 20 {
                    let _ = writeln!(
                        o,
                        "    ... and {} more (--json lists all)",
                        h.files.len() - 20
                    );
                }
            }
            let _ = write!(o, "{} disc(s) match", hits.len());
            Ok(Done::ok(o))
        }
        ArchiveCmd::Duplicates { lib, json } => {
            let l = Library::open(lib, false)?;
            let cat = Catalogue::load(&l)?;
            let d = search::duplicates(&cat.entries);
            if *json {
                return Ok(Done::ok(envelope("duplicates", lib, &d)));
            }
            let mut o = String::new();
            for g in &d.discs {
                let _ = writeln!(
                    o,
                    "Same disc archived {} times: {} ({})",
                    g.discs.len(),
                    g.name,
                    g.discs.join(", ")
                );
            }
            for g in d.files.iter().take(100) {
                let _ = writeln!(
                    o,
                    "{} in {} places ({} each):",
                    &g.sha256[..12],
                    g.places.len(),
                    human(g.size)
                );
                for p in &g.places {
                    let _ = writeln!(o, "    {}  {}  {}", p.disc, p.disc_name, p.path);
                }
            }
            let _ = write!(
                o,
                "{} file contents on several discs, {} stored more than once",
                d.files.len(),
                human(d.redundant_bytes)
            );
            Ok(Done::ok(o))
        }
        ArchiveCmd::Rebuild { lib, rehash, json } => {
            let l = Library::open(lib, false)?;
            let _lock = l.lock("archive rebuild")?;
            let r = catalogue::rebuild(&l, *rehash, &no)?;
            if *json {
                return Ok(Done::ok(envelope("rebuild", lib, &r)));
            }
            let mut o = format!(
                "Rebuilt the catalogue: {} disc(s), {} files",
                r.discs, r.files
            );
            if !r.removed_entries.is_empty() {
                let _ = write!(
                    o,
                    "; removed {} entr{} whose folder is gone ({})",
                    r.removed_entries.len(),
                    if r.removed_entries.len() == 1 {
                        "y"
                    } else {
                        "ies"
                    },
                    r.removed_entries.join(", ")
                );
            }
            Ok(Done::ok(o))
        }
        ArchiveCmd::Export {
            lib,
            html,
            csv,
            force,
            json,
        } => {
            let l = Library::open(lib, false)?;
            let cat = Catalogue::load(&l)?;
            let (what, path) = if let Some(dir) = html {
                export::html(&l, &cat.entries, dir, *force)?;
                ("html", dir.join("index.html"))
            } else if let Some(file) = csv {
                if file.exists() && !force {
                    return Err(format!(
                        "{} exists; pass --force to replace it",
                        file.display()
                    ));
                }
                drivesalvage_archive::fsutil::write_atomic(
                    file,
                    export::csv(&cat.entries).as_bytes(),
                )?;
                ("csv", file.clone())
            } else {
                return Err("nothing to export".into());
            };
            if *json {
                return Ok(Done::ok(envelope(
                    "export",
                    lib,
                    json!({"format":what,"path":path,"discs":cat.entries.len()}),
                )));
            }
            Ok(Done::ok(format!(
                "Wrote {} ({} disc(s))",
                path.display(),
                cat.entries.len()
            )))
        }
        ArchiveCmd::Note {
            lib,
            id,
            text,
            title,
            clear,
            json,
        } => {
            let l = Library::open(lib, false)?;
            let _lock = l.lock("archive note")?;
            let (folder, mut r): (PathBuf, DiscRecord) = l.find(id)?;
            if *clear {
                r.notes = None;
            }
            if let Some(t) = text {
                r.notes = Some(match r.notes.take() {
                    Some(old) if !old.is_empty() => format!("{old}\n{t}"),
                    _ => t.clone(),
                });
            }
            if let Some(t) = title {
                r.title = (!t.trim().is_empty()).then(|| t.trim().to_owned());
            }
            l.save_record(&folder, &r)?;
            let e = catalogue::update(&l, &folder, &no)?;
            if *json {
                return Ok(Done::ok(envelope(
                    "note",
                    lib,
                    json!({"id":r.id,"title":r.title,"notes":r.notes}),
                )));
            }
            Ok(Done::ok(format!(
                "Saved the notes of {} ({})",
                r.id,
                e.name()
            )))
        }
        ArchiveCmd::Batches { lib, json } => {
            let l = Library::open(lib, false)?;
            let all = batch::list(&l)?;
            if *json {
                let rows: Vec<Value> = all
                    .iter()
                    .map(|r| {
                        json!({"id":r.id,"name":r.name,"kind":r.kind,"started":r.started,
                               "ended":r.ended,"reason":r.reason,"counts":r.counts,
                               "drives":r.drives.iter().map(|d| &d.path).collect::<Vec<_>>()})
                    })
                    .collect();
                return Ok(Done::ok(envelope("batches", lib, rows)));
            }
            let mut o = String::new();
            for r in &all {
                let _ = writeln!(
                    o,
                    "{:<18} {:<5} {}  {}  {}{}",
                    r.id,
                    r.kind,
                    r.started.get(..16).unwrap_or(&r.started),
                    r.counts_line(),
                    r.reason
                        .as_deref()
                        .unwrap_or("not ended (running, or cut off)"),
                    r.name
                        .as_ref()
                        .map(|n| format!("  \"{n}\""))
                        .unwrap_or_default()
                );
            }
            let _ = write!(o, "{} batch(es)", all.len());
            Ok(Done::ok(o))
        }
        ArchiveCmd::BatchShow { lib, id, json } => {
            let l = Library::open(lib, false)?;
            let r = batch::load(&l, id)?;
            if *json {
                return Ok(Done::ok(envelope("batch show", lib, &r)));
            }
            let mut t = batch::text(&r);
            let _ = write!(
                t,
                "\nReport: {}",
                batch::dir(&l).join(format!("{}.html", r.id)).display()
            );
            Ok(Done::ok(t))
        }
        ArchiveCmd::PresetList { lib, json } => {
            let l = Library::open(lib, false)?;
            let all = preset::list(&l)?;
            if *json {
                return Ok(Done::ok(envelope("preset list", lib, &all)));
            }
            let mut o = String::new();
            for p in &all {
                let _ = writeln!(o, "{:<24} {}", p.name, preset_line(p));
            }
            let _ = write!(o, "{} preset(s)", all.len());
            Ok(Done::ok(o))
        }
        ArchiveCmd::PresetShow { lib, name, json } => {
            let l = Library::open(lib, false)?;
            let p = preset::get(&l, name)?;
            if *json {
                return Ok(Done::ok(envelope("preset show", lib, &p)));
            }
            Ok(Done::ok(format!(
                "{}{}\n{}",
                p.name,
                p.description
                    .as_ref()
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default(),
                preset_line(&p)
            )))
        }
        ArchiveCmd::PresetSave {
            lib,
            preset: p,
            force,
            json,
        } => {
            // A preset may be the first thing of a new library.
            let l = Library::open(lib, true)?;
            preset::save(&l, p, *force)?;
            if *json {
                return Ok(Done::ok(envelope("preset save", lib, p)));
            }
            Ok(Done::ok(format!(
                "Saved preset {}: {}",
                p.name,
                preset_line(p)
            )))
        }
        ArchiveCmd::PresetDelete { lib, name, json } => {
            let l = Library::open(lib, false)?;
            let p = preset::delete(&l, name)?;
            if *json {
                return Ok(Done::ok(envelope("preset delete", lib, &p)));
            }
            Ok(Done::ok(format!("Deleted preset {}", p.name)))
        }
    }
}

/// A preset's settings in one line, as command-line options.
pub fn preset_line(p: &Preset) -> String {
    let mut v: Vec<String> = Vec::new();
    if let Some(n) = p.passes {
        v.push(format!("--passes {n}"));
    }
    if let Some(m) = p.minutes {
        v.push(format!("--minutes {m}"));
    }
    if let Some(d) = &p.duplicates {
        v.push(format!("--duplicates {d}"));
    }
    if let Some(x) = &p.protection {
        v.push(format!("--protection {x}"));
    }
    if p.extract == Some(false) {
        v.push("--no-extract".into());
    }
    if p.eject == Some(false) {
        v.push("--no-eject".into());
    }
    match p.sound {
        Some(true) => v.push("--sound".into()),
        Some(false) => v.push("--no-sound".into()),
        None => {}
    }
    if let Some(n) = p.max_discs {
        v.push(format!("--max-discs {n}"));
    }
    if let Some(n) = p.max_failures {
        v.push(format!("--max-failures {n}"));
    }
    if let Some(n) = p.wait_seconds {
        v.push(format!("--wait {n}"));
    }
    if let Some(o) = &p.read_options {
        v.extend(o.iter().cloned());
    }
    if v.is_empty() {
        "(no settings)".into()
    } else {
        v.join(" ")
    }
}
