// SPDX-License-Identifier: GPL-3.0-or-later
//! The damaged-files model: one row per file of a `disc files --json` report.
//!
//! Provenance: original code over our own report format (crates/discfs,
//! `report.rs`).

use serde_json::Value;

/// What happened to a file's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileState {
    Intact,
    /// Intact in the BIN of a raw CD, damaged only in the 2048-byte view
    /// (Video CD / CD-ROM XA Form 2 files).
    IntactXa,
    Damaged,
    /// The file's metadata is unreadable: where its data is, is unknown.
    Lost,
}

impl FileState {
    pub fn label(self) -> &'static str {
        match self {
            FileState::Intact => "Intact",
            FileState::IntactXa => "Intact (XA)",
            FileState::Damaged => "Damaged",
            FileState::Lost => "Lost",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            FileState::Intact | FileState::IntactXa => "object-select-symbolic",
            FileState::Damaged => "dialog-warning-symbolic",
            FileState::Lost => "dialog-error-symbolic",
        }
    }
}

/// One file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub path: String,
    pub state: FileState,
    pub size: Option<u64>,
    /// Unrescued bytes in the file.
    pub bad_bytes: u64,
    /// Unrescued byte ranges within the file, `[start, end)`.
    pub bad_ranges: Vec<(u64, u64)>,
    /// Disc byte position of the file's first byte, when recorded.
    pub disc_offset: Option<u64>,
    /// Why a lost file is lost.
    pub reason: Option<String>,
}

impl FileRow {
    /// "bytes 4096-8191, 20480-24575" (at most a few ranges).
    pub fn ranges_text(&self) -> String {
        if self.bad_ranges.is_empty() {
            return match (&self.reason, self.state) {
                (Some(r), _) => r.clone(),
                (None, FileState::IntactXa) => "complete in the BIN/CUE".into(),
                _ => String::new(),
            };
        }
        let mut parts: Vec<String> = self
            .bad_ranges
            .iter()
            .take(4)
            .map(|(s, e)| format!("{s}-{}", e.saturating_sub(1)))
            .collect();
        if self.bad_ranges.len() > 4 {
            parts.push(format!("and {} more", self.bad_ranges.len() - 4));
        }
        format!("bytes {}", parts.join(", "))
    }
}

/// Counts for the panel's header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub intact: usize,
    pub damaged: usize,
    pub lost: usize,
    pub bad_bytes: u64,
}

/// The files of a report (the `report` object of `disc files --json`, or the
/// whole output). `xa` lists paths that are intact in the BIN (see
/// `crate::xa`).
pub fn rows(report: &Value, xa: &[String]) -> Vec<FileRow> {
    let r = if report.get("report").is_some() {
        &report["report"]
    } else {
        report
    };
    let mut out = Vec::new();
    for e in r["entries"].as_array().into_iter().flatten() {
        if e["kind"] != "file" {
            continue;
        }
        let path = e["path"].as_str().unwrap_or("?").to_owned();
        let mut state = match e["status"].as_str() {
            Some("intact") => FileState::Intact,
            Some("damaged") => FileState::Damaged,
            _ => FileState::Lost,
        };
        if state == FileState::Damaged && xa.contains(&path) {
            state = FileState::IntactXa;
        }
        let bad_ranges = if state == FileState::Damaged {
            e["bad_byte_ranges"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    let s = r["start"].as_u64()?;
                    let end = r["end"]
                        .as_u64()
                        .or_else(|| r["length"].as_u64().map(|l| s + l))?;
                    Some((s, end))
                })
                .collect()
        } else {
            Vec::new()
        };
        out.push(FileRow {
            disc_offset: e["extents"]
                .as_array()
                .and_then(|x| x.iter().find_map(|x| x["disc_offset"].as_u64())),
            size: e["size"].as_u64(),
            bad_bytes: if state == FileState::Damaged {
                e["bad_bytes"].as_u64().unwrap_or(0)
            } else {
                0
            },
            reason: e["reason"].as_str().map(str::to_owned),
            bad_ranges,
            state,
            path,
        });
    }
    // Problems first, then by path.
    out.sort_by(|a, b| {
        let rank = |s: FileState| match s {
            FileState::Lost => 0,
            FileState::Damaged => 1,
            _ => 2,
        };
        rank(a.state)
            .cmp(&rank(b.state))
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

/// Counts of `rows`.
pub fn counts(rows: &[FileRow]) -> Counts {
    let mut c = Counts::default();
    for r in rows {
        match r.state {
            FileState::Intact | FileState::IntactXa => c.intact += 1,
            FileState::Damaged => c.damaged += 1,
            FileState::Lost => c.lost += 1,
        }
        c.bad_bytes += r.bad_bytes;
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rows_from_a_report() {
        let v = json!({"report": {"entries": [
            {"path": "/", "kind": "directory", "status": "intact"},
            {"path": "/a.jpg", "kind": "file", "size": 9000, "status": "intact",
             "extents": [{"file_offset": 0, "length": 9000, "kind": "data", "disc_offset": 40960}]},
            {"path": "/b.jpg", "kind": "file", "size": 9000, "status": "damaged",
             "bad_bytes": 2048, "bad_byte_ranges": [{"start": 2048, "end": 4096}]},
            {"path": "/c.dat", "kind": "file", "status": "unknown", "reason": "directory unreadable"},
            {"path": "/v.dat", "kind": "file", "size": 4, "status": "damaged",
             "bad_bytes": 4, "bad_byte_ranges": [{"start": 0, "end": 4}]}
        ]}});
        let r = rows(&v, &["/v.dat".to_owned()]);
        assert_eq!(r.len(), 4);
        assert_eq!(r[0].state, FileState::Lost);
        assert_eq!(r[0].ranges_text(), "directory unreadable");
        assert_eq!(r[1].path, "/b.jpg");
        assert_eq!(r[1].ranges_text(), "bytes 2048-4095");
        assert_eq!(r[2].disc_offset, Some(40960));
        assert_eq!(r[3].state, FileState::IntactXa);
        let c = counts(&r);
        assert_eq!((c.intact, c.damaged, c.lost, c.bad_bytes), (2, 1, 1, 2048));
        // Hostile input: wrong types everywhere.
        assert!(rows(&json!({"entries": 5}), &[]).is_empty());
        assert_eq!(
            rows(
                &json!({"entries": [{"kind": "file", "bad_byte_ranges": "x"}]}),
                &[]
            )
            .len(),
            1
        );
    }
}
