// SPDX-License-Identifier: GPL-3.0-or-later
//! Reading the work logs back: the app's job index
//! (`XDG_STATE_HOME/drivesalvage/jobs.jsonl`) and each job's `worklog.jsonl`.
//!
//! Provenance: original code over our own log format (`crate::log`).

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The job index.
pub fn index_path() -> PathBuf {
    crate::xdg("XDG_STATE_HOME", ".local/state").join("jobs.jsonl")
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// No end recorded: still running, or the app stopped.
    Open,
    Ok(String),
    /// Finished, but something was lost (unreadable sectors, damaged files).
    Damaged(String),
    Cancelled(String),
    Failed(String),
}

/// One job of the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobEntry {
    pub started: String,
    pub ended: Option<String>,
    pub kind: String,
    pub label: String,
    pub folder: PathBuf,
    pub end: End,
}

impl JobEntry {
    /// "Disc backup", "Disk rescue", ...
    pub fn kind_title(&self) -> String {
        kind_title(&self.kind)
    }
}

/// A job kind for people.
pub fn kind_title(kind: &str) -> String {
    match kind {
        "disc-backup" => "Disc backup".into(),
        "disk-rescue" => "Disk rescue".into(),
        "image-extract" => "Extract files".into(),
        "image-convert" => "Convert image".into(),
        "image-verify" => "Verify image".into(),
        "create-image" => "Create image".into(),
        "" => "Job".into(),
        k => {
            let mut s = k.replace('-', " ");
            if let Some(f) = s.get_mut(0..1) {
                f.make_ascii_uppercase();
            }
            s
        }
    }
}

/// The jobs in `text` (the index), newest first. Lines that are not JSON
/// are skipped.
pub fn parse_index(text: &str) -> Vec<JobEntry> {
    let mut jobs: Vec<JobEntry> = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(folder) = v["path"].as_str().map(PathBuf::from) else {
            continue;
        };
        let time = v["timestamp"].as_str().unwrap_or_default().to_owned();
        let d = &v["data"];
        match v["event"].as_str() {
            Some("job-start") => jobs.push(JobEntry {
                started: time,
                ended: None,
                kind: d["kind"].as_str().unwrap_or("disc-backup").to_owned(),
                label: d["label"].as_str().unwrap_or_default().to_owned(),
                folder,
                end: End::Open,
            }),
            Some("job-end") => {
                if let Some(j) = jobs
                    .iter_mut()
                    .rev()
                    .find(|j| j.folder == folder && j.end == End::Open)
                {
                    j.ended = Some(time);
                    j.end = if let Some(e) = d["error"].as_str() {
                        if d["cancelled"].as_bool() == Some(true) {
                            End::Cancelled(e.to_owned())
                        } else {
                            End::Failed(e.to_owned())
                        }
                    } else {
                        let r = d["result"].as_str().unwrap_or("finished").to_owned();
                        // `damaged` (jobs::run), or a disc backup's `clean` and `failed`.
                        let lost = d["damaged"] == true
                            || d["clean"] == false
                            || d["failed"].as_u64().is_some_and(|n| n > 0);
                        if lost {
                            End::Damaged(r)
                        } else {
                            End::Ok(r)
                        }
                    };
                }
            }
            _ => {}
        }
    }
    jobs.reverse();
    jobs
}

/// The index at `path` (missing: empty).
pub fn load_index(path: &Path) -> Vec<JobEntry> {
    parse_index(&fs::read_to_string(path).unwrap_or_default())
}

/// One line of a job's work log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub time: String,
    pub event: String,
    pub text: String,
    /// Errors, failures and refusals.
    pub problem: bool,
}

