// SPDX-License-Identifier: GPL-3.0-or-later
//! `dsr init|info|import|merge|export|verify`: the native recovery project
//! (`drivesalvage-dsr`), and `optical read --project`.
//!
//! A project directory keeps every read of every drive (with C2 pointers, sense
//! data and timestamps), the drives and per-pass read settings, the TOC, the
//! resolved image with its mapfile and per-sector report, chunk checksums and a
//! case log. Format: `crates/dsr/DSR-FORMAT.md`.
//!
//! # Safety
//!
//! These commands open no device. Inputs (stores, images, mapfiles) must be
//! regular files and are opened read-only; outputs are created new and never
//! replace an existing file. `optical read --project` sends exactly the commands
//! `optical read --store` sends.
//!
//! Provenance: original code over `drivesalvage-dsr`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use drivesalvage_dsr::manifest::Manifest;
use drivesalvage_dsr::project::now;
use drivesalvage_dsr::{
    verify, CreateOptions, DriveInfo, ExportKind, ExportPaths, ImageImport, Layout, LayoutSession,
    LayoutTrack, MergeOptions, Options, Pass, PassSettings, Project,
};
use drivesalvage_transport::mmc::C2Field;
use drivesalvage_transport::Transport;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::files::{check_new_output, regular_input};
use crate::optical::drivestate::Session;
use crate::optical::{
    parse_range, DriveReport, DriveStateReport, Event, Mode, PassReport, ReadArgs, ReaderConfig,
};
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

/// A parsed `dsr` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DsrCmd {
    Init {
        dir: PathBuf,
        sector_size: u32,
        medium: String,
        lba_range: Option<Range<i64>>,
        preserve_subchannel: bool,
        preserve_timing: bool,
    },
    Info {
        dir: PathBuf,
    },
    ImportStore {
        dir: PathBuf,
        store: PathBuf,
    },
    ImportImage {
        dir: PathBuf,
        image: PathBuf,
        map: PathBuf,
        first_lba: i64,
        drive: Option<String>,
    },
    Merge {
        dir: PathBuf,
        range: Option<Range<i64>>,
        no_address_check: bool,
        agree: Option<u32>,
    },
    Export {
        dir: PathBuf,
        kind: ExportKind,
        out: PathBuf,
        map: Option<PathBuf>,
    },
    Verify {
        dir: PathBuf,
    },
}

fn parse_num<T: std::str::FromStr>(flag: &str, v: &str) -> Result<T, String> {
    v.parse()
        .map_err(|_| format!("{flag}: '{v}' is not a valid number"))
}

