// SPDX-License-Identifier: GPL-3.0-or-later
//! Batch reports: what one `archive run` or `archive retry` did, kept in the
//! library (`LIB/batches/ID.json`, with a readable `ID.txt` and `ID.html`).
//!
//! A report names the batch (id, optional name and notes), its start and
//! end, the software version, the settings, every drive used (vendor, model,
//! firmware, serial when the drive reports one) and every disc with its
//! outcome, its image and the image's SHA-256. It is written when the batch
//! starts and again after every disc, so a batch cut off by a crash still
//! leaves a report (without an end time).
//!
//! Provenance: original code. HTML per the WHATWG HTML Living Standard (text
//! escaped with [`crate::export::esc`]).

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::export::esc;
use crate::fsutil::{read_json, write_atomic, write_json};
use crate::library::Library;
use crate::model::{Protection, State};
use crate::{clock, Result};

/// Format number of a report file.
pub const REPORT_FORMAT: u32 = 1;

/// What became of one disc of a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// Archived completely.
    Done,
    /// Read to the end, but unreadable sectors or damaged files remain (on
    /// the "needs another pass" list).
    DoneWithErrors,
    /// Not finished: the time budget ran out or the batch was stopped (on
    /// the "needs another pass" list; the project resumes).
    NeedsAnotherPass,
    /// The batch could not finish the disc (a read or export error).
    Failed,
    /// Not read because of the copy-protection policy (`--protection skip`).
    Refused,
    /// Already in the library, or being read in another drive of the batch.
    Duplicate,
    /// Not read for another reason (blank, unsupported, not on the retry
    /// list).
    Skipped,
}

impl Outcome {
    pub const ALL: [Outcome; 7] = [
        Outcome::Done,
        Outcome::DoneWithErrors,
        Outcome::NeedsAnotherPass,
        Outcome::Failed,
        Outcome::Refused,
        Outcome::Duplicate,
        Outcome::Skipped,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Outcome::Done => "done",
            Outcome::DoneWithErrors => "done-with-errors",
            Outcome::NeedsAnotherPass => "needs-another-pass",
            Outcome::Failed => "failed",
            Outcome::Refused => "refused",
            Outcome::Duplicate => "duplicate",
            Outcome::Skipped => "skipped",
        }
    }

    /// In plain words, for headings.
    pub fn describe(self) -> &'static str {
        match self {
            Outcome::Done => "Done",
            Outcome::DoneWithErrors => "Done with errors",
            Outcome::NeedsAnotherPass => "Needs another pass",
            Outcome::Failed => "Failed",
            Outcome::Refused => "Refused (copy protection)",
            Outcome::Duplicate => "Skipped as duplicates",
            Outcome::Skipped => "Skipped",
        }
    }

    /// The outcome of an archived disc in `state`.
    pub fn of_state(state: State) -> Outcome {
        match state {
            State::Complete => Outcome::Done,
            State::Damaged => Outcome::DoneWithErrors,
            State::Interrupted => Outcome::NeedsAnotherPass,
        }
    }
}

/// How many discs ended each way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counts {
    pub done: u32,
    pub done_with_errors: u32,
    pub needs_another_pass: u32,
    pub failed: u32,
    pub refused: u32,
    pub duplicates: u32,
    pub skipped: u32,
}

impl Counts {
    pub fn add(&mut self, o: Outcome) {
        *self.slot(o) += 1;
    }

    pub fn get(&self, o: Outcome) -> u32 {
        let mut c = *self;
        *c.slot(o)
    }

    fn slot(&mut self, o: Outcome) -> &mut u32 {
        match o {
            Outcome::Done => &mut self.done,
            Outcome::DoneWithErrors => &mut self.done_with_errors,
            Outcome::NeedsAnotherPass => &mut self.needs_another_pass,
            Outcome::Failed => &mut self.failed,
            Outcome::Refused => &mut self.refused,
            Outcome::Duplicate => &mut self.duplicates,
            Outcome::Skipped => &mut self.skipped,
        }
    }

    pub fn total(&self) -> u32 {
        Outcome::ALL.iter().map(|o| self.get(*o)).sum()
    }
}

