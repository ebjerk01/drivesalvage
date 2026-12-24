// SPDX-License-Identifier: GPL-3.0-or-later
//! A repository on disk: create, open, lock, write files atomically, load
//! the index and the snapshots, read blobs. See docs/FBACKUP-FORMAT.md.
//!
//! ```text
//! REPO/config.json            format, version, flags, chunking, parity
//! REPO/packs/ab/<id>.pack     packs (and <id>.ecc parity sidecars)
//! REPO/index/<id>.idx         index files
//! REPO/snapshots/<id>.snap    snapshot files
//! REPO/tmp/                   files being written
//! REPO/lock                   flock(2): exclusive for run/prune
//! ```
//!
//! Crash safety: every file is written under `tmp/`, synced, then renamed
//! into place and its folder synced. Packs go first, then the index file
//! that lists them, then the snapshot. A run that dies leaves at most
//! unreferenced packs, which `prune` removes; earlier snapshots are never
//! touched.
//!
//! Provenance: original code. Atomic replacement by rename(2) and
//! durability by fsync(2) of the file and its folder, as POSIX describes
//! them; advisory locks with flock(2) (Rust `File::lock`).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::chunker::ChunkerParams;
use crate::format::{KNOWN_FLAGS, MAX_SNAPSHOT_FILE, REPO_FORMAT, VERSION};
use crate::index::{self, Index, Loc, MAX_INDEX_FILE};
use crate::pack::{self, Compression};
use crate::snapshot::Snapshot;
use crate::tree::Tree;
use crate::{io_err, Error, Id, Result};

/// Parity of packs (drivesalvage-ecc sidecars).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parity {
    /// Reed-Solomon parity layers of 255 (16 low, 32 normal, 64 high).
    pub roots: u16,
    /// ECC block size in bytes.
    pub block_size: u32,
}

/// `config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub format: String,
    pub version: u16,
    /// Feature flags; none are defined yet (bit 0 is reserved for
    /// encryption). A reader refuses flags it does not know.
    #[serde(default)]
    pub flags: u16,
    /// Reserved for encryption parameters; must be absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<serde_json::Value>,
    /// Random repository id (hex).
    pub id: String,
    pub created: String,
    pub chunker: ChunkerParams,
    pub compression: Compression,
    /// Target pack size in bytes.
    pub pack_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parity: Option<Parity>,
}

/// Choices for a new repository.
#[derive(Debug, Clone, Default)]
pub struct InitOptions {
    pub compression: Compression,
    /// Parity layers (roots); `None`: no parity.
    pub parity_roots: Option<u16>,
    /// Normal chunk size (power of two); `None`: 1 MiB.
    pub chunk_avg: Option<u32>,
    /// Target pack size; `None`: 16 MiB.
    pub pack_size: Option<u64>,
}

/// Readable snapshots with their ids, oldest first.
pub type SnapshotList = Vec<(Id, Snapshot)>;

/// An open repository.
#[derive(Debug)]
pub struct Repo {
    pub root: PathBuf,
    pub config: Config,
    /// Open packs, for reading blobs.
    packs: Mutex<HashMap<Id, File>>,
}

/// A held repository lock; released on drop.
#[derive(Debug)]
pub struct Lock(#[allow(dead_code)] Option<File>);

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn random_hex() -> String {
    let mut b = [0u8; 16];
    let ok = File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b))
        .is_ok();
    if !ok {
        let seed = format!("{}-{}", crate::format::now_ns(), std::process::id());
        b.copy_from_slice(&Id::of(seed.as_bytes()).0[..16]);
    }
    crate::format::hex(&b)
}

/// Syncs a folder so a rename in it is durable.
pub fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| io_err(dir.display(), e))
}