/// Parses the words after `dsr`; returns the command and `--json`. `Ok(None)`
/// means help.
pub fn parse(args: &[String]) -> Result<Option<(DsrCmd, bool)>, String> {
    let mut it = args.iter().map(String::as_str);
    let sub = match it.next() {
        Some(s @ ("init" | "info" | "import" | "merge" | "export" | "verify")) => s,
        Some("-h" | "--help") => return Ok(None),
        Some(s) => {
            return Err(format!(
                "dsr: unknown subcommand '{s}' (expected init, info, import, merge, export or \
                 verify)"
            ))
        }
        None => {
            return Err(
                "dsr: missing subcommand (init, info, import, merge, export, verify)".into(),
            )
        }
    };
    let cmd = format!("dsr {sub}");
    let mut pos: Vec<&str> = Vec::new();
    let mut json = false;
    let (mut sector_size, mut medium, mut lba_range) = (None, "unknown".to_string(), None);
    let (mut subch, mut timing, mut no_addr) = (false, false, false);
    let mut agree = None;
    let (mut store, mut image, mut map, mut out) = (None, None, None, None);
    let (mut first_lba, mut drive, mut range) = (0i64, None, None);
    let mut kind = ExportKind::Image;
    let mut only_positional = false;
    while let Some(w) = it.next() {
        if only_positional || !w.starts_with('-') || w == "-" {
            pos.push(w);
            continue;
        }
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v)),
            _ => (w, None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match inline {
                Some(v) => Ok(v.to_string()),
                None => it
                    .next()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{name} needs a value")),
            }
        };
        let switch = |name: &str| -> Result<bool, String> {
            match inline {
                Some(_) => Err(format!("{name} takes no value")),
                None => Ok(true),
            }
        };
        match (sub, flag) {
            (_, "--") => only_positional = true,
            (_, "-h" | "--help") => return Ok(None),
            (_, "--json") => json = switch("--json")?,
            ("init", "--sector-size") => {
                let n: u32 = parse_num("--sector-size", &value("--sector-size")?)?;
                if !(1..=65_536).contains(&n) {
                    return Err("--sector-size must be 1 to 65536".into());
                }
                sector_size = Some(n);
            }
            ("init", "--medium") => {
                medium = value("--medium")?;
                if !["cd", "dvd", "bd", "hd-dvd", "other", "unknown"].contains(&medium.as_str()) {
                    return Err(format!(
                        "unknown --medium '{medium}' (cd, dvd, bd, hd-dvd, other or unknown)"
                    ));
                }
            }
            ("init", "--lba-range") => lba_range = Some(parse_range(&value("--lba-range")?)?),
            ("init", "--preserve-subchannel") => subch = switch("--preserve-subchannel")?,
            ("init", "--preserve-timing") => timing = switch("--preserve-timing")?,
            ("import", "--store") => store = Some(PathBuf::from(value("--store")?)),
            ("import", "--image") => image = Some(PathBuf::from(value("--image")?)),
            ("import" | "export", "--map") => map = Some(PathBuf::from(value("--map")?)),
            ("import", "--first-lba") => {
                first_lba = parse_num("--first-lba", &value("--first-lba")?)?
            }
            ("import", "--drive") => drive = Some(value("--drive")?),
            ("merge", "--range") => range = Some(parse_range(&value("--range")?)?),
            ("merge", "--no-address-check") => no_addr = switch("--no-address-check")?,
            ("merge", "--agree") => agree = Some(crate::optical::parse_agree(&value("--agree")?)?),
            ("export", "-o" | "--output") => out = Some(PathBuf::from(value("-o")?)),
            ("export", "--format") => {
                kind = match value("--format")?.as_str() {
                    "image" => ExportKind::Image,
                    "user-data" | "iso" => ExportKind::UserData,
                    "cue" | "bin-cue" => ExportKind::Cue,
                    "ccd" | "clonecd" => ExportKind::Ccd,
                    o => {
                        return Err(format!(
                            "unknown --format '{o}' (image, user-data, cue or ccd)"
                        ))
                    }
                }
            }
            (_, f) => return Err(format!("{cmd}: unknown option '{f}'")),
        }
    }
    let dir = match pos.as_slice() {
        [d] => PathBuf::from(d),
        [] => return Err(format!("{cmd}: missing <DIR.dsr>")),
        _ => return Err(format!("{cmd}: only one <DIR.dsr> may be given")),
    };
    let c =
        match sub {
            "init" => DsrCmd::Init {
                dir,
                sector_size: sector_size
                    .ok_or("dsr init: missing --sector-size N (2352 raw CD, 2048 cooked)")?,
                medium,
                lba_range,
                preserve_subchannel: subch,
                preserve_timing: timing,
            },
            "info" => DsrCmd::Info { dir },
            "import" => match (store, image, map) {
                (Some(store), None, None) => DsrCmd::ImportStore { dir, store },
                (None, Some(image), Some(map)) => DsrCmd::ImportImage {
                    dir,
                    image,
                    map,
                    first_lba,
                    drive,
                },
                _ => return Err(
                    "dsr import: give --store <FILE.dsm>, or --image <IMAGE> with --map <MAPFILE>"
                        .into(),
                ),
            },
            "merge" => DsrCmd::Merge {
                dir,
                range,
                no_address_check: no_addr,
                agree,
            },
            "export" => DsrCmd::Export {
                dir,
                kind,
                out: out.ok_or("dsr export: missing -o <OUT>")?,
                map,
            },
            _ => DsrCmd::Verify { dir },
        };
    Ok(Some((c, json)))
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{}", msg.into(), crate::args::HELP),
        code: 2,
    }
}

/// `dsr ...`: parse and run.
pub fn run(args: &[String]) -> Done {
    if args.first().map(String::as_str) == Some("repair") {
        return crate::ecc::run_dsr_repair(&args[1..]);
    }
    match parse(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some((c, json))) => match execute(&c, json) {
            Ok(d) => d,
            Err(e) => Done::fail(e),
        },
        Err(e) => usage(e),
    }
}

#[derive(Serialize)]
struct Out<'a, T: Serialize> {
    tool: &'static str,
    version: &'static str,
    command: &'a str,
    project: String,
    result: T,
}

fn envelope<T: Serialize>(command: &str, dir: &Path, result: T) -> String {
    to_json(&Out {
        tool: TOOL,
        version: VERSION,
        command,
        project: dir.display().to_string(),
        result,
    })
}

