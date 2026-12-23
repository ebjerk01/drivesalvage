// SPDX-License-Identifier: GPL-3.0-or-later
//! What the Files page can open, as one interface: a disk image or rescued
//! disk (raw with its mapfile; qcow2, VMDK, VDI, E01, VHD(X) and DMG found by
//! their signature; `.dsvol` RAID/LVM volume files), a ZFS pool from its
//! member images (a dataset or snapshot at a chosen txg), and Android images
//! (GPT dumps, `super` images, sparse images, EROFS/F2FS/ext4 partitions).
//! Each one lists into a [`diskfiles::Tree`] with the same intact /
//! damaged / deleted ratings, and copies the chosen files out into a new or
//! empty folder without replacing anything.
//!
//! Disk images go through [`diskfiles`]; ZFS and Android are thin layers
//! over the reader crates (through the `drivesalvage` library's `zfs` and
//! `android` modules), never the command line. Everything is read-only;
//! encrypted ZFS datasets and Android FBE/FDE volumes are reported, not
//! decrypted.
//!
//! Provenance: original code over the drivesalvage library API.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage::android;
use drivesalvage::disk::diskfs::partition::Partition;
use drivesalvage::disk::{self, Volume};
use drivesalvage::zfs::{self as zcli, reader as zr, Sub, Target, ZfsArgs};
use serde_json::json;

use crate::diskfiles::{self, Copied, Node, Pick, Scanned, State, Tree};
use crate::{human, jobs, Result, Update};

/// Where the files come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A disk image or rescued disk: raw (with its mapfile), a virtual-disk
    /// container, or a `.dsvol` RAID/LVM volume file.
    Image {
        image: PathBuf,
        map: Option<PathBuf>,
    },
    /// A ZFS pool from its member images.
    Zfs(ZfsTarget),
    /// An Android image (dump, `super`, sparse, partition image); `slot`
    /// picks the A/B metadata slot of a `super` image.
    Android { image: PathBuf, slot: u32 },
}

/// A dataset of a ZFS pool at a txg.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ZfsTarget {
    /// The member images (whole-disk images with a ZFS partition work too).
    pub members: Vec<PathBuf>,
    /// The txg to read; `None`: the newest whose MOS reads.
    pub txg: Option<u64>,
    /// `pool/fs` or `pool/fs@snap`; `None`: the pool's root dataset.
    pub dataset: Option<String>,
    /// Also list the files still in the delete queue.
    pub deleted: bool,
}

impl Source {
    /// The first input file (for names and folders).
    pub fn path(&self) -> &Path {
        match self {
            Source::Image { image, .. } | Source::Android { image, .. } => image,
            Source::Zfs(t) => t.members.first().map_or(Path::new(""), |p| p.as_path()),
        }
    }

    /// The job label: the first input's file name.
    pub fn label(&self) -> String {
        self.path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// What a file is, to suggest how to open it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detected {
    /// A raw disk or partition image (or nothing recognised).
    Raw,
    /// A virtual-disk container: `qcow2`, `vmdk`, `vdi`, `e01`, `vhd` ...
    Container(String),
    /// A `.dsvol` RAID/LVM volume file.
    Volume,
    /// A ZFS pool member, with one line about it.
    ZfsMember(String),
    /// An Android image, with what it holds.
    Android(String),
}

impl Detected {
    /// One line for people.
    pub fn text(&self) -> String {
        match self {
            Detected::Raw => "Disk or partition image".into(),
            Detected::Container(k) => format!("{} virtual disk", k.to_uppercase()),
            Detected::Volume => "RAID / LVM volume file (.dsvol)".into(),
            Detected::ZfsMember(l) => format!("ZFS pool member: {l}"),
            Detected::Android(d) => format!("Android image: {d}"),
        }
    }
}

/// Partition names that mark an Android device dump.
const ANDROID_NAMES: [&str; 8] = [
    "super", "userdata", "system", "system_a", "vendor", "vendor_a", "boot_a", "metadata",
];

/// Look at a file (read-only, a few headers): which entry point opens it.
pub fn detect(path: &Path) -> Detected {
    if let Some(m) = crate::zfs::member(path) {
        return Detected::ZfsMember(m.line());
    }
    if let Ok(o) = disk::open(path, None, false) {
        match o.container {
            Some("volume") => return Detected::Volume,
            Some(k) => return Detected::Container(k.to_owned()),
            None => {}
        }
    }
    if let Ok(input) = android::Input::new(path, None, true, false) {
        if let Ok(inf) = android::info(&input, None, 0) {
            use android::lib::Content;
            let named = inf
                .partitions
                .iter()
                .any(|p| ANDROID_NAMES.contains(&p.name.as_str()));
            let what = match inf.content {
                Content::Sparse => Some("a sparse image".to_owned()),
                Content::Super => Some("dynamic partitions (super)".to_owned()),
                Content::PartitionTable if named => Some(format!(
                    "a device dump with {} partitions",
                    inf.partitions.len()
                )),
                _ => None,
            };
            if let Some(w) = what {
                return Detected::Android(w);
            }
        }
    }
    Detected::Raw
}

/// The mapfile of a raw image (next to it); containers and volume files
/// carry their own damage, so they get none.
pub fn map_for(image: &Path) -> Option<PathBuf> {
    let m = crate::images::find_map(image).or_else(|| disk::find_map(image))?;
    match disk::open(image, None, false) {
        Ok(o) if o.container.is_some() => None,
        _ => Some(m),
    }
}

/// Whether `p` is a folder copies may go into: new, or empty.
pub fn usable_out(p: &Path) -> bool {
    !p.exists()
        || std::fs::read_dir(p)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false)
}

