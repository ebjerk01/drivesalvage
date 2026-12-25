// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage unpack`: files out of damaged tar, cpio, zip, gzip, bzip2,
//! xz, zstd, LTFS and MTF (NTBackup, Backup Exec) images, with per-file
//! damage.
//!
//! Provenance: original code (command line and output); the formats are in
//! `drivesalvage-unpack`, which names its public sources.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use drivesalvage_unpack::extract::{ExtractOptions, ExtractReport, Extractor};
use drivesalvage_unpack::{
    Container, Ctl, Format, Member, NullSink, Options, Progress, Report, Status,
};
use serde::Serialize;

use crate::salvage::ProgressMode;
use crate::{to_json, Done, TOOL, VERSION};

pub const HELP: &str = "\
Usage:
    drivesalvage unpack info IMAGE [--map MAPFILE] [--json] [OPTIONS]
    drivesalvage unpack list IMAGE [--map MAPFILE] [--damaged] [--json] [OPTIONS]
    drivesalvage unpack extract IMAGE -o DIR [--map MAPFILE] [--include-damaged]
                           [--path PREFIX] [--force] [--json]
                           [--progress text|jsonl|none] [OPTIONS]

Files out of a damaged archive: tar (v7, ustar, GNU, pax), cpio (binary,
odc, newc, crc) and zip, also inside gzip, bzip2, xz or zstd, LTFS tapes,
and Microsoft Tape Format backups (NTBackup and Backup Exec: .bkf files
and tapes). IMAGE is the archive or an image of it: a file rescued with
holes (its GNU ddrescue mapfile: --map, or IMAGE.map next to it), a
file-NNNN.bin of a `drivesalvage tape read` folder (its bad blocks are
taken from report.json there), or, for LTFS and MTF tapes, the `tape
read` folder itself.

info      The format, compression layer and counts.
list      Every member: intact, damaged (with the byte ranges not
          recovered) or lost; encrypted zip members are listed as
          encrypted and never decrypted. --damaged lists only the others.
extract   Write the members into DIR (created if missing). Intact files
          only, unless --include-damaged (missing bytes are zeros and
          NAME.damage.json lists them). Existing files are not replaced
          without --force. Absolute paths, '..', symlinks that point out of
          DIR and device nodes are refused. --path PREFIX: only members
          under PREFIX.

After damage the reader resyncs at the next valid header (tar, cpio), the
next gzip member or bzip2/xz stream or zstd frame, the next MTF block
(checksum-verified), or scans for zip local headers when the central
directory is gone. Deflate data after a hole is lost (it cannot be
resumed). MTF members are SET/VOLUME/PATH (set-1/C/Users/...); NTFS
alternate data streams are members FILE:STREAM; encrypted, password
protected and software-compressed (LZS) sets are listed, not extracted.
Acronis True Image .tib file backups (2015 and later) are read with all
their slices (found next to the file): members are DRIVE/PATH (N/docs/..),
every block's checksum is verified; see docs/ACRONIS.md.

Options:
    --format tar|cpio|zip|mtf|raw the archive format (default: detected)
    --layer none|gzip|bzip2|xz|zstd
                                  the compression layer (default: detected)
    --no-map                      ignore IMAGE.map next to the image
    --index FILE                  LTFS: use this index XML
    --ltfs-other DIR              LTFS: the other partition's tape read folder
    --next PATH                   MTF: the next medium of a backup that spans
                                  media (a tape read folder or a .bkf);
                                  repeat in order
    --backup-version N            Acronis .tib: the backup version (slice)
                                  to read (default: the newest)
    --max-output BYTES            extract: stop after this many bytes
                                  (default 64 GiB)
    --max-decoded BYTES           stop decompressing after this many bytes
                                  (default 1 TiB)
    --max-ratio N                 stop when output exceeds N times the
                                  compressed input after 256 MiB (default
                                  250; 0 turns it off)
    --max-members N               list at most N members (default 1000000)

The input is only read. See docs/UNPACK.md.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sub {
    Info,
    List,
    Extract,
}

impl Sub {
    fn name(self) -> &'static str {
        match self {
            Sub::Info => "unpack info",
            Sub::List => "unpack list",
            Sub::Extract => "unpack extract",
        }
    }
}

