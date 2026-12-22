// SPDX-License-Identifier: GPL-3.0-or-later
//! Derived sectors: sector contents computed outside the drives, such as sectors
//! rebuilt from error-correction data (`ecc repair --project`, `dsr repair
//! --ecc`). They are stored as a pass of their own (kind e.g. `ecc-repair`, a
//! drive identity naming the source, read method e.g. `ecc-rs`), so that every
//! later merge keeps them, with their provenance; then the project is merged and
//! the new resolution's report lines for those LBAs get a marker member (e.g.
//! `"ecc_recovered": true`) and the summary a count under the same name.
//!
//! Provenance: our own design over the project API.

use std::collections::BTreeSet;
use std::fs;

use drivesalvage_merge::{ReadOutcome, ReadSample, Record, RecordMeta, SourceId};
use serde::Serialize;
use serde_json::{json, Value};

use crate::checksum;
use crate::error::{io_err, Error, Result};
use crate::fsutil::write_atomic;
use crate::manifest::{PassSettings, DEFAULT_CHUNK_SIZE};
use crate::project::{DriveInfo, Project};
use crate::resolve::{MergeOptions, REPORT, SUMMARY};

/// Sectors to add.
#[derive(Debug, Clone)]
pub struct Derived {
    /// Pass kind, e.g. `ecc-repair`.
    pub kind: String,
    /// Drive identity of the records, e.g. `ecc:disc.ecc`.
    pub identity: String,
    /// Read method of the records, e.g. `ecc-rs`.
    pub method: String,
    /// Recorded as the pass's `source`.
    pub source: Value,
    /// Report member set to `true` on these LBAs, and summary count name.
    pub mark: String,
    /// `(lba, sector bytes)`; each exactly the project's sector size.
    pub sectors: Vec<(i64, Vec<u8>)>,
}

/// What adding derived sectors did.
#[derive(Debug, Clone, Serialize)]
pub struct DerivedReport {
    /// The new pass.
    pub pass: u32,
    /// Records added.
    pub records: u64,
    /// The new resolution generation.
    pub generation: u64,
    /// Of the added LBAs, how many the new resolution counts as recovered.
    pub recovered: u64,
}

impl Project {
    /// Add derived sectors as a new pass, merge, and mark them in the new
    /// resolution.
    pub fn add_derived(&mut self, d: &Derived) -> Result<DerivedReport> {
        self.require_writable()?;
        let ss = self.sector_size();
        if let Some((lba, s)) = d.sectors.iter().find(|(_, s)| s.len() != ss) {
            return Err(Error::Invalid(format!(
                "derived sector {lba} has {} bytes, the project's sectors have {ss}",
                s.len()
            )));
        }
        if d.sectors.is_empty() {
            return Err(Error::Invalid("no sectors to add".into()));
        }
        let range = self
            .manifest()
            .resolved
            .as_ref()
            .map(|r| r.first_lba..r.end_lba);
        let drive = self.ensure_drive(&DriveInfo::identity(&d.identity))?;
        let first = d.sectors.iter().map(|s| s.0).min().unwrap_or(0);
        let end = d.sectors.iter().map(|s| s.0).max().unwrap_or(0) + 1;
        let pass = self.begin_pass(
            &d.kind,
            Some(drive),
            PassSettings {
                read_method: Some(d.method.clone()),
                range: Some([first, end]),
                ..PassSettings::default()
            },
        )?;
        if let Some(p) = self.pass_mut(pass) {
            p.source = Some(d.source.clone());
        }
        let source = SourceId::new(d.identity.clone(), 0, &d.method);
        let meta = RecordMeta::now();
        let mut records = 0u64;
        for chunk in d.sectors.chunks(256) {
            let batch: Vec<Record> = chunk
                .iter()
                .map(|(lba, bytes)| Record {
                    sample: ReadSample {
                        lba: *lba,
                        pass,
                        source: source.clone(),
                        outcome: ReadOutcome::Data {
                            bytes: bytes.clone(),
                            c2: None,
                        },
                    },
                    meta: meta.clone(),
                })
                .collect();
            records += self.add_records(batch)?.records;
        }
        self.end_pass(pass)?;
        self.commit()?;
        let outcome = self.merge(&MergeOptions {
            range,
            no_address_check: false,
            agree_reads: None,
        })?;
        let lbas: BTreeSet<i64> = d.sectors.iter().map(|s| s.0).collect();
        let recovered = self.mark_resolved(&lbas, &d.mark)?;
        self.record_event(
            &d.kind,
            &json!({
                "pass": pass,
                "identity": d.identity,
                "records": records,
                "generation": outcome.resolved.generation,
                "recovered": recovered,
                "source": d.source,
            }),
        )?;
        Ok(DerivedReport {
            pass,
            records,
            generation: outcome.resolved.generation,
            recovered,
        })
    }

    /// Set `mark: true` on the report lines of `lbas` in the current
    /// resolution and count those recovered (mapfile `+`) in the summary.
    fn mark_resolved(&mut self, lbas: &BTreeSet<i64>, mark: &str) -> Result<u64> {
        let resolved = self
            .manifest()
            .resolved
            .clone()
            .ok_or_else(|| Error::Invalid("no resolution".into()))?;
        let rp = self.path_of(&format!("{}/{REPORT}", resolved.path))?;
        let sp = self.path_of(&format!("{}/{SUMMARY}", resolved.path))?;
        let text =
            fs::read_to_string(&rp).map_err(io_err(format!("cannot read {}", rp.display())))?;
        let mut out = String::with_capacity(text.len() + lbas.len() * 24);
        let mut recovered = 0u64;
        for line in text.lines() {
            let mut v: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => {
                    out.push_str(line);
                    out.push('\n');
                    continue;
                }
            };
            let hit = v
                .get("lba")
                .and_then(Value::as_i64)
                .is_some_and(|l| lbas.contains(&l));
            if hit {
                if v.get("mapfile").and_then(Value::as_str) == Some("+") {
                    recovered += 1;
                }
                if let Some(o) = v.as_object_mut() {
                    o.insert(mark.to_string(), Value::Bool(true));
                }
            }
            out.push_str(&serde_json::to_string(&v).unwrap_or_default());
            out.push('\n');
        }
        write_atomic(&rp, out.as_bytes())?;
        let mut summary: Value = fs::read(&sp)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| json!({}));
        if let Some(o) = summary.as_object_mut() {
            o.insert(mark.to_string(), json!(recovered));
        }
        let mut sb = serde_json::to_vec_pretty(&summary).unwrap_or_default();
        sb.push(b'\n');
        write_atomic(&sp, &sb)?;
        let rel_r = format!("{}/{REPORT}", resolved.path);
        let rel_s = format!("{}/{SUMMARY}", resolved.path);
        let m = self.manifest_mut();
        if let Some(r) = m.resolved.as_mut() {
            if let Some(o) = r.summary.as_object_mut() {
                o.insert(mark.to_string(), json!(recovered));
            }
            for f in r.files.iter_mut() {
                let p = if f.path == rel_r {
                    &rp
                } else if f.path == rel_s {
                    &sp
                } else {
                    continue;
                };
                let size = fs::metadata(p)
                    .map_err(io_err(format!("cannot stat {}", p.display())))?
                    .len();
                f.size = size;
                f.checksums = checksum::of_file(p, size, DEFAULT_CHUNK_SIZE)
                    .map_err(io_err(format!("cannot read {}", p.display())))?;
            }
        }
        self.save()?;
        Ok(recovered)
    }
}
