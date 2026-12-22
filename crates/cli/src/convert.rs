// SPDX-License-Identifier: GPL-3.0-or-later
//! `inspect` and `convert`: disc image layouts, verification, and conversion
//! between CUE/BIN, ISO, CloneCD, CHD, MDS/MDF and NRG (CDI read) with a report of every lossy step.
//!
//! Provenance: original code over `drivesalvage-formats` (written from the public
//! cue sheet, CloneCD and ECMA-130 descriptions cited there). Inputs are `stat`ed
//! and must be regular files; they are opened read-only. Outputs never replace an
//! input and never an existing file without `--force`.

use std::fmt::Write as _;
use std::path::PathBuf;

use serde::Serialize;

use crate::{to_json, Done, TOOL, VERSION};
use drivesalvage_formats::inspect::InspectReport;
use drivesalvage_formats::{
    convert, inspect, open, ConvertOptions, ConvertReport, DiscType, Flags, Target,
};

/// Parsed `inspect` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectArgs {
    pub image: PathBuf,
    pub verify: bool,
    pub json: bool,
}

/// Parsed `convert` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertArgs {
    pub input: PathBuf,
    pub output: PathBuf,
    pub options: ConvertOptions,
    pub json: bool,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{}", msg.into(), crate::args::HELP),
        code: 2,
    }
}

/// Splits `args` into (flag, inline value) pairs and positionals; calls `on_flag`
/// for each flag with a function that fetches its value.
pub(crate) fn scan(
    cmd: &str,
    args: &[String],
    mut on_flag: impl FnMut(&str, &mut dyn FnMut() -> Result<String, String>) -> Result<bool, String>,
) -> Result<Option<Vec<String>>, String> {
    let mut it = args.iter();
    let mut pos = Vec::new();
    let mut only_positional = false;
    while let Some(w) = it.next() {
        if only_positional || !w.starts_with('-') || w == "-" {
            pos.push(w.clone());
            continue;
        }
        if w == "--" {
            only_positional = true;
            continue;
        }
        if w == "-h" || w == "--help" {
            return Ok(None);
        }
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v.to_string())),
            _ => (w.as_str(), None),
        };
        let mut taken = false;
        let mut value = || -> Result<String, String> {
            taken = true;
            match &inline {
                Some(v) => Ok(v.clone()),
                None => it
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{flag} needs a value")),
            }
        };
        if !on_flag(flag, &mut value)? {
            return Err(format!("{cmd}: unknown option '{flag}'"));
        }
        if inline.is_some() && !taken {
            return Err(format!("{flag} takes no value"));
        }
    }
    Ok(Some(pos))
}