/// Parsed `unpack` arguments.
#[derive(Debug, Clone)]
pub struct UnpackArgs {
    sub: Sub,
    pub image: PathBuf,
    pub map: Option<PathBuf>,
    pub no_map: bool,
    pub out: Option<PathBuf>,
    pub json: bool,
    pub progress: ProgressMode,
    pub damaged_only: bool,
    pub include_damaged: bool,
    pub force: bool,
    pub prefix: Option<String>,
    pub opts: Options,
    pub max_output: u64,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

fn number(flag: &str, v: &str) -> Result<u64, String> {
    let t = v.trim();
    let (n, mul) = match t.char_indices().last() {
        Some((i, 'K' | 'k')) => (&t[..i], 1u64 << 10),
        Some((i, 'M' | 'm')) => (&t[..i], 1 << 20),
        Some((i, 'G' | 'g')) => (&t[..i], 1 << 30),
        Some((i, 'T' | 't')) => (&t[..i], 1 << 40),
        _ => (t, 1),
    };
    n.parse::<u64>()
        .ok()
        .and_then(|x| x.checked_mul(mul))
        .ok_or_else(|| format!("{flag}: '{v}' is not a number of bytes (e.g. 4096, 64M, 2G)"))
}

/// Parse `unpack ...`; `Ok(None)` for help.
pub fn parse(args: &[String]) -> Result<Option<UnpackArgs>, String> {
    let mut it = args.iter();
    let sub = match it.next().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => return Ok(None),
        Some("info") => Sub::Info,
        Some("list" | "ls") => Sub::List,
        Some("extract") => Sub::Extract,
        Some(o) => {
            return Err(format!(
                "unknown unpack command '{o}' (info, list or extract)"
            ))
        }
    };
    let limits = drivesalvage_unpack::Limits::default();
    let mut a = UnpackArgs {
        sub,
        image: PathBuf::new(),
        map: None,
        no_map: false,
        out: None,
        json: false,
        progress: ProgressMode::Text,
        damaged_only: false,
        include_damaged: false,
        force: false,
        prefix: None,
        opts: Options::default(),
        max_output: limits.max_output,
    };
    let mut image = None;
    while let Some(w) = it.next() {
        let mut value = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match w.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => a.json = true,
            "--map" => a.map = Some(PathBuf::from(value("--map")?)),
            "--no-map" => a.no_map = true,
            "-o" | "--output" => a.out = Some(PathBuf::from(value("-o")?)),
            "--damaged" => a.damaged_only = true,
            "--include-damaged" => a.include_damaged = true,
            "--force" => a.force = true,
            "--path" => a.prefix = Some(value("--path")?),
            "--format" => {
                let v = value("--format")?;
                a.opts.format = Some(
                    Format::parse(&v)
                        .ok_or_else(|| format!("--format: '{v}' (tar, cpio, zip, mtf or raw)"))?,
                );
            }
            "--layer" => {
                let v = value("--layer")?;
                a.opts.container =
                    Some(Container::parse(&v).ok_or_else(|| {
                        format!("--layer: '{v}' (none, gzip, bzip2, xz or zstd)")
                    })?);
            }
            "--index" => a.opts.ltfs_index = Some(PathBuf::from(value("--index")?)),
            "--ltfs-other" => a.opts.ltfs_other = Some(PathBuf::from(value("--ltfs-other")?)),
            "--next" => a.opts.mtf_next.push(PathBuf::from(value("--next")?)),
            "--backup-version" => {
                let v = value("--backup-version")?;
                a.opts.tib_version = Some(
                    v.parse()
                        .map_err(|_| format!("--backup-version: '{v}' is not a version number"))?,
                );
            }
            "--max-output" => a.max_output = number("--max-output", &value("--max-output")?)?,
            "--max-decoded" => {
                a.opts.limits.max_decoded = number("--max-decoded", &value("--max-decoded")?)?
            }
            "--max-ratio" => {
                let v = value("--max-ratio")?;
                a.opts.limits.max_ratio = v
                    .parse()
                    .map_err(|_| format!("--max-ratio: '{v}' is not a number"))?;
            }
            "--max-members" => {
                let v = value("--max-members")?;
                a.opts.limits.max_members = v
                    .parse()
                    .map_err(|_| format!("--max-members: '{v}' is not a number"))?;
            }
            "--progress" => {
                a.progress = match value("--progress")?.as_str() {
                    "text" => ProgressMode::Text,
                    "jsonl" => ProgressMode::Jsonl,
                    "none" => ProgressMode::None,
                    v => {
                        return Err(format!(
                            "unknown --progress '{v}' (expected text, jsonl or none)"
                        ))
                    }
                }
            }
            s if s.starts_with('-') && s.len() > 1 => return Err(format!("unknown option '{s}'")),
            s => {
                if image.is_some() {
                    return Err(format!("unexpected argument '{s}' (one IMAGE only)"));
                }
                image = Some(PathBuf::from(s));
            }
        }
    }
    a.image = image.ok_or("unpack needs an IMAGE")?;
    if sub == Sub::Extract && a.out.is_none() {
        return Err("unpack extract needs -o DIR".into());
    }
    if sub != Sub::Extract && (a.out.is_some() || a.include_damaged || a.force) {
        return Err("-o, --include-damaged and --force are for unpack extract".into());
    }
    if a.map.is_some() && a.no_map {
        return Err("--map and --no-map together".into());
    }
    Ok(Some(a))
}