impl Repo {
    /// Creates a repository in `root`, which must not exist or be an empty
    /// folder.
    pub fn init(root: &Path, o: &InitOptions) -> Result<Repo> {
        if let Ok(mut rd) = fs::read_dir(root) {
            if rd.next().is_some() {
                return Err(Error::Exists(format!(
                    "{} is not empty; a new repository needs a new or empty folder",
                    root.display()
                )));
            }
        } else if root.exists() {
            return Err(Error::Invalid(format!(
                "{} is not a folder",
                root.display()
            )));
        }
        let chunker = match o.chunk_avg {
            Some(a) => ChunkerParams::with_avg(a).map_err(Error::Invalid)?,
            None => ChunkerParams::default(),
        };
        let pack_size = o.pack_size.unwrap_or(16 << 20);
        if !((1 << 20)..=(1 << 30)).contains(&pack_size) {
            return Err(Error::Invalid("pack size: 1 MiB to 1 GiB".into()));
        }
        let parity = match o.parity_roots {
            Some(r) if (1..=254).contains(&r) => Some(Parity {
                roots: r,
                block_size: 4096,
            }),
            Some(r) => return Err(Error::Invalid(format!("{r} parity layers: 1 to 254"))),
            None => None,
        };
        let config = Config {
            format: REPO_FORMAT.into(),
            version: VERSION,
            flags: 0,
            encryption: None,
            id: random_hex(),
            created: crate::format::rfc3339(crate::format::now_ns()),
            chunker,
            compression: o.compression,
            pack_size,
            parity,
        };
        for d in ["", "packs", "index", "snapshots", "tmp"] {
            let p = root.join(d);
            fs::create_dir_all(&p).map_err(|e| io_err(p.display(), e))?;
        }
        let readme = "This folder is a drivesalvage file backup repository.\n\
                      Do not change or delete files in it by hand: use\n\
                      `drivesalvage backup` (see docs/FBACKUP.md).\n";
        fs::write(root.join("README.txt"), readme)
            .map_err(|e| io_err(root.join("README.txt").display(), e))?;
        let repo = Repo {
            root: root.to_path_buf(),
            config,
            packs: Mutex::new(HashMap::new()),
        };
        let mut text = serde_json::to_vec_pretty(&repo.config).unwrap_or_default();
        text.push(b'\n');
        // config.json last: its presence marks a complete repository.
        repo.write_atomic(&root.join("config.json"), &text)?;
        Ok(repo)
    }

