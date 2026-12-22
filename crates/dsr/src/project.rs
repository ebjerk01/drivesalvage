// SPDX-License-Identifier: GPL-3.0-or-later
//! A recovery project on disk: create, open (with crash recovery), observation
//! logs, drives, passes, the manifest and the case log.
//!
//! # Crash safety
//!
//! - Observations go to an append-only sample store (one `write` per batch, each
//!   record with its own CRC). They are *committed* when the manifest records the
//!   log's new length and checksums ([`Project::commit`]).
//! - The manifest is replaced atomically (temporary file, `fsync`, `rename`,
//!   directory `fsync`). A crash leaves the previous manifest in place.
//! - On a writable open, records written after the last commit (a crash during a
//!   read) are adopted: the manifest is extended to cover them and their passes
//!   are listed as `adopted`. A torn last record beyond the committed length is
//!   truncated; damage inside the committed length is never truncated away (the
//!   open is refused, see [`Project::open`]).
//!
//! Provenance: our own design.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use drivesalvage_image::caselog::rfc3339_utc;
use drivesalvage_merge::store::ext;
use drivesalvage_merge::{Record, SampleSource, SampleStore, StoreError};
use serde_json::{json, Map, Value};

use crate::checksum;
use crate::error::{io_err, store_err, Error, Result};
use crate::events::EventLog;
use crate::fsutil::{self, project_path, require_regular, Lock};
use crate::manifest::*;

/// The manifest file name.
pub const MANIFEST: &str = "manifest.json";
/// The event log file name.
pub const EVENTS: &str = "events.jsonl";
/// Directory of the observation logs.
pub const OBSERVATIONS_DIR: &str = "observations";
/// Directory of the resolved generations.
pub const RESOLVED_DIR: &str = "resolved";
/// Directory of opt-in extra data.
pub const EXTRA_DIR: &str = "extra";
/// Largest manifest accepted (64 MiB).
pub const MAX_MANIFEST: u64 = 64 << 20;
/// Tool name written to the manifest.
pub const TOOL_NAME: &str = "drivesalvage";

/// The current time, RFC 3339 UTC.
pub fn now() -> String {
    rfc3339_utc(SystemTime::now())
}

/// RFC 3339 of a record timestamp (microseconds since the epoch); `None` for 0.
pub fn time_of_us(us: u64) -> Option<String> {
    (us != 0).then(|| rfc3339_utc(SystemTime::UNIX_EPOCH + std::time::Duration::from_micros(us)))
}

/// What [`Project::create`] needs.
#[derive(Debug, Clone)]
pub struct CreateOptions {
    /// Medium kind: `cd`, `dvd`, `bd`, `hd-dvd`, `other` or `unknown`.
    pub medium: String,
    /// Bytes per observed sector.
    pub sector_size: u32,
    /// `[first, end)` LBAs of the medium, if known.
    pub lba_range: Option<[i64; 2]>,
    /// Opt-in preservation of protection-significant data.
    pub options: Options,
    /// Version string of the creating tool.
    pub tool_version: String,
}

