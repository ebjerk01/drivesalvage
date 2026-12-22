// SPDX-License-Identifier: GPL-3.0-or-later
//! `verify`: checks a project without changing it.
//!
//! - the manifest parses, is ours, and its references are consistent;
//! - every observation log: header, sector size and version as recorded, at least
//!   the committed length, every committed chunk checksum, every record's CRC
//!   (the store scan), no damaged areas, the committed record count;
//! - the resolved files and the extra files: size and chunk checksums;
//! - the event log: every line is a JSON object (a torn last line is a warning);
//! - leftovers of interrupted operations (warnings).
//!
//! Errors mean data is damaged or missing; warnings mean something is pending or
//! out of date (uncommitted records, a stale resolution).
//!
//! Provenance: our own design.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use drivesalvage_merge::SampleStore;
use serde::Serialize;

use crate::checksum;
use crate::events::read_events;
use crate::fsutil::{project_path, tmp_path};
use crate::manifest::{Manifest, TrackedFile};
use crate::project::{load_manifest, MANIFEST};

/// One observation log's check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LogCheck {
    /// Relative path.
    pub path: String,
    /// Valid records found.
    pub records: u64,
    /// Records the manifest commits.
    pub committed_records: u64,
    /// Bytes beyond the committed length that hold valid records.
    pub uncommitted_bytes: u64,
    /// Damaged areas skipped by the scan.
    pub damaged_areas: u64,
    /// Torn tail bytes.
    pub torn_tail_bytes: u64,
    /// Chunk checksums that do not match.
    pub bad_chunks: Vec<usize>,
}

/// The result of [`verify`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct VerifyReport {
    /// Damage or inconsistency.
    pub errors: Vec<String>,
    /// Pending or out-of-date state.
    pub warnings: Vec<String>,
    /// Per observation log.
    pub logs: Vec<LogCheck>,
    /// Other files checked (resolved and extra).
    pub files_checked: u64,
    /// Events in the case log.
    pub events: u64,
    /// Manifest generation.
    pub generation: u64,
}

impl VerifyReport {
    /// Whether no error was found.
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
}

fn check_file(root: &Path, f: &TrackedFile, rep: &mut VerifyReport) {
    rep.files_checked += 1;
    let path = match project_path(root, &f.path) {
        Ok(p) => p,
        Err(e) => return rep.errors.push(e.to_string()),
    };
    match fs::symlink_metadata(&path) {
        Ok(m) if !m.file_type().is_file() => {
            return rep.errors.push(format!("{} is not a regular file", f.path))
        }
        Ok(m) if m.len() != f.size => rep.errors.push(format!(
            "{}: {} bytes, the manifest says {}",
            f.path,
            m.len(),
            f.size
        )),
        Ok(_) => {}
        Err(e) => return rep.errors.push(format!("{}: {e}", f.path)),
    }
    match checksum::mismatches(&path, f.size, &f.checksums) {
        Ok(bad) if !bad.is_empty() => rep.errors.push(format!(
            "{}: checksum mismatch in chunk(s) {bad:?} ({} bytes each)",
            f.path, f.checksums.chunk_size
        )),
        Ok(_) => {}
        Err(e) => rep.errors.push(format!("{}: {e}", f.path)),
    }
}