/// A drive the batch used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveUsed {
    /// The device path given (`/dev/sr0`).
    pub path: String,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub model: String,
    /// The firmware revision (INQUIRY product revision level).
    #[serde(default)]
    pub firmware: String,
    /// The unit serial number (INQUIRY VPD page 80h), when the drive has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Discs this drive took (every outcome).
    #[serde(default)]
    pub discs: u32,
    /// Why the drive stopped early and needs a person (too many failures in
    /// a row, the drive stopped answering).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<String>,
}

impl DriveUsed {
    /// "PIONEER BD-RW BDR-209 1.10 (SN 123)", or the path when the drive was
    /// never identified.
    pub fn name(&self) -> String {
        let mut s = [&self.vendor, &self.model, &self.firmware]
            .iter()
            .map(|x| x.trim())
            .filter(|x| !x.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if s.is_empty() {
            return self.path.clone();
        }
        if let Some(sn) = self.serial.as_deref().filter(|s| !s.trim().is_empty()) {
            let _ = write!(s, " (serial {})", sn.trim());
        }
        s
    }
}

/// One disc of a batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportDisc {
    pub outcome: Outcome,
    /// When the disc was taken (RFC 3339).
    pub time: String,
    /// The drive's path.
    pub drive: String,
    /// The disc's catalogue id (also for a duplicate or refused disc: the
    /// id it has or would have).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub label: String,
    /// The disc folder, relative to the library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<State>,
    /// The result in plain words, or why it was not read.
    pub text: String,
    /// The image file (relative to the disc folder's export).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_sha256: Option<String>,
    /// The disc in the library it matched (duplicates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protection: Option<Protection>,
    /// Seconds from taking the disc to its end.
    #[serde(default)]
    pub seconds: f64,
}

/// A batch report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchReport {
    pub format: u32,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// `run` or `retry`.
    pub kind: String,
    /// The preset the settings came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub started: String,
    /// When it ended; absent while it runs (or when it was cut off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// Why it ended ("no new disc arrived", "stopped", "10 discs done", ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `drivesalvage 1.2.3`.
    pub software: String,
    /// The batch's settings (passes, read options, minutes, duplicates,
    /// limits, protection policy, ...).
    #[serde(default)]
    pub settings: serde_json::Value,
    pub drives: Vec<DriveUsed>,
    pub discs: Vec<ReportDisc>,
    pub counts: Counts,
    /// The library's "needs another pass" list when the batch ended.
    #[serde(default)]
    pub needs_another_pass: Vec<String>,
}

impl BatchReport {
    /// A new report for a batch starting now.
    pub fn new(id: String, kind: &str, software: String) -> BatchReport {
        BatchReport {
            format: REPORT_FORMAT,
            id,
            name: None,
            notes: None,
            kind: kind.to_owned(),
            preset: None,
            started: clock::now_rfc3339(),
            ended: None,
            reason: None,
            software,
            settings: serde_json::Value::Null,
            drives: Vec::new(),
            discs: Vec::new(),
            counts: Counts::default(),
            needs_another_pass: Vec::new(),
        }
    }

    /// Adds a disc and counts it.
    pub fn push(&mut self, d: ReportDisc) {
        self.counts.add(d.outcome);
        if let Some(x) = self.drives.iter_mut().find(|x| x.path == d.drive) {
            x.discs += 1;
        }
        self.discs.push(d);
    }

    /// The title to show: the name, else "Batch ID".
    pub fn title(&self) -> String {
        match &self.name {
            Some(n) if !n.trim().is_empty() => n.trim().to_owned(),
            _ => format!("Batch {}", self.id),
        }
    }

    /// "3 done, 1 done with errors, 2 skipped as duplicates".
    pub fn counts_line(&self) -> String {
        let parts: Vec<String> = Outcome::ALL
            .iter()
            .filter(|o| self.counts.get(**o) > 0)
            .map(|o| format!("{} {}", self.counts.get(*o), o.describe().to_lowercase()))
            .collect();
        if parts.is_empty() {
            "no discs".into()
        } else {
            parts.join(", ")
        }
    }
}

/// The report folder of a library.
pub fn dir(lib: &Library) -> PathBuf {
    lib.root().join("batches")
}