impl CreateOptions {
    /// Options for a medium of `kind` with `sector_size`-byte sectors.
    pub fn new(kind: &str, sector_size: u32) -> Self {
        CreateOptions {
            medium: kind.into(),
            sector_size,
            lba_range: None,
            options: Options::default(),
            tool_version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

/// A drive to record ([`Project::ensure_drive`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DriveInfo {
    /// The identity string the observation records carry.
    pub identity: String,
    /// INQUIRY vendor.
    pub vendor: Option<String>,
    /// INQUIRY product.
    pub product: Option<String>,
    /// INQUIRY revision.
    pub revision: Option<String>,
    /// Serial number.
    pub serial: Option<String>,
    /// Read offset in samples, if measured.
    pub read_offset: Option<i64>,
    /// The full identify report.
    pub identify: Option<Value>,
}

impl DriveInfo {
    /// A drive known only by its identity string.
    pub fn identity(s: impl Into<String>) -> Self {
        DriveInfo {
            identity: s.into(),
            ..DriveInfo::default()
        }
    }
}

/// What [`Project::add_records`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AddReport {
    /// Records appended.
    pub records: u64,
    /// Grey extensions dropped because the project did not opt in.
    pub stripped_extensions: u64,
}

/// An open project.
#[derive(Debug)]
pub struct Project {
    root: PathBuf,
    manifest: Manifest,
    lock: Option<Lock>,
    /// Aligned with `manifest.observations`; opened lazily for read-only projects.
    logs: Vec<Option<SampleStore>>,
    events: Option<EventLog>,
    notes: Vec<String>,
    dirty: bool,
}

/// Reads and checks the manifest of the project at `root`.
pub fn load_manifest(root: &Path) -> Result<Manifest> {
    let path = root.join(MANIFEST);
    let m = require_regular(&path).map_err(|e| Error::Manifest(e.to_string()))?;
    if m.len() > MAX_MANIFEST {
        return Err(Error::Manifest(format!(
            "{} is {} bytes, more than {MAX_MANIFEST}",
            path.display(),
            m.len()
        )));
    }
    let text = fs::read(&path).map_err(io_err(format!("cannot read {}", path.display())))?;
    let manifest: Manifest = serde_json::from_slice(&text)
        .map_err(|e| Error::Manifest(format!("{}: {e}", path.display())))?;
    check_manifest(root, &manifest)?;
    Ok(manifest)
}

/// Structural checks every reader needs before trusting a manifest.
pub fn check_manifest(root: &Path, m: &Manifest) -> Result<()> {
    let bad = |s: String| Err(Error::Manifest(s));
    if m.format != FORMAT_NAME {
        return bad(format!("format is {:?}, not {FORMAT_NAME:?}", m.format));
    }
    if m.format_version == 0 || m.format_version > FORMAT_VERSION {
        return bad(format!(
            "format version {} is not supported (this drivesalvage reads up to {FORMAT_VERSION})",
            m.format_version
        ));
    }
    if m.medium.sector_size == 0
        || m.medium.sector_size as usize > drivesalvage_merge::store::MAX_SECTOR_SIZE
    {
        return bad(format!("sector size {}", m.medium.sector_size));
    }
    project_path(root, &m.events)?;
    if m.observations.is_empty() {
        return bad("no observation log".into());
    }
    let mut logs = BTreeSet::new();
    for o in &m.observations {
        project_path(root, &o.path)?;
        if o.sector_size != m.medium.sector_size {
            return bad(format!(
                "log {} has {}-byte sectors, the medium {}",
                o.path, o.sector_size, m.medium.sector_size
            ));
        }
        if !logs.insert(o.path.as_str()) {
            return bad(format!("log {} listed twice", o.path));
        }
    }
    let mut drives = BTreeSet::new();
    for d in &m.drives {
        if !drives.insert(d.id) {
            return bad(format!("drive id {} used twice", d.id));
        }
    }
    let mut passes = BTreeSet::new();
    for p in &m.passes {
        if !passes.insert(p.id) {
            return bad(format!("pass id {} used twice", p.id));
        }
        if let Some(d) = p.drive {
            if !drives.contains(&d) {
                return bad(format!("pass {} names unknown drive {d}", p.id));
            }
        }
        if !logs.contains(p.log.as_str()) {
            return bad(format!("pass {} names unknown log {}", p.id, p.log));
        }
    }
    if let Some(r) = &m.resolved {
        project_path(root, &r.path)?;
        for f in &r.files {
            project_path(root, &f.path)?;
        }
    }
    for f in &m.extras {
        project_path(root, &f.path)?;
    }
    Ok(())
}

/// Several observation logs viewed as one sample source.
pub(crate) struct Logs<'a>(pub Vec<&'a mut SampleStore>);

impl SampleSource for Logs<'_> {
    fn sector_size(&self) -> usize {
        self.0.first().map_or(0, |s| s.sector_size())
    }
    fn lbas(&self) -> Vec<i64> {
        let set: BTreeSet<i64> = self.0.iter().flat_map(|s| s.lbas()).collect();
        set.into_iter().collect()
    }
    fn samples_at(
        &mut self,
        lba: i64,
    ) -> std::result::Result<Vec<drivesalvage_merge::ReadSample>, StoreError> {
        let mut out = Vec::new();
        for s in &mut self.0 {
            out.extend(s.samples(lba)?);
        }
        Ok(out)
    }
}