fn e2s(e: drivesalvage_dsr::Error) -> String {
    e.to_string()
}

fn opened(p: &Project) -> String {
    p.notes().iter().map(|n| format!("note: {n}\n")).collect()
}

/// Runs one parsed command.
pub fn execute(c: &DsrCmd, json: bool) -> Result<Done, String> {
    match c {
        DsrCmd::Init {
            dir,
            sector_size,
            medium,
            lba_range,
            preserve_subchannel,
            preserve_timing,
        } => {
            let mut o = CreateOptions::new(medium, *sector_size);
            o.lba_range = lba_range.as_ref().map(|r| [r.start, r.end]);
            o.options = Options {
                preserve_subchannel: *preserve_subchannel,
                preserve_timing: *preserve_timing,
                extra: Map::new(),
            };
            let p = Project::create(dir, &o).map_err(e2s)?;
            let out = if json {
                envelope("dsr init", dir, p.manifest())
            } else {
                render_info(dir, p.manifest(), true)
            };
            Ok(Done::ok(out))
        }
        DsrCmd::Info { dir } => {
            let p = Project::open_read_only(dir).map_err(e2s)?;
            let current = p.resolved_is_current();
            let out = if json {
                envelope(
                    "dsr info",
                    dir,
                    json!({ "manifest": p.manifest(), "resolved_is_current": current }),
                )
            } else {
                render_info(dir, p.manifest(), current)
            };
            Ok(Done::ok(out))
        }
        DsrCmd::ImportStore { dir, store } => {
            regular_input("store", store)?;
            let mut p = Project::open(dir).map_err(e2s)?;
            let notes = opened(&p);
            let rep = p.import_store(store).map_err(e2s)?;
            let out = if json {
                envelope("dsr import", dir, &rep)
            } else {
                render_import(&rep)
            };
            Ok(Done {
                out,
                err: notes,
                code: 0,
            })
        }
        DsrCmd::ImportImage {
            dir,
            image,
            map,
            first_lba,
            drive,
        } => {
            regular_input("image", image)?;
            regular_input("mapfile", map)?;
            let mut p = Project::open(dir).map_err(e2s)?;
            let notes = opened(&p);
            let rep = p
                .import_image(
                    image,
                    map,
                    &ImageImport {
                        first_lba: *first_lba,
                        drive: drive.clone(),
                    },
                )
                .map_err(e2s)?;
            let out = if json {
                envelope("dsr import", dir, &rep)
            } else {
                render_import(&rep)
            };
            Ok(Done {
                out,
                err: notes,
                code: 0,
            })
        }
        DsrCmd::Merge {
            dir,
            range,
            no_address_check,
            agree,
        } => {
            let mut p = Project::open(dir).map_err(e2s)?;
            let notes = opened(&p);
            let m = p
                .merge(&MergeOptions {
                    range: range.clone(),
                    no_address_check: *no_address_check,
                    agree_reads: *agree,
                })
                .map_err(e2s)?;
            let out = if json {
                envelope(
                    "dsr merge",
                    dir,
                    json!({
                        "resolved": m.resolved,
                        "summary": m.summary,
                        "rescue_curve": m.rescue_curve,
                        "drives": m.drives,
                    }),
                )
            } else {
                let s = &m.summary;
                let mut o = String::new();
                line(&mut o, "Project", dir.display());
                line(
                    &mut o,
                    "Resolution",
                    format!(
                        "generation {} in {}",
                        m.resolved.generation, m.resolved.path
                    ),
                );
                line(
                    &mut o,
                    "Range",
                    format!(
                        "LBA {}..{} ({} sectors, {} bytes each, check {})",
                        m.resolved.first_lba,
                        m.resolved.end_lba,
                        s.sectors,
                        m.resolved.sector_size,
                        m.resolved.checker
                    ),
                );
                line(
                    &mut o,
                    "Recovered",
                    format!(
                        "{} (verified {}, repaired {}, searched {}, audio confirmed by \
                         agreeing reads {})",
                        s.recovered(),
                        s.verified,
                        s.repaired,
                        s.searched,
                        s.agreed
                    ),
                );
                line(
                    &mut o,
                    "Not recovered",
                    format!(
                        "{} best guess, {} no data, {} never read",
                        s.best_guess, s.no_data, s.untried
                    ),
                );
                let curve: Vec<String> = m
                    .rescue_curve
                    .iter()
                    .map(|(p, n)| format!("pass {p}: {n}"))
                    .collect();
                if !curve.is_empty() {
                    line(&mut o, "Recovered by pass", curve.join(", "));
                }
                if m.drives.len() > 1 {
                    for d in &m.drives {
                        line(
                            &mut o,
                            "Drive",
                            format!(
                                "{}: {} reads ({} failed), data in {} recovered sectors, {} \
                                 from this drive alone",
                                d.drive,
                                d.samples,
                                d.failed_samples,
                                d.contributed_sectors,
                                d.sole_sectors
                            ),
                        );
                    }
                }
                o
            };
            Ok(Done {
                out,
                err: notes,
                code: 0,
            })
        }
        DsrCmd::Export {
            dir,
            kind,
            out,
            map,
        } => {
            let p = Project::open_read_only(dir).map_err(e2s)?;
            let map = map.clone().unwrap_or_else(|| {
                let base = match kind {
                    ExportKind::Cue => out.with_extension("bin"),
                    ExportKind::Ccd => out.with_extension("img"),
                    _ => out.clone(),
                };
                let mut s = base.into_os_string();
                s.push(".map");
                PathBuf::from(s)
            });
            let mut outs = vec![("output", out.clone()), ("mapfile", map.clone())];
            if *kind == ExportKind::Cue {
                outs.push(("BIN", out.with_extension("bin")));
            }
            if *kind == ExportKind::Ccd {
                outs.push(("IMG", out.with_extension("img")));
            }
            // A new folder for the outputs is created (never anything else).
            for (what, path) in &outs {
                if let Some(parent) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                    if !parent.exists() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            format!(
                                "cannot create the folder {} for the {what}: {e} (create it, or \
                                 give -o in a folder that exists)",
                                parent.display()
                            )
                        })?;
                    }
                }
            }
            for (k, (what, path)) in outs.iter().enumerate() {
                check_new_output(what, path, &[])?;
                if outs[..k].iter().any(|(_, q)| q == path) {
                    return Err(format!("{what} {} is given twice", path.display()));
                }
            }
            let rep = p
                .export(
                    *kind,
                    &ExportPaths {
                        image: out.clone(),
                        mapfile: map,
                    },
                )
                .map_err(e2s)?;
            let text = if json {
                envelope("dsr export", dir, &rep)
            } else {
                let mut o = String::new();
                for f in &rep.outputs {
                    line(&mut o, "Wrote", f);
                }
                line(
                    &mut o,
                    "Sectors",
                    format!(
                        "{} of {} bytes from LBA {} (resolution {})",
                        rep.sectors, rep.sector_size, rep.first_lba, rep.generation
                    ),
                );
                line(&mut o, "Not recovered", rep.not_recovered);
                if rep.not_user_data > 0 {
                    line(&mut o, "Not user data", rep.not_user_data);
                }
                for d in &rep.dropped {
                    line(&mut o, "Not exported", d);
                }
                o
            };
            let err = if rep.stale {
                "warning: newer observations exist than this resolution; run dsr merge".into()
            } else {
                String::new()
            };
            Ok(Done {
                out: text,
                err,
                code: 0,
            })
        }
        DsrCmd::Verify { dir } => {
            let rep = verify(dir).map_err(e2s)?;
            let out = if json {
                envelope("dsr verify", dir, &rep)
            } else {
                let mut o = String::new();
                line(&mut o, "Project", dir.display());
                line(&mut o, "Manifest", format!("generation {}", rep.generation));
                for l in &rep.logs {
                    line(
                        &mut o,
                        "Observation log",
                        format!(
                            "{}: {} records ({} committed)",
                            l.path, l.records, l.committed_records
                        ),
                    );
                }
                line(&mut o, "Other files", rep.files_checked);
                line(&mut o, "Events", rep.events);
                for w in &rep.warnings {
                    line(&mut o, "Warning", w);
                }
                for e in &rep.errors {
                    line(&mut o, "Error", e);
                }
                line(&mut o, "Result", if rep.ok() { "OK" } else { "DAMAGED" });
                o
            };
            Ok(Done {
                out,
                err: String::new(),
                code: u8::from(!rep.ok()),
            })
        }
    }
}

