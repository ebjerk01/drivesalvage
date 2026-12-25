// SPDX-License-Identifier: GPL-3.0-or-later
//! The Work log page's state machine, free of any toolkit: the job index
//! with search and filters, the selected job and its work log lines (with
//! an "only problems" switch and a search). The jobs and lines come from
//! appcore's `worklog` (the files every job writes).
//!
//! Provenance: original code; the feature set is that of the 1.0.0-rc2
//! desktop app's Work log page.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::worklog::{short_time, End, JobEntry, LogLine};

use crate::backup::Tone;
use crate::status::Status;

/// Which jobs the list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    /// Failed, cancelled or finished with damage.
    Problems,
    /// No end recorded: running, or the app stopped.
    Open,
}

impl Filter {
    pub const ALL: [Filter; 3] = [Filter::All, Filter::Problems, Filter::Open];

    pub fn title(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Problems => "Problems",
            Filter::Open => "Running",
        }
    }

    pub fn from_index(i: i32) -> Filter {
        Filter::ALL
            .get(usize::try_from(i).unwrap_or(0))
            .copied()
            .unwrap_or_default()
    }

    fn keeps(self, j: &JobEntry) -> bool {
        match self {
            Filter::All => true,
            Filter::Problems => {
                matches!(j.end, End::Failed(_) | End::Cancelled(_) | End::Damaged(_))
            }
            Filter::Open => j.end == End::Open,
        }
    }
}

/// The most lines of one work log kept on screen at once (the file has all).
pub const MAX_LINES: usize = 20_000;

/// A job's state in the app's one vocabulary: a job that lost anything is
/// "finished with damage", never complete.
pub fn end_status(e: &End) -> Status {
    match e {
        End::Open => Status::Working,
        End::Ok(_) => Status::Complete,
        End::Damaged(_) => Status::Damaged,
        End::Cancelled(_) => Status::Stopped,
        End::Failed(_) => Status::Failed,
    }
}

/// A job's end in plain words, with its tone (the tone of its state).
pub fn end_text(e: &End) -> (String, Tone) {
    let t = end_status(e).tone();
    match e {
        End::Open => ("running, or the app stopped".into(), t),
        End::Ok(r) | End::Damaged(r) | End::Cancelled(r) | End::Failed(r) => (first_line(r), t),
    }
}

/// The short status word of a job.
pub fn end_word(e: &End) -> &'static str {
    end_status(e).word()
}

fn first_line(s: &str) -> String {
    let l = s.lines().next().unwrap_or_default().trim();
    if l.is_empty() {
        "finished".into()
    } else {
        l.chars().take(300).collect()
    }
}

/// "Disc backup: HOLIDAY_2024".
pub fn job_title(j: &JobEntry) -> String {
    if j.label.trim().is_empty() {
        j.kind_title()
    } else {
        format!("{}: {}", j.kind_title(), j.label)
    }
}

/// Seconds between two RFC 3339 times, when both parse.
pub fn seconds_between(a: &str, b: &str) -> Option<f64> {
    let a: jiff::Timestamp = a.parse().ok()?;
    let b: jiff::Timestamp = b.parse().ok()?;
    let d = b.as_millisecond() - a.as_millisecond();
    (d >= 0).then_some(d as f64 / 1000.0)
}

#[derive(Debug, Clone, Default)]
pub struct WorkLog {
    /// Every job of the index, newest first.
    pub jobs: Vec<JobEntry>,
    /// Why the index could not be read.
    pub error: Option<String>,
    pub loaded: bool,
    pub search: String,
    pub filter: Filter,
    /// The kinds present (titles), for the kind filter; `kind` 0 is all.
    pub kinds: Vec<String>,
    pub kind: usize,
    /// Indices into `jobs` of the jobs shown, in order.
    pub shown: Vec<usize>,
    /// The selected job's folder (kept across reloads).
    pub selected: Option<PathBuf>,
    /// The selected job's work log, once read.
    pub lines: Vec<LogLine>,
    pub lines_for: Option<PathBuf>,
    pub lines_error: Option<String>,
    pub only_problems: bool,
    pub line_search: String,
    /// Indices into `lines` of the lines shown.
    pub shown_lines: Vec<usize>,
}