    /// Opens an existing repository.
    pub fn open(root: &Path) -> Result<Repo> {
        let cp = root.join("config.json");
        let b = match fs::read(&cp) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::NotFound(format!(
                    "{} is not a backup repository (no config.json); create one with \
                     `drivesalvage backup init`",
                    root.display()
                )))
            }
            Err(e) => return Err(io_err(cp.display(), e)),
        };
        let config: Config = serde_json::from_slice(&b)
            .map_err(|e| Error::Corrupt(format!("{}: {e}", cp.display())))?;
        if config.format != REPO_FORMAT {
            return Err(Error::Invalid(format!(
                "{} is not a drivesalvage backup repository",
                root.display()
            )));
        }
        if config.version != VERSION {
            return Err(Error::Unsupported(format!(
                "repository format version {} (this drivesalvage reads version {VERSION})",
                config.version
            )));
        }
        if config.flags & !KNOWN_FLAGS != 0 || config.encryption.is_some() {
            return Err(Error::Unsupported(
                "an encrypted or newer repository; update drivesalvage".into(),
            ));
        }
        config.chunker.validate().map_err(Error::Corrupt)?;
        if let Some(p) = config.parity {
            if !(1..=254).contains(&p.roots) {
                return Err(Error::Corrupt("parity layers out of range".into()));
            }
        }
        Ok(Repo {
            root: root.to_path_buf(),
            config,
            packs: Mutex::new(HashMap::new()),
        })
    }

    /// Locks the repository: `exclusive` for writers (run, prune, repair),
    /// shared for readers. `wait`: block until free, else fail at once.
    ///
    /// A reader of a repository it cannot write (a backup disk mounted
    /// read-only, another user's repository) takes the shared lock on the
    /// existing lock file opened read-only (`flock` does not need write
    /// access), or none when there is no lock file: then no backup has ever
    /// run here, and none can run through this read-only path.
    pub fn lock(&self, exclusive: bool, wait: bool) -> Result<Lock> {
        let p = self.root.join("lock");
        let f = match File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&p)
        {
            Ok(f) => f,
            Err(e)
                if !exclusive
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::ReadOnlyFilesystem
                            | std::io::ErrorKind::PermissionDenied
                    ) =>
            {
                match File::open(&p) {
                    Ok(f) => f,
                    Err(e2) if e2.kind() == std::io::ErrorKind::NotFound => return Ok(Lock(None)),
                    Err(_) => return Err(io_err(p.display(), e)),
                }
            }
            Err(e) => return Err(io_err(p.display(), e)),
        };
        let r = match (exclusive, wait) {
            (true, true) => f.lock().map_err(std::fs::TryLockError::Error),
            (false, true) => f.lock_shared().map_err(std::fs::TryLockError::Error),
            (true, false) => f.try_lock(),
            (false, false) => f.try_lock_shared(),
        };
        match r {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                let who = fs::read_to_string(&p).unwrap_or_default();
                let who = who.trim();
                return Err(Error::Locked(format!(
                    "the repository is in use by another backup or prune{}; try again \
                     when it has finished",
                    if who.is_empty() {
                        String::new()
                    } else {
                        format!(" ({who})")
                    }
                )));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(io_err(p.display(), e)),
        }
        if exclusive {
            let mut g = &f;
            let _ = g.set_len(0);
            let _ = writeln!(
                g,
                "pid {} since {}",
                std::process::id(),
                crate::format::rfc3339(crate::format::now_ns())
            );
        }
        Ok(Lock(Some(f)))
    }

    /// A new file name under `tmp/`.
    pub fn tmp_path(&self, what: &str) -> PathBuf {
        self.root.join("tmp").join(format!(
            "{what}-{}-{}-{}",
            std::process::id(),
            crate::format::now_ns(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// Writes `bytes` to `dest` atomically (tmp, fsync, rename, fsync dir).
    pub fn write_atomic(&self, dest: &Path, bytes: &[u8]) -> Result<()> {
        let tmp = self.tmp_path("w");
        let mut f = File::options()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| io_err(tmp.display(), e))?;
        f.write_all(bytes)
            .and_then(|_| f.sync_all())
            .map_err(|e| io_err(tmp.display(), e))?;
        drop(f);
        self.move_into_place(&tmp, dest)
    }

    /// Renames a synced file from `tmp/` to `dest` and syncs the folder.
    pub fn move_into_place(&self, tmp: &Path, dest: &Path) -> Result<()> {
        let dir = dest
            .parent()
            .ok_or_else(|| Error::Invalid("no parent folder".into()))?;
        fs::create_dir_all(dir).map_err(|e| io_err(dir.display(), e))?;
        fs::rename(tmp, dest).map_err(|e| {
            let _ = fs::remove_file(tmp);
            io_err(dest.display(), e)
        })?;
        sync_dir(dir)
    }

    /// Files `dir/*.ext` whose stem is an id, with their sizes.
    fn listed(&self, dir: &str, ext: &str, nested: bool) -> Result<Vec<(Id, PathBuf, u64)>> {
        let base = self.root.join(dir);
        let mut dirs = vec![base.clone()];
        if nested {
            dirs = match fs::read_dir(&base) {
                Ok(rd) => rd
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(io_err(base.display(), e)),
            };
        }
        let mut out = Vec::new();
        for d in dirs {
            let rd = match fs::read_dir(&d) {
                Ok(r) => r,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_err(d.display(), e)),
            };
            for e in rd.filter_map(|e| e.ok()) {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some(ext) {
                    continue;
                }
                let Some(id) = p.file_stem().and_then(|s| s.to_str()).and_then(Id::parse) else {
                    continue;
                };
                let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                out.push((id, p, len));
            }
        }
        out.sort_by_key(|x| x.0);
        Ok(out)
    }

    /// Every pack file: id, path, size.
    pub fn pack_files(&self) -> Result<Vec<(Id, PathBuf, u64)>> {
        self.listed("packs", "pack", true)
    }

    pub fn index_files(&self) -> Result<Vec<(Id, PathBuf, u64)>> {
        self.listed("index", "idx", false)
    }

    pub fn snapshot_files(&self) -> Result<Vec<(Id, PathBuf, u64)>> {
        self.listed("snapshots", "snap", false)
    }

    /// Loads every index file. Damaged ones are skipped and described in
    /// the returned problems (`verify --repair` rebuilds them from packs).
    pub fn load_index(&self) -> Result<(Index, Vec<String>)> {
        let mut idx = Index::default();
        let mut problems = Vec::new();
        for (id, p, len) in self.index_files()? {
            if len > MAX_INDEX_FILE {
                problems.push(format!("{}: too large for an index file", p.display()));
                continue;
            }
            match fs::read(&p)
                .map_err(|e| io_err(p.display(), e))
                .and_then(|b| index::decode(&b, Some(&id)))
            {
                Ok(locs) => locs.into_iter().for_each(|l| idx.insert(l)),
                Err(e) => problems.push(format!("index file {}: {e}", id.short())),
            }
        }
        Ok((idx, problems))
    }

    /// Writes an index file listing `locs`; returns its id.
    pub fn write_index(&self, locs: &[Loc]) -> Result<Id> {
        let (b, id) = index::encode(locs);
        let dest = self.root.join("index").join(format!("{}.idx", id.hex()));
        self.write_atomic(&dest, &b)?;
        Ok(id)
    }

    /// Every readable snapshot, oldest first, plus problems with the others.
    pub fn snapshots(&self) -> Result<(SnapshotList, Vec<String>)> {
        let mut out = Vec::new();
        let mut problems = Vec::new();
        for (id, p, len) in self.snapshot_files()? {
            if len > MAX_SNAPSHOT_FILE {
                problems.push(format!("snapshot {}: file too large", id.short()));
                continue;
            }
            match fs::read(&p)
                .map_err(|e| io_err(p.display(), e))
                .and_then(|b| Snapshot::decode(&b, Some(&id)))
            {
                Ok(s) => out.push((id, s)),
                Err(e) => problems.push(format!("snapshot {}: {e}", id.short())),
            }
        }
        out.sort_by(|a, b| a.1.time_ns.cmp(&b.1.time_ns).then(a.0.cmp(&b.0)));
        Ok((out, problems))
    }

    /// Writes a snapshot file; returns its id.
    pub fn write_snapshot(&self, s: &Snapshot) -> Result<Id> {
        let b = s.encode();
        let id = Id::of(&b);
        let dest = self.snapshot_path(&id);
        self.write_atomic(&dest, &b)?;
        Ok(id)
    }

    pub fn snapshot_path(&self, id: &Id) -> PathBuf {
        self.root
            .join("snapshots")
            .join(format!("{}.snap", id.hex()))
    }

    /// A snapshot by id prefix (at least 4 hex digits), `latest`, or
    /// `latest:JOB` (the newest of a job).
    pub fn find_snapshot(&self, spec: &str) -> Result<(Id, Snapshot)> {
        let (list, _) = self.snapshots()?;
        let pick = if spec == "latest" {
            list.into_iter().last()
        } else if let Some(job) = spec.strip_prefix("latest:") {
            list.into_iter()
                .rfind(|(_, s)| s.job.as_deref() == Some(job))
        } else {
            let want = spec.to_ascii_lowercase();
            if want.len() < 4 || !want.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err(Error::Invalid(format!(
                    "'{spec}': give a snapshot id (at least 4 hex digits), latest or latest:JOB"
                )));
            }
            let mut m: Vec<_> = list
                .into_iter()
                .filter(|(id, _)| id.hex().starts_with(&want))
                .collect();
            if m.len() > 1 {
                return Err(Error::Invalid(format!(
                    "'{spec}' matches {} snapshots; give more digits",
                    m.len()
                )));
            }
            m.pop()
        };
        pick.ok_or_else(|| Error::NotFound(format!("no snapshot '{spec}' in the repository")))
    }

    /// Reads blob `id`, trying every copy the index knows; checks it.
    pub fn blob(&self, idx: &Index, id: &Id) -> Result<Vec<u8>> {
        let locs = idx.get(id);
        if locs.is_empty() {
            return Err(Error::NotFound(format!(
                "blob {} is not in the index",
                id.short()
            )));
        }
        let mut last = None;
        for l in locs {
            match self.read_loc(l) {
                Ok(b) => return Ok(b),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| Error::NotFound(id.short())))
    }

    fn read_loc(&self, l: &Loc) -> Result<Vec<u8>> {
        let f = self.pack_handle(&l.pack)?;
        pack::read_blob(&f, &l.entry)
    }

    /// Reads the stored (compressed) bytes of a blob, header checked.
    pub fn stored(&self, l: &Loc) -> Result<Vec<u8>> {
        let f = self.pack_handle(&l.pack)?;
        pack::read_stored(&f, &l.entry)
    }

    fn pack_handle(&self, id: &Id) -> Result<File> {
        let mut g = self.packs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = g.get(id) {
            return f.try_clone().map_err(|e| Error::Io(e.to_string()));
        }
        let p = pack::pack_path(&self.root, id);
        let f = File::open(&p).map_err(|e| io_err(p.display(), e))?;
        if g.len() >= 64 {
            g.clear();
        }
        let c = f.try_clone().map_err(|e| Error::Io(e.to_string()))?;
        g.insert(*id, f);
        Ok(c)
    }

    /// Forgets open pack handles (after packs were replaced or removed).
    pub fn forget_handles(&self) {
        self.packs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Reads and checks a tree blob.
    pub fn tree(&self, idx: &Index, id: &Id) -> Result<Tree> {
        Tree::decode(&self.blob(idx, id)?)
    }

    /// Removes files left in `tmp/` by runs that died (call with the
    /// exclusive lock held).
    pub fn clean_tmp(&self) -> u64 {
        let mut n = 0;
        if let Ok(rd) = fs::read_dir(self.root.join("tmp")) {
            for e in rd.filter_map(|e| e.ok()) {
                if fs::remove_file(e.path()).is_ok() {
                    n += 1;
                }
            }
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn init_open_lock() {
        let d = TempDir::new("repo");
        let root = d.join("r");
        let r = Repo::init(
            &root,
            &InitOptions {
                parity_roots: Some(16),
                ..InitOptions::default()
            },
        )
        .unwrap();
        assert!(matches!(
            Repo::init(&root, &InitOptions::default()),
            Err(Error::Exists(_))
        ));
        let o = Repo::open(&root).unwrap();
        assert_eq!(o.config, r.config);
        assert_eq!(o.config.parity.unwrap().roots, 16);
        let l = o.lock(true, false).unwrap();
        assert!(matches!(r.lock(true, false), Err(Error::Locked(_))));
        assert!(matches!(r.lock(false, false), Err(Error::Locked(_))));
        drop(l);
        // A child that another test in this process is spawning holds a copy
        // of the lock's descriptor until its exec (flock locks belong to the
        // open file description), so the first try right after the drop may
        // still see the lock: try for a while.
        let relock = |repo: &Repo| {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match repo.lock(false, false) {
                    Err(Error::Locked(_)) if std::time::Instant::now() < until => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    other => break other.unwrap(),
                }
            }
        };
        let a = relock(&r);
        let _b = relock(&o);
        drop(a);
        assert!(matches!(
            Repo::open(&d.join("nothing")),
            Err(Error::NotFound(_))
        ));
        // Unknown flags (a future encrypted repository) are refused.
        let mut c: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
        c["flags"] = 1.into();
        fs::write(root.join("config.json"), c.to_string()).unwrap();
        assert!(matches!(Repo::open(&root), Err(Error::Unsupported(_))));
        fs::write(root.join("config.json"), b"{garbage").unwrap();
        assert!(matches!(Repo::open(&root), Err(Error::Corrupt(_))));
    }

    /// A backup disk mounted read-only (found on a USB SSD, docs/HWTEST.md):
    /// restore and verify failed creating the lock file. Simulated with
    /// permissions, so skipped as root (which ignores them).
    #[test]
    fn readers_lock_a_repository_they_cannot_write() {
        use std::os::unix::fs::PermissionsExt;
        let d = TempDir::new("rorepo");
        let root = d.join("r");
        let r = Repo::init(&root, &InitOptions::default()).unwrap();
        drop(r.lock(true, false).unwrap());
        let mode =
            |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        mode(&root.join("lock"), 0o444);
        mode(&root, 0o555);
        if File::create(root.join("probe")).is_ok() {
            eprintln!("skipped: permissions are not enforced here (root?)");
            mode(&root, 0o755);
            return;
        }
        let o = Repo::open(&root).unwrap();
        let a = o
            .lock(false, false)
            .expect("shared lock through a read-only descriptor");
        assert!(
            matches!(o.lock(true, false), Err(Error::Io(..))),
            "writers still fail"
        );
        drop(a);
        // No lock file at all: readers go on without one.
        mode(&root, 0o755);
        fs::remove_file(root.join("lock")).unwrap();
        mode(&root, 0o555);
        assert!(o.lock(false, false).is_ok());
        mode(&root, 0o755);
    }
}