fn render_import(rep: &drivesalvage_dsr::ImportReport) -> String {
    let mut o = String::new();
    line(&mut o, "Source", &rep.source);
    line(&mut o, "Records", rep.records);
    for p in &rep.passes {
        line(
            &mut o,
            &format!("Pass {}", p.pass),
            format!(
                "{} records from {} (source pass {})",
                p.records, p.drive, p.source_pass
            ),
        );
    }
    if rep.data_sectors + rep.failed_sectors + rep.untried_sectors > 0 {
        line(
            &mut o,
            "Sectors",
            format!(
                "{} data, {} failed, {} never tried",
                rep.data_sectors, rep.failed_sectors, rep.untried_sectors
            ),
        );
    }
    if rep.source_damaged_areas > 0 || rep.source_torn_tail_bytes > 0 {
        line(
            &mut o,
            "Source damage",
            format!(
                "{} damaged areas skipped, torn tail {} bytes (not imported)",
                rep.source_damaged_areas, rep.source_torn_tail_bytes
            ),
        );
    }
    if rep.stripped_extensions > 0 {
        line(
            &mut o,
            "Not kept",
            format!(
                "{} subchannel/timing extensions (the project did not opt in)",
                rep.stripped_extensions
            ),
        );
    }
    o
}

fn render_info(dir: &Path, m: &Manifest, current: bool) -> String {
    let mut o = String::new();
    line(&mut o, "Project", dir.display());
    line(
        &mut o,
        "Format",
        format!(
            "{} version {}, generation {}",
            m.format, m.format_version, m.generation
        ),
    );
    line(&mut o, "Created", &m.created);
    line(&mut o, "Updated", &m.updated);
    line(
        &mut o,
        "Medium",
        format!(
            "{}, {}-byte sectors{}",
            m.medium.kind,
            m.medium.sector_size,
            m.medium
                .lba_range
                .map(|r| format!(", LBA {}..{}", r[0], r[1]))
                .unwrap_or_default()
        ),
    );
    let opt = &m.options;
    if opt.preserve_subchannel || opt.preserve_timing {
        line(
            &mut o,
            "Preserving",
            format!(
                "{}{}",
                if opt.preserve_subchannel {
                    "subchannel "
                } else {
                    ""
                },
                if opt.preserve_timing { "timing" } else { "" }
            ),
        );
    }
    if let Some(l) = &m.layout {
        line(
            &mut o,
            "Layout",
            format!(
                "{} session(s), {} track(s), from {}",
                l.sessions.len(),
                l.tracks.len(),
                l.source
            ),
        );
    }
    for d in &m.drives {
        line(&mut o, &format!("Drive {}", d.id), &d.identity);
    }
    for p in &m.passes {
        line(
            &mut o,
            &format!("Pass {}", p.id),
            format!(
                "{}{}, {} records{}{}",
                p.kind,
                p.drive
                    .map(|d| format!(" by drive {d}"))
                    .unwrap_or_default(),
                p.samples,
                p.settings
                    .read_method
                    .as_ref()
                    .map(|m| format!(", {m}"))
                    .unwrap_or_default(),
                p.started
                    .as_ref()
                    .map(|t| format!(", {t}"))
                    .unwrap_or_default()
            ),
        );
    }
    for l in &m.observations {
        line(
            &mut o,
            "Observation log",
            format!(
                "{}: {} records, {} bytes",
                l.path, l.records, l.committed_bytes
            ),
        );
    }
    match &m.resolved {
        Some(r) => line(
            &mut o,
            "Resolved",
            format!(
                "generation {} ({}), LBA {}..{}, {} recovered of {}{}",
                r.generation,
                r.path,
                r.first_lba,
                r.end_lba,
                r.summary["recovered"],
                r.summary["sectors"],
                if current {
                    ""
                } else {
                    "; out of date, run dsr merge"
                }
            ),
        ),
        None => line(&mut o, "Resolved", "not yet (run dsr merge)"),
    }
    o
}

