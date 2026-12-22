// SPDX-License-Identifier: GPL-3.0-or-later
//! Importing observations: from a bare sample store (`.dsm`, as `optical read
//! --store` writes it) and from an image with its GNU ddrescue mapfile.
//!
//! Imported records are copied into the project's active log, so the project is
//! self-contained. Pass numbers are remapped to new project-wide ids, one per
//! (source pass, drive) pair, so passes of different drives or stores never share
//! a number. The source files are opened read-only and never changed.
//!
//! Provenance: our own design; mapfile semantics from the public GNU ddrescue
//! manual 1.30, chapter 8 (through `drivesalvage-image`).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use drivesalvage_image::{BlockStatus, Mapfile};
use drivesalvage_merge::{ReadOutcome, ReadSample, Record, RecordMeta, SampleStore, SourceId};
use serde::Serialize;
use serde_json::{json, Map};

use crate::error::{io_err, store_err, Error, Result};
use crate::fsutil::require_regular;
use crate::manifest::{Pass, PassSettings};
use crate::project::{now, time_of_us, DriveInfo, Project};

/// Records copied per write.
const BATCH: usize = 256;

/// One imported pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportedPass {
    /// Pass number in the source (0 for an image import).
    pub source_pass: u32,
    /// Drive identity of its records.
    pub drive: String,
    /// New project pass id.
    pub pass: u32,
    /// Records.
    pub records: u64,
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportReport {
    /// The source file.
    pub source: String,
    /// Records copied.
    pub records: u64,
    /// Passes created.
    pub passes: Vec<ImportedPass>,
    /// Grey extensions dropped (the project did not opt in).
    pub stripped_extensions: u64,
    /// Damaged areas the source store skipped.
    pub source_damaged_areas: u64,
    /// Torn tail bytes of the source store (not imported).
    pub source_torn_tail_bytes: u64,
    /// Image import: sectors read as data.
    pub data_sectors: u64,
    /// Image import: sectors recorded as failed reads.
    pub failed_sectors: u64,
    /// Image import: sectors never tried (no record).
    pub untried_sectors: u64,
}

/// Options of an image import.
#[derive(Debug, Clone)]
pub struct ImageImport {
    /// LBA of image byte 0.
    pub first_lba: i64,
    /// Drive identity for the records; default `image:<file name>`.
    pub drive: Option<String>,
}

#[derive(Default)]
struct PassAcc {
    id: u32,
    records: u64,
    methods: Vec<String>,
    speeds: Vec<u32>,
    first_us: u64,
    last_us: u64,
    lba_min: i64,
    lba_max: i64,
}

impl PassAcc {
    fn add(&mut self, r: &Record) {
        if self.records == 0 {
            self.lba_min = r.sample.lba;
            self.lba_max = r.sample.lba;
        }
        self.records += 1;
        self.lba_min = self.lba_min.min(r.sample.lba);
        self.lba_max = self.lba_max.max(r.sample.lba);
        if !self.methods.contains(&r.sample.source.method) {
            self.methods.push(r.sample.source.method.clone());
        }
        if !self.speeds.contains(&r.sample.source.speed_kbps) {
            self.speeds.push(r.sample.source.speed_kbps);
        }
        let t = r.meta.time_us;
        if t != 0 {
            self.first_us = if self.first_us == 0 {
                t
            } else {
                self.first_us.min(t)
            };
            self.last_us = self.last_us.max(t);
        }
    }
}