impl Project {
    /// Creates a new project directory at `root` (which must not exist; its
    /// parent must) with an empty observation log, and opens it for writing.
    pub fn create(root: &Path, opts: &CreateOptions) -> Result<Project> {
        if fs::symlink_metadata(root).is_ok() {
            return Err(Error::Invalid(format!(
                "{} already exists; give a new directory",
                root.display()
            )));
        }
        let ss = opts.sector_size;
        if ss == 0 || ss as usize > drivesalvage_merge::store::MAX_SECTOR_SIZE {
            return Err(Error::Invalid(format!("sector size {ss} out of range")));
        }
        fs::create_dir(root).map_err(io_err(format!("cannot create {}", root.display())))?;
        let lock = Lock::acquire(root)?;
        for d in [OBSERVATIONS_DIR, RESOLVED_DIR, EXTRA_DIR] {
            fs::create_dir(root.join(d))
                .map_err(io_err(format!("cannot create {}", root.join(d).display())))?;
        }
        let log_rel = format!("{OBSERVATIONS_DIR}/log-0001.dsm");
        let log_path = root.join(&log_rel);
        let store = SampleStore::create(&log_path, ss as usize)
            .map_err(store_err(format!("cannot create {}", log_path.display())))?;
        let committed = store.valid_len();
        let sums = checksum::of_file(&log_path, committed, DEFAULT_CHUNK_SIZE)
            .map_err(io_err(format!("cannot read {}", log_path.display())))?;
        let t = now();
        let manifest = Manifest {
            format: FORMAT_NAME.into(),
            format_version: FORMAT_VERSION,
            created: t.clone(),
            updated: t,
            generation: 0,
            tool: ToolInfo {
                name: TOOL_NAME.into(),
                version: opts.tool_version.clone(),
                extra: Map::new(),
            },
            medium: Medium {
                kind: opts.medium.clone(),
                sector_size: ss,
                lba_range: opts.lba_range,
                extra: Map::new(),
            },
            options: opts.options.clone(),
            layout: None,
            drives: Vec::new(),
            passes: Vec::new(),
            observations: vec![ObservationLog {
                path: log_rel,
                store_version: store.version(),
                sector_size: ss,
                records: 0,
                committed_bytes: committed,
                checksums: sums,
                extra: Map::new(),
            }],
            resolved: None,
            extras: Vec::new(),
            events: EVENTS.into(),
            extra: Map::new(),
        };
        let events = EventLog::open(&root.join(EVENTS)).map_err(io_err(format!(
            "cannot create {}",
            root.join(EVENTS).display()
        )))?;
        let mut p = Project {
            root: root.to_path_buf(),
            manifest,
            lock: Some(lock),
            logs: vec![Some(store)],
            events: Some(events),
            notes: Vec::new(),
            dirty: true,
        };
        p.save()?;
        p.record_event(
            "project-created",
            &json!({
                "medium": opts.medium,
                "sector_size": ss,
                "lba_range": opts.lba_range,
                "preserve_subchannel": opts.options.preserve_subchannel,
                "preserve_timing": opts.options.preserve_timing,
            }),
        )?;
        fsutil::sync_dir(root);
        if let Some(parent) = root.parent() {
            fsutil::sync_dir(parent);
        }
        Ok(p)
    }

