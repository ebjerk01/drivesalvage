// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage archive check`: the library bit-rot check (docs/ARCHIVE.md,
//! "Checking the library").
//!
//! Provenance: original code over `drivesalvage_archive::check` and the
//! `drivesalvage-notify` alerts.

use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use drivesalvage_archive::check::{self, Hooks, Options, Repair, Report};
use drivesalvage_archive::export::human;
use drivesalvage_archive::Library;
use serde_json::json;

use crate::args::ProgressMode;
use crate::{to_json, Done, TOOL, VERSION};

pub const HELP: &str = "\
drivesalvage archive check: look for bit rot in a disc library

    drivesalvage archive check LIB [--disc ID]... [--older-than DAYS] [--sample N]
                               [--images-only | --files-only]
                               [--repair [--in-place] [--force]]
                               [--create-ecc [--redundancy low|normal|high|N%]]
                               [--restart] [--no-record] [--alert]
                               [--progress text|jsonl|none] [--json]

Re-reads every archived image and extracted file and compares it with the
SHA-256 recorded when the disc was archived. Reports files that changed,
went missing or cannot be read. Nothing is changed unless you ask for a
repair or for ECC data.

    --disc ID           only this disc (repeatable; a unique prefix is enough)
    --older-than DAYS   only discs not checked in the last DAYS days
    --sample N          at most N discs, those checked longest ago first
    --images-only, --files-only
    --repair            a damaged image with error-correction data (IMAGE.ecc or
                        an augmented image) is repaired into a new file next to
                        it (NAME.repaired.EXT); --force replaces such a copy;
                        --in-place --force repairs the image itself
    --create-ecc        make ECC data (IMAGE.ecc) for images without it, after
                        their hash checked out; --redundancy as in `ecc create`
    --restart           forget an unfinished check instead of going on with it
    --no-record         do not write each disc's archive-check.json
    --alert             send a disc-attention alert for each disc with problems
                        (see `drivesalvage alert`)

Ctrl-C stops after the current file; the next run goes on from there. Each
disc's last check is kept in its folder (archive-check.json). Exit code: 0 when
everything matched, 1 when something changed, is missing or unreadable, or the
check was stopped.";

/// Parsed `archive check` arguments.
#[derive(Debug, Clone)]
pub struct CheckArgs {
    pub lib: PathBuf,
    pub opts: Options,
    pub alert: bool,
    pub progress: ProgressMode,
    pub json: bool,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

/// Parses the words after `archive check`. `Ok(None)`: help.
pub fn parse(args: &[String]) -> Result<Option<CheckArgs>, String> {
    let mut lib = None;
    let mut o = Options::default();
    let (mut repair, mut in_place, mut force) = (false, false, false);
    let (mut create, mut redundancy) = (false, None::<String>);
    let (mut alert, mut json) = (false, false);
    let mut progress = ProgressMode::Text;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |f: &str| it.next().cloned().ok_or(format!("{f} needs a value"));
        match a.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => json = true,
            "--disc" => o.discs.push(val("--disc")?),
            "--older-than" => {
                let v = val("--older-than")?;
                o.older_than_days = Some(
                    v.parse()
                        .map_err(|_| format!("--older-than: '{v}' is not a number of days"))?,
                );
            }
            "--sample" => {
                let v = val("--sample")?;
                let n: usize = v
                    .parse()
                    .map_err(|_| format!("--sample: '{v}' is not a number"))?;
                if n == 0 {
                    return Err("--sample: at least 1".into());
                }
                o.sample = Some(n);
            }
            "--images-only" => o.no_files = true,
            "--files-only" => o.no_images = true,
            "--repair" => repair = true,
            "--in-place" => in_place = true,
            "--force" => force = true,
            "--create-ecc" => create = true,
            "--redundancy" => redundancy = Some(val("--redundancy")?),
            "--restart" => o.restart = true,
            "--no-record" => o.no_record = true,
            "--alert" => alert = true,
            "--progress" => {
                progress = match val("--progress")?.as_str() {
                    "text" => ProgressMode::Text,
                    "jsonl" => ProgressMode::Jsonl,
                    "none" => ProgressMode::None,
                    v => return Err(format!("--progress: '{v}' (text, jsonl or none)")),
                }
            }
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            s if lib.is_none() => lib = Some(PathBuf::from(s)),
            s => return Err(format!("unexpected '{s}'")),
        }
    }
    if o.no_files && o.no_images {
        return Err("--images-only and --files-only exclude each other".into());
    }
    if in_place && !repair {
        return Err("--in-place goes with --repair".into());
    }
    if in_place && !force {
        return Err(
            "--repair --in-place changes the archived image: add --force if you mean it \
                    (without --in-place a repaired copy is written next to it)"
                .into(),
        );
    }
    o.repair = match (repair, in_place) {
        (false, _) => Repair::No,
        (true, false) => Repair::Copy { force },
        (true, true) => Repair::InPlace,
    };
    if redundancy.is_some() && !create {
        return Err("--redundancy goes with --create-ecc".into());
    }
    if create {
        o.create_ecc = Some(drivesalvage_ecc::parse_redundancy(
            redundancy.as_deref().unwrap_or("normal"),
        )?);
    }
    let lib = lib.ok_or("archive check needs the library folder")?;
    Ok(Some(CheckArgs {
        lib,
        opts: o,
        alert,
        progress,
        json,
    }))
}