impl Project {
    fn flush(&mut self, batch: &mut Vec<Record>, rep: &mut ImportReport) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let r = self.add_records(std::mem::take(batch))?;
        rep.records += r.records;
        rep.stripped_extensions += r.stripped_extensions;
        Ok(())
    }

    /// Imports every record of the sample store at `path` (opened read-only).
    /// Its sector size must be the project's.
    pub fn import_store(&mut self, path: &Path) -> Result<ImportReport> {
        self.require_writable()?;
        require_regular(path)?;
        let ctx = format!("sample store {}", path.display());
        let (mut src, open) = SampleStore::open_read_only(path).map_err(store_err(ctx.clone()))?;
        if src.sector_size() != self.sector_size() {
            return Err(Error::Invalid(format!(
                "{ctx} holds {}-byte sectors; the project has {}",
                src.sector_size(),
                self.sector_size()
            )));
        }
        let mut rep = ImportReport {
            source: path.display().to_string(),
            source_damaged_areas: open.skipped.len() as u64,
            source_torn_tail_bytes: open.torn_tail_bytes,
            ..ImportReport::default()
        };
        let log = self.active_log().to_string();
        let mut next = self.next_pass_id();
        let mut map: BTreeMap<(u32, String), PassAcc> = BTreeMap::new();
        let mut order: Vec<(u32, String)> = Vec::new();
        let mut batch: Vec<Record> = Vec::with_capacity(BATCH);
        let mut failure: Option<Error> = None;
        let res = src.for_each_record(|mut r| {
            let key = (r.sample.pass, r.sample.source.drive.clone());
            if !map.contains_key(&key) {
                // List the pass before its first record is written.
                let drive = match self.ensure_drive(&DriveInfo::identity(&key.1)) {
                    Ok(d) => d,
                    Err(e) => {
                        failure = Some(e);
                        return Err(drivesalvage_merge::StoreError::ReadOnly);
                    }
                };
                let pass = Pass {
                    id: next,
                    drive: Some(drive),
                    kind: "import-store".into(),
                    log: log.clone(),
                    started: None,
                    ended: None,
                    samples: 0,
                    settings: PassSettings::default(),
                    source: Some(json!({ "path": path.display().to_string(), "pass": key.0 })),
                    extra: Map::new(),
                };
                if let Err(e) = self.add_pass(pass) {
                    failure = Some(e);
                    return Err(drivesalvage_merge::StoreError::ReadOnly);
                }
                map.insert(
                    key.clone(),
                    PassAcc {
                        id: next,
                        ..PassAcc::default()
                    },
                );
                order.push(key.clone());
                next += 1;
            }
            let acc = map.get_mut(&key).expect("inserted above");
            acc.add(&r);
            r.sample.pass = acc.id;
            batch.push(r);
            if batch.len() >= BATCH {
                if let Err(e) = self.flush(&mut batch, &mut rep) {
                    failure = Some(e);
                    return Err(drivesalvage_merge::StoreError::ReadOnly);
                }
            }
            Ok(())
        });
        if let Some(e) = failure {
            return Err(e);
        }
        res.map_err(store_err(ctx.clone()))?;
        self.flush(&mut batch, &mut rep)?;
        for key in &order {
            let acc = &map[key];
            let settings = PassSettings {
                read_method: (acc.methods.len() == 1).then(|| acc.methods[0].clone()),
                speed_requested_kbps: (acc.speeds.len() == 1).then(|| acc.speeds[0]),
                range: Some([acc.lba_min, acc.lba_max + 1]),
                ..PassSettings::default()
            };
            let (methods, speeds) = (acc.methods.clone(), acc.speeds.clone());
            let (first, last) = (time_of_us(acc.first_us), time_of_us(acc.last_us));
            if let Some(p) = self.pass_mut(acc.id) {
                p.settings = settings;
                p.started = first;
                p.ended = last;
                if methods.len() > 1 {
                    p.extra.insert("read_methods".into(), json!(methods));
                }
                if speeds.len() > 1 {
                    p.extra.insert("speeds_kbps".into(), json!(speeds));
                }
            }
            rep.passes.push(ImportedPass {
                source_pass: key.0,
                drive: key.1.clone(),
                pass: acc.id,
                records: acc.records,
            });
        }
        self.commit()?;
        self.record_event(
            "import-store",
            &serde_json::to_value(&rep).unwrap_or_default(),
        )?;
        Ok(rep)
    }

    /// Imports an image and its GNU ddrescue mapfile as cooked observations: each
    /// sector wholly inside a finished (`+`) area becomes a data record, each
    /// sector touching a bad, non-trimmed or non-scraped area a failed record;
    /// never-tried (`?`) sectors get no record. Image byte 0 is LBA
    /// `opts.first_lba`; sectors are the project's sector size.
    pub fn import_image(
        &mut self,
        image: &Path,
        mapfile: &Path,
        opts: &ImageImport,
    ) -> Result<ImportReport> {
        self.require_writable()?;
        let img_meta = require_regular(image)?;
        require_regular(mapfile)?;
        let map = Mapfile::load(mapfile)
            .map_err(|e| Error::Invalid(format!("mapfile {}: {e}", mapfile.display())))?;
        let ss = self.sector_size() as u64;
        let name = image
            .file_name()
            .map_or("image".into(), |n| n.to_string_lossy().into_owned());
        let identity = opts
            .drive
            .clone()
            .unwrap_or_else(|| format!("image:{name}"));
        let drive = self.ensure_drive(&DriveInfo::identity(&identity))?;
        let method = "import-image";
        let sectors = map.domain_end().div_ceil(ss);
        let pass = self.begin_pass(
            "import-image",
            Some(drive),
            PassSettings {
                read_method: Some(method.into()),
                range: Some([opts.first_lba, opts.first_lba + sectors as i64]),
                ..PassSettings::default()
            },
        )?;
        if let Some(p) = self.pass_mut(pass) {
            p.source = Some(json!({
                "image": image.display().to_string(),
                "mapfile": mapfile.display().to_string(),
                "image_bytes": img_meta.len(),
                "first_lba": opts.first_lba,
            }));
        }
        let mut rep = ImportReport {
            source: image.display().to_string(),
            ..ImportReport::default()
        };
        let source = SourceId::new(identity.clone(), 0, method);
        let mut f = BufReader::with_capacity(
            1 << 20,
            File::open(image).map_err(io_err(format!("cannot open {}", image.display())))?,
        );
        let mut buf = vec![0u8; ss as usize];
        let mut batch = Vec::with_capacity(BATCH);
        let meta = RecordMeta::now();
        // Worst status per sector, walking the blocks in order.
        let mut bi = 0usize;
        let mut pos_in_file: Option<u64> = None;
        for i in 0..sectors {
            let (a, b) = (i * ss, (i + 1) * ss);
            while bi < map.blocks.len() && map.blocks[bi].end() <= a {
                bi += 1;
            }
            let mut all_finished = true;
            let mut any_tried = false;
            let mut j = bi;
            while j < map.blocks.len() && map.blocks[j].pos < b {
                match map.blocks[j].status {
                    BlockStatus::Finished => any_tried = true,
                    BlockStatus::NonTried => all_finished = false,
                    _ => {
                        all_finished = false;
                        any_tried = true;
                    }
                }
                j += 1;
            }
            let lba = opts.first_lba + i as i64;
            let outcome = if all_finished && b <= img_meta.len() && j > bi {
                if pos_in_file != Some(a) {
                    f.seek(SeekFrom::Start(a))
                        .map_err(io_err(format!("cannot read {}", image.display())))?;
                }
                f.read_exact(&mut buf)
                    .map_err(io_err(format!("cannot read {}", image.display())))?;
                pos_in_file = Some(b);
                rep.data_sectors += 1;
                ReadOutcome::Data {
                    bytes: buf.clone(),
                    c2: None,
                }
            } else if any_tried {
                rep.failed_sectors += 1;
                ReadOutcome::Failed { sense: None }
            } else {
                rep.untried_sectors += 1;
                continue;
            };
            batch.push(Record {
                sample: ReadSample {
                    lba,
                    pass,
                    source: source.clone(),
                    outcome,
                },
                meta: meta.clone(),
            });
            if batch.len() >= BATCH {
                self.flush(&mut batch, &mut rep)?;
            }
        }
        self.flush(&mut batch, &mut rep)?;
        self.end_pass(pass)?;
        rep.passes.push(ImportedPass {
            source_pass: 0,
            drive: identity,
            pass,
            records: rep.records,
        });
        self.commit()?;
        self.record_event(
            "import-image",
            &json!({
                "image": image.display().to_string(),
                "mapfile": mapfile.display().to_string(),
                "first_lba": opts.first_lba,
                "report": rep,
                "time": now(),
            }),
        )?;
        Ok(rep)
    }
}