/// List the files of `src` (a logged job). `search`: also search a disk
/// image for lost partitions.
pub fn scan(
    src: &Source,
    search: bool,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Scanned> {
    match src {
        Source::Image { image, map } => {
            diskfiles::scan(image, map.as_deref(), search, stop, update)
        }
        Source::Zfs(t) => zfs_scan(t, stop, update),
        Source::Android { image, slot } => android_scan(image, *slot, stop, update),
    }
}

/// Copy what `picks` choose of a scan of `src` into `out` (new or empty):
/// damaged files with zeros where nothing could be read, deleted ones
/// apart; nothing is replaced.
pub fn copy(
    src: &Source,
    scanned: &Scanned,
    picks: &[Pick],
    deleted: bool,
    out: &Path,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Copied> {
    if !usable_out(out) {
        return Err(format!(
            "{} is not empty: choose a new or empty folder (nothing is replaced)",
            out.display()
        ));
    }
    if picks.is_empty() {
        return Err("Nothing chosen to copy".into());
    }
    match src {
        Source::Image { image, .. } => diskfiles::copy(
            &diskfiles::Copy {
                image: image.clone(),
                map: scanned.map.clone(),
                volumes: scanned.volumes.clone(),
                picks: picks.to_vec(),
                deleted,
                out: out.to_owned(),
            },
            stop,
            update,
        ),
        Source::Zfs(t) => zfs_copy(t, picks, deleted, out, stop, update),
        Source::Android { image, slot } => {
            android_copy(image, *slot, scanned, picks, out, stop, update)
        }
    }
}

// ---- a tree from paths ----

/// One file or folder for [`tree_of`].
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// Path components from the volume root.
    pub components: Vec<String>,
    pub dir: bool,
    pub size: Option<u64>,
    pub state: State,
    pub deleted: bool,
    pub mtime: Option<String>,
    pub detail: String,
}

/// The most entries taken into a tree (a hostile listing cannot make the
/// app allocate without bound).
pub const MAX_ITEMS: usize = 1_000_000;

/// A tree of volume rows (`roots`: name and detail) and their items, sorted
/// as [`Tree::build`] sorts: folders first, then by name, live before
/// deleted. Folders missing from the listing are made up on the way.
pub fn tree_of(volumes: Vec<(String, String, Vec<Item>)>) -> Tree {
    let mut t = Tree::default();
    let mut taken = 0usize;
    for (vi, (name, detail, items)) in volumes.into_iter().enumerate() {
        t.nodes.push(Node {
            name,
            path: "/".into(),
            volume: vi,
            dir: true,
            size: None,
            state: State::Volume,
            deleted: false,
            reconstructed: false,
            made_up: false,
            mtime: None,
            detail,
            entry: None,
            children: Vec::new(),
        });
        let root = t.nodes.len() - 1;
        t.roots.push(root);
        let mut index: HashMap<(usize, String, bool), usize> = HashMap::new();
        for mut it in items {
            it.components
                .retain(|c| !c.is_empty() && c != "." && c != "..");
            if it.components.is_empty() {
                continue;
            }
            taken += 1;
            if taken > MAX_ITEMS {
                break;
            }
            let mut parent = root;
            let last = it.components.len() - 1;
            for (k, c) in it.components.iter().enumerate() {
                let path = format!("/{}", it.components[..=k].join("/"));
                let key = (parent, c.clone(), it.deleted && k == last);
                if k < last {
                    let found = index
                        .get(&(parent, c.clone(), false))
                        .or_else(|| index.get(&(parent, c.clone(), true)))
                        .copied();
                    parent = match found {
                        Some(n) => n,
                        None => {
                            t.nodes.push(Node {
                                name: c.clone(),
                                path,
                                volume: vi,
                                dir: true,
                                size: None,
                                state: if it.deleted {
                                    State::Good
                                } else {
                                    State::Intact
                                },
                                deleted: it.deleted,
                                reconstructed: false,
                                made_up: false,
                                mtime: None,
                                detail: String::new(),
                                entry: None,
                                children: Vec::new(),
                            });
                            let n = t.nodes.len() - 1;
                            t.nodes[parent].children.push(n);
                            index.insert((parent, c.clone(), it.deleted), n);
                            n
                        }
                    };
                    continue;
                }
                let node = Node {
                    name: c.clone(),
                    path,
                    volume: vi,
                    dir: it.dir,
                    size: if it.dir { None } else { it.size },
                    state: it.state,
                    deleted: it.deleted,
                    reconstructed: false,
                    made_up: false,
                    mtime: it.mtime.clone(),
                    detail: it.detail.clone(),
                    entry: None,
                    children: Vec::new(),
                };
                match index.get(&key).copied().filter(|_| it.dir) {
                    // A folder made up earlier takes the listed details.
                    Some(n) => {
                        let kids = std::mem::take(&mut t.nodes[n].children);
                        t.nodes[n] = Node {
                            children: kids,
                            ..node
                        };
                    }
                    None => {
                        t.nodes.push(node);
                        let n = t.nodes.len() - 1;
                        t.nodes[parent].children.push(n);
                        if it.dir {
                            index.insert(key, n);
                        }
                    }
                }
            }
        }
    }
    for i in 0..t.nodes.len() {
        let mut kids = std::mem::take(&mut t.nodes[i].children);
        kids.sort_by(|&a, &b| {
            let (x, y) = (&t.nodes[a], &t.nodes[b]);
            y.dir
                .cmp(&x.dir)
                .then_with(|| x.name.to_lowercase().cmp(&y.name.to_lowercase()))
                .then(x.deleted.cmp(&y.deleted))
        });
        t.nodes[i].children = kids;
    }
    t
}

fn under(path: &str, prefix: &str) -> bool {
    prefix == "/"
        || path == prefix
        || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

/// Whether `picks` choose the entry at `path` of volume `v` (the rules of
/// [`diskfiles::picked`]).
pub fn chosen(picks: &[Pick], v: usize, path: &str, is_deleted: bool, deleted: bool) -> bool {
    picks.iter().any(|p| {
        p.volume == v
            && if p.folder {
                under(path, &p.path) && (deleted || !is_deleted) && (!p.deleted || is_deleted)
            } else {
                path == p.path && is_deleted == p.deleted
            }
    })
}

/// The picks without those another (folder) pick already covers.
pub fn minimal(picks: &[Pick]) -> Vec<Pick> {
    picks
        .iter()
        .filter(|p| {
            !picks.iter().any(|q| {
                q != *p
                    && q.volume == p.volume
                    && q.folder
                    && q.path != p.path
                    && under(&p.path, &q.path)
            })
        })
        .cloned()
        .collect()
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

// ---- ZFS ----

/// One uberblock (a txg the pool can be read at).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Txg {
    pub txg: u64,
    /// When it was written (UTC).
    pub time: String,
    /// Its checksum matches.
    pub valid: bool,
}

/// One dataset or snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatasetRow {
    pub name: String,
    /// `filesystem`, `volume`, `snapshot` ...
    pub kind: String,
    pub referenced: u64,
    pub created: String,
    pub encrypted: bool,
}

/// A ZFS pool as the member images show it, at one txg.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PoolView {
    pub name: String,
    /// The txgs, newest first.
    pub txgs: Vec<Txg>,
    /// The txg read (the newest whose MOS reads, or the one asked for).
    pub active: Option<u64>,
    pub datasets: Vec<DatasetRow>,
    /// Problems, worst first.
    pub notes: Vec<String>,
}