/// The layout (sessions and tracks) from the drive's TOC, if it read one.
fn layout_from_report(r: &DriveReport) -> Option<Layout> {
    let toc = r.toc.as_ref()?;
    let mut tracks = Vec::new();
    for (i, t) in toc.tracks.iter().enumerate() {
        let (start, end) = toc.track_range(i)?;
        let info = r.tracks.iter().find(|x| x.track == u16::from(t.number));
        let mode = if !t.control.data {
            "audio"
        } else {
            match info.map(|x| x.data_mode) {
                Some(1) => "mode1",
                Some(2) => "mode2",
                _ => "data",
            }
        };
        let session = info.map_or(1, |x| x.session.clamp(1, 99) as u8);
        tracks.push(LayoutTrack {
            number: t.number,
            session,
            mode: mode.into(),
            control: Some(t.control.raw),
            start,
            end,
            extra: Map::new(),
        });
    }
    end_sessions_at_leadout(&mut tracks, &r.raw_toc_sessions);
    let mut sessions: Vec<LayoutSession> = Vec::new();
    for t in &tracks {
        match sessions.last_mut() {
            Some(s) if s.number == t.session => s.leadout = Some(t.end),
            _ => sessions.push(LayoutSession {
                number: t.session,
                leadout: Some(t.end),
                disc_type: r
                    .raw_toc_sessions
                    .iter()
                    .find(|s| s.number == t.session)
                    .and_then(|s| s.disc_type),
                extra: Map::new(),
            }),
        }
    }
    Some(Layout {
        source: "toc".into(),
        sessions,
        tracks,
        raw: Some(json!({
            "toc": r.toc,
            "sessions": r.sessions,
            "raw_toc_sessions": r.raw_toc_sessions,
            "raw_toc": r.raw_toc,
            "tracks": r.tracks,
        })),
        extra: Map::new(),
    })
}