/// A readable line for one work-log event.
pub fn describe(event: &str, d: &Value) -> String {
    let s = |k: &str| d[k].as_str().unwrap_or_default().to_owned();
    match event {
        "job-start" => format!("Started: {}", s("label")),
        "job-end" => match d["error"].as_str() {
            Some(e) => format!("Ended: {e}"),
            None => format!("Ended: {}", s("result")),
        },
        "step-start" => {
            let cmd = d["command"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            format!("{} — {cmd}", s("step"))
        }
        "step-end" => format!(
            "{} done in {}",
            s("step"),
            crate::human::duration(d["seconds"].as_f64().unwrap_or(0.0))
        ),
        "pass-start" => format!(
            "Pass {}: {} sectors forward, {} retries",
            d["pass"], d["forward"], d["retries"]
        ),
        "progress" => format!(
            "Pass {}: {} of {} sectors, {} failed",
            d["pass"], d["done"], d["total"], d["failed"]
        ),
        "failure-range" => format!("Read failed at sector {} (pass {})", d["start"], d["pass"]),
        "disc" => {
            let q = &d["inquiry"];
            let drive = format!(
                "{} {}",
                q["vendor"].as_str().unwrap_or_default().trim(),
                q["product"].as_str().unwrap_or_default().trim()
            );
            let profile = d["configuration"]["current_profile"].as_u64();
            format!(
                "Drive {}; disc: {}",
                if drive.trim().is_empty() {
                    "(unknown)"
                } else {
                    drive.trim()
                },
                profile.map_or("none or unknown", profile_name)
            )
        }
        "plan" => format!(
            "Plan: {} disc, {} mode, {} passes, {}-byte sectors",
            s("medium"),
            s("mode"),
            d["passes"],
            d["sector_size"]
        ),
        "sectors" => format!(
            "{} sectors recovered, {} failed",
            d["recovered"], d["failed"]
        ),
        _ => match d {
            Value::String(t) => t.clone(),
            Value::Null => String::new(),
            other => {
                let t = other.to_string();
                if t.len() > 400 {
                    format!("{}…", &t[..t.floor_char_boundary_compat(400)])
                } else {
                    t
                }
            }
        },
    }
}

/// MMC profile numbers (the medium in the drive), as plain names.
fn profile_name(p: u64) -> &'static str {
    match p {
        0 => "none",
        0x08 => "CD-ROM",
        0x09 => "CD-R",
        0x0A => "CD-RW",
        0x10 => "DVD-ROM",
        0x11 | 0x15 | 0x16 => "DVD-R",
        0x12 => "DVD-RAM",
        0x13 | 0x14 | 0x17 => "DVD-RW",
        0x1A | 0x2A => "DVD+RW",
        0x1B | 0x2B => "DVD+R",
        0x40 => "BD-ROM",
        0x41 | 0x42 => "BD-R",
        0x43 => "BD-RE",
        _ => "other",
    }
}

trait FloorBoundary {
    fn floor_char_boundary_compat(&self, i: usize) -> usize;
}
impl FloorBoundary for String {
    fn floor_char_boundary_compat(&self, mut i: usize) -> usize {
        i = i.min(self.len());
        while !self.is_char_boundary(i) {
            i -= 1;
        }
        i
    }
}

/// The lines of a job's work log text (`worklog.jsonl`).
pub fn parse_worklog(text: &str) -> Vec<LogLine> {
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|v| {
            let event = v["event"].as_str().unwrap_or("?").to_owned();
            let d = &v["data"];
            LogLine {
                time: v["timestamp"].as_str().unwrap_or_default().to_owned(),
                problem: matches!(
                    event.as_str(),
                    "error" | "panic" | "failure-range" | "read-message" | "file-report-warning"
                ) || d.get("error").is_some_and(|e| !e.is_null()),
                text: describe(&event, d),
                event,
            }
        })
        .collect()
}

/// A job folder's work log (missing: empty).
pub fn load_worklog(folder: &Path) -> Vec<LogLine> {
    parse_worklog(&fs::read_to_string(folder.join("worklog.jsonl")).unwrap_or_default())
}