/// A ddrescue mapfile next to the image (IMAGE.map, or the extension
/// replaced by .map).
fn find_map(image: &Path) -> Option<PathBuf> {
    let mut a = image.as_os_str().to_owned();
    a.push(".map");
    [PathBuf::from(a), image.with_extension("map")]
        .into_iter()
        .find(|p| p != image && p.is_file())
}

/// `unpack ...` from the command line.
pub fn run(args: &[String]) -> Done {
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let cancel = || stop.load(std::sync::atomic::Ordering::Relaxed);
    let jsonl = args
        .windows(2)
        .any(|w| w[0] == "--progress" && w[1] == "jsonl");
    if jsonl {
        run_with(args, &cancel, &mut io::stdout())
    } else {
        run_with(args, &cancel, &mut io::stderr())
    }
}

/// `unpack ...` with a caller's cancel check and progress sink (desktop app).
pub fn run_with(args: &[String], cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match parse(args) {
        Ok(Some(a)) => execute(&a, cancel, live),
        Ok(None) => Done::ok(HELP.to_string()),
        Err(e) => usage(e),
    }
}

#[derive(Serialize)]
struct Output<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    map: Option<String>,
    report: &'a Report,
    #[serde(skip_serializing_if = "Option::is_none")]
    extract: Option<&'a ExtractReport>,
}

/// The outcome of a command, for the desktop app.
pub struct Outcome {
    pub report: Report,
    pub extract: Option<ExtractReport>,
    pub map: Option<PathBuf>,
}

