// SPDX-License-Identifier: GPL-3.0-or-later
//! `disc sessions`: every session of a multi-session disc image, its volume
//! descriptors and file tree, and the files only older sessions hold (deleted
//! or replaced later); with `-o DIR`, those files are copied out.
//!
//! Provenance: original code over `drivesalvage-discfs::session` (ECMA-119).

use std::fmt::Write as _;
use std::path::Path;

use serde::Serialize;

use drivesalvage_discfs::extract::{extract_entries, ExtractReport};
use drivesalvage_discfs::session::{analyze_sessions, Change, SessionsReport};
use drivesalvage_discfs::xa::write_xa_file;
use drivesalvage_discfs::{DiscImage, Entry, ExtractOptions, Source};
use drivesalvage_image::stats::human_bytes;

use crate::disc::{open_source, sessions_of, DiscArgs};
use crate::discsrc::Src;
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

#[derive(Serialize)]
struct Output<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mapfile: Option<String>,
    format: &'static str,
    report: &'a SessionsReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extract: Option<&'a ExtractReport>,
}

/// Analyse the sessions of `a.image` (library entry point for the app).
pub fn sessions(a: &DiscArgs) -> Result<(SessionsReport, &'static str), String> {
    let mut src = open_source(a)?;
    let (specs, from) = sessions_of(&mut src);
    Ok((analyze_sessions(&mut src.img, &specs, from), src.format))
}

/// The older files placed under `session-N/` for extraction.
fn older_entries(r: &SessionsReport) -> Vec<Entry> {
    r.older_files
        .iter()
        .map(|f| {
            let mut e = f.entry.clone();
            e.components.insert(0, format!("session-{}", f.session));
            e.path = drivesalvage_discfs::report::join_path(&e.components);
            e
        })
        .collect()
}

/// `disc sessions`.
pub fn run(a: &DiscArgs) -> Done {
    if let Some(out) = &a.out {
        if let Some(e) = crate::disc::refuse_output(a, out) {
            return Done::fail(e);
        }
    }
    let mut src = match open_source(a) {
        Ok(s) => s,
        Err(e) => return Done::fail(e),
    };
    let (specs, from) = sessions_of(&mut src);
    let r = analyze_sessions(&mut src.img, &specs, from);
    let mut x = None;
    if let Some(out) = &a.out {
        let entries = older_entries(&r);
        let opts = ExtractOptions {
            include_damaged: a.include_damaged,
            force: a.force,
        };
        let mut xa = |img: &mut DiscImage<Src>, e: &Entry, w: &mut dyn std::io::Write| match img
            .inner_mut()
        {
            Src::Raw(v) => write_xa_file(v, e, w),
            Src::Plain(_) | Src::User(_) => Err("CD-ROM XA file without a raw image".to_string()),
        };
        match extract_entries(&mut src.img, &entries, out, opts, Some(&mut xa)) {
            Ok(rep) => x = Some(rep),
            Err(e) => return Done::fail(format!("cannot create {}: {e}", out.display())),
        }
    }
    let failed = x.as_ref().is_some_and(|x| !x.errors.is_empty());
    let code = if r.sessions.iter().any(|s| s.listing.is_some()) && !failed {
        0
    } else {
        1
    };
    let out = if a.json {
        to_json(&Output {
            tool: TOOL,
            version: VERSION,
            command: "disc sessions",
            image: a.image.display().to_string(),
            mapfile: a.map.as_ref().map(|m| m.display().to_string()),
            format: src.format,
            report: &r,
            output: a.out.as_ref().map(|o| o.display().to_string()),
            extract: x.as_ref(),
        })
    } else {
        render(a, &r, x.as_ref(), a.out.as_deref())
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

fn render(
    a: &DiscArgs,
    r: &SessionsReport,
    x: Option<&ExtractReport>,
    out: Option<&Path>,
) -> String {
    let mut o = String::new();
    line(&mut o, "Image", a.image.display().to_string());
    line(
        &mut o,
        "Sessions",
        format!(
            "{} (from {})",
            r.sessions.len(),
            if r.layout_source == "layout" {
                "the disc layout"
            } else {
                "a scan for volume descriptor sets"
            }
        ),
    );
    for s in &r.sessions {
        let _ = writeln!(
            o,
            "\nSession {}: sectors {}..{}, volume descriptors at {}",
            s.spec.number,
            s.spec.start,
            s.spec.end.map_or("?".to_string(), |e| e.to_string()),
            s.vds_sector
        );
        if let Some(i) = &s.iso9660 {
            let _ = writeln!(
                o,
                "  volume '{}', {} blocks{}{}",
                i.volume_id.as_deref().unwrap_or(""),
                i.volume_blocks.unwrap_or(0),
                i.joliet_level
                    .map_or(String::new(), |l| format!(", Joliet level {l}")),
                if i.rock_ridge { ", Rock Ridge" } else { "" }
            );
        }
        let m = &s.summary;
        let _ = writeln!(
            o,
            "  {}: {} file(s), {}: {} intact, {} damaged, {} unknown",
            s.listing.map_or("no readable tree", Source::name),
            m.files,
            human_bytes(m.total_bytes),
            m.intact_files,
            m.damaged_files,
            m.unknown_files
        );
    }
    if r.older_files.is_empty() {
        o.push_str("\nNo files only in older sessions.\n");
    } else {
        let _ = writeln!(
            o,
            "\nFiles only in older sessions ({}):\n{:<9} {:<8} {:>10} {:<8}  PATH",
            r.older_files.len(),
            "CHANGE",
            "SESSION",
            "SIZE",
            "STATUS"
        );
        for f in &r.older_files {
            let _ = writeln!(
                o,
                "{:<9} {:<8} {:>10} {:<8}  {}",
                match f.change {
                    Change::Deleted => "deleted",
                    Change::Replaced => "replaced",
                },
                f.session,
                f.entry.size.map_or("-".into(), human_bytes),
                f.entry.status.label(),
                f.entry.path
            );
        }
        if x.is_none() {
            o.push_str("Copy them out with -o DIR (into DIR/session-N/...).\n");
        }
    }
    if let (Some(x), Some(out)) = (x, out) {
        let _ = writeln!(
            o,
            "\nExtracted {} file(s), {}, into {}",
            x.written.len(),
            human_bytes(x.bytes_written),
            out.display()
        );
        for s in &x.skipped {
            let _ = writeln!(o, "skipped  {}: {}", s.path, s.reason);
        }
        for s in &x.errors {
            let _ = writeln!(o, "FAILED   {}: {}", s.path, s.reason);
        }
    }
    if !r.issues.is_empty() {
        let _ = writeln!(o, "\nIssues ({}):", r.issues.len());
        for i in r.issues.iter().take(40) {
            let _ = writeln!(o, "  {:<10} {}", i.area, i.message);
        }
    }
    o
}