/// Ends the last track of each session at that session's lead-out. The
/// format 0 TOC only gives track starts, so without this a session's last
/// track would run on to the next session's first track, over the unreadable
/// lead-out, lead-in and link blocks between sessions.
fn end_sessions_at_leadout(
    tracks: &mut [LayoutTrack],
    sessions: &[drivesalvage_core::mmc::RawSession],
) {
    for s in sessions {
        let (Some(last), Some(leadout)) = (s.last_track, s.lead_out_lba) else {
            continue;
        };
        if let Some(t) = tracks.iter_mut().find(|t| t.number == last) {
            if t.start < leadout && leadout < t.end {
                t.end = leadout;
            }
        }
    }
}

fn medium_kind(r: &DriveReport) -> &'static str {
    use drivesalvage_core::mmc::MediaFamily;
    match r.summary.media {
        MediaFamily::Cd => "cd",
        MediaFamily::Dvd => "dvd",
        MediaFamily::Bd => "bd",
        MediaFamily::HdDvd => "hd-dvd",
        MediaFamily::Other => "other",
        MediaFamily::None => "unknown",
    }
}

fn settings_of(
    a: &ReadArgs,
    r: &DriveReport,
    cfg: &ReaderConfig,
    pr: &PassReport,
    ds: Option<&DriveStateReport>,
) -> PassSettings {
    let mut extra = Map::new();
    let first = pr.forward_speed.or(pr.retry_speed);
    if let Some(acc) = first.and_then(|u| u.accepted_kbps) {
        extra.insert("speed_accepted_kbps".into(), json!(acc));
    }
    if let Some(u) = pr.retry_speed {
        extra.insert("retry_speed_requested_kbps".into(), json!(u.requested_kbps));
        if let Some(acc) = u.accepted_kbps {
            extra.insert("retry_speed_accepted_kbps".into(), json!(acc));
        }
    }
    let set_count = ds.and_then(|d| d.retry_count_accepted.or(d.retry_count_requested));
    if set_count.is_some() {
        extra.insert("drive_retry_count_set".into(), json!(true));
    }
    if cfg.raw_fallback {
        extra.insert("raw_fallback".into(), json!(true));
    }
    if cfg.retry != crate::optical::RetryStrategy::default() {
        extra.insert("retry_strategy".into(), json!(cfg.retry));
    }
    PassSettings {
        read_method: Some(cfg.method()),
        mode: Some(
            match cfg.mode {
                Mode::Raw => "raw",
                Mode::Cooked => "cooked",
                Mode::OmniRaw => "omnidrive-raw",
            }
            .into(),
        ),
        // Without --allow-drive-state (or --read-speed) the drive chooses.
        speed_requested_kbps: Some(first.map_or(0, |u| u.requested_kbps)),
        c2: (cfg.mode == Mode::Raw).then(|| {
            match cfg.c2 {
                C2Field::None => "none",
                C2Field::Flags => "flags",
                C2Field::FlagsAndBlockError => "flags-and-block-error",
            }
            .into()
        }),
        c2_order: (cfg.mode == Mode::Raw).then(|| {
            match cfg.c2_order {
                drivesalvage_cdsector::BitOrder::MsbFirst => "msb",
                drivesalvage_cdsector::BitOrder::LsbFirst => "lsb",
            }
            .into()
        }),
        c2_shift: (cfg.mode == Mode::Raw).then_some(cfg.c2_shift as i64),
        drive_retry_count: set_count.map(u32::from).or_else(|| {
            r.error_recovery
                .as_ref()
                .map(|e| u32::from(e.read_retry_count))
        }),
        max_samples: cfg.max_samples,
        chunk: Some(cfg.chunk),
        reverse: Some(cfg.reverse_retries),
        range: Some([cfg.range.start, cfg.range.end]),
        timeout_s: Some(a.timeout_s),
        extra,
    }
}