    /// Opens a project for reading and writing. Takes the project lock, removes a
    /// stale temporary manifest, checks every observation log against the
    /// manifest, adopts records written after the last commit, and removes
    /// resolved generations the manifest does not name.
    ///
    /// Refused (nothing changed) when a log is shorter than its committed length,
    /// or has a torn tail that starts inside the committed part.
    pub fn open(root: &Path) -> Result<Project> {
        if !root.join(MANIFEST).is_file() {
            return Err(Error::Manifest(format!(
                "{} is not a recovery project (no {MANIFEST})",
                root.display()
            )));
        }
        let lock = Lock::acquire(root)?;
        let mut notes = Vec::new();
        let tmp = fsutil::tmp_path(&root.join(MANIFEST));
        if fs::symlink_metadata(&tmp).is_ok_and(|m| m.file_type().is_file()) {
            fs::remove_file(&tmp).map_err(io_err(format!("cannot remove {}", tmp.display())))?;
            notes.push(format!(
                "removed {} left by an interrupted manifest update; the previous manifest is used",
                tmp.display()
            ));
        }
        let manifest = load_manifest(root)?;
        let events = EventLog::open(&project_path(root, &manifest.events)?)
            .map_err(io_err("cannot open the event log"))?;
        let n = manifest.observations.len();
        let mut p = Project {
            root: root.to_path_buf(),
            manifest,
            lock: Some(lock),
            logs: (0..n).map(|_| None).collect(),
            events: Some(events),
            notes,
            dirty: false,
        };
        for i in 0..n {
            p.open_log(i, i + 1 == n)?;
        }
        p.adopt_uncommitted()?;
        p.clean_resolved()?;
        if p.dirty {
            p.save()?;
        }
        let notes = p.notes.clone();
        for n in &notes {
            p.record_event("open-note", &json!({ "note": n }))?;
        }
        Ok(p)
    }

    /// Opens a project without changing anything (no lock; logs opened
    /// read-only on first use).
    pub fn open_read_only(root: &Path) -> Result<Project> {
        let manifest = load_manifest(root)?;
        let n = manifest.observations.len();
        Ok(Project {
            root: root.to_path_buf(),
            manifest,
            lock: None,
            logs: (0..n).map(|_| None).collect(),
            events: None,
            notes: Vec::new(),
            dirty: false,
        })
    }