/// Parses the words after `inspect`. `Ok(None)` means help.
pub fn parse_inspect(args: &[String]) -> Result<Option<InspectArgs>, String> {
    let (mut verify, mut json) = (false, false);
    let pos = scan("inspect", args, |f, _| {
        match f {
            "--verify" => verify = true,
            "--json" => json = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let Some(pos) = pos else { return Ok(None) };
    match pos.as_slice() {
        [image] => Ok(Some(InspectArgs {
            image: image.into(),
            verify,
            json,
        })),
        [] => Err("inspect: missing <IMAGE>".into()),
        _ => Err("inspect: only one <IMAGE> may be given".into()),
    }
}

/// Parses the words after `convert`. `Ok(None)` means help.
pub fn parse_convert(args: &[String]) -> Result<Option<ConvertArgs>, String> {
    let mut options = ConvertOptions::default();
    let mut json = false;
    let pos = scan("convert", args, |f, value| {
        match f {
            "--to" => {
                let v = value()?;
                options.target = Some(Target::from_name(&v).ok_or_else(|| {
                    format!(
                        "unknown --to '{v}' (expected cue, iso, ccd, raw, chd, chd-cd, \
                         chd-dvd, mds or nrg)"
                    )
                })?);
            }
            "--repair" => options.repair = true,
            "--force" => options.force = true,
            "--multi-bin" => options.multi_bin = true,
            "--keep-protection-data" => options.keep_protection_data = true,
            "--json" => json = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let Some(pos) = pos else { return Ok(None) };
    match pos.as_slice() {
        [input, output] => Ok(Some(ConvertArgs {
            input: input.into(),
            output: output.into(),
            options,
            json,
        })),
        [] => Err("convert: missing <IN> <OUT>".into()),
        [_] => Err("convert: missing <OUT>".into()),
        _ => Err("convert: too many arguments (expected <IN> <OUT>)".into()),
    }
}

#[derive(Serialize)]
struct Envelope<'a, T: Serialize> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    result: &'a T,
}

fn flags_text(f: Flags) -> String {
    let mut v = Vec::new();
    for (on, w) in [
        (f.dcp, "DCP"),
        (f.four_channel, "4CH"),
        (f.pre_emphasis, "PRE"),
        (f.scms, "SCMS"),
    ] {
        if on {
            v.push(w);
        }
    }
    v.join(" ")
}

fn render_inspect(r: &InspectReport) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "{:<14}{} ({})", "Image:", r.path, r.format.name());
    let sessions: Vec<String> = r
        .sessions
        .iter()
        .map(|(n, t)| {
            let name = match t {
                DiscType::CdDaOrCdRom => "CD-DA or CD-ROM",
                DiscType::CdI => "CD-I",
                DiscType::CdRomXa => "CD-ROM XA",
            };
            format!("{n}: {name}")
        })
        .collect();
    let _ = writeln!(o, "{:<14}{}", "Sessions:", sessions.join(", "));
    let _ = writeln!(o, "{:<14}LBA {}", "Lead-out:", r.leadout);
    if let Some(c) = &r.catalog {
        let _ = writeln!(o, "{:<14}{c}", "Catalog:");
    }
    if let Some(t) = &r.cdtext.title {
        let _ = writeln!(o, "{:<14}{t}", "Title:");
    }
    let _ = writeln!(
        o,
        "{:<14}{}",
        "Subchannel:",
        if r.subchannel { "stored" } else { "none" }
    );
    if r.toc_entries > 0 {
        let _ = writeln!(o, "{:<14}{} raw entries", "TOC:", r.toc_entries);
    }
    if let Some(c) = &r.container.chd {
        let codecs = if c.codecs.is_empty() {
            "uncompressed".to_string()
        } else {
            c.codecs.join(", ")
        };
        let _ = writeln!(
            o,
            "{:<14}v{} {:?}, {} hunks of {} bytes, {} bytes ({codecs})",
            "CHD:", c.version, c.medium, c.hunks, c.hunk_bytes, c.logical_bytes
        );
        if let Some(s) = &c.sha1 {
            let _ = writeln!(o, "{:<14}{s}", "CHD SHA-1:");
        }
        for m in &c.metadata {
            let _ = writeln!(o, "{:<14}{m}", "CHD meta:");
        }
    }
    if let Some(m) = r.container.mds_media_type {
        let _ = writeln!(o, "{:<14}{m:#06x}", "MDS media:");
    }
    if let Some(p) = &r.container.protection {
        let _ = writeln!(
            o,
            "{:<14}{} ({} bytes at {:#x}); kept as evidence, exported only with \
             convert --keep-protection-data",
            "Protection:", p.kind, p.len, p.offset
        );
        if !p.read_error_lbas.is_empty() {
            let _ = writeln!(
                o,
                "{:<14}{} recorded read-error LBAs",
                "",
                p.read_error_lbas.len()
            );
        }
    }
    let _ = writeln!(o, "Files:");
    for f in &r.files {
        let _ = writeln!(o, "  {:<40} {:<10} {} bytes", f.name, f.kind, f.bytes);
    }
    if r.missing_sectors > 0 {
        let _ = writeln!(
            o,
            "WARNING: {} sectors are missing from the files",
            r.missing_sectors
        );
    }
    let _ = writeln!(o, "Tracks:");
    let _ = writeln!(
        o,
        "  {:>2} {:>3} {:<11} {:>8} {:>8} {:>7}  flags / ISRC",
        "#", "ses", "type", "start", "length", "pregap"
    );
    for t in &r.tracks {
        let ty = t
            .cue_type
            .map(str::to_string)
            .unwrap_or_else(|| format!("{}/{:?}", t.mode.name(), t.format));
        let mut extra = flags_text(t.flags);
        if let Some(i) = &t.isrc {
            extra.push_str(&format!(" ISRC {i}"));
        }
        let pregap = if t.pregap_unstored > 0 {
            format!("{}*", t.pregap)
        } else {
            t.pregap.to_string()
        };
        let row = format!(
            "  {:>2} {:>3} {:<11} {:>8} {:>8} {:>7}  {}",
            t.number,
            t.session,
            ty,
            t.start,
            t.length,
            pregap,
            extra.trim()
        );
        let _ = writeln!(o, "{}", row.trim_end());
    }
    if r.tracks.iter().any(|t| t.pregap_unstored > 0) {
        let _ = writeln!(o, "  (* includes a pregap that no file stores)");
    }
    if let Some(v) = &r.verify {
        let _ = writeln!(o, "Verification:");
        for t in v {
            let mut parts = Vec::new();
            for (n, what) in [
                (t.verified, "verified"),
                (t.damaged, "DAMAGED"),
                (t.not_data, "NOT DATA"),
                (t.missing, "MISSING"),
                (t.unprotected, "unprotected (no EDC)"),
                (t.cooked, "2048-byte (no EDC/ECC stored)"),
                (t.audio, "audio (nothing to check)"),
                (t.unstored, "unstored gap"),
                (t.header_mismatch, "header address mismatch"),
            ] {
                if n > 0 {
                    parts.push(format!("{n} {what}"));
                }
            }
            let _ = writeln!(o, "  {:>2}: {}", t.number, parts.join(", "));
            if !t.bad_lbas.is_empty() {
                let l: Vec<String> = t.bad_lbas.iter().map(|x| x.to_string()).collect();
                let _ = writeln!(o, "      bad LBAs: {}", l.join(" "));
            }
            if let Some(s) = &t.sub {
                let _ = writeln!(
                    o,
                    "      subchannel: {} sectors, {} bad Q CRC, {} Q position mismatch",
                    s.sectors, s.q_crc_bad, s.q_position_mismatch
                );
            }
        }
    }
    if let Some(v) = &r.chd_verify {
        let _ = writeln!(o, "CHD verify:   {}", if v.ok { "OK" } else { "FAILED" });
        let _ = writeln!(
            o,
            "  data SHA-1  {} (recorded {})",
            v.raw_sha1,
            v.raw_sha1_recorded.as_deref().unwrap_or("none")
        );
        let _ = writeln!(
            o,
            "  SHA-1       {} (recorded {})",
            v.sha1,
            v.sha1_recorded.as_deref().unwrap_or("none")
        );
        if !v.bad_hunks.is_empty() {
            let l: Vec<String> = v.bad_hunks.iter().map(|x| x.to_string()).collect();
            let _ = writeln!(o, "  bad hunks: {}", l.join(" "));
        }
    }
    if !r.notes.is_empty() {
        let _ = writeln!(o, "Notes:");
        for n in &r.notes {
            let _ = writeln!(o, "  - {n}");
        }
    }
    o
}

fn render_convert(r: &ConvertReport) -> String {
    let mut o = String::new();
    let _ = writeln!(
        o,
        "Converted {} ({}) to {}: {} sectors in {} track(s)",
        r.input,
        r.input_format.name(),
        r.target.name(),
        r.sectors,
        r.tracks
    );
    let _ = writeln!(o, "Wrote:");
    for p in &r.outputs {
        let _ = writeln!(o, "  {p}");
    }
    if r.lossless {
        let _ = writeln!(o, "Lossless: nothing was dropped, generated or changed.");
    } else {
        let _ = writeln!(o, "LOSSY STEPS:");
        for l in &r.losses {
            let _ = writeln!(o, "  - [{}] {}", kind_name(l.kind), l.detail);
        }
    }
    if !r.notes.is_empty() {
        let _ = writeln!(o, "Notes:");
        for n in &r.notes {
            let _ = writeln!(o, "  - {n}");
        }
    }
    if r.has_bad_sectors() {
        let _ = writeln!(
            o,
            "The output was written but holds {} damaged and {} missing sector(s); exit \
             status 1.",
            r.damaged.count, r.missing.count
        );
    }
    o
}

fn kind_name(k: drivesalvage_formats::LossKind) -> String {
    serde_json::to_value(k)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{k:?}"))
}

fn run_inspect(a: &InspectArgs) -> Done {
    let img = match open(&a.image) {
        Ok(i) => i,
        Err(e) => return Done::fail(e.to_string()),
    };
    let r = match inspect(&img, a.verify) {
        Ok(r) => r,
        Err(e) => return Done::fail(e.to_string()),
    };
    // A container (DMG, VHD, VHDX, ISZ) gets its own section.
    let section = crate::imagetools::container_section(&a.image, a.verify);
    let out = match (&section, a.json) {
        (Some(c), true) => crate::imagetools::inspect_json(&r, c),
        (None, true) => to_json(&Envelope {
            tool: TOOL,
            version: VERSION,
            command: "inspect",
            result: &r,
        }),
        (Some(c), false) => crate::imagetools::render_section(c) + &render_inspect(&r),
        (None, false) => render_inspect(&r),
    };
    Done {
        out,
        err: String::new(),
        code: u8::from(r.has_problems() || section.is_some_and(|c| !c.ok())),
    }
}

fn run_convert(a: &ConvertArgs) -> Done {
    let img = match open(&a.input) {
        Ok(i) => i,
        Err(e) => return Done::fail(e.to_string()),
    };
    let r = match convert(&img, &a.output, &a.options) {
        Ok(r) => r,
        Err(e) => return Done::fail(e.to_string()),
    };
    let out = if a.json {
        to_json(&Envelope {
            tool: TOOL,
            version: VERSION,
            command: "convert",
            result: &r,
        })
    } else {
        render_convert(&r)
    };
    Done {
        out,
        err: String::new(),
        code: u8::from(r.has_bad_sectors()),
    }
}

/// `inspect ...`: parse and run.
pub fn inspect_cmd(args: &[String]) -> Done {
    match parse_inspect(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some(a)) => run_inspect(&a),
        Err(e) => usage(e),
    }
}

/// `convert ...`: parse and run.
pub fn convert_cmd(args: &[String]) -> Done {
    // `--to raw`: a container decoded to its plain image.
    if let Some(d) = crate::imagetools::convert_raw(args) {
        return d;
    }
    match parse_convert(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some(a)) => run_convert(&a),
        Err(e) => usage(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_arguments() {
        assert_eq!(
            parse_inspect(&s(&["a.cue", "--verify", "--json"])),
            Ok(Some(InspectArgs {
                image: "a.cue".into(),
                verify: true,
                json: true
            }))
        );
        assert_eq!(parse_inspect(&s(&["-h"])), Ok(None));
        assert!(parse_inspect(&s(&[])).unwrap_err().contains("missing"));
        assert!(parse_inspect(&s(&["a", "b"]))
            .unwrap_err()
            .contains("only one"));
        assert!(parse_inspect(&s(&["a", "--repair"]))
            .unwrap_err()
            .contains("unknown option"));

        let c = parse_convert(&s(&[
            "in.cue",
            "--to=iso",
            "out",
            "--repair",
            "--force",
            "--multi-bin",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(c.options.target, Some(Target::Iso));
        assert!(c.options.repair && c.options.force && c.options.multi_bin && !c.json);
        assert_eq!((c.input, c.output), ("in.cue".into(), "out".into()));
        let c = parse_convert(&s(&["a", "b", "--to", "ccd", "--json"]))
            .unwrap()
            .unwrap();
        assert_eq!(c.options.target, Some(Target::Ccd));
        assert!(c.json);
        assert!(parse_convert(&s(&["a"]))
            .unwrap_err()
            .contains("missing <OUT>"));
        assert!(parse_convert(&s(&["a", "b", "c"]))
            .unwrap_err()
            .contains("too many"));
        let c = parse_convert(&s(&["a", "b", "--to", "chd", "--keep-protection-data"]))
            .unwrap()
            .unwrap();
        assert_eq!(c.options.target, Some(Target::Chd));
        assert!(c.options.keep_protection_data);
        assert!(parse_convert(&s(&["a", "b", "--to", "vhd"]))
            .unwrap_err()
            .contains("unknown --to"));
        assert!(parse_convert(&s(&["a", "b", "--to"]))
            .unwrap_err()
            .contains("needs a value"));
        assert!(parse_convert(&s(&["a", "b", "--force=yes"]))
            .unwrap_err()
            .contains("takes no value"));
        assert_eq!(
            parse_convert(&s(&["--", "-in.iso", "o.cue"]))
                .unwrap()
                .unwrap()
                .input,
            PathBuf::from("-in.iso")
        );
    }

    #[test]
    fn converts_and_inspects_an_iso() {
        let tmp = TempDir::new("formats");
        let iso: Vec<u8> = (0..20 * 2048u32).map(|i| (i * 7 % 251) as u8).collect();
        std::fs::write(tmp.join("a.iso"), &iso).unwrap();
        let p = |n: &str| tmp.join(n).display().to_string();

        let d = convert_cmd(&s(&[&p("a.iso"), &p("b.cue")]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert!(d.out.contains("LOSSY STEPS"), "{}", d.out);
        assert!(d.out.contains("raw_fields_generated"), "{}", d.out);

        let d = inspect_cmd(&s(&[&p("b.cue"), "--verify"]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert!(d.out.contains("MODE1/2352"), "{}", d.out);
        assert!(d.out.contains("20 verified"), "{}", d.out);

        let d = convert_cmd(&s(&[&p("b.cue"), &p("c.iso"), "--json"]));
        assert_eq!(d.code, 0, "{}", d.err);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["command"], "convert");
        assert_eq!(v["result"]["target"], "iso");
        assert_eq!(v["result"]["losses"][0]["kind"], "raw_fields_dropped");
        assert_eq!(std::fs::read(tmp.join("c.iso")).unwrap(), iso);

        // Never overwrites without --force; never the input.
        let d = convert_cmd(&s(&[&p("b.cue"), &p("c.iso")]));
        assert_eq!(d.code, 1);
        assert!(d.err.contains("already exists"), "{}", d.err);
        let d = convert_cmd(&s(&[&p("b.cue"), &p("b.bin"), "--to", "iso", "--force"]));
        assert_eq!(d.code, 1);
        assert!(d.err.contains("never written"), "{}", d.err);
        let d = inspect_cmd(&s(&["/dev/null"]));
        assert_eq!(d.code, 1);
        assert!(d.err.contains("not a regular file"), "{}", d.err);
        let d = convert_cmd(&s(&["x"]));
        assert_eq!(d.code, 2);
    }
}