impl WorkLog {
    /// A new job index (or why it could not be read). Keeps the selection
    /// when the job is still there, else selects the newest shown job.
    /// Returns the folder whose work log should be (re)read.
    pub fn set_jobs(&mut self, r: Result<Vec<JobEntry>, String>) -> Option<PathBuf> {
        self.loaded = true;
        match r {
            Ok(j) => {
                self.jobs = j;
                self.error = None;
            }
            Err(e) => {
                self.jobs.clear();
                self.error = Some(e);
            }
        }
        let mut kinds: Vec<String> = self.jobs.iter().map(JobEntry::kind_title).collect();
        kinds.sort();
        kinds.dedup();
        let current = self.kind_title().map(str::to_owned);
        self.kinds = kinds;
        self.kind = current
            .and_then(|c| self.kinds.iter().position(|k| *k == c).map(|i| i + 1))
            .unwrap_or(0);
        self.refilter();
        if self
            .selected
            .as_ref()
            .is_none_or(|s| !self.jobs.iter().any(|j| &j.folder == s))
        {
            self.selected = self.shown.first().map(|&i| self.jobs[i].folder.clone());
        }
        self.selected.clone()
    }

    /// The kind filter's title (`None`: every kind).
    pub fn kind_title(&self) -> Option<&str> {
        self.kind
            .checked_sub(1)
            .and_then(|i| self.kinds.get(i))
            .map(String::as_str)
    }

    /// The kind choices for the window: "All kinds" first.
    pub fn kind_options(&self) -> Vec<String> {
        std::iter::once("All".to_owned())
            .chain(self.kinds.iter().cloned())
            .collect()
    }

    fn matches(&self, j: &JobEntry) -> bool {
        if !self.filter.keeps(j) {
            return false;
        }
        if let Some(k) = self.kind_title() {
            if j.kind_title() != k {
                return false;
            }
        }
        let words: Vec<String> = self
            .search
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        if words.is_empty() {
            return true;
        }
        let hay = format!(
            "{}\n{}\n{}\n{}\n{}",
            j.kind_title(),
            j.label,
            j.folder.display(),
            j.started,
            end_text(&j.end).0
        )
        .to_lowercase();
        words.iter().all(|w| hay.contains(w.as_str()))
    }

    fn refilter(&mut self) {
        self.shown = (0..self.jobs.len())
            .filter(|&i| self.matches(&self.jobs[i]))
            .collect();
    }

    pub fn set_search(&mut self, s: &str) {
        self.search = s.chars().take(200).collect();
        self.refilter();
    }

    pub fn set_filter(&mut self, f: Filter) {
        self.filter = f;
        self.refilter();
    }

    pub fn set_kind(&mut self, k: usize) {
        self.kind = if k <= self.kinds.len() { k } else { 0 };
        self.refilter();
    }

    /// The selected job's place in the shown list.
    pub fn current(&self) -> Option<usize> {
        let s = self.selected.as_ref()?;
        self.shown.iter().position(|&i| &self.jobs[i].folder == s)
    }

    pub fn job(&self) -> Option<&JobEntry> {
        let s = self.selected.as_ref()?;
        self.jobs.iter().find(|j| &j.folder == s)
    }

    /// Select the `i`th shown job; returns its folder when the selection
    /// changed (its work log should be read).
    pub fn select(&mut self, i: usize) -> Option<PathBuf> {
        let folder = self.jobs.get(*self.shown.get(i)?)?.folder.clone();
        if self.selected.as_ref() == Some(&folder) && self.lines_for.as_ref() == Some(&folder) {
            return None;
        }
        self.selected = Some(folder.clone());
        if self.lines_for.as_ref() != Some(&folder) {
            self.lines.clear();
            self.shown_lines.clear();
            self.lines_error = None;
        }
        Some(folder)
    }

    /// The work log of `folder` (ignored when another job is selected by
    /// now). Returns whether it was taken.
    pub fn set_lines(&mut self, folder: &Path, r: Result<Vec<LogLine>, String>) -> bool {
        if self.selected.as_deref() != Some(folder) {
            return false;
        }
        self.lines_for = Some(folder.to_owned());
        match r {
            Ok(mut l) => {
                // A huge log: the newest lines (the file keeps everything).
                if l.len() > MAX_LINES {
                    l.drain(..l.len() - MAX_LINES);
                }
                self.lines = l;
                self.lines_error = None;
            }
            Err(e) => {
                self.lines.clear();
                self.lines_error = Some(e);
            }
        }
        self.refilter_lines();
        true
    }

    fn refilter_lines(&mut self) {
        let words: Vec<String> = self
            .line_search
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.shown_lines = (0..self.lines.len())
            .filter(|&i| {
                let l = &self.lines[i];
                (!self.only_problems || l.problem) && {
                    let hay = format!("{} {}", l.event, l.text).to_lowercase();
                    words.iter().all(|w| hay.contains(w.as_str()))
                }
            })
            .collect();
    }

    pub fn set_only_problems(&mut self, on: bool) {
        self.only_problems = on;
        self.refilter_lines();
    }

    pub fn set_line_search(&mut self, s: &str) {
        self.line_search = s.chars().take(200).collect();
        self.refilter_lines();
    }