/// `optical read --project DIR`: reads into the project's active observation log
/// (creating the project if needed) and records the drive, the TOC and each
/// pass with its settings and times in the manifest.
#[allow(clippy::too_many_arguments)]
pub(crate) fn optical_read_project<T: Transport + ?Sized>(
    dev: &mut T,
    a: &ReadArgs,
    dir: &Path,
    r: &DriveReport,
    mut cfg: ReaderConfig,
    warnings: &[String],
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
    session: Option<&mut Session>,
    map: &mut dyn crate::optical::MapObserver,
) -> Done {
    let ss = cfg.sector_size() as u32;
    let blocks = r.blocks().map(|b| [0, b as i64]);
    let opened = if dir.join(drivesalvage_dsr::project::MANIFEST).exists() {
        Project::open(dir)
    } else {
        let mut o = CreateOptions::new(medium_kind(r), ss);
        o.lba_range = blocks;
        Project::create(dir, &o)
    };
    let mut p = match opened {
        Ok(p) => p,
        Err(e) => return Done::fail(format!("project {}: {e}", dir.display())),
    };
    if p.sector_size() != ss as usize {
        return Done::fail(format!(
            "project {} holds {}-byte sectors; {} reads need {ss} (use another project)",
            dir.display(),
            p.sector_size(),
            cfg.method()
        ));
    }
    let notes = opened_notes(&p);
    match setup_project(dev, &mut p, r, blocks, &cfg) {
        Ok(drive) => {
            cfg.first_pass = p.next_pass_id();
            let note = format!("{} observations", p.total_records());
            let times: RefCell<BTreeMap<u32, (String, Option<String>)>> =
                RefCell::new(BTreeMap::new());
            let mut ev = |e: Event| {
                match &e {
                    Event::PassStart { pass, .. } => {
                        times.borrow_mut().insert(*pass, (now(), None));
                    }
                    Event::PassEnd(rep) => {
                        if let Some(t) = times.borrow_mut().get_mut(&rep.pass) {
                            t.1 = Some(now());
                        }
                    }
                    _ => {}
                }
                events(e);
            };
            let result = match p.log_mut() {
                Ok(store) => {
                    crate::optical::run_reader(dev, store, &cfg, stop, &mut ev, session, map)
                }
                Err(e) => Err(e.to_string()),
            };
            let report = match result {
                Ok(rep) => rep,
                // Records already written are adopted on the next open.
                Err(e) => return Done::fail(format!("{notes}{e}")),
            };
            let log = p.active_log().to_string();
            let times = times.into_inner();
            let mut errs = Vec::new();
            for pr in &report.passes {
                let (started, ended) = times
                    .get(&pr.pass)
                    .map_or((None, None), |(s, e)| (Some(s.clone()), e.clone()));
                let mut extra = Map::new();
                extra.insert(
                    "stats".into(),
                    serde_json::to_value(pr).unwrap_or(Value::Null),
                );
                if let Err(e) = p.add_pass(Pass {
                    id: pr.pass,
                    drive: Some(drive),
                    kind: "read".into(),
                    log: log.clone(),
                    started,
                    ended,
                    samples: 0,
                    settings: settings_of(a, r, &cfg, pr, report.drive_state.as_ref()),
                    source: None,
                    extra,
                }) {
                    errs.push(e.to_string());
                }
            }
            let committed = p.commit().and_then(|()| {
                if let Some(ds) = &report.drive_state {
                    p.record_event("drive-state", &serde_json::to_value(ds).unwrap_or_default())?;
                }
                // Where the drive stopped answering, for a later run to read
                // around (docs/STALLS.md).
                for s in &report.stalls {
                    p.record_event("drive-stall", &serde_json::to_value(s).unwrap_or_default())?;
                }
                p.record_event("read", &serde_json::to_value(&report).unwrap_or_default())
            });
            if let Err(e) = committed {
                errs.push(e.to_string());
            }
            let mut warnings = warnings.to_vec();
            warnings.extend(earlier_stalls(&p));
            let mut d = crate::optical::read_done(a, &report, &warnings, &note);
            if !errs.is_empty() {
                d.code = 1;
                d.err = format!("{}project: {}", d.err, errs.join("; "));
            }
            if !notes.is_empty() {
                d.err = format!("{notes}{}", d.err);
            }
            d
        }
        Err(e) => Done::fail(format!("{notes}project {}: {e}", dir.display())),
    }
}