/// Read (and with `-o`, extract) as the arguments say.
pub fn unpack(
    a: &UnpackArgs,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Outcome, String> {
    let map = match (&a.map, a.no_map) {
        (Some(m), _) => Some(m.clone()),
        (None, false) if a.image.is_file() => find_map(&a.image),
        _ => None,
    };
    if let Some(out) = &a.out {
        if let (Ok(i), Ok(o)) = (a.image.canonicalize(), out.canonicalize()) {
            if o == i || (a.image.is_dir() && o.starts_with(&i)) {
                return Err(format!(
                    "{} is the input or inside it: choose another output folder",
                    out.display()
                ));
            }
        }
    }
    match &a.out {
        Some(out) => {
            let eo = ExtractOptions {
                include_damaged: a.include_damaged,
                force: a.force,
                prefix: a.prefix.clone(),
                max_output: a.max_output,
                set_times: true,
            };
            let mut x = Extractor::new(out, eo)?;
            let r = {
                let mut ctl = Ctl {
                    inner: &mut x,
                    cancel,
                    progress,
                };
                drivesalvage_unpack::read_path(&a.image, map.as_deref(), &a.opts, &mut ctl)
            };
            let xr = x.finish();
            let mut report = r.map_err(|e| e.0)?;
            if xr.limited {
                report.complete = false;
            }
            Ok(Outcome {
                report,
                extract: Some(xr),
                map,
            })
        }
        None => {
            let mut ns = NullSink;
            let mut ctl = Ctl {
                inner: &mut ns,
                cancel,
                progress,
            };
            let report =
                drivesalvage_unpack::read_path(&a.image, map.as_deref(), &a.opts, &mut ctl)
                    .map_err(|e| e.0)?;
            Ok(Outcome {
                report,
                extract: None,
                map,
            })
        }
    }
}

fn human(n: u64) -> String {
    const U: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn ranges_text(m: &Member) -> String {
    let mut parts: Vec<String> = m
        .damaged
        .iter()
        .take(4)
        .map(|r| format!("{}..{}", r.start, r.end))
        .collect();
    if m.damaged.len() > 4 {
        parts.push(format!("+{} more", m.damaged.len() - 4));
    }
    parts.join(", ")
}

fn info_text(a: &UnpackArgs, o: &Outcome) -> String {
    let r = &o.report;
    let s = &r.summary;
    let mut t = String::new();
    let _ = writeln!(t, "{:<16}{}", "Input:", r.input);
    if let Some(m) = &o.map {
        let _ = writeln!(t, "{:<16}{}", "Mapfile:", m.display());
    }
    let _ = writeln!(
        t,
        "{:<16}{} ({}), {} missing",
        "Size:",
        human(r.input_bytes),
        r.input_bytes,
        human(r.missing_bytes)
    );
    let _ = writeln!(t, "{:<16}{}", "Format:", r.detail);
    if let Some(m) = &r.mtf {
        mtf_text(&mut t, m);
    }
    let _ = writeln!(
        t,
        "{:<16}{} ({} intact, {} damaged, {} lost, {} encrypted, {} unsupported)",
        "Members:", s.members, s.intact, s.damaged, s.lost, s.encrypted, s.unsupported
    );
    let _ = writeln!(
        t,
        "{:<16}{} of file data, {} not recovered",
        "Data:",
        human(s.bytes),
        human(s.damaged_bytes)
    );
    if !r.lost_regions.is_empty() {
        let n: u64 = r.lost_regions.iter().map(|l| l.end - l.start).sum();
        let _ = writeln!(
            t,
            "{:<16}{} stretches, {} skipped (members that started there are lost)",
            "Skipped:",
            r.lost_regions.len(),
            human(n)
        );
    }
    if let Some(l) = &r.layer {
        let _ = writeln!(
            t,
            "{:<16}{}: {} compressed -> {} decoded{}",
            "Layer:",
            l.kind,
            human(l.compressed_bytes),
            human(l.decoded_bytes),
            if l.skipped.is_empty() {
                String::new()
            } else {
                format!(
                    ", {} skipped after damage",
                    human(l.skipped.iter().map(|r| r.end - r.start).sum())
                )
            }
        );
        for n in l.notes.iter().take(20) {
            let _ = writeln!(t, "  {n}");
        }
    }
    let _ = writeln!(
        t,
        "{:<16}{}",
        "Complete:",
        if r.complete {
            "yes"
        } else {
            "no (interrupted or a limit was reached)"
        }
    );
    for n in r.notes.iter().take(30) {
        let _ = writeln!(t, "Note: {n}");
    }
    if r.notes.len() > 30 {
        let _ = writeln!(t, "Note: ... {} more (--json for all)", r.notes.len() - 30);
    }
    if a.sub == Sub::Info && s.damaged + s.lost > 0 {
        let _ = writeln!(
            t,
            "\nList the damage with: drivesalvage unpack list {} --damaged",
            a.image.display()
        );
    }
    t
}

/// MTF media and backup sets, for people.
fn mtf_text(t: &mut String, m: &drivesalvage_unpack::mtf::MtfInfo) {
    for md in &m.media {
        let _ = writeln!(
            t,
            "{:<16}#{} {}{}{}",
            "Medium:",
            md.sequence,
            md.name.as_deref().unwrap_or("(no name)"),
            md.date
                .as_ref()
                .map(|d| format!(", written {d}"))
                .unwrap_or_default(),
            if md.continues {
                ", continues on the next medium"
            } else {
                ""
            }
        );
    }
    for s in &m.sets {
        let mut flags = Vec::new();
        if s.encrypted {
            flags.push("ENCRYPTED: not extracted");
        }
        if s.password {
            flags.push("password protected: not extracted");
        }
        if s.compressed {
            flags.push("software compression");
        }
        if !s.ended {
            flags.push("no end-of-set block");
        }
        if s.aborted {
            flags.push("aborted");
        }
        if s.continued {
            flags.push("continued from an earlier medium");
        }
        let _ = writeln!(
            t,
            "{:<16}{} \"{}\" ({}), {} by {}, {}{}",
            "Backup set:",
            s.number,
            s.name.as_deref().unwrap_or(""),
            s.backup_type.as_deref().unwrap_or("?"),
            s.date.as_deref().unwrap_or("undated"),
            s.user.as_deref().unwrap_or("?"),
            s.software
                .as_deref()
                .map(|x| format!("{x} (version {})", s.software_version))
                .unwrap_or_else(|| format!("software {}", s.software_version)),
            if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join(", "))
            }
        );
        if let Some(d) = &s.description {
            let _ = writeln!(t, "{:<16}  {d}", "");
        }
        for v in &s.volumes {
            let _ = writeln!(
                t,
                "{:<16}  {} {}{} -> {}",
                "",
                v.device.as_deref().unwrap_or("(no device)"),
                v.name.as_deref().unwrap_or(""),
                v.machine
                    .as_deref()
                    .map(|x| format!(" on {x}"))
                    .unwrap_or_default(),
                v.path
            );
        }
        let _ = writeln!(
            t,
            "{:<16}  {} files, {} folders, {}{}",
            "",
            s.files,
            s.directories,
            human(s.bytes),
            s.corrupt_files
                .map(|n| format!("; {n} files the backup program could not read"))
                .unwrap_or_default()
        );
    }
}