fn check_log(root: &Path, m: &Manifest, i: usize, rep: &mut VerifyReport) {
    let lm = &m.observations[i];
    let mut lc = LogCheck {
        path: lm.path.clone(),
        committed_records: lm.records,
        ..LogCheck::default()
    };
    let path = match project_path(root, &lm.path) {
        Ok(p) => p,
        Err(e) => {
            rep.errors.push(e.to_string());
            rep.logs.push(lc);
            return;
        }
    };
    let file_len = match fs::symlink_metadata(&path) {
        Ok(md) if md.file_type().is_file() => md.len(),
        Ok(_) => {
            rep.errors
                .push(format!("{} is not a regular file", lm.path));
            rep.logs.push(lc);
            return;
        }
        Err(e) => {
            rep.errors.push(format!("{}: {e}", lm.path));
            rep.logs.push(lc);
            return;
        }
    };
    if file_len < lm.committed_bytes {
        rep.errors.push(format!(
            "{}: {file_len} bytes, but {} were committed (committed observations lost)",
            lm.path, lm.committed_bytes
        ));
    }
    match checksum::mismatches(&path, lm.committed_bytes, &lm.checksums) {
        Ok(bad) => {
            if !bad.is_empty() {
                rep.errors.push(format!(
                    "{}: checksum mismatch in committed chunk(s) {bad:?} ({} bytes each)",
                    lm.path, lm.checksums.chunk_size
                ));
            }
            lc.bad_chunks = bad;
        }
        Err(e) => rep.errors.push(format!("{}: {e}", lm.path)),
    }
    match SampleStore::open_read_only(&path) {
        Ok((st, open)) => {
            lc.records = st.len();
            lc.damaged_areas = open.skipped.len() as u64;
            lc.torn_tail_bytes = open.torn_tail_bytes;
            lc.uncommitted_bytes = st.valid_len().saturating_sub(lm.committed_bytes);
            if st.sector_size() != lm.sector_size as usize || st.version() != lm.store_version {
                rep.errors.push(format!(
                    "{}: {}-byte sectors, store version {}; the manifest says {} and {}",
                    lm.path,
                    st.sector_size(),
                    st.version(),
                    lm.sector_size,
                    lm.store_version
                ));
            }
            for (off, len) in &open.skipped {
                let what = if *off < lm.committed_bytes {
                    "committed"
                } else {
                    "uncommitted"
                };
                rep.errors.push(format!(
                    "{}: damaged {what} area at byte {off} ({len} bytes); its records are lost",
                    lm.path
                ));
            }
            if st.valid_len() < lm.committed_bytes {
                rep.errors.push(format!(
                    "{}: valid records end at byte {}, inside the committed {} bytes",
                    lm.path,
                    st.valid_len(),
                    lm.committed_bytes
                ));
            }
            if open.torn_tail_bytes > 0 && st.valid_len() >= lm.committed_bytes {
                rep.warnings.push(format!(
                    "{}: torn last record ({} bytes) after the committed data, from an \
                     interrupted write; removed on the next writable open",
                    lm.path, open.torn_tail_bytes
                ));
            }
            if lc.uncommitted_bytes > 0 {
                rep.warnings.push(format!(
                    "{}: {} bytes of valid records after the committed data (an interrupted \
                     run); adopted on the next writable open",
                    lm.path, lc.uncommitted_bytes
                ));
            }
            if st.len() < lm.records || (lc.uncommitted_bytes == 0 && st.len() != lm.records) {
                rep.errors.push(format!(
                    "{}: {} valid records, {} committed",
                    lm.path,
                    st.len(),
                    lm.records
                ));
            }
            let known: BTreeSet<u32> = m
                .passes
                .iter()
                .filter(|p| p.log == lm.path)
                .map(|p| p.id)
                .collect();
            let counts = st.pass_counts();
            let unknown: Vec<u32> = counts
                .keys()
                .copied()
                .filter(|p| !known.contains(p))
                .collect();
            if !unknown.is_empty() {
                let msg = format!(
                    "{}: records of passes {unknown:?} that the manifest does not list",
                    lm.path
                );
                if lc.uncommitted_bytes > 0 {
                    rep.warnings.push(msg);
                } else {
                    rep.errors.push(msg);
                }
            }
            if lc.uncommitted_bytes == 0 {
                for p in m.passes.iter().filter(|p| p.log == lm.path) {
                    let n = counts.get(&p.id).copied().unwrap_or(0);
                    if n != p.samples {
                        rep.errors.push(format!(
                            "{}: pass {} has {n} records, the manifest says {}",
                            lm.path, p.id, p.samples
                        ));
                    }
                }
            }
        }
        Err(e) => rep.errors.push(format!("{}: {e}", lm.path)),
    }
    rep.logs.push(lc);
}

/// Verifies the project at `root`. Fails only if the manifest cannot be used at
/// all; everything else is reported.
pub fn verify(root: &Path) -> crate::error::Result<VerifyReport> {
    let m = load_manifest(root)?;
    let mut rep = VerifyReport {
        generation: m.generation,
        ..VerifyReport::default()
    };
    for i in 0..m.observations.len() {
        check_log(root, &m, i, &mut rep);
    }
    if let Some(r) = &m.resolved {
        for role in ["image", "mapfile", "report", "summary"] {
            if r.file(role).is_none() {
                rep.errors
                    .push(format!("the resolution lists no {role} file"));
            }
        }
        for f in &r.files {
            check_file(root, f, &mut rep);
        }
        if let Some(img) = r.file("image") {
            let want = (r.end_lba - r.first_lba).max(0) as u64 * u64::from(r.sector_size);
            if img.size != want {
                rep.errors.push(format!(
                    "{}: {} bytes, but LBA {}..{} of {}-byte sectors need {want}",
                    img.path, img.size, r.first_lba, r.end_lba, r.sector_size
                ));
            }
        }
        let current = r.inputs.len() == m.observations.len()
            && r.inputs
                .iter()
                .zip(&m.observations)
                .all(|(a, b)| a.path == b.path && a.committed_bytes == b.committed_bytes);
        if !current {
            rep.warnings.push(format!(
                "the resolution (generation {}) predates the latest observations; run dsr merge",
                r.generation
            ));
        }
    } else if m.observations.iter().any(|o| o.records > 0) {
        rep.warnings
            .push("observations exist but nothing is resolved yet; run dsr merge".into());
    }
    for f in &m.extras {
        check_file(root, f, &mut rep);
    }
    match project_path(root, &m.events).map(|p| read_events(&p)) {
        Ok(Ok(ev)) => {
            rep.events = ev.events.len() as u64;
            if !ev.bad_lines.is_empty() {
                rep.errors.push(format!(
                    "{}: line(s) {:?} are not JSON objects",
                    m.events, ev.bad_lines
                ));
            }
            if ev.torn_tail {
                rep.warnings.push(format!(
                    "{}: torn last line (an interrupted append)",
                    m.events
                ));
            }
        }
        Ok(Err(e)) => rep.errors.push(format!("{}: {e}", m.events)),
        Err(e) => rep.errors.push(e.to_string()),
    }
    if tmp_path(&root.join(MANIFEST)).exists() {
        rep.warnings.push(format!(
            "{MANIFEST}.tmp exists (an interrupted manifest update); it is ignored and removed \
             on the next writable open"
        ));
    }
    if root.join("LOCK").exists() {
        rep.warnings
            .push("LOCK exists: the project is open for writing, or a writer crashed".into());
    }
    Ok(rep)
}