/// A new batch id: `YYYYMMDD-HHMMSS`, with `-2`, `-3`... when taken.
pub fn new_id(lib: &Library) -> String {
    let base = clock::stamp(&clock::now());
    let d = dir(lib);
    let taken = |id: &str| d.join(format!("{id}.json")).exists();
    if !taken(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|c| !taken(c))
        .unwrap_or(base)
}

/// Writes the report's JSON, text and HTML into `LIB/batches/`. Returns the
/// JSON's path.
pub fn save(lib: &Library, r: &BatchReport) -> Result<PathBuf> {
    let d = dir(lib);
    let json = d.join(format!("{}.json", r.id));
    write_json(&json, r)?;
    write_atomic(&d.join(format!("{}.txt", r.id)), text(r).as_bytes())?;
    write_atomic(&d.join(format!("{}.html", r.id)), html(r).as_bytes())?;
    Ok(json)
}

/// Every report, oldest first. Unreadable files are skipped.
pub fn list(lib: &Library) -> Result<Vec<BatchReport>> {
    let d = dir(lib);
    let mut v = Vec::new();
    if d.is_dir() {
        for e in fs::read_dir(&d).map_err(|e| format!("{}: {e}", d.display()))? {
            let p = e.map_err(|e| e.to_string())?.path();
            if p.extension().is_some_and(|x| x == "json") {
                if let Ok(r) = read_json::<BatchReport>(&p) {
                    v.push(r);
                }
            }
        }
    }
    v.sort_by(|a, b| a.started.cmp(&b.started).then(a.id.cmp(&b.id)));
    Ok(v)
}

/// The report with this id (a unique prefix is enough).
pub fn load(lib: &Library, id: &str) -> Result<BatchReport> {
    let exact = dir(lib).join(format!("{id}.json"));
    if !id.contains('/') && exact.is_file() {
        return read_json(&exact);
    }
    let hits: Vec<_> = list(lib)?
        .into_iter()
        .filter(|r| r.id.starts_with(id))
        .collect();
    match hits.len() {
        1 => Ok(hits.into_iter().next().unwrap_or_else(|| unreachable!())),
        0 => Err(format!("no batch {id} in {}", lib.root().display())),
        _ => Err(format!("{id} matches several batches; give more of the id")),
    }
}

fn seconds(s: f64) -> String {
    let s = s.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// The report as plain text.
pub fn text(r: &BatchReport) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "{}", r.title());
    let _ = writeln!(o, "{}", "=".repeat(r.title().chars().count()));
    let mut line = |k: &str, v: &str| {
        if !v.is_empty() {
            let _ = writeln!(o, "{k:<14}{v}");
        }
    };
    line("Batch", &r.id);
    line("Kind", &r.kind);
    line("Started", &r.started);
    line(
        "Ended",
        r.ended.as_deref().unwrap_or("(still running, or cut off)"),
    );
    line("Why", r.reason.as_deref().unwrap_or(""));
    line("Preset", r.preset.as_deref().unwrap_or(""));
    line("Software", &r.software);
    line("Result", &r.counts_line());
    if !r.needs_another_pass.is_empty() {
        line("Another pass", &r.needs_another_pass.join(", "));
    }
    if let Some(n) = &r.notes {
        let _ = writeln!(o, "\nNotes:\n{n}");
    }
    let _ = writeln!(o, "\nDrives:");
    for d in &r.drives {
        let _ = writeln!(
            o,
            "  {}  {}  {} disc(s){}",
            d.path,
            d.name(),
            d.discs,
            d.attention
                .as_ref()
                .map(|a| format!("  NEEDS ATTENTION: {a}"))
                .unwrap_or_default()
        );
    }
    for out in Outcome::ALL {
        let discs: Vec<&ReportDisc> = r.discs.iter().filter(|d| d.outcome == out).collect();
        if discs.is_empty() {
            continue;
        }
        let _ = writeln!(o, "\n{} ({}):", out.describe(), discs.len());
        for d in discs {
            let _ = writeln!(
                o,
                "  {}  {:<24} {}  {}  {}",
                d.id.as_deref().unwrap_or("-"),
                d.label,
                d.drive,
                seconds(d.seconds),
                d.text
            );
            if let Some(h) = &d.image_sha256 {
                let _ = writeln!(o, "      SHA-256 {h}  {}", d.image.as_deref().unwrap_or(""));
            }
            if let Some(p) = &d.protection {
                let _ = writeln!(o, "      {}: {}", p.line(), p.how);
            }
        }
    }
    o
}