    /// Problems in the selected job's log.
    pub fn problems(&self) -> usize {
        self.lines.iter().filter(|l| l.problem).count()
    }

    /// "128 jobs · 3 with problems · 1 running".
    pub fn counts(&self) -> String {
        let n = self.jobs.len();
        let bad = self
            .jobs
            .iter()
            .filter(|j| Filter::Problems.keeps(j))
            .count();
        let open = self.jobs.iter().filter(|j| j.end == End::Open).count();
        let mut parts = vec![format!("{n} job{}", if n == 1 { "" } else { "s" })];
        if bad > 0 {
            parts.push(format!("{bad} with problems"));
        }
        if open > 0 {
            parts.push(format!("{open} running"));
        }
        parts.join(" · ")
    }

    /// One shown job as a list row: title, subtitle, meta, tone, badge.
    pub fn row(&self, i: usize) -> Option<(String, String, String, Tone, &'static str)> {
        let j = self.jobs.get(*self.shown.get(i)?)?;
        let (end, tone) = end_text(&j.end);
        // Minutes are enough in the list; the job panel shows seconds.
        let when: String = short_time(&j.started).chars().take(16).collect();
        Some((job_title(j), end, when, tone, end_word(&j.end)))
    }

    /// The selected job's figures: (label, value, tone).
    pub fn stats(&self) -> Vec<(String, String, Tone)> {
        let Some(j) = self.job() else {
            return Vec::new();
        };
        let (_, tone) = end_text(&j.end);
        let took = j
            .ended
            .as_deref()
            .and_then(|e| seconds_between(&j.started, e))
            .map_or("–".into(), crate::human::duration);
        let steps = self
            .lines
            .iter()
            .filter(|l| l.event == "step-start")
            .count();
        let problems = self.problems();
        vec![
            ("STARTED".into(), short_time(&j.started), Tone::Neutral),
            (
                "ENDED".into(),
                j.ended.as_deref().map_or("–".into(), short_time),
                Tone::Neutral,
            ),
            ("TOOK".into(), took, Tone::Neutral),
            (
                "STATE".into(),
                end_status(&j.end).label().to_lowercase(),
                tone,
            ),
            ("STEPS".into(), steps.to_string(), Tone::Neutral),
            (
                "PROBLEMS".into(),
                problems.to_string(),
                if problems > 0 { Tone::Warn } else { Tone::Good },
            ),
        ]
    }

    /// One shown line: time, event, text, tone.
    pub fn line(&self, i: usize) -> Option<(String, String, String, Tone)> {
        let l = self.lines.get(*self.shown_lines.get(i)?)?;
        let tone = if l.problem {
            Tone::Bad
        } else if l.event == "job-end" || l.event == "job-start" || l.event == "step-start" {
            Tone::Accent
        } else {
            Tone::Neutral
        };
        Some((
            short_time(&l.time)
                .rsplit(' ')
                .next()
                .unwrap_or_default()
                .to_owned(),
            l.event.clone(),
            l.text.clone(),
            tone,
        ))
    }

    /// What the line list shows when it is empty.
    pub fn lines_note(&self) -> String {
        if let Some(e) = &self.lines_error {
            return format!("Cannot read the work log: {e}");
        }
        if self.selected.is_none() {
            return "Select a job to see its work log.".into();
        }
        if self.lines_for != self.selected {
            return "Reading the work log…".into();
        }
        if self.lines.is_empty() {
            "This job has no work log.".into()
        } else if self.only_problems && self.line_search.trim().is_empty() {
            "No problems logged.".into()
        } else {
            "No line matches the search.".into()
        }
    }