fn list_text(a: &UnpackArgs, o: &Outcome) -> String {
    let mut t = String::new();
    for m in &o.report.members {
        if a.damaged_only && m.status == Status::Intact {
            continue;
        }
        let what = match m.kind {
            drivesalvage_unpack::Kind::File => String::new(),
            k => format!(" [{}]", k.name()),
        };
        let link = m
            .link
            .as_ref()
            .map(|l| format!(" -> {l}"))
            .unwrap_or_default();
        let dmg = if m.damaged.is_empty() {
            String::new()
        } else {
            format!(
                "  ({} bytes missing: {})",
                m.damaged_bytes(),
                ranges_text(m)
            )
        };
        let crc = if m.checksum_ok == Some(false) {
            "  (checksum mismatch)"
        } else {
            ""
        };
        let _ = writeln!(
            t,
            "{:<11} {:>14}  {}{what}{link}{dmg}{crc}",
            m.status.name(),
            m.size,
            m.path
        );
    }
    t.push('\n');
    t + &info_text(a, o)
}

fn extract_text(a: &UnpackArgs, o: &Outcome) -> String {
    let mut t = String::new();
    if let Some(x) = &o.extract {
        let damaged = x.written.iter().filter(|w| w.damaged).count();
        let _ = writeln!(
            t,
            "{:<16}{} files and links written ({} damaged, zero-filled), {} folders, {}",
            "Extracted:",
            x.written.len(),
            damaged,
            x.directories,
            human(x.bytes_written)
        );
        let _ = writeln!(t, "{:<16}{}", "Into:", x.output);
        if x.limited {
            let _ = writeln!(t, "Stopped: the --max-output limit was reached");
        }
        for s in x.skipped.iter().take(40) {
            let _ = writeln!(t, "  skipped {}: {}", s.path, s.reason);
        }
        if x.skipped.len() > 40 {
            let _ = writeln!(
                t,
                "  ... {} more skipped (--json for all)",
                x.skipped.len() - 40
            );
        }
        for e in x.errors.iter().take(40) {
            let _ = writeln!(t, "  ERROR {}: {}", e.path, e.reason);
        }
    }
    t.push('\n');
    t + &info_text(a, o)
}