const STYLE: &str = "body{font:15px/1.45 system-ui,sans-serif;margin:2em auto;max-width:72em;padding:0 1em;color:#222}\
h1{font-size:1.5em}h2{font-size:1.15em;margin-top:1.6em}table{border-collapse:collapse;width:100%}\
td,th{text-align:left;padding:.3em .6em;border-bottom:1px solid #ddd;vertical-align:top}\
th{background:#f3f3f3}.mono{font-family:ui-monospace,monospace;font-size:.85em;word-break:break-all}\
.warn{color:#9a5b00}.bad{color:#b00020}.ok{color:#1b6e20}dl{display:grid;grid-template-columns:max-content auto;gap:.2em 1em}\
dt{font-weight:600}dd{margin:0}@media(prefers-color-scheme:dark){body{background:#1e1e1e;color:#ddd}th{background:#2c2c2c}td,th{border-color:#444}}\n";

/// The report as a self-contained HTML page (no scripts, no network).
pub fn html(r: &BatchReport) -> String {
    let mut h = String::new();
    let _ = write!(
        h,
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"generator\" content=\"drivesalvage archive\">\n<title>{}</title>\n\
         <style>\n{STYLE}</style>\n</head>\n<body>\n<h1>{}</h1>\n<dl>\n",
        esc(&r.title()),
        esc(&r.title())
    );
    let mut item = |k: &str, v: &str| {
        if !v.is_empty() {
            let _ = writeln!(h, "<dt>{}</dt><dd>{}</dd>", esc(k), esc(v));
        }
    };
    item("Batch", &r.id);
    item("Kind", &r.kind);
    item("Started", &r.started);
    item(
        "Ended",
        r.ended.as_deref().unwrap_or("still running, or cut off"),
    );
    item("Why it ended", r.reason.as_deref().unwrap_or(""));
    item("Preset", r.preset.as_deref().unwrap_or(""));
    item("Software", &r.software);
    item("Result", &r.counts_line());
    item("Needs another pass", &r.needs_another_pass.join(", "));
    item("Notes", r.notes.as_deref().unwrap_or(""));
    h.push_str("</dl>\n<h2>Drives</h2>\n<table>\n<tr><th>Device</th><th>Drive</th><th>Discs</th><th>State</th></tr>\n");
    for d in &r.drives {
        let _ = writeln!(
            h,
            "<tr><td class=\"mono\">{}</td><td>{}</td><td>{}</td><td{}>{}</td></tr>",
            esc(&d.path),
            esc(&d.name()),
            d.discs,
            if d.attention.is_some() {
                " class=\"warn\""
            } else {
                ""
            },
            esc(d.attention.as_deref().unwrap_or("fine"))
        );
    }
    h.push_str("</table>\n");
    for out in Outcome::ALL {
        let discs: Vec<&ReportDisc> = r.discs.iter().filter(|d| d.outcome == out).collect();
        if discs.is_empty() {
            continue;
        }
        let class = match out {
            Outcome::Done => "ok",
            Outcome::Failed => "bad",
            Outcome::DoneWithErrors | Outcome::NeedsAnotherPass | Outcome::Refused => "warn",
            Outcome::Duplicate | Outcome::Skipped => "",
        };
        let _ = writeln!(
            h,
            "<h2 class=\"{class}\">{} ({})</h2>\n<table>\n<tr><th>Disc</th><th>Drive</th><th>Time</th><th>Result</th><th>Image SHA-256</th></tr>",
            esc(out.describe()),
            discs.len()
        );
        for d in discs {
            let mut result = esc(&d.text);
            if let Some(p) = &d.protection {
                let _ = write!(result, "<br>{}: {}", esc(&p.line()), esc(&p.how));
            }
            let _ = writeln!(
                h,
                "<tr><td>{}<br><span class=\"mono\">{}</span></td><td class=\"mono\">{}</td><td>{}</td><td>{}</td><td class=\"mono\">{}{}</td></tr>",
                esc(&d.label),
                esc(d.id.as_deref().unwrap_or("")),
                esc(&d.drive),
                esc(&seconds(d.seconds)),
                result,
                esc(d.image_sha256.as_deref().unwrap_or("")),
                d.image
                    .as_deref()
                    .map(|i| format!("<br>{}", esc(i)))
                    .unwrap_or_default()
            );
        }
        h.push_str("</table>\n");
    }
    h.push_str("</body>\n</html>\n");
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProtectionStatus;

    fn disc(outcome: Outcome, label: &str) -> ReportDisc {
        ReportDisc {
            outcome,
            time: "2026-12-22T10:00:00+01:00".into(),
            drive: "/dev/sr1".into(),
            id: Some("0123456789ab".into()),
            label: label.into(),
            folder: None,
            state: None,
            text: "All 4 files intact <ok>".into(),
            image: Some("X.iso".into()),
            image_sha256: Some("ab".repeat(32)),
            matched: None,
            protection: Some(Protection {
                status: ProtectionStatus::Protected,
                system: Some("CSS/CPPM".into()),
                how: "READ DISC STRUCTURE copyright information".into(),
            }),
            seconds: 3723.0,
        }
    }

    #[test]
    fn report_round_trip_and_pages() {
        let d = std::env::temp_dir().join(format!("ds-arch-batch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let lib = Library::open(&d, true).unwrap();
        let id = new_id(&lib);
        let mut r = BatchReport::new(id.clone(), "run", "drivesalvage 0.0.0".into());
        r.name = Some("Box 3 <attic>".into());
        r.drives.push(DriveUsed {
            path: "/dev/sr1".into(),
            vendor: "DSTEST".into(),
            model: "Virtual".into(),
            firmware: "1.0".into(),
            serial: Some("S1".into()),
            discs: 0,
            attention: Some("3 failures in a row".into()),
        });
        r.push(disc(Outcome::Done, "HOLIDAY"));
        r.push(disc(Outcome::Refused, "FILM"));
        r.push(disc(Outcome::Duplicate, "HOLIDAY"));
        assert_eq!(r.counts.total(), 3);
        assert_eq!(r.drives[0].discs, 3);
        assert_eq!(
            r.counts_line(),
            "1 done, 1 refused (copy protection), 1 skipped as duplicates"
        );
        let p = save(&lib, &r).unwrap();
        assert!(p.is_file());
        let back = load(&lib, &id[..8]).unwrap();
        assert_eq!(back, r);
        assert_ne!(new_id(&lib), id, "a taken id is not reused");
        let t = text(&r);
        assert!(
            t.contains("NEEDS ATTENTION") && t.contains("1:02:03"),
            "{t}"
        );
        assert!(t.contains("DSTEST Virtual 1.0 (serial S1)"), "{t}");
        let h = html(&r);
        assert!(
            h.contains("Box 3 &lt;attic&gt;") && !h.contains("<attic>"),
            "{h}"
        );
        assert!(h.contains("&lt;ok&gt;"));
        assert_eq!(list(&lib).unwrap().len(), 1);
        assert!(load(&lib, "nope").is_err());
        // A broken file is skipped by the list.
        fs::write(dir(&lib).join("broken.json"), b"{").unwrap();
        assert_eq!(list(&lib).unwrap().len(), 1);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn outcomes_of_states() {
        assert_eq!(Outcome::of_state(State::Complete), Outcome::Done);
        assert_eq!(Outcome::of_state(State::Damaged), Outcome::DoneWithErrors);
        assert_eq!(
            Outcome::of_state(State::Interrupted),
            Outcome::NeedsAnotherPass
        );
        let mut c = Counts::default();
        for o in Outcome::ALL {
            c.add(o);
        }
        assert_eq!(c.total(), 7);
        assert_eq!(
            serde_json::to_value(Outcome::DoneWithErrors).unwrap(),
            "done-with-errors"
        );
    }
}