    /// The project directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The manifest as last loaded or changed.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub(crate) fn manifest_mut(&mut self) -> &mut Manifest {
        self.dirty = true;
        &mut self.manifest
    }

    /// Bytes per observed sector.
    pub fn sector_size(&self) -> usize {
        self.manifest.medium.sector_size as usize
    }

    /// Whether the project was opened for writing.
    pub fn is_writable(&self) -> bool {
        self.lock.is_some()
    }

    /// What opening found and did (adopted records, removed leftovers, damage).
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// The absolute path of a project-relative path from the manifest.
    pub fn path_of(&self, rel: &str) -> Result<PathBuf> {
        project_path(&self.root, rel)
    }

    pub(crate) fn require_writable(&self) -> Result<()> {
        if self.lock.is_none() {
            return Err(Error::Invalid("the project was opened read-only".into()));
        }
        Ok(())
    }

    /// Opens log `i` (read-only, then writable for the active log of a writable
    /// project) after checking it against the manifest.
    fn open_log(&mut self, i: usize, active: bool) -> Result<()> {
        if self.logs[i].is_some() {
            return Ok(());
        }
        let lm = self.manifest.observations[i].clone();
        let path = project_path(&self.root, &lm.path)?;
        let meta = require_regular(&path)?;
        let ctx = format!("observation log {}", lm.path);
        let (st, rep) = SampleStore::open_read_only(&path).map_err(store_err(ctx.clone()))?;
        if st.sector_size() != lm.sector_size as usize {
            return Err(Error::Damaged(format!(
                "{ctx}: holds {}-byte sectors, the manifest says {}",
                st.sector_size(),
                lm.sector_size
            )));
        }
        if st.version() != lm.store_version {
            return Err(Error::Damaged(format!(
                "{ctx}: store version {}, the manifest says {}",
                st.version(),
                lm.store_version
            )));
        }
        if self.lock.is_some() {
            if meta.len() < lm.committed_bytes {
                return Err(Error::Damaged(format!(
                    "{ctx}: the file has {} bytes but {} were committed; committed observations are \
                     missing (run dsr verify; restore the file from a backup)",
                    meta.len(),
                    lm.committed_bytes
                )));
            }
            if st.valid_len() < lm.committed_bytes {
                return Err(Error::Damaged(format!(
                    "{ctx}: the valid records end at byte {} inside the committed {} bytes; \
                     refusing to truncate committed data (run dsr verify)",
                    st.valid_len(),
                    lm.committed_bytes
                )));
            }
            if !rep.skipped.is_empty() {
                self.notes.push(format!(
                    "{ctx}: {} damaged areas skipped (run dsr verify)",
                    rep.skipped.len()
                ));
            }
        }
        let st = if active && self.lock.is_some() {
            let (st, torn) = st.into_writable().map_err(store_err(ctx.clone()))?;
            if torn > 0 {
                self.notes.push(format!(
                    "{ctx}: removed a torn last record ({torn} bytes) left by an interrupted write"
                ));
            }
            st
        } else {
            st
        };
        self.logs[i] = Some(st);
        Ok(())
    }

    /// Opens every log (read-only projects open them on demand).
    pub fn open_logs(&mut self) -> Result<()> {
        let n = self.logs.len();
        for i in 0..n {
            self.open_log(i, self.lock.is_some() && i + 1 == n)?;
        }
        Ok(())
    }

    /// Records beyond the committed length of a log (written before a crash)
    /// become committed; passes the manifest does not know are listed as adopted.
    fn adopt_uncommitted(&mut self) -> Result<()> {
        for i in 0..self.logs.len() {
            let Some(st) = self.logs[i].as_ref() else {
                continue;
            };
            let lm = &self.manifest.observations[i];
            if st.valid_len() <= lm.committed_bytes {
                continue;
            }
            let (old_len, new_len) = (lm.committed_bytes, st.valid_len());
            let (old_records, new_records) = (lm.records, st.len());
            let counts = st.pass_counts();
            let log_rel = lm.path.clone();
            let path = project_path(&self.root, &log_rel)?;
            let sums = checksum::extend(&path, &lm.checksums, old_len, new_len)
                .map_err(io_err(format!("cannot read {}", path.display())))?;
            let lm = &mut self.manifest.observations[i];
            lm.committed_bytes = new_len;
            lm.records = new_records;
            lm.checksums = sums;
            let mut adopted = Vec::new();
            for (&pass, &n) in &counts {
                if self.manifest.pass(pass).is_none() {
                    adopted.push(pass);
                    self.manifest.passes.push(Pass {
                        id: pass,
                        drive: None,
                        kind: "adopted".into(),
                        log: log_rel.clone(),
                        started: None,
                        ended: None,
                        samples: n,
                        settings: PassSettings::default(),
                        source: None,
                        extra: Map::new(),
                    });
                }
            }
            self.manifest.passes.sort_by_key(|p| p.id);
            self.notes.push(format!(
                "observation log {log_rel}: adopted {} records ({} bytes) written after the last \
                 commit{}",
                new_records.saturating_sub(old_records),
                new_len - old_len,
                if adopted.is_empty() {
                    String::new()
                } else {
                    format!(", passes {adopted:?} listed as adopted")
                }
            ));
            self.refresh_pass_counts();
            self.dirty = true;
        }
        Ok(())
    }

    /// Removes `resolved/gen-*` directories the manifest does not name (left by
    /// an interrupted merge).
    fn clean_resolved(&mut self) -> Result<()> {
        let dir = self.root.join(RESOLVED_DIR);
        let Ok(rd) = fs::read_dir(&dir) else {
            return Ok(());
        };
        let keep = self
            .manifest
            .resolved
            .as_ref()
            .map(|r| self.root.join(&r.path));
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let is_gen = name
                .strip_prefix("gen-")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            if is_gen && is_dir && keep.as_deref() != Some(e.path().as_path()) {
                fs::remove_dir_all(e.path())
                    .map_err(io_err(format!("cannot remove {}", e.path().display())))?;
                self.notes.push(format!(
                    "removed {RESOLVED_DIR}/{name}, left by an interrupted merge"
                ));
            }
        }
        Ok(())
    }

    fn refresh_pass_counts(&mut self) {
        let mut counts: BTreeMap<(String, u32), u64> = BTreeMap::new();
        for (i, st) in self.logs.iter().enumerate() {
            if let Some(st) = st {
                let log = &self.manifest.observations[i].path;
                for (p, n) in st.pass_counts() {
                    counts.insert((log.clone(), p), n);
                }
            } else {
                return; // not all logs open: keep the recorded counts
            }
        }
        for p in &mut self.manifest.passes {
            p.samples = counts.get(&(p.log.clone(), p.id)).copied().unwrap_or(0);
        }
    }

    /// Writes the manifest atomically (generation + 1).
    pub fn save(&mut self) -> Result<()> {
        self.require_writable()?;
        self.manifest.generation += 1;
        self.manifest.updated = now();
        self.manifest.tool.name = TOOL_NAME.into();
        self.manifest.tool.version = env!("CARGO_PKG_VERSION").into();
        let mut bytes = serde_json::to_vec_pretty(&self.manifest)
            .map_err(|e| Error::Manifest(format!("cannot serialise: {e}")))?;
        bytes.push(b'\n');
        fsutil::write_atomic(&self.root.join(MANIFEST), &bytes)?;
        self.dirty = false;
        Ok(())
    }

    /// Appends an event to the case log.
    pub fn record_event(&mut self, event: &str, data: &Value) -> Result<()> {
        self.require_writable()?;
        if let Some(e) = self.events.as_mut() {
            e.record(event, data)
                .map_err(io_err("cannot append to the event log"))?;
        }
        Ok(())
    }

    /// The active observation log (the last one), open for appending.
    pub fn log_mut(&mut self) -> Result<&mut SampleStore> {
        self.require_writable()?;
        let i = self.logs.len() - 1;
        self.open_log(i, true)?;
        Ok(self.logs[i].as_mut().expect("opened above"))
    }

    /// Relative path of the active observation log.
    pub fn active_log(&self) -> &str {
        &self.manifest.observations[self.manifest.observations.len() - 1].path
    }

    /// One more than the highest pass id in the manifest or any open log.
    pub fn next_pass_id(&self) -> u32 {
        let logs = self
            .logs
            .iter()
            .flatten()
            .map(SampleStore::next_pass)
            .max()
            .unwrap_or(1);
        self.manifest.next_pass_id().max(logs)
    }

    /// Records a drive (or updates fields it did not have) and returns its id.
    pub fn ensure_drive(&mut self, info: &DriveInfo) -> Result<u32> {
        self.require_writable()?;
        if let Some(d) = self
            .manifest
            .drives
            .iter_mut()
            .find(|d| d.identity == info.identity)
        {
            let fill = |slot: &mut Option<String>, v: &Option<String>| {
                if slot.is_none() {
                    slot.clone_from(v);
                }
            };
            fill(&mut d.vendor, &info.vendor);
            fill(&mut d.product, &info.product);
            fill(&mut d.revision, &info.revision);
            fill(&mut d.serial, &info.serial);
            if d.read_offset.is_none() {
                d.read_offset = info.read_offset;
            }
            if d.identify.is_none() {
                d.identify.clone_from(&info.identify);
            }
            self.dirty = true;
            return Ok(d.id);
        }
        let id = self
            .manifest
            .drives
            .iter()
            .map(|d| d.id + 1)
            .max()
            .unwrap_or(0);
        self.manifest.drives.push(Drive {
            id,
            identity: info.identity.clone(),
            vendor: info.vendor.clone(),
            product: info.product.clone(),
            revision: info.revision.clone(),
            serial: info.serial.clone(),
            read_offset: info.read_offset,
            first_seen: Some(now()),
            identify: info.identify.clone(),
            extra: Map::new(),
        });
        self.dirty = true;
        self.record_event(
            "drive-added",
            &json!({ "id": id, "identity": info.identity }),
        )?;
        Ok(id)
    }

    /// Starts a pass: allocates a project-unique id and lists it (started now).
    pub fn begin_pass(
        &mut self,
        kind: &str,
        drive: Option<u32>,
        settings: PassSettings,
    ) -> Result<u32> {
        self.require_writable()?;
        let id = self.next_pass_id();
        self.add_pass(Pass {
            id,
            drive,
            kind: kind.into(),
            log: self.active_log().to_string(),
            started: Some(now()),
            ended: None,
            samples: 0,
            settings,
            source: None,
            extra: Map::new(),
        })?;
        Ok(id)
    }

    /// Lists a pass whose id the caller chose (it must be unused).
    pub fn add_pass(&mut self, pass: Pass) -> Result<()> {
        self.require_writable()?;
        if self.manifest.pass(pass.id).is_some() {
            return Err(Error::Invalid(format!("pass {} already exists", pass.id)));
        }
        if let Some(d) = pass.drive {
            if !self.manifest.drives.iter().any(|x| x.id == d) {
                return Err(Error::Invalid(format!("unknown drive {d}")));
            }
        }
        project_path(&self.root, &pass.log)?;
        if !self
            .manifest
            .observations
            .iter()
            .any(|o| o.path == pass.log)
        {
            return Err(Error::Invalid(format!("unknown log {}", pass.log)));
        }
        self.manifest.passes.push(pass);
        self.manifest.passes.sort_by_key(|p| p.id);
        self.dirty = true;
        Ok(())
    }

    /// A listed pass, for changing its end time, settings or source.
    pub fn pass_mut(&mut self, id: u32) -> Option<&mut Pass> {
        self.dirty = true;
        self.manifest.passes.iter_mut().find(|p| p.id == id)
    }

    /// Ends a pass now.
    pub fn end_pass(&mut self, id: u32) -> Result<()> {
        let t = now();
        let p = self
            .pass_mut(id)
            .ok_or_else(|| Error::Invalid(format!("unknown pass {id}")))?;
        p.ended = Some(t);
        Ok(())
    }

    /// Sets the medium's LBA range.
    pub fn set_lba_range(&mut self, range: Option<[i64; 2]>) {
        self.manifest.medium.lba_range = range;
        self.dirty = true;
    }

    /// Sets the sessions and tracks.
    pub fn set_layout(&mut self, layout: Option<Layout>) {
        self.manifest.layout = layout;
        self.dirty = true;
    }

    /// Drops grey (protection-significant) extensions the project did not opt
    /// into; returns how many.
    fn strip_grey(&self, r: &mut Record) -> u64 {
        let o = &self.manifest.options;
        let before = r.meta.extensions.len();
        r.meta.extensions.retain(|e| match e.tag {
            ext::SUBCHANNEL_PW_RAW | ext::SUBCHANNEL_Q => o.preserve_subchannel,
            ext::READ_DURATION_US => o.preserve_timing,
            _ => true,
        });
        (before - r.meta.extensions.len()) as u64
    }

    /// Appends observations to the active log, with one write. Every record's
    /// pass must be listed ([`Self::begin_pass`]). Subchannel and timing
    /// extensions are kept only if the project opted in; others are dropped (and
    /// counted). Durable after [`Self::commit`].
    pub fn add_records(&mut self, records: Vec<Record>) -> Result<AddReport> {
        self.require_writable()?;
        let active = self.active_log().to_string();
        let mut rep = AddReport::default();
        let mut records = records;
        for r in &mut records {
            match self.manifest.pass(r.sample.pass) {
                Some(p) if p.log == active => {}
                Some(_) => {
                    return Err(Error::Invalid(format!(
                        "pass {} belongs to another log",
                        r.sample.pass
                    )))
                }
                None => {
                    return Err(Error::Invalid(format!(
                        "pass {} is not listed; begin the pass first",
                        r.sample.pass
                    )))
                }
            }
            rep.stripped_extensions += self.strip_grey(r);
        }
        let st = self.log_mut()?;
        st.append_records(&records)
            .map_err(store_err(format!("cannot append to {active}")))?;
        rep.records = records.len() as u64;
        self.dirty = true;
        Ok(rep)
    }

    /// Makes appended observations durable and commits them and every manifest
    /// change: syncs the active log, extends its checksums, recounts the passes
    /// and replaces the manifest atomically.
    pub fn commit(&mut self) -> Result<()> {
        self.require_writable()?;
        let i = self.logs.len() - 1;
        self.open_log(i, true)?;
        let st = self.logs[i].as_mut().expect("opened above");
        st.sync()
            .map_err(store_err("cannot sync the observation log"))?;
        let (len, records) = (st.valid_len(), st.len());
        let lm = &self.manifest.observations[i];
        if len != lm.committed_bytes || records != lm.records {
            let path = project_path(&self.root, &lm.path)?;
            let sums = checksum::extend(&path, &lm.checksums, lm.committed_bytes, len)
                .map_err(io_err(format!("cannot read {}", path.display())))?;
            let lm = &mut self.manifest.observations[i];
            lm.checksums = sums;
            lm.committed_bytes = len;
            lm.records = records;
            self.dirty = true;
        }
        self.refresh_pass_counts();
        self.save()
    }

    /// LBAs with at least one observation, ascending.
    pub fn lbas(&mut self) -> Result<Vec<i64>> {
        self.open_logs()?;
        Ok(Logs(self.logs.iter_mut().flatten().collect()).lbas())
    }

    /// Every observation of `lba` (all logs), with timestamps and extensions.
    pub fn records(&mut self, lba: i64) -> Result<Vec<Record>> {
        self.open_logs()?;
        let mut out = Vec::new();
        for (i, st) in self.logs.iter_mut().enumerate() {
            if let Some(st) = st {
                out.extend(st.records(lba).map_err(store_err(format!(
                    "observation log {}",
                    self.manifest.observations[i].path
                )))?);
            }
        }
        Ok(out)
    }

    /// All open logs as one sample source.
    pub(crate) fn sample_source(&mut self) -> Result<Logs<'_>> {
        self.open_logs()?;
        Ok(Logs(self.logs.iter_mut().flatten().collect()))
    }

    /// Total observation records committed.
    pub fn total_records(&self) -> u64 {
        self.manifest.observations.iter().map(|o| o.records).sum()
    }

    /// Stores opt-in extra data (e.g. DPM or timing measurements, a subchannel
    /// dump) as `extra/<name>`, checksummed in the manifest. `role` `subchannel`
    /// needs the project's `preserve_subchannel` option, `timing` and `dpm` need
    /// `preserve_timing`; anything else is refused, so nothing protection-relevant
    /// is ever written without the operator's explicit request.
    pub fn add_extra(&mut self, name: &str, role: &str, bytes: &[u8]) -> Result<()> {
        self.require_writable()?;
        let o = &self.manifest.options;
        let allowed = match role {
            "subchannel" => o.preserve_subchannel,
            "timing" | "dpm" => o.preserve_timing,
            _ => {
                return Err(Error::Invalid(format!(
                    "unknown extra role {role:?} (subchannel, timing or dpm)"
                )))
            }
        };
        if !allowed {
            return Err(Error::Invalid(format!(
                "{role} data is protection-significant and is kept only when the project opts \
                 in (dsr init --preserve-{})",
                if role == "subchannel" {
                    "subchannel"
                } else {
                    "timing"
                }
            )));
        }
        let rel = format!("{EXTRA_DIR}/{name}");
        let path = project_path(&self.root, &rel)?;
        if name.contains('/') || self.manifest.extras.iter().any(|f| f.path == rel) {
            return Err(Error::Invalid(format!(
                "extra {name:?} is not a new plain name"
            )));
        }
        fs::create_dir_all(self.root.join(EXTRA_DIR))
            .map_err(io_err("cannot create the extra directory"))?;
        fsutil::write_new(&path, bytes)?;
        self.manifest.extras.push(TrackedFile {
            path: rel.clone(),
            role: role.into(),
            size: bytes.len() as u64,
            checksums: checksum::of_bytes(bytes, DEFAULT_CHUNK_SIZE),
            extra: Map::new(),
        });
        self.dirty = true;
        self.record_event("extra-added", &json!({ "path": rel, "role": role }))?;
        self.save()
    }
}