    /// What the job list shows when it is empty.
    pub fn jobs_note(&self) -> String {
        if !self.loaded {
            "Reading the job index…".into()
        } else if self.error.is_some() {
            "The job index could not be read (above).".into()
        } else if self.jobs.is_empty() {
            "No jobs yet. Every backup, rescue, rip and check the app runs is listed here.".into()
        } else {
            "No job matches the search and filters.".into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(kind: &str, label: &str, end: End, n: u32) -> JobEntry {
        JobEntry {
            started: format!("2026-12-2{n}T10:00:00+01:00"),
            ended: (end != End::Open).then(|| format!("2026-12-2{n}T10:04:10+01:00")),
            kind: kind.into(),
            label: label.into(),
            folder: PathBuf::from(format!("/jobs/{label}")),
            end,
        }
    }

    fn jobs() -> Vec<JobEntry> {
        vec![
            job(
                "backup",
                "HOLIDAY",
                End::Ok("All 53 files intact".into()),
                3,
            ),
            job(
                "rescue",
                "OLD DISK",
                End::Failed("cannot open\nmore".into()),
                2,
            ),
            job("audio-rip", "ALBUM", End::Open, 1),
            job("backup", "WEDDING", End::Cancelled("Cancelled".into()), 0),
        ]
    }

    fn line(event: &str, text: &str, problem: bool) -> LogLine {
        LogLine {
            time: "2026-12-23T10:00:01.123+01:00".into(),
            event: event.into(),
            text: text.into(),
            problem,
        }
    }

    #[test]
    fn filters_search_and_selection() {
        let mut w = WorkLog::default();
        assert_eq!(w.jobs_note(), "Reading the job index…");
        let first = w.set_jobs(Ok(jobs()));
        assert_eq!(first, Some(PathBuf::from("/jobs/HOLIDAY")));
        assert_eq!(w.shown.len(), 4);
        assert!(w.counts().contains("4 jobs · 2 with problems · 1 running"));
        w.set_filter(Filter::Problems);
        assert_eq!(w.shown.len(), 2);
        // The selection stays, even when filtered out.
        assert_eq!(w.current(), None);
        assert_eq!(w.select(0), Some(PathBuf::from("/jobs/OLD DISK")));
        assert_eq!(w.row(0).unwrap().1, "cannot open");
        w.set_filter(Filter::All);
        w.set_search("wedding  BACKUP");
        assert_eq!(w.shown.len(), 1);
        w.set_search("");
        assert!(w.kind_options().contains(&"Disc backup".to_owned()) || w.kinds.len() == 3);
        let k = w
            .kinds
            .iter()
            .position(|k| k == &w.jobs[0].kind_title())
            .unwrap();
        w.set_kind(k + 1);
        assert_eq!(w.shown.len(), 2);
        // A reload keeps the kind and the selection.
        let again = w.set_jobs(Ok(jobs()));
        assert_eq!(again, Some(PathBuf::from("/jobs/OLD DISK")));
        assert_eq!(w.shown.len(), 2);
        w.set_kind(99);
        assert_eq!(w.kind, 0);
        let e = w.set_jobs(Err("Permission denied".into()));
        assert!(e.is_none() && w.error.is_some() && w.shown.is_empty());
    }

    #[test]
    fn lines_only_problems_and_late_answers() {
        let mut w = WorkLog::default();
        w.set_jobs(Ok(jobs()));
        let f = PathBuf::from("/jobs/HOLIDAY");
        assert_eq!(w.lines_note(), "Reading the work log…");
        // An answer for a job no longer selected is dropped.
        assert!(!w.set_lines(Path::new("/jobs/OTHER"), Ok(vec![])));
        assert!(w.set_lines(
            &f,
            Ok(vec![
                line("job-start", "Disc backup", false),
                line("step-start", "Read disc", false),
                line("error", "LBA 300 unreadable", true),
                line("job-end", "done", false),
            ])
        ));
        assert_eq!(w.shown_lines.len(), 4);
        assert_eq!(w.line(0).unwrap().0, "10:00:01");
        w.set_only_problems(true);
        assert_eq!(w.shown_lines.len(), 1);
        assert_eq!(w.line(0).unwrap().3, Tone::Bad);
        w.set_only_problems(false);
        w.set_line_search("lba");
        assert_eq!(w.shown_lines.len(), 1);
        w.set_line_search("nothing-like-this");
        assert_eq!(w.lines_note(), "No line matches the search.");
        let s = w.stats();
        assert_eq!(s[2].1, "4 min 10 s");
        assert_eq!(s[4].1, "1");
        assert_eq!(s[5].1, "1");
        // A huge log keeps the newest lines.
        let many: Vec<LogLine> = (0..MAX_LINES + 10)
            .map(|i| line("note", &i.to_string(), false))
            .collect();
        w.set_line_search("");
        w.set_lines(&f, Ok(many));
        assert_eq!(w.lines.len(), MAX_LINES);
        assert_eq!(w.lines[0].text, "10");
        w.set_lines(&f, Err("gone".into()));
        assert!(w.lines_note().contains("gone"));
    }

    #[test]
    fn hostile_entries_do_not_panic() {
        let mut w = WorkLog::default();
        let mut j = job("", "", End::Failed(String::new()), 1);
        j.started = "not a time".into();
        j.ended = Some("\u{0}".into());
        w.set_jobs(Ok(vec![j]));
        assert_eq!(w.row(0).unwrap().1, "finished");
        assert_eq!(w.stats()[2].1, "–");
        assert!(w.row(5).is_none() && w.line(0).is_none() && w.select(9).is_none());
        w.set_search(&"x".repeat(10_000));
        assert_eq!(w.search.len(), 200);
        assert!(seconds_between("2026-01-01T00:00:10Z", "2026-01-01T00:00:00Z").is_none());
    }
}