/// From the command line: Ctrl-C stops after the current file.
pub fn run(args: &[String]) -> Done {
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let cancel = || stop.load(std::sync::atomic::Ordering::Relaxed);
    let jsonl = matches!(parse(args), Ok(Some(ref a)) if a.progress == ProgressMode::Jsonl);
    if jsonl {
        run_with(args, &cancel, &mut std::io::stdout())
    } else {
        run_with(args, &cancel, &mut std::io::stderr())
    }
}

/// In process: `stop` ends the check after the current file (it goes on
/// from there next time); `live` receives progress.
pub fn run_with(args: &[String], stop: &(dyn Fn() -> bool + Sync), live: &mut dyn Write) -> Done {
    match parse(args) {
        Ok(None) => Done::ok(HELP.into()),
        Ok(Some(a)) => execute(&a, stop, live),
        Err(e) => usage(e),
    }
}

/// Runs a parsed check.
pub fn execute(a: &CheckArgs, stop: &(dyn Fn() -> bool + Sync), live: &mut dyn Write) -> Done {
    let lib = match Library::open(&a.lib, false) {
        Ok(l) => l,
        Err(e) => return Done::fail(e),
    };
    let mut last = Instant::now() - std::time::Duration::from_secs(10);
    let mut last_disc = 0;
    let mode = a.progress;
    let mut progress = |p: &check::Progress| match mode {
        ProgressMode::Jsonl => {
            let _ = writeln!(live, "{}", json!({"type": "progress", "progress": p}));
        }
        ProgressMode::Text if p.disc != last_disc || last.elapsed().as_secs() >= 1 => {
            last = Instant::now();
            last_disc = p.disc;
            let _ = writeln!(
                live,
                "check: disc {}/{} {}: {} of {}",
                p.disc,
                p.discs,
                p.id,
                human(p.done),
                human(p.total)
            );
        }
        _ => {}
    };
    let r = match check::run(
        &lib,
        &a.opts,
        &mut Hooks {
            stop,
            progress: &mut progress,
        },
    ) {
        Ok(r) => r,
        Err(e) => return Done::fail(e),
    };
    let sent = if a.alert {
        send_alerts(&a.lib, &r)
    } else {
        Vec::new()
    };
    let code = u8::from(!r.ok() || r.cancelled);
    let out = if a.json {
        to_json(&json!({
            "tool": TOOL,
            "version": VERSION,
            "command": "archive check",
            "library": a.lib,
            "result": r,
            "alerts": sent,
        }))
    } else {
        let mut s = human_report(&r);
        for o in &sent {
            let _ = writeln!(
                s,
                "alert {}: {}",
                o.sink.name(),
                if o.ok { "sent" } else { o.detail.as_str() }
            );
        }
        s
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

/// One disc-attention alert per disc with problems.
fn send_alerts(lib: &Path, r: &Report) -> Vec<drivesalvage_notify::Outcome> {
    let dir = drivesalvage_notify::config::dir();
    let mut out = Vec::new();
    for d in r.discs.iter().filter(|d| !d.ok()) {
        let n = d.findings.len();
        let mut msg = format!(
            "{n} archived file{} of this disc changed, went missing or cannot be read. \
             Read the disc again if you still have it.",
            if n == 1 { "" } else { "s" }
        );
        if let Some(e) = &d.ecc {
            if e.repairable_blocks > 0 && e.repairable_blocks == e.damaged_blocks {
                msg.push_str(" Its image can be repaired from its error-correction data (archive check --repair).");
            }
        }
        let a = drivesalvage_notify::Alert::new(
            drivesalvage_notify::Event::DiscAttention,
            format!("Library check: {} needs attention", d.name),
            msg,
        )
        .disc(d.id.clone())
        .library(lib.display().to_string());
        out.extend(drivesalvage_notify::send(&dir, &a));
    }
    out
}

/// The report in plain words.
pub fn human_report(r: &Report) -> String {
    let mut s = String::new();
    let state = if r.cancelled {
        "Stopped; run the check again to go on"
    } else if r.ok() {
        "Everything matches"
    } else {
        "PROBLEMS FOUND"
    };
    let _ = writeln!(
        s,
        "{state}: {} of {} disc(s) checked{}, {} files, {}",
        r.discs_checked,
        r.discs_chosen,
        if r.resumed { " (continued)" } else { "" },
        r.files,
        human(r.bytes)
    );
    if r.discs_skipped > 0 {
        let _ = writeln!(s, "{} disc(s) left for another time", r.discs_skipped);
    }
    if !r.ok() {
        let _ = writeln!(
            s,
            "{} changed, {} missing, {} unreadable",
            r.changed, r.missing, r.unreadable
        );
    }
    for d in &r.discs {
        let _ = writeln!(s, "\n{} ({}) in {}", d.name, d.id, d.folder);
        for f in d.findings.iter().take(50) {
            let _ = writeln!(
                s,
                "  {:<10} {} {}{}",
                f.problem.name(),
                f.what,
                f.disc_path.as_deref().unwrap_or(&f.path),
                f.error
                    .as_deref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            );
        }
        if d.findings.len() > 50 {
            let _ = writeln!(s, "  ... and {} more (see --json)", d.findings.len() - 50);
        }
        if let Some(e) = &d.ecc {
            if e.created {
                let _ = writeln!(s, "  ECC data created: {}", e.source);
            }
            if let Some(st) = &e.status {
                let _ = writeln!(
                    s,
                    "  ECC ({}): {st}, {} of {} damaged blocks repairable",
                    e.source, e.repairable_blocks, e.damaged_blocks
                );
            }
            if let Some(p) = &e.repaired {
                let _ = writeln!(
                    s,
                    "  repaired image: {p}{}",
                    match e.repaired_matches {
                        Some(true) => " (matches the archived SHA-256)",
                        Some(false) => " (does NOT match the archived SHA-256)",
                        None => "",
                    }
                );
            }
            if let Some(err) = &e.error {
                let _ = writeln!(s, "  {err}");
            }
        }
    }
    if !r.repairable.is_empty()
        && r.discs
            .iter()
            .all(|d| d.ecc.as_ref().is_none_or(|e| e.repaired.is_none()))
    {
        let _ = writeln!(
            s,
            "\n{} image(s) can be repaired: run again with --repair",
            r.repairable.len()
        );
    }
    if r.ecc_created > 0 {
        let _ = writeln!(s, "ECC data created for {} image(s)", r.ecc_created);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(a: &[&str]) -> Vec<String> {
        a.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_rules() {
        let a = parse(&s(&[
            "L",
            "--older-than",
            "30",
            "--sample",
            "5",
            "--repair",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(a.opts.older_than_days, Some(30));
        assert_eq!(a.opts.sample, Some(5));
        assert_eq!(a.opts.repair, Repair::Copy { force: false });
        assert!(parse(&s(&["L", "--repair", "--in-place"])).is_err());
        let a = parse(&s(&["L", "--repair", "--in-place", "--force"]))
            .unwrap()
            .unwrap();
        assert_eq!(a.opts.repair, Repair::InPlace);
        assert!(parse(&s(&["L", "--images-only", "--files-only"])).is_err());
        assert!(parse(&s(&["L", "--redundancy", "high"])).is_err());
        let a = parse(&s(&["L", "--create-ecc", "--redundancy", "high"]))
            .unwrap()
            .unwrap();
        assert!(a.opts.create_ecc.is_some());
        assert!(parse(&s(&[])).is_err());
        assert!(parse(&s(&["L", "--sample", "0"])).is_err());
        assert!(parse(&s(&["--help"])).unwrap().is_none());
        let d = run_with(&s(&["/no/such/library"]), &|| false, &mut Vec::new());
        assert_eq!(d.code, 1);
        assert!(d.err.contains("not a disc library"));
    }
}
