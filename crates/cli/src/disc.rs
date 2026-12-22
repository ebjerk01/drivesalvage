// SPDX-License-Identifier: GPL-3.0-or-later
//! `disc files` and `disc extract`: which files of an optical disc image are
//! intact, damaged or lost, and copying them out.
//!
//! Provenance: original code over `drivesalvage-discfs` (written from ECMA-119,
//! Joliet, SUSP / Rock Ridge, ECMA-167 and OSTA UDF) and `drivesalvage-image`
//! (GNU ddrescue mapfiles). The image and the mapfile are opened read-only, and
//! only after `stat` shows regular files.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_discfs::xa::{resolve_xa, write_xa_file, RawStats};
use drivesalvage_discfs::{
    analyze_layout, extract_with, session, DiscImage, DiscReport, Entry, EntryKind, ExtractOptions,
    ExtractReport, Options, ScanMode, SessionSpec, Severity, Source, Status, Summary, View, SECTOR,
};
use drivesalvage_image::stats::human_bytes;

use crate::discsrc::{self, Opened, SourceArgs, Src};
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

/// Most bad ranges printed per file, and issues printed, in the human output.
const SHOW_RANGES: usize = 5;
const SHOW_ISSUES: usize = 40;

/// Which `disc` subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sub {
    /// `disc files`.
    Files,
    /// `disc extract`.
    Extract,
    /// `disc sessions`.
    Sessions,
}

/// Parsed `disc` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscArgs {
    pub sub: Sub,
    pub extract: bool,
    pub image: PathBuf,
    pub map: Option<PathBuf>,
    pub offset: u64,
    /// `--session-start`: see [`drivesalvage_discfs::Options::session_start`].
    pub session_start: u64,
    /// `--session N`: the session numbered N of the layout or the scan.
    pub session: Option<u32>,
    /// `--session-start` was given (else the last session is listed).
    pub session_start_given: bool,
    /// `--layout PATH`: cue sheet, CCD file or `.dsr` project.
    pub layout: Option<PathBuf>,
    /// `--raw`: a bare image of 2352-byte sectors.
    pub raw: bool,
    /// `--first-lba N`: LBA of a bare raw image's first sector.
    pub first_lba: i64,
    pub view: View,
    pub scan: ScanMode,
    pub json: bool,
    pub out: Option<PathBuf>,
    pub include_damaged: bool,
    pub force: bool,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{}", msg.into(), crate::args::HELP),
        code: 2,
    }
}

/// Parse the words after `disc`. `Ok(None)` means help was asked for.
pub fn parse(args: &[String]) -> Result<Option<DiscArgs>, String> {
    let mut it = args.iter().map(String::as_str);
    let sub = match it.next() {
        Some("files") => Sub::Files,
        Some("extract") => Sub::Extract,
        Some("sessions") => Sub::Sessions,
        Some("-h" | "--help") => return Ok(None),
        Some(s) => {
            return Err(format!(
                "disc: unknown subcommand '{s}' (expected files, extract, sessions or salvage)"
            ))
        }
        None => {
            return Err("disc: missing subcommand (files, extract, sessions or salvage)".into())
        }
    };
    let extract = sub == Sub::Extract;
    let cmd = match sub {
        Sub::Files => "disc files",
        Sub::Extract => "disc extract",
        Sub::Sessions => "disc sessions",
    };
    let mut a = DiscArgs {
        sub,
        extract,
        image: PathBuf::new(),
        map: None,
        offset: 0,
        session_start: 0,
        session: None,
        session_start_given: false,
        layout: None,
        raw: false,
        first_lba: 0,
        view: View::Auto,
        scan: ScanMode::Auto,
        json: false,
        out: None,
        include_damaged: false,
        force: false,
    };
    let mut image = None;
    let mut only_positional = false;
    let mut start_given = false;
    while let Some(w) = it.next() {
        if only_positional || !w.starts_with('-') || w == "-" {
            if image.replace(PathBuf::from(w)).is_some() {
                return Err(format!("{cmd}: only one <IMAGE> may be given"));
            }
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
        let listing = sub != Sub::Sessions;
        match flag {
            "--" => only_positional = true,
            "-h" | "--help" => return Ok(None),
            "--json" => a.json = switch("--json")?,
            "--map" => a.map = Some(PathBuf::from(value("--map")?)),
            "--offset" => a.offset = crate::args::parse_u64("--offset", &value("--offset")?)?,
            "--layout" => a.layout = Some(PathBuf::from(value("--layout")?)),
            "--raw" => a.raw = switch("--raw")?,
            "--first-lba" => {
                let v = value("--first-lba")?;
                a.first_lba = v
                    .parse::<i64>()
                    .map_err(|_| format!("--first-lba: '{v}' is not a whole number"))?;
                a.raw = true;
            }
            "--session-start" if listing => {
                a.session_start =
                    crate::args::parse_u64("--session-start", &value("--session-start")?)?;
                start_given = true;
            }
            "--session" if listing => {
                let v = value("--session")?;
                a.session = Some(
                    v.parse::<u32>()
                        .ok()
                        .filter(|n| (1..=99).contains(n))
                        .ok_or_else(|| format!("--session: '{v}' is not a session number 1..99"))?,
                );
            }
            "--view" if listing => {
                a.view = match value("--view")?.as_str() {
                    "auto" => View::Auto,
                    "udf" => View::Udf,
                    "iso" => View::Iso,
                    "hfs" => View::Hfs,
                    o => {
                        return Err(format!(
                            "unknown --view '{o}' (expected auto, udf, iso or hfs)"
                        ))
                    }
                }
            }
            "--scan" if listing => {
                a.scan = match value("--scan")?.as_str() {
                    "auto" => ScanMode::Auto,
                    "always" => ScanMode::Always,
                    "never" => ScanMode::Never,
                    o => {
                        return Err(format!(
                            "unknown --scan '{o}' (expected auto, always or never)"
                        ))
                    }
                }
            }
            "-o" | "--output" if sub != Sub::Files => a.out = Some(PathBuf::from(value("-o")?)),
            "--include-damaged" if sub != Sub::Files => {
                a.include_damaged = switch("--include-damaged")?
            }
            "--force" if sub != Sub::Files => a.force = switch("--force")?,
            f => return Err(format!("{cmd}: unknown option '{f}'")),
        }
    }
    a.image = image.ok_or_else(|| format!("{cmd}: missing <IMAGE>"))?;
    if extract && a.out.is_none() {
        return Err("disc extract: missing -o <DIR>".into());
    }
    a.session_start_given = start_given;
    if start_given && a.session.is_some() {
        return Err(format!(
            "{cmd}: give --session or --session-start, not both"
        ));
    }
    Ok(Some(a))
}

/// `disc ...`: parse and run.
pub fn run(args: &[String]) -> Done {
    if args.first().map(String::as_str) == Some("salvage") {
        return crate::salvage::run(&args[1..]);
    }
    match parse(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some(a)) => match a.sub {
            Sub::Extract => run_extract(&a),
            Sub::Files => files(&a),
            Sub::Sessions => crate::discsessions::run(&a),
        },
        Err(e) => usage(e),
    }
}