fn when(t: u64) -> String {
    jiff::Timestamp::from_second(t as i64)
        .map(|ts| ts.strftime("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|_| "?".into())
}

fn zfs_args(t: &ZfsTarget, sub: Sub) -> ZfsArgs {
    ZfsArgs {
        sub,
        members: t.members.clone(),
        map: None,
        no_map: false,
        allow_device: false,
        pool: None,
        txg: t.txg,
        dataset: t.dataset.clone(),
        snapshot: None,
        path: None,
        quick: false,
        deleted: t.deleted,
        history: false,
        mos_at: None,
        objset_at: None,
        assume_single: false,
        out: None,
        include_damaged: true,
        force: false,
        progress: drivesalvage::salvage::ProgressMode::None,
        json: false,
        step: 1 << 20,
    }
}

fn zfs_words(t: &ZfsTarget, cmd: &str) -> Vec<String> {
    let mut v = vec!["zfs".to_string(), cmd.into()];
    v.extend(t.members.iter().map(|p| p.to_string_lossy().into_owned()));
    if let Some(x) = t.txg {
        v.extend(["--txg".into(), x.to_string()]);
    }
    if let Some(d) = &t.dataset {
        v.extend(["--dataset".into(), d.clone()]);
    }
    if t.deleted {
        v.push("--deleted".into());
    }
    v
}

/// The pool of `members` at `txg` (`None`: the newest that reads): its
/// txgs, datasets and snapshots. Reads labels and metadata only.
pub fn zfs_pool(members: &[PathBuf], txg: Option<u64>) -> Result<PoolView> {
    if members.is_empty() {
        return Err("Choose the member images of the pool".into());
    }
    let t = ZfsTarget {
        members: members.to_vec(),
        txg,
        ..ZfsTarget::default()
    };
    let mut pool = zcli::open_pool(&zfs_args(&t, Sub::Datasets))?;
    let mut notes: Vec<String> = Vec::new();
    let read = pool.select(txg).and_then(|_| pool.mos());
    let mut datasets = Vec::new();
    match read {
        Ok(mos) => {
            let name = pool.name.clone();
            let (sets, issues) = zr::dsl::datasets(&mut pool, &mos, &name);
            notes.extend(issues.iter().map(|i| i.message.clone()));
            datasets = sets
                .iter()
                .map(|d| DatasetRow {
                    name: d.name.clone(),
                    kind: d.kind.clone(),
                    referenced: d.referenced_bytes,
                    created: when(d.creation_time),
                    encrypted: d.encrypted,
                })
                .collect();
        }
        Err(e) => notes.push(format!("No dataset can be read at this txg: {e}")),
    }
    notes.extend(pool.issues.iter().map(|i| i.message.clone()));
    let mut txgs: Vec<Txg> = Vec::new();
    for u in &pool.uberblocks {
        if let Some(x) = txgs.iter_mut().find(|x| x.txg == u.txg) {
            x.valid |= u.checksum_ok;
            continue;
        }
        txgs.push(Txg {
            txg: u.txg,
            time: when(u.timestamp),
            valid: u.checksum_ok,
        });
    }
    txgs.sort_by_key(|t| std::cmp::Reverse(t.txg));
    Ok(PoolView {
        name: pool.name.clone(),
        txgs,
        active: pool.active.as_ref().map(|u| u.txg),
        datasets,
        notes,
    })
}

fn zfs_state(s: &zr::zpl::FileStatus, deleted: bool) -> State {
    use zr::zpl::FileStatus as F;
    match (s, deleted) {
        (F::Unchecked | F::Intact, false) => State::Intact,
        (F::Damaged { .. }, false) => State::Damaged,
        (F::Unknown { .. }, false) => State::Unknown,
        (F::Unchecked | F::Intact, true) => State::Good,
        (F::Damaged { .. }, true) => State::Partial,
        (F::Unknown { .. }, true) => State::Poor,
    }
}

fn open_fs(t: &ZfsTarget, sub: Sub) -> Result<(zr::Pool, zr::zpl::Fs)> {
    let a = zfs_args(t, sub);
    let mut pool = zcli::open_pool(&a)?;
    match zcli::open_target(&a, &mut pool)? {
        Target::Fs(f) => Ok((pool, f)),
        Target::Volume(v) => Err(format!(
            "{} is a ZFS volume (a disk image of its own): copy it out with `drivesalvage zfs extract`, then open that image",
            v.name
        )),
    }
}

fn zfs_scan(t: &ZfsTarget, stop: &AtomicBool, update: &mut dyn FnMut(Update)) -> Result<Scanned> {
    let src = Source::Zfs(t.clone());
    let folder = jobs::state_job_folder("files")?;
    jobs::run(
        "files",
        &src.label(),
        &folder,
        json!({"zfs_members": t.members, "txg": t.txg, "dataset": t.dataset, "deleted": t.deleted}),
        stop,
        update,
        |c| {
            let tm = c.step("List the files", &zfs_words(t, "ls"))?;
            let (mut pool, fs) = open_fs(t, Sub::Ls)?;
            let listing = {
                let up = &mut *c.update;
                zr::zpl::list(
                    &mut pool,
                    &fs,
                    &zr::zpl::ListOptions {
                        verify: true,
                        prefix: None,
                        deleted: t.deleted,
                    },
                    &mut |done, total, path| {
                        if total > 0 && done % 64 == 0 {
                            up(Update::Fraction(
                                Some(done as f64 / total as f64),
                                format!("Checking file {done} of {total}: {path}"),
                            ));
                        }
                        !stop.load(Ordering::Relaxed)
                    },
                )
            }
            .map_err(|e| format!("{}: {e}", fs.name))?;
            c.end(
                "List the files",
                tm,
                &json!({"files": listing.totals.files, "damaged": listing.totals.damaged_files}),
            )?;
            let txg = pool.active.as_ref().map(|u| u.txg);
            let items: Vec<Item> = listing
                .entries
                .iter()
                .map(|e| Item {
                    components: e
                        .components
                        .iter()
                        .map(|c| String::from_utf8_lossy(c).into_owned())
                        .collect(),
                    dir: e.kind == drivesalvage::disk::FsEntryKind::Directory,
                    size: e.size,
                    state: zfs_state(&e.status, e.deleted),
                    deleted: e.deleted,
                    mtime: e.mtime.clone(),
                    detail: e
                        .target
                        .clone()
                        .map(|t| format!("→ {t}"))
                        .unwrap_or_default(),
                })
                .collect();
            let tot = &listing.totals;
            let detail = format!(
                "ZFS{} · {} file{}",
                txg.map(|x| format!(" · txg {x}")).unwrap_or_default(),
                tot.files,
                if tot.files == 1 { "" } else { "s" }
            );
            let tree = tree_of(vec![(listing.dataset.clone(), detail, items)]);
            let summary = if tot.files == 0 {
                "No files in this dataset".to_string()
            } else {
                format!(
                    "{} file{}: {} intact, {} damaged",
                    tot.files,
                    if tot.files == 1 { "" } else { "s" },
                    tot.intact_files,
                    tot.damaged_files
                )
            };
            let mut notes = vec![format!(
                "Pool {} read at txg {}",
                pool.name,
                txg.map_or("?".into(), |x| x.to_string())
            )];
            notes.extend(listing.issues.iter().take(10).map(|i| i.message.clone()));
            Ok(Scanned {
                image: src.path().to_owned(),
                map: None,
                table: "zfs".into(),
                volumes: Vec::new(),
                tree,
                summary,
                notes,
                empty: listing.entries.is_empty(),
                searched: false,
            })
        },
        |s| s.summary.clone(),
    )
}

fn zfs_copy(
    t: &ZfsTarget,
    picks: &[Pick],
    deleted: bool,
    out: &Path,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Copied> {
    let src = Source::Zfs(t.clone());
    let folder = jobs::state_job_folder("files-copy")?;
    jobs::run(
        "files-copy",
        &src.label(),
        &folder,
        json!({"zfs_members": t.members, "txg": t.txg, "dataset": t.dataset, "out": out}),
        stop,
        update,
        |c| {
            let mut words = zfs_words(t, "extract");
            words.extend([
                "-o".into(),
                out.to_string_lossy().into_owned(),
                "--include-damaged".into(),
            ]);
            let tm = c.step("Copy the files out", &words)?;
            let (mut pool, fs) = open_fs(t, Sub::Extract)?;
            let listing = zr::zpl::list(
                &mut pool,
                &fs,
                &zr::zpl::ListOptions {
                    verify: false,
                    prefix: None,
                    deleted: t.deleted || deleted,
                },
                &mut |_, _, _| !stop.load(Ordering::Relaxed),
            )
            .map_err(|e| format!("{}: {e}", fs.name))?;
            let sel: Vec<_> = listing
                .entries
                .into_iter()
                .filter(|e| chosen(picks, 0, &e.path, e.deleted, deleted))
                .collect();
            std::fs::create_dir_all(out)
                .map_err(|e| format!("cannot create {}: {e}", out.display()))?;
            let rep = {
                let up = &mut *c.update;
                zr::extract::extract(
                    &mut pool,
                    &fs,
                    &sel,
                    out,
                    &zr::extract::ExtractOptions {
                        include_damaged: true,
                        force: false,
                    },
                    &mut |done, total, path| {
                        up(Update::Fraction(
                            Some(done.saturating_sub(1) as f64 / total.max(1) as f64),
                            format!("{done} of {total}: {path}"),
                        ));
                        !stop.load(Ordering::Relaxed)
                    },
                )
            }?;
            let mut r = Copied {
                out: out.to_owned(),
                files: rep.written.len() as u64,
                damaged: rep.damaged_written,
                deleted: sel.iter().filter(|e| e.deleted).count() as u64,
                skipped: rep.skipped.len() as u64,
                errors: Vec::new(),
                cancelled: stop.load(Ordering::Relaxed),
                verdict: String::new(),
            };
            r.verdict = diskfiles::copied_verdict(&r);
            c.end(
                "Copy the files out",
                tm,
                &json!({"written": r.files, "damaged": r.damaged, "skipped": r.skipped, "bytes": rep.bytes}),
            )?;
            Ok(r)
        },
        |r| r.verdict.clone(),
    )
}

/// What copying a ZFS volume out did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VolumeCopied {
    /// The disk image written (`None`: nothing was written).
    pub image: Option<PathBuf>,
    pub bytes: u64,
    /// Blocks that did not read are zeros; a `.damage.json` sidecar says
    /// where.
    pub damaged: bool,
    pub verdict: String,
}

/// Copy the ZFS volume `t.dataset` (a zvol: a disk image of its own) out
/// of the pool as `<name>.img`, a sparse disk image, into `out`, a new or
/// empty folder. A damaged volume is kept with its unreadable blocks as
/// zeros and a `.damage.json` sidecar; an existing file is never
/// replaced. Reads the member images only. A logged job; it cannot be
/// stopped part way (the copy is one pass over the volume).
pub fn zfs_copy_volume(
    t: &ZfsTarget,
    out: &Path,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<VolumeCopied> {
    if t.dataset.is_none() {
        return Err("Choose the volume's dataset".into());
    }
    if let Ok(mut d) = std::fs::read_dir(out) {
        if d.next().is_some() {
            return Err(format!(
                "{} is not empty: choose a new or empty folder",
                out.display()
            ));
        }
    }
    let src = Source::Zfs(t.clone());
    let folder = jobs::state_job_folder("files-copy")?;
    jobs::run(
        "files-copy",
        &src.label(),
        &folder,
        json!({"zfs_members": t.members, "txg": t.txg, "dataset": t.dataset, "out": out, "volume": true}),
        stop,
        update,
        |c| {
            let mut words = zfs_words(t, "extract");
            words.extend([
                "-o".into(),
                out.to_string_lossy().into_owned(),
                "--include-damaged".into(),
            ]);
            let tm = c.step("Copy the volume out", &words)?;
            let a = zfs_args(t, Sub::Extract);
            let mut pool = zcli::open_pool(&a)?;
            let vol = match zcli::open_target(&a, &mut pool)? {
                Target::Volume(v) => v,
                Target::Fs(f) => {
                    return Err(format!(
                        "{} is a file system, not a volume: read its files instead",
                        f.name
                    ))
                }
            };
            (c.update)(Update::Fraction(
                None,
                format!("Copying volume {} ({})…", vol.name, human::bytes(vol.size)),
            ));
            let rep = zr::extract::extract_volume(
                &mut pool,
                &vol,
                out,
                &zr::extract::ExtractOptions {
                    include_damaged: true,
                    force: false,
                },
            )?;
            let image = rep
                .written
                .first()
                .map(|w| out.join(zr::extract::safe_name(w.path.as_bytes())));
            let damaged = rep.damaged_written > 0;
            let verdict = match (&image, damaged) {
                (None, _) => format!(
                    "Volume {} not copied: {}",
                    vol.name,
                    rep.skipped
                        .first()
                        .map_or("nothing could be read", |s| s.reason.as_str())
                ),
                (Some(p), false) => format!(
                    "Volume {} copied: {} ({})",
                    vol.name,
                    p.display(),
                    human::bytes(rep.bytes)
                ),
                (Some(p), true) => format!(
                    "Volume {} copied with damage: {} ({}; unreadable blocks are zeros, see its .damage.json)",
                    vol.name,
                    p.display(),
                    human::bytes(rep.bytes)
                ),
            };
            c.end(
                "Copy the volume out",
                tm,
                &json!({"written": image.is_some(), "damaged": damaged, "bytes": rep.bytes}),
            )?;
            Ok(VolumeCopied {
                image,
                bytes: rep.bytes,
                damaged,
                verdict,
            })
        },
        |r| r.verdict.clone(),
    )
}

// ---- Android ----

fn android_scan(
    image: &Path,
    slot: u32,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Scanned> {
    let folder = jobs::state_job_folder("files")?;
    let label = Source::Android {
        image: image.to_owned(),
        slot,
    }
    .label();
    jobs::run(
        "files",
        &label,
        &folder,
        json!({"android": image, "slot": slot}),
        stop,
        update,
        |c| {
            let words = vec![
                "android".to_string(),
                "files".into(),
                image.to_string_lossy().into_owned(),
                "--slot".into(),
                slot.to_string(),
            ];
            let tm = c.step("List the files", &words)?;
            let input = android::Input::new(image, None, false, false)?;
            let names = android::volume_names(&input, slot)?;
            let mut notes = vec![match &input.map {
                Some(m) => format!(
                    "Map {}: its unreadable areas are marked damaged",
                    m.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                None => "No map: every byte counts as read".into(),
            }];
            let mut vols: Vec<Volume> = Vec::new();
            let mut titles: Vec<String> = Vec::new();
            let n = names.len();
            for (i, name) in names.iter().enumerate() {
                c.check()?;
                let title = name.clone().unwrap_or_else(|| "Whole image".into());
                (c.update)(Update::Fraction(
                    Some(i as f64 / n.max(1) as f64),
                    format!("Reading {title} ({} of {n})…", i + 1),
                ));
                match android::read_volume(&input, name.as_deref(), slot) {
                    Ok((_, v)) => {
                        if let Some(e) = v.encryption.as_ref().filter(|e| e.scheme != "none") {
                            notes.push(format!(
                                "{title}: {} (listed, not decrypted; encrypted names and contents cannot be copied)",
                                e.detail
                            ));
                        }
                        let fs = v.file_system;
                        vols.push(Volume {
                            partition: Partition {
                                number: (i + 1) as u32,
                                offset: 0,
                                length: fs.size_bytes,
                                type_id: "android".into(),
                                type_name: name.clone(),
                                name: name.clone(),
                                found_by_search: false,
                                guid: None,
                                bootable: false,
                                logical: false,
                                fs: Some(fs.kind),
                                notes: Vec::new(),
                            },
                            file_system: Some(fs),
                        });
                        titles.push(title);
                    }
                    Err(e) => notes.push(format!("{title}: {e}")),
                }
            }
            c.end("List the files", tm, &json!({"volumes": vols.len()}))?;
            let mut tree = Tree::build(&vols);
            for (k, &r) in tree.roots.clone().iter().enumerate() {
                if let Some(t) = titles.get(k) {
                    tree.nodes[r].name = t.clone();
                }
            }
            let empty = vols.is_empty();
            let summary = if empty {
                "No readable file system found in this Android image".to_string()
            } else {
                capital(&disk::plain_summary(&disk::totals(&vols), false))
            };
            Ok(Scanned {
                image: image.to_owned(),
                map: input.map.clone(),
                table: "android".into(),
                volumes: vols,
                tree,
                summary,
                notes,
                empty,
                searched: false,
            })
        },
        |s| s.summary.clone(),
    )
}

fn android_copy(
    image: &Path,
    slot: u32,
    scanned: &Scanned,
    picks: &[Pick],
    out: &Path,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Copied> {
    let folder = jobs::state_job_folder("files-copy")?;
    let label = Source::Android {
        image: image.to_owned(),
        slot,
    }
    .label();
    let picks = minimal(picks);
    jobs::run(
        "files-copy",
        &label,
        &folder,
        json!({"android": image, "slot": slot, "out": out}),
        stop,
        update,
        |c| {
            let input = android::Input::new(image, None, false, false)?;
            let mut vis: Vec<usize> = picks.iter().map(|p| p.volume).collect();
            vis.sort_unstable();
            vis.dedup();
            let mut r = Copied {
                out: out.to_owned(),
                ..Copied::default()
            };
            'vols: for &vi in &vis {
                let Some(v) = scanned.volumes.get(vi) else {
                    continue;
                };
                let pname = v.partition.name.clone();
                let dir = if vis.len() > 1 {
                    out.join(crate::safe_label(pname.as_deref().unwrap_or("image")))
                } else {
                    out.to_owned()
                };
                let mut words = vec![
                    "android".to_string(),
                    "extract".into(),
                    image.to_string_lossy().into_owned(),
                    "-o".into(),
                    dir.to_string_lossy().into_owned(),
                    "--include-damaged".into(),
                ];
                if let Some(p) = &pname {
                    words.extend(["--partition".into(), p.clone()]);
                }
                let tm = c.step("Copy the files out", &words)?;
                let (mut layer, av) = android::read_volume(&input, pname.as_deref(), slot)?;
                for p in picks.iter().filter(|p| p.volume == vi) {
                    let path = (p.path != "/").then_some(p.path.as_str());
                    let (rep, cancelled) = {
                        let up = &mut *c.update;
                        android::extract_volume(
                            &mut layer,
                            &av,
                            &dir,
                            path,
                            true,
                            false,
                            &mut |pr| {
                                if let android::Progress::Extract {
                                    index,
                                    total,
                                    path,
                                    bytes,
                                    ..
                                } = pr
                                {
                                    up(Update::Fraction(
                                        Some(index.saturating_sub(1) as f64 / total.max(1) as f64),
                                        format!(
                                            "{index} of {total}: {path} ({})",
                                            human::bytes(bytes)
                                        ),
                                    ));
                                }
                                !stop.load(Ordering::Relaxed)
                            },
                        )?
                    };
                    r.files += rep.written.len() as u64;
                    r.damaged += rep.written.iter().filter(|w| w.damaged).count() as u64;
                    r.skipped += rep.skipped.len() as u64;
                    r.errors.extend(
                        rep.errors
                            .iter()
                            .map(|e| format!("{}: {}", e.path, e.reason)),
                    );
                    if cancelled {
                        r.cancelled = true;
                        c.end("Copy the files out", tm, &json!({"cancelled": true}))?;
                        break 'vols;
                    }
                }
                c.end("Copy the files out", tm, &json!({"written": r.files}))?;
            }
            r.verdict = diskfiles::copied_verdict(&r);
            Ok(r)
        },
        |r| r.verdict.clone(),
    )
}

/// Longest side of a photo preview on the Files page, in pixels.
pub const PREVIEW_SIDE: u32 = 240;

/// A PNG preview (longest side `side`) of the photo at node `node` of a
/// scan of `src`. Only intact photos (or deleted ones whose space is still
/// free) of a disk image have one; the image is only read.
pub fn photo_preview(src: &Source, s: &Scanned, node: usize, side: u32) -> Result<Vec<u8>> {
    if !matches!(src, Source::Image { .. }) {
        return Err("Previews show photos of disk images only".into());
    }
    let n = s.tree.nodes.get(node).ok_or("No such file")?;
    if !n.is_photo() || !matches!(n.state, State::Intact | State::Good) {
        return Err(format!("{} has no preview: only intact photos do", n.name));
    }
    let r = n.entry.ok_or("No such file")?;
    let e = diskfiles::entry(&s.volumes, r).ok_or("No such file")?;
    let v = s.volumes.get(r.volume).ok_or("No such volume")?;
    let data = diskfiles::preview(&s.image, s.map.as_deref(), v, e)?;
    drivesalvage_salvage::analyze(
        &n.name,
        &data,
        &[],
        &drivesalvage_salvage::AnalyzeOptions {
            preview: true,
            preview_side: side.clamp(16, 1024),
            partial: false,
        },
    )
    .preview
    .ok_or_else(|| format!("{} could not be decoded", n.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, dir: bool, deleted: bool) -> Item {
        Item {
            components: path
                .trim_start_matches('/')
                .split('/')
                .map(str::to_owned)
                .collect(),
            dir,
            size: (!dir).then_some(10),
            state: if deleted { State::Good } else { State::Intact },
            deleted,
            mtime: None,
            detail: String::new(),
        }
    }

    #[test]
    fn trees_from_paths_make_up_missing_folders_and_sort() {
        let t = tree_of(vec![(
            "tank/home".into(),
            "ZFS".into(),
            vec![
                item("/b/x.txt", false, false),
                item("/a.txt", false, false),
                item("/b", true, false),
                item("/b/gone.txt", false, true),
                item("", false, false),
            ],
        )]);
        assert_eq!(t.roots.len(), 1);
        let root = &t.nodes[t.roots[0]];
        assert_eq!(root.state, State::Volume);
        let kids: Vec<&str> = root
            .children
            .iter()
            .map(|&i| t.nodes[i].name.as_str())
            .collect();
        assert_eq!(kids, ["b", "a.txt"]);
        let b = root.children[0];
        assert_eq!(t.nodes[b].path, "/b");
        assert_eq!(t.children(b, false).len(), 1);
        assert_eq!(t.children(b, true).len(), 2);
        assert_eq!(t.search("GONE", true, 10).len(), 1);
    }

    #[test]
    fn picks_choose_like_the_disk_tree_and_minimal_drops_covered_ones() {
        let folder = Pick {
            volume: 0,
            path: "/b".into(),
            deleted: false,
            folder: true,
        };
        let file = Pick {
            volume: 0,
            path: "/b/x.txt".into(),
            deleted: false,
            folder: false,
        };
        assert!(chosen(
            std::slice::from_ref(&folder),
            0,
            "/b/x.txt",
            false,
            false
        ));
        assert!(!chosen(
            std::slice::from_ref(&folder),
            0,
            "/bc",
            false,
            false
        ));
        assert!(!chosen(
            std::slice::from_ref(&folder),
            0,
            "/b/gone",
            true,
            false
        ));
        assert!(chosen(
            std::slice::from_ref(&folder),
            0,
            "/b/gone",
            true,
            true
        ));
        assert!(!chosen(
            std::slice::from_ref(&folder),
            1,
            "/b/x.txt",
            false,
            false
        ));
        assert_eq!(minimal(&[folder.clone(), file]), vec![folder]);
    }

    #[test]
    fn hostile_and_missing_inputs_are_errors_not_panics() {
        let dir = std::env::temp_dir().join(format!("ds-sources-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("junk.img");
        let mut b = vec![0u8; 1 << 16];
        let mut x = 0x2545_f491_u32;
        for v in b.iter_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *v = x as u8;
        }
        std::fs::write(&f, &b).unwrap();
        assert_eq!(detect(&f), Detected::Raw);
        assert!(map_for(&f).is_none());
        assert!(zfs_pool(std::slice::from_ref(&f), None).is_err());
        assert!(zfs_pool(&[], None).is_err());
        assert!(usable_out(&dir.join("new")));
        assert!(!usable_out(&dir));
        let s = Scanned {
            image: f.clone(),
            map: None,
            table: "none".into(),
            volumes: Vec::new(),
            tree: tree_of(vec![(
                "Volume 1".into(),
                String::new(),
                vec![
                    item("/a.jpg", false, false),
                    item("/notes.txt", false, false),
                ],
            )]),
            summary: String::new(),
            notes: Vec::new(),
            empty: false,
            searched: false,
        };
        let img = Source::Image {
            image: f.clone(),
            map: None,
        };
        let zfs = Source::Zfs(ZfsTarget::default());
        let at = |p: &str| s.tree.nodes.iter().position(|n| n.path == p).unwrap();
        assert!(photo_preview(&zfs, &s, at("/a.jpg"), 64).is_err());
        assert!(photo_preview(&img, &s, at("/notes.txt"), 64)
            .unwrap_err()
            .contains("no preview"));
        assert!(photo_preview(&img, &s, 9999, 64).is_err());
        // No entry behind the made-up tree: an error, not a panic.
        assert!(photo_preview(&img, &s, at("/a.jpg"), 64).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