/// A work-log timestamp for a list: date and time to the second.
pub fn short_time(t: &str) -> String {
    // RFC 3339 "2026-12-22T10:11:12.123+01:00" -> "2026-12-22 10:11:12".
    let t = t.replace('T', " ");
    t.get(..19).unwrap_or(&t).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn index_pairs_starts_and_ends() {
        let lines = [
            json!({"timestamp":"t1","event":"app-start","path":null,"data":{}}),
            json!({"timestamp":"t2","event":"job-start","path":"/b/A","data":{"label":"A"}}),
            json!({"timestamp":"t3","event":"job-end","path":"/b/A","data":{"result":"All 3 files intact"}}),
            json!({"timestamp":"t4","event":"job-start","path":"/r/B","data":{"label":"B","kind":"disk-rescue"}}),
            json!({"timestamp":"t5","event":"job-end","path":"/r/B","data":{"error":"Cancelled","cancelled":true}}),
            json!({"timestamp":"t6","event":"job-start","path":"/b/A","data":{"label":"A again"}}),
            json!({"timestamp":"t7","event":"job-start","path":"/r/C","data":{"label":"C","kind":"disk-rescue"}}),
            json!({"timestamp":"t8","event":"job-end","path":"/r/C","data":{"result":"Rescued 99 %","damaged":true}}),
            json!({"timestamp":"t9","event":"job-start","path":"/b/D","data":{"label":"D"}}),
            json!({"timestamp":"t10","event":"job-end","path":"/b/D","data":{"result":"2 files damaged","failed":12,"clean":false}}),
        ];
        let mut text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        text.push_str("garbage\n{\"half\":");
        let j = parse_index(&text);
        assert_eq!(j.len(), 5);
        // A job that lost something is not "ok".
        assert_eq!(j[0].end, End::Damaged("2 files damaged".into()));
        assert_eq!(j[1].end, End::Damaged("Rescued 99 %".into()));
        assert_eq!(j[2].label, "A again");
        assert_eq!(j[2].end, End::Open);
        assert_eq!(j[3].kind_title(), "Disk rescue");
        assert_eq!(j[3].end, End::Cancelled("Cancelled".into()));
        assert_eq!(j[4].end, End::Ok("All 3 files intact".into()));
        assert_eq!(j[4].kind, "disc-backup");
        assert_eq!(kind_title("audio-rip"), "Audio rip");
    }

    #[test]
    fn worklog_lines_read_well() {
        let text = [
            json!({"timestamp":"t","event":"step-start","data":{"step":"Read disc","command":["drivesalvage","optical","read"]}}),
            json!({"timestamp":"t","event":"failure-range","data":{"pass":1,"start":40,"end":41}}),
            json!({"timestamp":"t","event":"step-end","data":{"step":"Read disc","seconds":65.0}}),
            json!({"timestamp":"t","event":"other","data":{"big":"é".repeat(500)}}),
            json!({"timestamp":"t","event":"disc","data":{"inquiry":{"vendor":"DSTEST ","product":"VDRIVE"},"configuration":{"current_profile":16}}}),
            json!({"timestamp":"t","event":"plan","data":{"medium":"dvd","mode":"cooked","passes":2,"sector_size":2048}}),
            json!({"timestamp":"t","event":"disc","data":[1]}),
        ]
        .iter()
        .map(|l| format!("{l}\n"))
        .collect::<String>();
        let l = parse_worklog(&text);
        assert_eq!(l[0].text, "Read disc — drivesalvage optical read");
        assert!(l[1].problem);
        assert_eq!(l[2].text, "Read disc done in 1 min 05 s");
        assert!(l[3].text.ends_with('…'));
        assert_eq!(l[4].text, "Drive DSTEST VDRIVE; disc: DVD-ROM");
        assert_eq!(
            l[5].text,
            "Plan: dvd disc, cooked mode, 2 passes, 2048-byte sectors"
        );
        assert_eq!(l[6].text, "Drive (unknown); disc: none or unknown");
    }

    #[test]
    fn short_times() {
        assert_eq!(
            short_time("2026-12-22T10:11:12.123+01:00"),
            "2026-12-22 10:11:12"
        );
        assert_eq!(short_time("2026-12-22T10:11"), "2026-12-22 10:11");
        assert_eq!(short_time(""), "");
    }
}
