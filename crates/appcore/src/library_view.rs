// SPDX-License-Identifier: GPL-3.0-or-later
//! The Disc library page's catalogue view (docs/ARCHIVE.md): each disc's
//! bit-rot check status from its last library check, the library's check
//! summary, and catalogue search as entry positions. No toolkit code here.
//!
//! Provenance: original code over the archive crate (`check`, `search`).

use std::collections::BTreeMap;
use std::path::Path;

use drivesalvage_archive::check::{self, LastCheck};
use drivesalvage_archive::{search, Entry, Library};
use jiff::Timestamp;

use crate::library_check::DUE_DAYS;
use crate::Result;

/// A disc's check status for the catalogue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLine {
    pub text: String,
    /// Not checked in the last [`DUE_DAYS`] days (or never).
    pub due: bool,
    /// The last check found changed, missing or unreadable files.
    pub problem: bool,
}

fn days_since(time: &str, now: Timestamp) -> Option<i64> {
    let t: Timestamp = time.parse().ok()?;
    Some(now.duration_since(t).as_secs().max(0) / 86_400)
}

fn ago(days: i64) -> String {
    match days {
        0 => "today".into(),
        1 => "yesterday".into(),
        d => format!("{d} days ago"),
    }
}

/// The status line of one disc's last check (`None`: never checked).
pub fn check_line(c: Option<&LastCheck>, now: Timestamp) -> CheckLine {
    let Some(c) = c else {
        return CheckLine {
            text: "never checked for bit rot".into(),
            due: true,
            problem: false,
        };
    };
    let days = days_since(&c.time, now);
    let when = days.map_or_else(|| "checked".to_owned(), |d| format!("checked {}", ago(d)));
    let due = days.is_none_or(|d| d >= DUE_DAYS as i64);
    if c.ok {
        return CheckLine {
            text: format!("{when}: all {} files intact", c.files),
            due,
            problem: false,
        };
    }
    let mut p = Vec::new();
    for (n, what) in [
        (c.changed, "changed"),
        (c.missing, "missing"),
        (c.unreadable, "unreadable"),
    ] {
        if n > 0 {
            p.push(format!("{n} {what}"));
        }
    }
    CheckLine {
        text: format!("{when}: {}", p.join(", ")),
        due,
        problem: true,
    }
}

/// The library's check status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckSummary {
    pub discs: usize,
    pub never: usize,
    /// Due again (including never checked).
    pub due: usize,
    /// Discs whose last check found problems.
    pub problems: usize,
    /// The newest check (RFC 3339).
    pub newest: Option<String>,
}

impl CheckSummary {
    pub fn new(entries: &[Entry], checks: &BTreeMap<String, LastCheck>, now: Timestamp) -> Self {
        let mut s = CheckSummary {
            discs: entries.len(),
            ..CheckSummary::default()
        };
        for e in entries {
            let c = checks.get(&e.record.id);
            let l = check_line(c, now);
            s.never += usize::from(c.is_none());
            s.due += usize::from(l.due);
            s.problems += usize::from(l.problem);
            if let Some(c) = c {
                if s.newest.as_deref().is_none_or(|n| c.time.as_str() > n) {
                    s.newest = Some(c.time.clone());
                }
            }
        }
        s
    }

    /// "12 discs · 3 due for a check (1 never checked) · 1 with problems".
    pub fn text(&self) -> String {
        if self.discs == 0 {
            return "No discs in the library yet".into();
        }
        let mut p = vec![format!(
            "{} disc{}",
            self.discs,
            if self.discs == 1 { "" } else { "s" }
        )];
        p.push(match (self.due, self.never) {
            (0, _) => "every disc checked in the last 30 days".into(),
            (d, 0) => format!("{d} due for a check"),
            (d, n) => format!("{d} due for a check ({n} never checked)"),
        });
        if self.problems > 0 {
            p.push(format!("{} with problems at the last check", self.problems));
        }
        p.join(" · ")
    }
}

/// Every disc's last check of the library at `root`.
pub fn last_checks(root: &Path) -> Result<BTreeMap<String, LastCheck>> {
    check::last_checks(&Library::open(root, false)?)
}

/// The positions in `entries` of the discs matching `query` (every word,
/// in names, labels, notes and file names); all for an empty query.
pub fn search(entries: &[Entry], query: &str) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_owned).collect();
    if words.is_empty() {
        return (0..entries.len()).collect();
    }
    let hits = search::search(entries, &words, None);
    let mut v: Vec<usize> = hits
        .iter()
        .filter_map(|h| entries.iter().position(|e| e.record.id == h.id))
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(time: &str, ok: bool) -> LastCheck {
        serde_json::from_value(serde_json::json!({
            "format": 1, "time": time, "ok": ok, "files": 10, "bytes": 100,
            "changed": if ok { 0 } else { 2 }, "missing": 0, "unreadable": 0
        }))
        .unwrap()
    }

    #[test]
    fn check_lines_and_summary() {
        let now: Timestamp = "2026-12-23T00:00:00Z".parse().unwrap();
        let l = check_line(None, now);
        assert!(l.due && !l.problem);
        let l = check_line(Some(&check("2026-12-22T10:00:00Z", true)), now);
        assert_eq!(l.text, "checked today: all 10 files intact");
        assert!(!l.due);
        let l = check_line(Some(&check("2026-10-01T10:00:00Z", false)), now);
        assert!(l.due && l.problem, "{l:?}");
        assert!(l.text.ends_with("2 changed"), "{}", l.text);
        let l = check_line(Some(&check("not a time", true)), now);
        assert!(l.due);
        assert_eq!(
            CheckSummary::default().text(),
            "No discs in the library yet"
        );
    }
}