fn execute(a: &UnpackArgs, cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    let mode = a.progress;
    let mut last = u64::MAX;
    let mut progress = |p: Progress| {
        let pct = (p.done.min(p.total) * 100)
            .checked_div(p.total)
            .unwrap_or(0)
            .min(100);
        match mode {
            ProgressMode::Jsonl => {
                if pct != last {
                    last = pct;
                    let _ = writeln!(
                        live,
                        "{}",
                        serde_json::json!({"type": "progress", "progress": {"stage": "read", "done": p.done, "total": p.total, "members": p.members}})
                    );
                }
            }
            ProgressMode::Text => {
                if a.sub == Sub::Extract && pct / 5 != last {
                    last = pct / 5;
                    let _ = writeln!(live, "unpack: {pct}% ({} members)", p.members);
                }
            }
            ProgressMode::None => {}
        }
    };
    let o = match unpack(a, cancel, &mut progress) {
        Ok(o) => o,
        Err(e) => return Done::fail(e),
    };
    let errors = o.extract.as_ref().is_some_and(|x| !x.errors.is_empty());
    let out = if a.json || mode == ProgressMode::Jsonl {
        let env = Output {
            tool: TOOL,
            version: VERSION,
            command: a.sub.name(),
            image: a.image.display().to_string(),
            map: o.map.as_ref().map(|m| m.display().to_string()),
            report: &o.report,
            extract: o.extract.as_ref(),
        };
        if mode == ProgressMode::Jsonl && !a.json {
            serde_json::json!({"type": "result", "result": env}).to_string()
        } else {
            to_json(&env)
        }
    } else {
        match a.sub {
            Sub::Info => info_text(a, &o),
            Sub::List => list_text(a, &o),
            Sub::Extract => extract_text(a, &o),
        }
    };
    Done {
        out,
        err: if errors {
            "some members could not be written (see the errors above)".into()
        } else {
            String::new()
        },
        code: u8::from(errors),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn parses() {
        let a = parse(&words(
            "extract x.tar.gz -o out --include-damaged --max-output 2G --format tar",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(a.sub, Sub::Extract);
        assert_eq!(a.max_output, 2 << 30);
        assert_eq!(a.opts.format, Some(Format::Tar));
        assert!(parse(&words("list x")).unwrap().is_some());
        assert!(parse(&words("extract x")).is_err());
        assert!(parse(&words("list x -o y")).is_err());
        assert!(parse(&words("list x y")).is_err());
        assert!(parse(&words("frob x")).is_err());
        assert!(parse(&words("--help")).unwrap().is_none());
        assert!(parse(&words("info x --layer lz4")).is_err());
        let a = parse(&words("list t1 --format bkf --next t2 --next t3"))
            .unwrap()
            .unwrap();
        assert_eq!(a.opts.format, Some(Format::Mtf));
        assert_eq!(
            a.opts.mtf_next,
            vec![PathBuf::from("t2"), PathBuf::from("t3")]
        );
        assert!(parse(&words("list t1 --next")).is_err());
    }

    #[test]
    fn end_to_end_tar_with_mapfile() {
        let dir = std::env::temp_dir().join(format!("ds-unpack-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A tar with two files; the second one's data half unrescued.
        let mut tar = Vec::new();
        for (name, len) in [("a", 1000usize), ("b", 4096)] {
            let mut h = vec![0u8; 512];
            h[..1].copy_from_slice(name.as_bytes());
            h[100..108].copy_from_slice(b"0000644\0");
            h[124..136].copy_from_slice(format!("{len:011o}\0").as_bytes());
            h[136..148].copy_from_slice(b"00000000000\0");
            h[156] = b'0';
            h[257..263].copy_from_slice(b"ustar\0");
            h[263..265].copy_from_slice(b"00");
            h[148..156].copy_from_slice(b"        ");
            let sum: u32 = h.iter().map(|&b| b as u32).sum();
            h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            tar.extend(h);
            tar.extend(vec![b'x'; len]);
            while tar.len() % 512 != 0 {
                tar.push(0);
            }
        }
        tar.extend(vec![0u8; 1024]);
        let img = dir.join("x.tar");
        std::fs::write(&img, &tar).unwrap();
        // b's data is at 512+1024+512 = 2048; bytes 3072..4096 not rescued.
        std::fs::write(
            dir.join("x.tar.map"),
            format!(
                "# Mapfile\n0x0 + 1\n0x0 0xC00 +\n0xC00 0x400 -\n0x1000 {:#x} +\n",
                tar.len() - 4096
            ),
        )
        .unwrap();
        let out = dir.join("out");
        let d = run_with(
            &words(&format!(
                "extract {} -o {} --json",
                img.display(),
                out.display()
            )),
            &|| false,
            &mut io::sink(),
        );
        assert_eq!(d.code, 0, "{}", d.err);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["report"]["summary"]["intact"], 1);
        assert_eq!(v["report"]["summary"]["damaged"], 1);
        assert_eq!(v["report"]["members"][1]["damaged"][0]["start"], 1024);
        assert!(out.join("a").is_file());
        assert!(!out.join("b").exists());
        let d = run_with(
            &words(&format!("list {} --damaged", img.display())),
            &|| false,
            &mut io::sink(),
        );
        assert!(
            d.out.contains("damaged") && d.out.contains("1024..2048"),
            "{}",
            d.out
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