/// Where earlier runs on this project saw the drive stop answering (its
/// `drive-stall` case-log events, docs/STALLS.md), as a warning.
fn earlier_stalls(p: &Project) -> Option<String> {
    let path = p.root().join(drivesalvage_dsr::project::EVENTS);
    let ev = drivesalvage_dsr::events::read_events(&path).ok()?;
    let lbas: std::collections::BTreeSet<u64> = ev
        .events
        .iter()
        .filter(|e| e["event"] == "drive-stall")
        .filter_map(|e| e["data"]["lba"].as_u64())
        .collect();
    if lbas.is_empty() {
        return None;
    }
    let mut list: Vec<String> = lbas.iter().take(8).map(u64::to_string).collect();
    if lbas.len() > 8 {
        list.push(format!("and {} more", lbas.len() - 8));
    }
    Some(format!(
        "the drive stopped answering at LBA {} in a run on this project; if it hangs there \
         again, stop (Ctrl-C), replug the drive and read around it with --range \
         (docs/STALLS.md)",
        list.join(", ")
    ))
}

fn opened_notes(p: &Project) -> String {
    opened(p)
}

/// Audio CDs: the media catalog number, each audio track's ISRC (READ
/// SUB-CHANNEL formats 02h/03h) and the raw CD-TEXT packs (READ TOC format
/// 0101b), kept in the layout so the BIN/CUE and CloneCD exports carry them.
/// Read once per project (`codes_read`); unassigned (all-zero) codes are
/// left out.
fn read_disc_codes<T: Transport + ?Sized>(dev: &mut T, l: &mut Layout) {
    use drivesalvage_audio::disc as ad;
    if l.extra.contains_key("codes_read") || !l.tracks.iter().any(|t| t.mode == "audio") {
        return;
    }
    let audio: Vec<u8> = l
        .tracks
        .iter()
        .filter(|t| t.mode == "audio")
        .map(|t| t.number)
        .collect();
    let codes = ad::read_codes(dev, &audio);
    if let Some(m) = &codes.mcn {
        l.extra.insert("catalog".into(), json!(m));
    }
    let packs = ad::read_cdtext_packs(dev);
    if !packs.is_empty() {
        let hex: Vec<String> = packs
            .iter()
            .map(|p| p.iter().map(|b| format!("{b:02x}")).collect())
            .collect();
        l.extra.insert("cdtext_packs".into(), json!(hex));
    }
    for t in l.tracks.iter_mut().filter(|t| t.mode == "audio") {
        if let Some(i) = codes.isrcs.get(&t.number) {
            t.extra.insert("isrc".into(), json!(i));
        }
    }
    l.extra.insert("codes_read".into(), json!(true));
}

/// Records the drive, the medium range and the TOC; returns the drive id.
fn setup_project<T: Transport + ?Sized>(
    dev: &mut T,
    p: &mut Project,
    r: &DriveReport,
    blocks: Option<[i64; 2]>,
    cfg: &ReaderConfig,
) -> drivesalvage_dsr::Result<u32> {
    if p.manifest().medium.lba_range.is_none() && blocks.is_some() {
        p.set_lba_range(blocks);
    }
    match p.manifest().layout.clone() {
        None => {
            if let Some(mut l) = layout_from_report(r) {
                read_disc_codes(dev, &mut l);
                p.set_layout(Some(l));
            }
        }
        // Projects read before the codes were kept get them on the next read.
        Some(mut l) if l.source == "toc" && !l.extra.contains_key("codes_read") => {
            read_disc_codes(dev, &mut l);
            if l.extra.contains_key("codes_read") {
                p.set_layout(Some(l));
            }
        }
        Some(_) => {}
    }
    let i = &r.inquiry;
    let nonempty = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    let drive = p.ensure_drive(&DriveInfo {
        identity: cfg.drive.clone(),
        vendor: nonempty(&i.vendor),
        product: nonempty(&i.product),
        revision: nonempty(&i.revision),
        serial: r.serial.clone(),
        read_offset: None,
        identify: serde_json::to_value(r).ok(),
    })?;
    p.record_event(
        "read-started",
        &json!({
            "drive": drive,
            "method": cfg.method(),
            "range": [cfg.range.start, cfg.range.end],
            "passes": cfg.passes,
        }),
    )?;
    p.commit()?;
    Ok(drive)
}

#[cfg(test)]
mod tests;