/// The input of `a`, opened.
pub fn open_source(a: &DiscArgs) -> Result<Opened, String> {
    discsrc::open(
        &SourceArgs {
            image: a.image.clone(),
            map: a.map.clone(),
            offset: a.offset,
            raw: a.raw,
            first_lba: a.first_lba,
            layout: a.layout.clone(),
        },
        &mut |_, _| false,
    )
}

/// The session layout: from the image or `--layout`, else a scan.
pub fn sessions_of(o: &mut Opened) -> (Vec<SessionSpec>, &'static str) {
    match &o.layout {
        Some(l) if !l.is_empty() => (l.clone(), "layout"),
        _ => (session::scan(&mut o.img, &mut |_, _| false), "scan"),
    }
}

/// What `load` produced.
pub struct Loaded {
    pub src: Opened,
    pub report: DiscReport,
    /// Files re-assessed from the raw sectors (CD-ROM XA Form 2).
    pub xa_files: u64,
    /// The session listed, when `--session` chose one.
    pub session: Option<SessionSpec>,
}

/// Open the image and the mapfile, and analyse.
pub fn load(a: &DiscArgs) -> Result<Loaded, String> {
    let mut src = open_source(a)?;
    let mut session_start = a.session_start;
    let mut chosen = None;
    if let Some(n) = a.session {
        let (specs, from) = sessions_of(&mut src);
        let s = specs.iter().find(|s| s.number == n).ok_or_else(|| {
            format!(
                "--session {n}: the {} has {} session(s){}",
                if from == "layout" { "layout" } else { "scan" },
                specs.len(),
                if from == "scan" {
                    " (found by scanning for volume descriptor sets; give --layout with the \
                     disc's cue sheet, CCD file or .dsr project)"
                } else {
                    ""
                }
            )
        })?;
        session_start = s.start;
        chosen = Some(*s);
    } else if !a.session_start_given {
        // The last session describes the disc as the writer left it.
        let specs = match &src.layout {
            Some(l) => l.clone(),
            None => match session::first_session_end(&mut src.img) {
                Some(end) if end.saturating_add(16) < src.img.sectors() => {
                    session::scan_from(&mut src.img, end, &mut |_, _| false)
                }
                _ => Vec::new(),
            },
        };
        if specs.len() > 1 {
            if let Some(s) = specs.last() {
                session_start = s.start;
                chosen = Some(*s);
            }
        }
    }
    let opts = Options {
        view: a.view,
        no_fill: false,
        session_start,
        scan: a.scan,
    };
    // Raw images: audio sectors (no sync) hold no volume descriptors.
    let not_data: Vec<u64> = match src.img.inner_mut() {
        Src::Raw(v) => (session_start + 16..session_start + 80)
            .filter(|&l| {
                i64::try_from(l).is_ok_and(|l| v.kind(l) == drivesalvage_discfs::xa::Kind::NotData)
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut report = analyze_layout(&mut src.img, opts, &|s| not_data.contains(&s));
    let mut xa_files = 0;
    if let Src::Raw(v) = src.img.inner_mut() {
        xa_files = resolve_xa(&mut report, v);
    }
    Ok(Loaded {
        src,
        report,
        xa_files,
        session: chosen,
    })
}

#[derive(Serialize)]
struct FilesOutput<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mapfile: Option<String>,
    offset: u64,
    /// `iso`, `cue`, `ccd` or `raw`.
    format: &'static str,
    /// Sector kinds of a raw image.
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_sectors: Option<&'a RawStats>,
    /// The session listed (`--session`).
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<SessionSpec>,
    report: &'a DiscReport,
}

fn files(a: &DiscArgs) -> Done {
    let l = match load(a) {
        Ok(x) => x,
        Err(e) => return Done::fail(e),
    };
    let r = &l.report;
    let code = if r.listing.is_some() { 0 } else { 1 };
    let out = if a.json {
        to_json(&FilesOutput {
            tool: TOOL,
            version: VERSION,
            command: "disc files",
            image: a.image.display().to_string(),
            mapfile: a.map.as_ref().map(|m| m.display().to_string()),
            offset: a.offset,
            format: l.src.format,
            raw_sectors: l.src.raw.as_ref(),
            session: l.session,
            report: r,
        })
    } else {
        render(a, &l)
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

fn formats(r: &DiscReport) -> String {
    let mut parts = Vec::new();
    if let Some(i) = &r.iso9660 {
        let mut ext = Vec::new();
        if let Some(l) = i.joliet_level {
            ext.push(format!("Joliet level {l}"));
        }
        if i.rock_ridge {
            ext.push("Rock Ridge".into());
        }
        if i.el_torito {
            ext.push("El Torito boot record".into());
        }
        parts.push(if ext.is_empty() {
            "ISO 9660".to_string()
        } else {
            format!("ISO 9660 ({})", ext.join(", "))
        });
    }
    if let Some(u) = &r.udf {
        parts.push(match &u.revision {
            Some(v) => format!("UDF {v}"),
            None => "UDF (unreadable)".into(),
        });
    }
    let bridge = parts.len() == 2;
    if let Some(h) = &r.hfs {
        let kind = match h.kind.as_str() {
            "hfs" => "HFS",
            "hfs_plus" => "HFS+",
            "hfsx" => "HFSX",
            "hfs_wrapper_plus" => "HFS+ (in an HFS wrapper)",
            _ => "Apple partition map (no readable HFS volume)",
        };
        let mut t = kind.to_string();
        if !h.partitions.is_empty() {
            t.push_str(" in an Apple partition map");
        }
        if h.header == "alternate" {
            t.push_str(", alternate volume header");
        }
        parts.push(t);
    }
    match (parts.len(), bridge) {
        (0, _) => "none found".into(),
        (_, true) => format!("{} (bridge disc)", parts.join(" + ")),
        (n, _) if n > 1 && r.hfs.is_some() => format!("{} (hybrid disc)", parts.join(" + ")),
        _ => parts.join(" + "),
    }
}

/// Disc sector holding byte `off` of the file.
fn disc_sector(e: &Entry, off: u64) -> Option<u64> {
    e.extents
        .iter()
        .find(|x| x.file_offset <= off && off < x.file_end())
        .and_then(|x| x.disc_offset.map(|d| (d + off - x.file_offset) / SECTOR))
}

fn size_of(e: &Entry) -> String {
    e.size.map_or("-".into(), human_bytes)
}

fn first_sector(e: &Entry) -> String {
    e.extents
        .iter()
        .find_map(|x| x.start_sector)
        .map_or("-".into(), |s| s.to_string())
}

fn render(a: &DiscArgs, l: &Loaded) -> String {
    let r = &l.report;
    let map_note = l.src.map_note.as_str();
    let mut o = String::new();
    line(
        &mut o,
        "Image",
        format!(
            "{} ({}, {} sectors{})",
            a.image.display(),
            human_bytes(r.image_bytes),
            r.sectors,
            if a.offset > 0 {
                format!(", from byte {}", a.offset)
            } else {
                String::new()
            }
        ),
    );
    if a.map.is_some() {
        line(
            &mut o,
            "Mapfile",
            format!(
                "{map_note}: {} not rescued ({} sectors)",
                human_bytes(r.unrescued_bytes),
                r.unrescued_bytes.div_ceil(SECTOR)
            ),
        );
    } else {
        line(&mut o, "Mapfile", map_note);
    }
    if let Some(st) = &l.src.raw {
        line(
            &mut o,
            "Raw sectors",
            format!(
                "{} ({}): {} Mode 1, {} Mode 2 Form 1, {} Form 2, {} audio/other, {} not \
                 recovered",
                st.sectors, l.src.format, st.mode1, st.form1, st.form2, st.not_data, st.unread
            ),
        );
    }
    if let Some(s) = &l.session {
        line(
            &mut o,
            "Session",
            format!(
                "{} (starts at sector {}{})",
                s.number,
                s.start,
                if a.session.is_none() {
                    "; the last session, --session N lists another"
                } else {
                    ""
                }
            ),
        );
    }
    line(&mut o, "File systems", formats(r));
    let mut vol = Vec::new();
    if let Some(v) = r.iso9660.as_ref().and_then(|i| i.volume_id.clone()) {
        vol.push(format!("ISO '{v}'"));
    }
    if let Some(v) = r.iso9660.as_ref().and_then(|i| i.joliet_volume_id.clone()) {
        vol.push(format!("Joliet '{v}'"));
    }
    if let Some(v) = r.udf.as_ref().and_then(|u| u.logical_volume_id.clone()) {
        vol.push(format!("UDF '{v}'"));
    }
    if !vol.is_empty() {
        line(&mut o, "Volume", vol.join(", "));
    }
    if let Some(v) = r.hfs.as_ref().and_then(|h| h.volume_name.clone()) {
        line(&mut o, "HFS volume", v);
    }
    line(
        &mut o,
        "Listing from",
        r.listing.map_or("nothing readable", Source::name),
    );
    if let Some(sc) = &r.scan {
        line(
            &mut o,
            "Scan",
            format!(
                "{}: {} ISO 9660 director(ies), {} UDF file entr(ies) found; {} entr(ies) \
                 rebuilt (marked RECON)",
                sc.reason, sc.iso_directories, sc.udf_file_entries, sc.entries_added
            ),
        );
    }

    let _ = writeln!(
        o,
        "\n{:<8} {:>10} {:>10} {:>8}  PATH",
        "STATUS", "SIZE", "START", "SECTORS"
    );
    for e in &r.entries {
        if e.kind == EntryKind::Directory && e.status == Status::Intact && !e.reconstructed {
            continue;
        }
        let sectors: u64 = e.extents.iter().map(|x| x.sectors).sum();
        let (mut label, sectors) = match (e.kind, &e.status) {
            (EntryKind::Lost, _) => ("LOST".to_string(), "-".to_string()),
            (_, s) => (s.label().to_string(), sectors.to_string()),
        };
        if e.xa.is_some() {
            label.push_str("/XA");
        }
        if e.reconstructed {
            label = format!("{label}/RECON");
        }
        let mut path = e.path.clone();
        match e.kind {
            EntryKind::Directory => path.push('/'),
            EntryKind::Symlink => path.push_str(" (symlink)"),
            EntryKind::Other => path.push_str(" (special file)"),
            _ => {}
        }
        let _ = writeln!(
            o,
            "{label:<8} {:>10} {:>10} {sectors:>8}  {path}",
            size_of(e),
            first_sector(e)
        );
        match &e.status {
            Status::Damaged {
                bad_byte_ranges,
                bad_bytes,
            } => {
                let _ = writeln!(
                    o,
                    "{:>40}  {} not rescued in {} range(s):",
                    "",
                    human_bytes(*bad_bytes),
                    bad_byte_ranges.len()
                );
                for b in bad_byte_ranges.iter().take(SHOW_RANGES) {
                    let ds = disc_sector(e, b.start);
                    let de = disc_sector(e, b.end.saturating_sub(1));
                    let _ = writeln!(
                        o,
                        "{:>40}    file bytes {}..{} ({} bytes){}",
                        "",
                        b.start,
                        b.end,
                        b.len(),
                        match (ds, de) {
                            (Some(s), Some(t)) => format!(", disc sectors {s}..={t}"),
                            _ => String::new(),
                        }
                    );
                }
                if bad_byte_ranges.len() > SHOW_RANGES {
                    let _ = writeln!(
                        o,
                        "{:>40}    ... {} more (see --json)",
                        "",
                        bad_byte_ranges.len() - SHOW_RANGES
                    );
                }
            }
            Status::Unknown { reason } => {
                let _ = writeln!(o, "{:>40}  {reason}", "");
            }
            Status::Intact => {}
        }
        for n in &e.notes {
            if n.contains("taken from")
                || n.contains("listed only by")
                || n.starts_with("CD-ROM XA")
            {
                let _ = writeln!(o, "{:>40}  note: {n}", "");
            }
        }
    }
    o.push('\n');
    o.push_str(&summary_line(&r.summary));
    if let Some(c) = &r.cross_check {
        let _ = write!(
            o,
            "\nBridge check (UDF vs {}): {} file(s) in both, {} agree",
            c.iso_view.map_or("ISO 9660", Source::name),
            c.compared,
            c.agree
        );
        if !c.mismatches.is_empty() {
            let _ = write!(o, ", {} DISAGREE", c.mismatches.len());
        }
        if c.only_in_udf_count + c.only_in_iso_count > 0 {
            let _ = write!(
                o,
                "; {} only in UDF, {} only in ISO 9660",
                c.only_in_udf_count, c.only_in_iso_count
            );
        }
        o.push('\n');
        for m in &c.mismatches {
            let _ = writeln!(o, "  {}: {}", m.path, m.reason);
        }
    }
    if !r.issues.is_empty() {
        let _ = writeln!(o, "\nIssues ({}):", r.issues.len());
        for i in r.issues.iter().take(SHOW_ISSUES) {
            let sev = match i.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
                Severity::Info => "info",
            };
            let at = i.sector.map_or(String::new(), |s| format!(" (sector {s})"));
            let _ = writeln!(o, "  {sev:<7} {:<10} {}{at}", i.area, i.message);
        }
        if r.issues.len() > SHOW_ISSUES {
            let _ = writeln!(
                o,
                "  ... {} more (see --json)",
                r.issues.len() - SHOW_ISSUES
            );
        }
    }
    o
}

fn summary_line(s: &Summary) -> String {
    let mut t = format!(
        "Summary: {} file(s), {}: {} intact, {} damaged ({} not rescued), {} unknown",
        s.files,
        human_bytes(s.total_bytes),
        s.intact_files,
        s.damaged_files,
        human_bytes(s.bad_bytes_in_files),
        s.unknown_files
    );
    let _ = write!(t, "; {} director(ies)", s.directories);
    if s.unreadable_directories > 0 {
        let _ = write!(t, ", {} unreadable", s.unreadable_directories);
    }
    if s.lost_areas > 0 {
        let _ = write!(t, "; {} lost directory area(s)", s.lost_areas);
    }
    if s.other > 0 {
        let _ = write!(t, "; {} symlink(s) / special file(s)", s.other);
    }
    t.push('\n');
    t
}

/// Where `p` points once created: itself if it exists, else its parent resolved.
fn resolve(p: &Path) -> Option<PathBuf> {
    if let Ok(c) = std::fs::canonicalize(p) {
        return Some(c);
    }
    let parent = match p.parent() {
        Some(x) if !x.as_os_str().is_empty() => x,
        _ => Path::new("."),
    };
    Some(std::fs::canonicalize(parent).ok()?.join(p.file_name()?))
}

#[derive(Serialize)]
struct ExtractOutput<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mapfile: Option<String>,
    output: String,
    listing: Option<Source>,
    summary: &'a Summary,
    extract: &'a ExtractReport,
}

/// Why `out` must not be written to: it is the image, the mapfile or the
/// layout, or exists and is not a directory.
pub fn refuse_output(a: &DiscArgs, out: &Path) -> Option<String> {
    let target = resolve(out);
    for (what, p) in [
        ("image", Some(&a.image)),
        ("mapfile", a.map.as_ref()),
        ("layout", a.layout.as_ref()),
    ] {
        let Some(p) = p else { continue };
        if target.is_some() && std::fs::canonicalize(p).ok() == target {
            return Some(format!(
                "refusing to extract into {}: it is the {what}",
                out.display()
            ));
        }
    }
    if let Ok(m) = std::fs::metadata(out) {
        if !m.is_dir() {
            return Some(format!("{} exists and is not a directory", out.display()));
        }
    }
    None
}

fn run_extract(a: &DiscArgs) -> Done {
    let Some(out) = a.out.as_deref() else {
        return usage("disc extract: missing -o <DIR>");
    };
    if let Some(e) = refuse_output(a, out) {
        return Done::fail(e);
    }
    let Loaded {
        mut src, report: r, ..
    } = match load(a) {
        Ok(x) => x,
        Err(e) => return Done::fail(e),
    };
    if r.listing.is_none() {
        return Done::fail("no readable file system in the image; nothing extracted");
    }
    let opts = ExtractOptions {
        include_damaged: a.include_damaged,
        force: a.force,
    };
    let mut xa =
        |img: &mut DiscImage<Src>, e: &Entry, w: &mut dyn std::io::Write| match img.inner_mut() {
            Src::Raw(v) => write_xa_file(v, e, w),
            Src::Plain(_) | Src::User(_) => Err("CD-ROM XA file without a raw image".to_string()),
        };
    let x = match extract_with(&mut src.img, &r, out, opts, Some(&mut xa)) {
        Ok(x) => x,
        Err(e) => return Done::fail(format!("cannot create {}: {e}", out.display())),
    };
    let code = if x.errors.is_empty() { 0 } else { 1 };
    let text = if a.json {
        to_json(&ExtractOutput {
            tool: TOOL,
            version: VERSION,
            command: "disc extract",
            image: a.image.display().to_string(),
            mapfile: a.map.as_ref().map(|m| m.display().to_string()),
            output: out.display().to_string(),
            listing: r.listing,
            summary: &r.summary,
            extract: &x,
        })
    } else {
        let mut o = String::new();
        let damaged = x.written.iter().filter(|w| w.damaged).count();
        let _ = writeln!(
            o,
            "Extracted {} file(s), {}, into {} ({} director(ies)){}",
            x.written.len(),
            human_bytes(x.bytes_written),
            out.display(),
            x.directories,
            if damaged > 0 {
                format!(
                    "; {damaged} damaged file(s) written with zero-filled holes and a \
                     .damage.json sidecar"
                )
            } else {
                String::new()
            }
        );
        for s in &x.skipped {
            let _ = writeln!(o, "skipped  {}: {}", s.path, s.reason);
        }
        for s in &x.errors {
            let _ = writeln!(o, "FAILED   {}: {}", s.path, s.reason);
        }
        o.push_str(&summary_line(&r.summary));
        o
    };
    Done {
        out: text,
        err: String::new(),
        code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use drivesalvage_discfs::testkit::{build, noise, Spec, TestFile, Udf};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn disc() -> drivesalvage_discfs::testkit::Built {
        build(&Spec {
            files: vec![
                TestFile::new("Setup.exe", noise(1, 20 * 2048)),
                TestFile::new("data/readme.txt", noise(2, 300)),
            ],
            joliet: true,
            udf: Some(Udf::V102),
            ..Spec::default()
        })
    }

    #[test]
    fn parses_arguments() {
        let a = parse(&s(&[
            "files",
            "x.iso",
            "--map=x.map",
            "--json",
            "--offset",
            "0x800",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(a.image, PathBuf::from("x.iso"));
        assert_eq!(a.map, Some(PathBuf::from("x.map")));
        assert!(a.json && !a.extract);
        assert_eq!(a.offset, 0x800);
        let a = parse(&s(&[
            "extract",
            "--include-damaged",
            "x.iso",
            "-o",
            "out",
            "--force",
            "--view",
            "iso",
        ]))
        .unwrap()
        .unwrap();
        assert!(a.extract && a.include_damaged && a.force);
        assert_eq!(a.view, View::Iso);
        assert_eq!(a.out, Some(PathBuf::from("out")));
        assert_eq!(parse(&s(&["files", "--help"])), Ok(None));
        for (bad, msg) in [
            (vec![], "missing subcommand"),
            (vec!["burn"], "unknown subcommand"),
            (vec!["files"], "missing <IMAGE>"),
            (vec!["files", "a", "b"], "only one"),
            (vec!["files", "a", "--force"], "unknown option"),
            (vec!["files", "a", "--map"], "needs a value"),
            (vec!["files", "a", "--json=1"], "takes no value"),
            (vec!["files", "a", "--view", "xyz"], "unknown --view"),
            (vec!["files", "a", "--scan", "xyz"], "unknown --scan"),
            (vec!["files", "a", "--session", "0"], "not a session number"),
            (
                vec!["files", "a", "--session", "2", "--session-start", "5"],
                "not both",
            ),
            (vec!["sessions", "a", "--view", "iso"], "unknown option"),
            (vec!["extract", "a"], "missing -o"),
        ] {
            let e = parse(&s(&bad)).unwrap_err();
            assert!(e.contains(msg), "{bad:?}: {e}");
        }
        assert_eq!(run(&s(&["files"])).code, 2);
        assert!(crate::args::HELP.contains("disc files"));
        assert!(crate::args::HELP.contains("disc extract"));
    }

    #[test]
    fn files_reports_damage_from_the_mapfile() {
        let t = TempDir::new("disc-files");
        let b = disc();
        let iso = t.join("disc.iso");
        std::fs::write(&iso, &b.image).unwrap();
        let first = b.data["/Setup.exe"][0].0;
        let bad = (first + 5) * SECTOR;
        let size = b.image.len() as u64;
        let map = t.join("disc.map");
        std::fs::write(
            &map,
            format!(
                "0 + 1\n0 {bad:#x} +\n{bad:#x} 0x1000 -\n{:#x} {:#x} +\n",
                bad + 0x1000,
                size - bad - 0x1000
            ),
        )
        .unwrap();
        let p = |x: &Path| x.to_str().unwrap().to_string();
        let d = run(&["files".into(), p(&iso), "--map".into(), p(&map)]);
        assert_eq!(d.code, 0, "{}", d.err);
        let o = &d.out;
        assert!(o.contains("UDF 1.02") && o.contains("(bridge disc)"), "{o}");
        assert!(o.contains("DAMAGED"), "{o}");
        assert!(o.contains("file bytes 10240..14336 (4096 bytes)"), "{o}");
        assert!(
            o.contains(&format!("disc sectors {}..={}", first + 5, first + 6)),
            "{o}"
        );
        assert!(
            o.contains("2 file(s)") && o.contains("1 intact, 1 damaged"),
            "{o}"
        );
        assert!(o.contains("2 file(s) in both, 2 agree"), "{o}");

        let d = run(&[
            "files".into(),
            p(&iso),
            "--map".into(),
            p(&map),
            "--json".into(),
        ]);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["command"], "disc files");
        let r = &v["report"];
        assert_eq!(r["listing"], "udf");
        assert_eq!(r["summary"]["damaged_files"], 1);
        let e = r["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == "/Setup.exe")
            .unwrap();
        assert_eq!(e["status"], "damaged");
        assert_eq!(e["bad_byte_ranges"][0]["start"], 10240);
        assert_eq!(e["extents"][0]["start_sector"], first);

        // Not a regular file / missing.
        assert_eq!(run(&["files".into(), p(t.path())]).code, 1);
    }

    /// A BIN/CUE (one MODE2/2352 track) of a disc whose `/MPEGAV/AVSEQ01.DAT`
    /// lies in 4 Form 2 sectors of `noise(9, ..)`.
    fn xa_cue(t: &TempDir) -> (PathBuf, Vec<u8>, u64) {
        use drivesalvage_discfs::testkit::{build, noise, Spec, TestFile};
        use drivesalvage_discfs::xa::{FORM2, RAW, SYNC};
        let b = build(&Spec {
            files: vec![
                TestFile::new("MPEGAV/AVSEQ01.DAT", vec![0u8; 4 * 2048]),
                TestFile::new("VCD/INFO.VCD", noise(5, 2048)),
            ],
            ..Spec::default()
        });
        let first = b.data["/MPEGAV/AVSEQ01.DAT"][0].0;
        let payload = noise(9, 4 * FORM2 as usize);
        let mut bin = Vec::new();
        for (i, s) in b.image.chunks(2048).enumerate() {
            let i = i as u64;
            let mut r = vec![0u8; RAW as usize];
            r[..12].copy_from_slice(&SYNC);
            r[15] = 2;
            if (first..first + 4).contains(&i) {
                r[18] = 0x20;
                r[22] = 0x20;
                let k = ((i - first) * FORM2) as usize;
                r[24..24 + FORM2 as usize].copy_from_slice(&payload[k..k + FORM2 as usize]);
            } else {
                r[24..24 + 2048].copy_from_slice(s);
            }
            bin.extend(r);
        }
        std::fs::write(t.join("vcd.bin"), &bin).unwrap();
        let cue = t.join("vcd.cue");
        std::fs::write(
            &cue,
            "FILE \"vcd.bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n",
        )
        .unwrap();
        (cue, payload, first)
    }

    #[test]
    fn xa_form2_files_from_a_cue_are_listed_and_extracted() {
        use drivesalvage_discfs::xa::{FORM2, RAW};
        let t = TempDir::new("disc-xa");
        let (cue, payload, first) = xa_cue(&t);
        let p = |x: &Path| x.to_str().unwrap().to_string();
        let d = run(&["files".into(), p(&cue)]);
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert!(d.out.contains("intact/XA"), "{}", d.out);
        assert!(d.out.contains("4 Form 2"), "{}", d.out);
        let d = run(&["files".into(), p(&cue), "--json".into()]);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["format"], "cue");
        assert_eq!(v["raw_sectors"]["form2"], 4);
        let e = v["report"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == "/MPEGAV/AVSEQ01.DAT")
            .unwrap();
        assert_eq!(e["status"], "intact");
        assert_eq!(e["size"], 4 * FORM2);
        assert_eq!(e["xa"]["form2_sectors"], 4);
        assert_eq!(e["extents"][0]["start_sector"], first);
        let out = t.join("out");
        let d = run(&["extract".into(), p(&cue), "-o".into(), p(&out)]);
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert_eq!(
            std::fs::read(out.join("MPEGAV/AVSEQ01.DAT")).unwrap(),
            payload
        );
        assert_eq!(
            std::fs::read(out.join("VCD/INFO.VCD")).unwrap(),
            drivesalvage_discfs::testkit::noise(5, 2048)
        );
        // The same disc converted to CHD, NRG and MDS: Form 2 sectors are read
        // through each format's raw sector source.
        let img = drivesalvage_formats::open(&cue).unwrap();
        for name in ["vcd.chd", "vcd.nrg", "vcd.mds"] {
            let o = t.join(name);
            drivesalvage_formats::convert(&img, &o, &Default::default()).unwrap();
            let d = run(&["files".into(), p(&o), "--json".into()]);
            assert_eq!(d.code, 0, "{name}: {}{}", d.out, d.err);
            let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
            assert_eq!(v["raw_sectors"]["form2"], 4, "{name}: {}", d.out);
            let out = t.join(format!("out-{name}").as_str());
            let d = run(&["extract".into(), p(&o), "-o".into(), p(&out)]);
            assert_eq!(d.code, 0, "{name}: {}{}", d.out, d.err);
            assert_eq!(
                std::fs::read(out.join("MPEGAV/AVSEQ01.DAT")).unwrap(),
                payload,
                "{name}"
            );
        }
        // The same BIN bare, with a mapfile losing one Form 2 sector.
        let bin = t.join("vcd.bin");
        let len = std::fs::metadata(&bin).unwrap().len();
        let hole = (first + 1) * RAW;
        let map = t.join("vcd.map");
        std::fs::write(
            &map,
            format!(
                "0 + 1\n0 {hole:#x} +\n{hole:#x} {RAW:#x} -\n{:#x} {:#x} +\n",
                hole + RAW,
                len - hole - RAW
            ),
        )
        .unwrap();
        let out2 = t.join("out2");
        let d = run(&[
            "extract".into(),
            p(&bin),
            "--raw".into(),
            "--map".into(),
            p(&map),
            "-o".into(),
            p(&out2),
            "--include-damaged".into(),
        ]);
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        let got = std::fs::read(out2.join("MPEGAV/AVSEQ01.DAT")).unwrap();
        let f2 = FORM2 as usize;
        assert_eq!(&got[..f2], &payload[..f2]);
        assert!(got[f2..2 * f2].iter().all(|&x| x == 0));
        assert_eq!(&got[2 * f2..], &payload[2 * f2..]);
        assert!(out2.join("MPEGAV/AVSEQ01.DAT.damage.json").is_file());
    }

    #[test]
    fn extract_refuses_the_image_and_writes_files() {
        let t = TempDir::new("disc-extract");
        let b = disc();
        let iso = t.join("disc.iso");
        std::fs::write(&iso, &b.image).unwrap();
        let p = |x: &Path| x.to_str().unwrap().to_string();
        let d = run(&["extract".into(), p(&iso), "-o".into(), p(&iso)]);
        assert_eq!(d.code, 1);
        assert!(d.err.contains("it is the image"), "{}", d.err);
        assert_eq!(std::fs::read(&iso).unwrap(), b.image);

        let out = t.join("out");
        let d = run(&["extract".into(), p(&iso), "-o".into(), p(&out)]);
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert!(d.out.contains("Extracted 2 file(s)"), "{}", d.out);
        assert_eq!(
            std::fs::read(out.join("Setup.exe")).unwrap(),
            noise(1, 20 * 2048)
        );
        assert_eq!(
            std::fs::read(out.join("data/readme.txt")).unwrap(),
            noise(2, 300)
        );
        // Again: nothing is overwritten, exit 1.
        let d = run(&[
            "extract".into(),
            p(&iso),
            "-o".into(),
            p(&out),
            "--json".into(),
        ]);
        assert_eq!(d.code, 1);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["extract"]["errors"].as_array().unwrap().len(), 2);
        assert_eq!(std::fs::read(&iso).unwrap(), b.image);
    }
    #[test]
    fn files_and_extract_read_disc_image_formats() {
        let t = TempDir::new("disc-containers");
        let b = disc();
        let iso = t.join("disc.iso");
        std::fs::write(&iso, &b.image).unwrap();
        let p = |x: &Path| x.to_str().unwrap().to_string();
        let img = drivesalvage_formats::open(&iso).unwrap();
        for name in ["disc.cue", "disc.chd", "cd.mds", "disc.nrg", "disc.ccd"] {
            let o = t.join(name);
            let mut opts = drivesalvage_formats::ConvertOptions::default();
            if name == "cd.mds" {
                // A CD-sized ISO goes to MDS as a raw Mode 1 track.
                opts.target = Some(drivesalvage_formats::Target::Mds);
            }
            drivesalvage_formats::convert(&img, &o, &opts).unwrap();
            let d = run(&["files".into(), p(&o), "--json".into()]);
            assert_eq!(d.code, 0, "{name}: {}{}", d.out, d.err);
            let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
            assert_eq!(
                v["report"]["summary"]["intact_files"], 2,
                "{name}: {}",
                d.out
            );
            let out = t.join(&format!("out-{name}"));
            let d = run(&["extract".into(), p(&o), "-o".into(), p(&out)]);
            assert_eq!(d.code, 0, "{name}: {}{}", d.out, d.err);
            assert_eq!(
                std::fs::read(out.join("Setup.exe")).unwrap(),
                noise(1, 20 * 2048),
                "{name}"
            );
            // A mapfile belongs to a plain image, not to a disc image format.
            let d = run(&["files".into(), p(&o), "--map".into(), "x.map".into()]);
            assert_eq!(d.code, 1);
            assert!(d.err.contains("--map and --offset"), "{}", d.err);
        }
    }
}
