// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage zfs ...`: read-only recovery of ZFS pools from member
//! images or devices: labels, uberblocks, datasets and snapshots, files
//! with per-file damage, extraction, older txgs and carved object sets.
//!
//! Provenance: original code over `drivesalvage-zfs` (written from the
//! public ZFS On-Disk Specification and black-box observation of OpenZFS).
//! Members are opened read-only, regular files only unless
//! `--allow-device`; nothing here calls `zpool` or `zfs`.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use drivesalvage_discfs::{BadRanges, EntryKind, Issue, Severity};
use drivesalvage_image::stats::human_bytes;
use drivesalvage_zfs::dmu::ObjSet;
use drivesalvage_zfs::dsl::{self, Dataset};
use drivesalvage_zfs::extract::{self, ExtractOptions, ExtractReport};
use drivesalvage_zfs::label::{self, Label};
use drivesalvage_zfs::scan::{self, Found};
use drivesalvage_zfs::vdev::{FileSource, Source};
use drivesalvage_zfs::zpl::{self, FileStatus, Fs, ListOptions, Listing};
use drivesalvage_zfs::zvol::Volume;
use drivesalvage_zfs::{OpenOptions, Pool};
use serde::Serialize;

use crate::salvage::ProgressMode;
use crate::{to_json, Done, TOOL, VERSION};

/// The reader crate, for the desktop app.
pub use drivesalvage_zfs as reader;

pub const HELP: &str = "\
drivesalvage zfs - read-only recovery of ZFS pools

USAGE:
    drivesalvage zfs info       <MEMBER>... [options]
    drivesalvage zfs labels     <MEMBER>... [--json]
    drivesalvage zfs uberblocks <MEMBER>... [--json]
    drivesalvage zfs datasets   <MEMBER>... [--txg N] [--history] [--mos-at M:OFF]
    drivesalvage zfs ls         <MEMBER>... [--dataset D] [--snapshot S] [--txg N]
                                [--path P] [--quick] [--deleted] [--history]
    drivesalvage zfs extract    <MEMBER>... -o <DIR> [--dataset D] [--snapshot S]
                                [--txg N] [--path P] [--include-damaged] [--force]
                                [--progress text|jsonl|none]
    drivesalvage zfs scan       <MEMBER>... [--step BYTES]

MEMBER is an image of a pool member (a whole disk or the ZFS partition, as
`drivesalvage image` or ddrescue rescued it) or, with --allow-device, a block
device. Give as many members as you have, in any order: they are matched by
the GUIDs in their labels. Missing members of a mirror or RAID-Z are rebuilt
from the others when the redundancy allows. A mapfile next to an image
(IMAGE.map) marks unrescued bytes, which are never used as data.

    info        The pool: name, state (also destroyed pools), vdev tree with
                which members are present, the txg in use, datasets.
    labels      The four labels of each member: configuration, checksum.
    uberblocks  Every uberblock in every label: txg, time, valid or not.
    datasets    File systems, volumes and snapshots (encrypted ones are
                listed as encrypted; nothing is decrypted). --history reads
                every older uberblock too and lists datasets that existed
                in older txgs but are gone now (destroyed), with the txg to
                pass to --txg.
    ls          Files of a dataset (default: the pool's root dataset) with
                whether each was read intact (every block's checksum
                verified) or which byte ranges are damaged. --quick lists
                names and sizes without reading the data. --deleted adds
                files still in the delete queue. --history also reads the
                dataset at every older txg still on disk and lists files
                that are gone now (deleted), with the txg to extract them
                from and whether their blocks still read. For a volume
                (zvol): its size and whether every block reads.
    extract     Copy files into DIR (created new). Damaged files are kept
                only with --include-damaged: bad blocks are zeros and a
                <name>.damage.json sidecar lists them. Never overwrites
                without --force; never writes to a member. A volume is
                copied to DIR/<pool_volume>.img (sparse).
    scan        Search the members for object sets no uberblock points at
                any more: older MOS copies (a pool state of an older txg) and
                file systems of destroyed datasets. Use a result with
                --mos-at or --objset-at.

OPTIONS:
    --pool NAME|GUID   Which pool, when the members hold several.
    --txg N            Use the uberblock of txg N (rewind) instead of the
                       newest one that reads.
    --dataset D        Dataset (`fs`, `pool/fs`); --snapshot S its snapshot.
    --path P           Only this file or folder.
    --mos-at M:OFF     Use a MOS found by `zfs scan` (member M, byte OFF).
    --objset-at M:OFF  Read the file system found by `zfs scan` there.
    --assume-single    Members without labels: read as a single-disk pool.
    --map MAPFILE      Mapfile of the (single) member; --no-map: none.
    --allow-device     Accept block devices as members (opened read-only).
    -o, --output DIR   Where `extract` writes.
    --json             Machine-readable output.

See docs/ZFS.md.
";

/// Which subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sub {
    /// `zfs info`.
    Info,
    /// `zfs labels`.
    Labels,
    /// `zfs uberblocks`.
    Uberblocks,
    /// `zfs datasets`.
    Datasets,
    /// `zfs ls`.
    Ls,
    /// `zfs extract`.
    Extract,
    /// `zfs scan`.
    Scan,
}

impl Sub {
    fn name(self) -> &'static str {
        match self {
            Sub::Info => "zfs info",
            Sub::Labels => "zfs labels",
            Sub::Uberblocks => "zfs uberblocks",
            Sub::Datasets => "zfs datasets",
            Sub::Ls => "zfs ls",
            Sub::Extract => "zfs extract",
            Sub::Scan => "zfs scan",
        }
    }
}

/// Parsed arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZfsArgs {
    pub sub: Sub,
    pub members: Vec<PathBuf>,
    pub map: Option<PathBuf>,
    pub no_map: bool,
    pub allow_device: bool,
    pub pool: Option<String>,
    pub txg: Option<u64>,
    pub dataset: Option<String>,
    pub snapshot: Option<String>,
    pub path: Option<String>,
    pub quick: bool,
    pub deleted: bool,
    pub history: bool,
    pub mos_at: Option<(usize, u64)>,
    pub objset_at: Option<(usize, u64)>,
    pub assume_single: bool,
    pub out: Option<PathBuf>,
    pub include_damaged: bool,
    pub force: bool,
    pub progress: ProgressMode,
    pub json: bool,
    pub step: u64,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

/// Parse the words after `zfs`. `Ok(None)`: help.
pub fn parse(args: &[String]) -> Result<Option<ZfsArgs>, String> {
    let mut it = args.iter().map(String::as_str);
    let sub = match it.next() {
        Some("info") => Sub::Info,
        Some("labels") => Sub::Labels,
        Some("uberblocks") => Sub::Uberblocks,
        Some("datasets") => Sub::Datasets,
        Some("ls") => Sub::Ls,
        Some("extract") => Sub::Extract,
        Some("scan") => Sub::Scan,
        Some("-h" | "--help" | "help") | None => return Ok(None),
        Some(s) => {
            return Err(format!(
                "zfs: unknown subcommand '{s}' (expected info, labels, uberblocks, datasets, ls, extract or scan)"
            ))
        }
    };
    let cmd = sub.name();
    let mut a = ZfsArgs {
        sub,
        members: Vec::new(),
        map: None,
        no_map: false,
        allow_device: false,
        pool: None,
        txg: None,
        dataset: None,
        snapshot: None,
        path: None,
        quick: false,
        deleted: false,
        history: false,
        mos_at: None,
        objset_at: None,
        assume_single: false,
        out: None,
        include_damaged: false,
        force: false,
        progress: ProgressMode::Text,
        json: false,
        step: 512,
    };
    let mut only_positional = false;
    let files = matches!(sub, Sub::Ls | Sub::Extract);
    while let Some(w) = it.next() {
        if only_positional || !w.starts_with('-') || w == "-" {
            a.members.push(PathBuf::from(w));
            continue;
        }
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v)),
            _ => (w, None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match inline {
                Some(v) => Ok(v.to_string()),
                None => it
                    .next()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{name} needs a value")),
            }
        };
        let switch = |name: &str| -> Result<bool, String> {
            match inline {
                Some(_) => Err(format!("{name} takes no value")),
                None => Ok(true),
            }
        };
        match flag {
            "--" => only_positional = true,
            "-h" | "--help" => return Ok(None),
            "--json" => a.json = switch("--json")?,
            "--map" => a.map = Some(PathBuf::from(value("--map")?)),
            "--no-map" => a.no_map = switch("--no-map")?,
            "--allow-device" => a.allow_device = switch("--allow-device")?,
            "--assume-single" => a.assume_single = switch("--assume-single")?,
            "--pool" => a.pool = Some(value("--pool")?),
            "--txg" => a.txg = Some(crate::args::parse_u64("--txg", &value("--txg")?)?),
            "--history" if matches!(sub, Sub::Datasets | Sub::Ls) => {
                a.history = switch("--history")?
            }
            "--mos-at" if matches!(sub, Sub::Datasets | Sub::Ls | Sub::Extract | Sub::Info) => {
                a.mos_at = Some(
                    scan::parse_at(&value("--mos-at")?).map_err(|e| format!("--mos-at: {e}"))?,
                )
            }
            "--objset-at" if files => {
                a.objset_at = Some(
                    scan::parse_at(&value("--objset-at")?)
                        .map_err(|e| format!("--objset-at: {e}"))?,
                )
            }
            "--dataset" if files => a.dataset = Some(value("--dataset")?),
            "--snapshot" if files => {
                a.snapshot = Some(value("--snapshot")?.trim_start_matches('@').to_string())
            }
            "--path" if files => {
                let p = value("--path")?;
                a.path = Some(format!("/{}", p.trim_matches('/')));
            }
            "--quick" if sub == Sub::Ls => a.quick = switch("--quick")?,
            "--deleted" if files => a.deleted = switch("--deleted")?,
            "-o" | "--output" if sub == Sub::Extract => a.out = Some(PathBuf::from(value("-o")?)),
            "--include-damaged" if sub == Sub::Extract => {
                a.include_damaged = switch("--include-damaged")?
            }
            "--force" if sub == Sub::Extract => a.force = switch("--force")?,
            "--step" if sub == Sub::Scan => {
                a.step = crate::args::parse_u64("--step", &value("--step")?)?
            }
            "--progress" => {
                a.progress = match value("--progress")?.as_str() {
                    "text" => ProgressMode::Text,
                    "jsonl" => ProgressMode::Jsonl,
                    "none" => ProgressMode::None,
                    v => {
                        return Err(format!(
                            "unknown --progress '{v}' (expected text, jsonl or none)"
                        ))
                    }
                }
            }
            f => return Err(format!("{cmd}: unknown option '{f}'")),
        }
    }
    if a.members.is_empty() {
        return Err(format!(
            "{cmd}: give at least one <MEMBER> (image or device)"
        ));
    }
    if a.map.is_some() && a.members.len() > 1 {
        return Err(format!(
            "{cmd}: --map applies to a single member; put IMAGE.map next to each image instead"
        ));
    }
    if a.map.is_some() && a.no_map {
        return Err(format!("{cmd}: give --map or --no-map, not both"));
    }
    if sub == Sub::Extract && a.out.is_none() {
        return Err("zfs extract: missing -o <DIR>".into());
    }
    if a.objset_at.is_some() && (a.dataset.is_some() || a.snapshot.is_some() || a.mos_at.is_some())
    {
        return Err(format!("{cmd}: --objset-at reads one file system; it takes no --dataset, --snapshot or --mos-at"));
    }
    if a.mos_at.is_some() && a.txg.is_some() {
        return Err(format!("{cmd}: give --mos-at or --txg, not both"));
    }
    if a.snapshot.as_deref().is_some_and(str::is_empty) {
        return Err("--snapshot needs a name".into());
    }
    Ok(Some(a))
}

/// A named pool member.
type Member = (String, Box<dyn Source>);

/// The members in `p`: the image or device itself when it has a ZFS label,
/// else each ZFS partition of its partition table (a whole-disk image).
fn members_in(a: &ZfsArgs, p: &Path) -> Result<Vec<Member>, String> {
    let (mut src, bad) = open_member(a, p)?;
    let name = p.display().to_string();
    if drivesalvage_zfs::member_summary(src.as_mut()).is_some() || a.sub == Sub::Scan {
        return Ok(vec![(name, src)]);
    }
    let parts = {
        let f = std::fs::File::open(p).map_err(|e| format!("cannot open {name}: {e}"))?;
        let mut img = drivesalvage_discfs::DiscImage::new(io::BufReader::new(f), 0, bad.clone())
            .map_err(|e| format!("cannot read {name}: {e}"))?;
        drivesalvage_diskfs::partition::read_with(&mut img, false, &mut |_, _| true)
    };
    let zfs: Vec<_> = parts
        .partitions
        .iter()
        .filter(|q| q.fs == Some(drivesalvage_diskfs::FsKind::Zfs))
        .collect();
    if zfs.is_empty() {
        return Ok(vec![(name, src)]);
    }
    let mut out: Vec<Member> = Vec::new();
    for q in zfs {
        let (inner, _) = open_member(a, p)?;
        out.push((
            format!("{name} partition {}", q.number),
            Box::new(drivesalvage_zfs::vdev::Slice::new(
                inner, q.offset, q.length,
            )),
        ));
    }
    Ok(out)
}

/// Open one member read-only.
fn open_member(a: &ZfsArgs, p: &Path) -> Result<(Box<dyn Source>, BadRanges), String> {
    let m = std::fs::metadata(p).map_err(|e| format!("cannot stat member {}: {e}", p.display()))?;
    #[cfg(unix)]
    let is_dev = {
        use std::os::unix::fs::FileTypeExt;
        m.file_type().is_block_device()
    };
    #[cfg(not(unix))]
    let is_dev = false;
    if is_dev && !a.allow_device {
        return Err(format!(
            "{} is a block device: add --allow-device to read it (read-only)",
            p.display()
        ));
    }
    if !is_dev && !m.is_file() {
        return Err(format!(
            "member {} is not a regular file or block device",
            p.display()
        ));
    }
    let map = match (&a.map, a.no_map, is_dev) {
        (Some(m), _, _) => Some(m.clone()),
        (None, false, false) => crate::disk::find_map(p),
        _ => None,
    };
    let bad = match map {
        Some(m) => {
            let mf = crate::map::load(&m)?;
            BadRanges::from_mapfile(&mf, 0)
        }
        None => BadRanges::new(),
    };
    Ok((Box::new(FileSource::open(p, bad.clone())?), bad))
}

/// Open the pool on the members `a` names (without choosing a txg).
pub fn open_pool(a: &ZfsArgs) -> Result<Pool, String> {
    let mut srcs = Vec::new();
    for p in &a.members {
        srcs.extend(members_in(a, p)?);
    }
    let carve = a.sub == Sub::Scan || a.mos_at.is_some() || a.objset_at.is_some();
    Pool::open(
        srcs,
        &OpenOptions {
            pool: a.pool.clone(),
            assume_single: a.assume_single || carve,
        },
    )
}

/// `zfs ...` from the command line.
pub fn run(args: &[String]) -> Done {
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let cancel = || stop.load(std::sync::atomic::Ordering::Relaxed);
    let jsonl = args
        .windows(2)
        .any(|w| w[0] == "--progress" && w[1] == "jsonl")
        || args.iter().any(|w| w == "--progress=jsonl");
    if jsonl {
        run_with(args, &cancel, &mut io::stdout())
    } else {
        run_with(args, &cancel, &mut io::stderr())
    }
}

/// `zfs ...` with a caller's cancel check and progress sink (desktop app).
pub fn run_with(args: &[String], cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match parse(args) {
        Ok(Some(a)) => execute(&a, cancel, live),
        Ok(None) => Done::ok(HELP.to_string()),
        Err(e) => usage(e),
    }
}

#[derive(Serialize)]
struct Output<'a, T: Serialize> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    members: Vec<String>,
    #[serde(flatten)]
    result: &'a T,
}

fn envelope<T: Serialize>(a: &ZfsArgs, r: &T) -> String {
    to_json(&Output {
        tool: TOOL,
        version: VERSION,
        command: a.sub.name(),
        members: a.members.iter().map(|p| p.display().to_string()).collect(),
        result: r,
    })
}

fn issues_text(s: &mut String, issues: &[Issue]) {
    for i in issues.iter().take(40) {
        let tag = match i.severity {
            Severity::Error => "ERROR",
            Severity::Warning => "warning",
            Severity::Info => "note",
        };
        let _ = writeln!(s, "  {tag}: {}", i.message);
    }
    if issues.len() > 40 {
        let _ = writeln!(s, "  ... {} more", issues.len() - 40);
    }
}

fn when(t: u64) -> String {
    drivesalvage_zfs::time::iso8601(t as i64)
}

fn execute(a: &ZfsArgs, cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    let mut pool = match open_pool(a) {
        Ok(p) => p,
        Err(e) => return Done::fail(e),
    };
    match a.sub {
        Sub::Labels => labels(a, &pool),
        Sub::Uberblocks => uberblocks(a, &mut pool),
        Sub::Info => info(a, &mut pool),
        Sub::Datasets => datasets_cmd(a, &mut pool),
        Sub::Ls | Sub::Extract => files(a, &mut pool, cancel, live),
        Sub::Scan => scan_cmd(a, &mut pool, cancel, live),
    }
}

// ---- labels / uberblocks ----

#[derive(Serialize)]
struct LabelsOut<'a> {
    members: Vec<MemberLabels<'a>>,
}

#[derive(Serialize)]
struct MemberLabels<'a> {
    member: &'a str,
    size: u64,
    labels: &'a [Label],
}

fn label_line(l: &Label) -> String {
    let mut s = format!("  label {} at {:#x}: ", l.index, l.offset);
    match &l.config {
        Some(c) => {
            let _ = write!(
                s,
                "pool '{}' guid {} state {} txg {}; leaf guid {}{}",
                c.str("name").unwrap_or("?"),
                c.u64("pool_guid").unwrap_or(0),
                label::state_name(c.u64("state").unwrap_or(99)),
                c.u64("txg").unwrap_or(0),
                c.u64("guid").unwrap_or(0),
                if l.config_checksum_ok {
                    ""
                } else {
                    " (CHECKSUM BAD)"
                }
            );
            if let Some(t) = c.list("vdev_tree") {
                let v = drivesalvage_zfs::vdev::Vdev::from_nvlist(t, 0);
                let _ = write!(
                    s,
                    "; top-level vdev {} {} ashift {}",
                    v.id,
                    v.shape(),
                    v.ashift
                );
            }
        }
        None => s.push_str(l.error.as_deref().unwrap_or("no configuration")),
    }
    let good = l.uberblocks.iter().filter(|u| u.checksum_ok).count();
    let _ = write!(s, "; {} uberblocks ({good} valid)", l.uberblocks.len());
    s
}

fn labels(a: &ZfsArgs, pool: &Pool) -> Done {
    let out = LabelsOut {
        members: pool
            .members
            .iter()
            .map(|m| MemberLabels {
                member: &m.name,
                size: m.size,
                labels: &m.labels,
            })
            .collect(),
    };
    let any = pool
        .members
        .iter()
        .any(|m| m.labels.iter().any(|l| l.config.is_some()));
    let text = if a.json {
        envelope(a, &out)
    } else {
        let mut s = String::new();
        for m in &pool.members {
            let _ = writeln!(s, "{} ({}):", m.name, human_bytes(m.size));
            for l in &m.labels {
                let _ = writeln!(s, "{}", label_line(l));
            }
        }
        s
    };
    Done {
        out: text,
        err: if any {
            String::new()
        } else {
            "no readable label on any member".into()
        },
        code: u8::from(!any),
    }
}

#[derive(Serialize)]
struct UberOut<'a> {
    pool: &'a str,
    active_txg: Option<u64>,
    uberblocks: Vec<UberRow>,
}

#[derive(Serialize)]
struct UberRow {
    txg: u64,
    time: String,
    valid: bool,
    copies: usize,
    version: u64,
    guid_sum: u64,
    rootbp: String,
    checkpoint_txg: u64,
}

fn uber_rows(pool: &Pool) -> Vec<UberRow> {
    let mut rows: Vec<UberRow> = Vec::new();
    for u in &pool.uberblocks {
        let copies = pool
            .members
            .iter()
            .flat_map(|m| m.labels.iter())
            .flat_map(|l| l.uberblocks.iter())
            .filter(|x| x.txg == u.txg && x.rootbp.checksum == u.rootbp.checksum)
            .count();
        rows.push(UberRow {
            txg: u.txg,
            time: when(u.timestamp),
            valid: u.checksum_ok,
            copies,
            version: u.version,
            guid_sum: u.guid_sum,
            rootbp: u.rootbp.describe(),
            checkpoint_txg: u.checkpoint_txg,
        });
    }
    rows
}

fn uberblocks(a: &ZfsArgs, pool: &mut Pool) -> Done {
    let sel = pool.select(None);
    let active = pool.active.as_ref().map(|u| u.txg);
    let out = UberOut {
        pool: &pool.name.clone(),
        active_txg: active,
        uberblocks: uber_rows(pool),
    };
    let text = if a.json {
        envelope(a, &out)
    } else {
        let mut s = format!(
            "Pool '{}': {} distinct uberblocks\n",
            pool.name,
            out.uberblocks.len()
        );
        let _ = writeln!(
            s,
            "  {:>10}  {:<20}  {:<7}  {:>6}  root block pointer",
            "txg", "written (UTC)", "valid", "copies"
        );
        for r in &out.uberblocks {
            let _ = writeln!(
                s,
                "{} {:>10}  {:<20}  {:<7}  {:>6}  {}",
                if Some(r.txg) == active { "*" } else { " " },
                r.txg,
                r.time,
                if r.valid { "yes" } else { "NO" },
                r.copies,
                r.rootbp
            );
        }
        match &sel {
            Ok(()) => {
                let _ = writeln!(s, "* = the uberblock a read uses (newest whose MOS reads); pick another with --txg N");
            }
            Err(e) => {
                let _ = writeln!(s, "No uberblock leads to a readable MOS: {e}");
            }
        }
        s
    };
    Done {
        out: text,
        err: String::new(),
        code: u8::from(out.uberblocks.is_empty()),
    }
}

// ---- info / datasets ----

#[derive(Serialize)]
struct InfoOut<'a> {
    pool: &'a str,
    guid: u64,
    state: &'static str,
    hostname: Option<&'a str>,
    version: Option<u64>,
    features_for_read: Vec<String>,
    vdevs: Vec<Option<drivesalvage_zfs::vdev::Vdev>>,
    members: Vec<MemberRow>,
    txg: Option<u64>,
    txg_time: Option<String>,
    datasets: Vec<Dataset>,
    reads: drivesalvage_zfs::vdev::ReadStats,
    issues: Vec<Issue>,
}

#[derive(Serialize)]
struct MemberRow {
    member: String,
    used: bool,
    guid: Option<u64>,
    valid_labels: usize,
}

fn mos_of(a: &ZfsArgs, pool: &mut Pool) -> Result<drivesalvage_zfs::dmu::ObjSet, String> {
    if let Some((m, off)) = a.mos_at {
        let os = scan::objset_at(pool, m, off)?;
        if os.os_type != 1 {
            return Err(format!("the object set at {m}:{off:#x} is not a MOS"));
        }
        return Ok(os);
    }
    pool.select(a.txg)?;
    pool.mos()
}

fn info(a: &ZfsArgs, pool: &mut Pool) -> Done {
    let mos = mos_of(a, pool);
    let (sets, mut extra) = match &mos {
        Ok(m) => {
            let name = pool.name.clone();
            dsl::datasets(pool, m, &name)
        }
        Err(e) => (
            Vec::new(),
            vec![Issue::new(Severity::Error, "zfs", None, e.clone())],
        ),
    };
    let mut issues = pool.issues.clone();
    issues.append(&mut extra);
    if let (Some(u), Some(s)) = (&pool.active, pool.leaf_guid_sum()) {
        if u.guid_sum != s && pool.tops.iter().all(Option::is_some) {
            issues.push(Issue::new(
                Severity::Info,
                "zfs",
                None,
                "the uberblock's GUID sum differs from the vdev tree's (a member was replaced or the tree is incomplete)",
            ));
        }
    }
    let cfg = pool.config.clone();
    let out = InfoOut {
        pool: &pool.name,
        guid: pool.guid,
        state: label::state_name(pool.state.unwrap_or(99)),
        hostname: cfg.as_ref().and_then(|c| c.str("hostname")),
        version: cfg.as_ref().and_then(|c| c.u64("version")),
        features_for_read: cfg
            .as_ref()
            .and_then(|c| c.list("features_for_read"))
            .map(|l| l.names())
            .unwrap_or_default(),
        vdevs: pool.tops.clone(),
        members: pool
            .members
            .iter()
            .map(|m| MemberRow {
                member: m.name.clone(),
                used: m.used,
                guid: m.guid,
                valid_labels: m
                    .labels
                    .iter()
                    .filter(|l| l.config.is_some() && l.config_checksum_ok)
                    .count(),
            })
            .collect(),
        txg: pool.active.as_ref().map(|u| u.txg),
        txg_time: pool.active.as_ref().map(|u| when(u.timestamp)),
        datasets: sets,
        reads: pool.devs.stats.clone(),
        issues,
    };
    let ok = mos.is_ok();
    let text = if a.json {
        envelope(a, &out)
    } else {
        let mut s = format!(
            "Pool:      {} (GUID {}), state {}\n",
            out.pool, out.guid, out.state
        );
        if let Some(h) = out.hostname {
            let _ = writeln!(s, "Last host: {h}");
        }
        if let (Some(t), Some(w)) = (out.txg, &out.txg_time) {
            let _ = writeln!(s, "In use:    txg {t}, written {w}");
        }
        if !out.features_for_read.is_empty() {
            let _ = writeln!(
                s,
                "Features needed to read: {}",
                out.features_for_read.join(", ")
            );
        }
        s.push_str("Vdevs:\n");
        for (i, v) in out.vdevs.iter().enumerate() {
            match v {
                None => {
                    let _ = writeln!(s, "  {i}: MISSING (no member of it given)");
                }
                Some(v) => {
                    let _ = writeln!(s, "  {i}: {} ashift {}", v.describe(), v.ashift);
                    for l in v.leaves() {
                        let who = match l.kind {
                            drivesalvage_zfs::vdev::Kind::Leaf { member: Some(m) } => {
                                pool.members[m].name.clone()
                            }
                            _ => "MISSING".into(),
                        };
                        let _ = writeln!(
                            s,
                            "     - {} (GUID {}): {who}",
                            l.path.as_deref().unwrap_or("?"),
                            l.guid
                        );
                    }
                }
            }
        }
        let _ = writeln!(s, "Datasets:  {}", out.datasets.len());
        for d in out.datasets.iter().take(50) {
            let _ = writeln!(s, "  {:<11} {}", d.kind, d.name);
        }
        if !out.issues.is_empty() {
            s.push_str("Problems:\n");
            issues_text(&mut s, &out.issues);
        }
        let _ = writeln!(s, "Next: drivesalvage zfs ls|extract ... --dataset NAME");
        s
    };
    Done {
        out: text,
        err: if ok {
            String::new()
        } else {
            "the pool's MOS could not be read (try zfs uberblocks / --txg, or zfs scan)".into()
        },
        code: u8::from(!ok),
    }
}

#[derive(Serialize)]
struct DatasetsOut<'a> {
    pool: &'a str,
    txg: Option<u64>,
    datasets: &'a [Dataset],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    gone: Vec<Gone>,
    issues: Vec<Issue>,
}

/// A dataset found only at older txgs.
#[derive(Debug, Clone, Serialize)]
pub struct Gone {
    /// Name.
    pub name: String,
    /// Kind.
    pub kind: String,
    /// Newest txg whose MOS still lists it.
    pub last_txg: u64,
    /// Oldest txg (among the uberblocks) that lists it.
    pub first_txg: u64,
    /// Its object set could still be read at `last_txg`.
    pub readable: bool,
}

/// Datasets that older uberblocks know but the active one does not.
pub fn history(pool: &mut Pool, current: &[Dataset]) -> (Vec<Gone>, Vec<Issue>) {
    let mut gone: Vec<Gone> = Vec::new();
    let mut issues = Vec::new();
    let ubs: Vec<_> = pool
        .uberblocks
        .iter()
        .filter(|u| u.checksum_ok)
        .cloned()
        .collect();
    let name = pool.name.clone();
    for u in ubs.iter().take(256) {
        let mos = match pool.objset(&u.rootbp) {
            Ok(m) => m,
            Err(e) => {
                issues.push(Issue::new(
                    Severity::Info,
                    "zfs",
                    None,
                    format!("txg {}: MOS {e}", u.txg),
                ));
                continue;
            }
        };
        let (sets, _) = dsl::datasets(pool, &mos, &name);
        for d in sets {
            if current.iter().any(|c| c.name == d.name && c.guid == d.guid) {
                continue;
            }
            match gone.iter_mut().find(|g| g.name == d.name) {
                Some(g) => {
                    g.first_txg = g.first_txg.min(u.txg);
                    if u.txg > g.last_txg {
                        g.last_txg = u.txg;
                        g.readable = d.error.is_none();
                    }
                }
                None => gone.push(Gone {
                    readable: d.error.is_none(),
                    name: d.name,
                    kind: d.kind,
                    last_txg: u.txg,
                    first_txg: u.txg,
                }),
            }
        }
    }
    (gone, issues)
}

fn datasets_cmd(a: &ZfsArgs, pool: &mut Pool) -> Done {
    let mos = match mos_of(a, pool) {
        Ok(m) => m,
        Err(e) => return Done::fail(e),
    };
    let name = pool.name.clone();
    let (sets, mut issues) = dsl::datasets(pool, &mos, &name);
    let mut all = pool.issues.clone();
    all.append(&mut issues);
    let gone = if a.history {
        let (g, mut i) = history(pool, &sets);
        all.append(&mut i);
        g
    } else {
        Vec::new()
    };
    let out = DatasetsOut {
        pool: &name,
        txg: pool.active.as_ref().map(|u| u.txg),
        datasets: &sets,
        gone,
        issues: all,
    };
    let text = if a.json {
        envelope(a, &out)
    } else {
        let mut s = format!(
            "Pool '{}'{}:\n  {:<11} {:>10}  {:<20}  name\n",
            name,
            out.txg.map(|t| format!(" at txg {t}")).unwrap_or_default(),
            "kind",
            "refer",
            "created (UTC)"
        );
        for d in out.datasets {
            let _ = writeln!(
                s,
                "  {:<11} {:>10}  {:<20}  {}{}{}",
                d.kind,
                human_bytes(d.referenced_bytes),
                when(d.creation_time),
                d.name,
                d.origin
                    .as_ref()
                    .map(|o| format!(" (clone of {o})"))
                    .unwrap_or_default(),
                d.error
                    .as_ref()
                    .map(|e| format!("  [{e}]"))
                    .unwrap_or_default()
            );
        }
        if a.history {
            if out.gone.is_empty() {
                s.push_str("No destroyed datasets found in the older uberblocks.\n");
            } else {
                s.push_str("Gone now, but listed by older txgs (read them with --txg N):\n");
                for g in &out.gone {
                    let _ = writeln!(
                        s,
                        "  {:<11} {}  txg {}..{}{}",
                        g.kind,
                        g.name,
                        g.first_txg,
                        g.last_txg,
                        if g.readable {
                            ""
                        } else {
                            " (object set unreadable)"
                        }
                    );
                }
            }
        }
        if !out.issues.is_empty() {
            s.push_str("Problems:\n");
            issues_text(&mut s, &out.issues);
        }
        s
    };
    Done::ok(text)
}

// ---- ls / extract ----

#[derive(Serialize)]
struct FilesOut<'a> {
    pool: &'a str,
    txg: Option<u64>,
    dataset: &'a str,
    listing: &'a Listing,
    reads: drivesalvage_zfs::vdev::ReadStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    extract: Option<&'a ExtractReport>,
    /// `ls --history`: files only older txgs have.
    #[serde(skip_serializing_if = "Option::is_none")]
    earlier: Option<&'a [Earlier]>,
    issues: Vec<Issue>,
}

/// A file that an older txg has and the one in use does not (deleted,
/// renamed or in a destroyed folder).
#[derive(Debug, Clone, Serialize)]
pub struct Earlier {
    /// Path from the dataset root.
    pub path: String,
    /// Size in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Modification time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<String>,
    /// The newest txg that still has it: pass it to `--txg`.
    pub txg: u64,
    /// Whether its blocks still read with good checksums at that txg.
    #[serde(flatten)]
    pub status: FileStatus,
}

/// Files of `fs` in older txgs (newest first) that `current` lacks.
fn earlier_files(
    a: &ZfsArgs,
    pool: &mut Pool,
    fs: &Fs,
    current: &Listing,
    cancel: &dyn Fn() -> bool,
) -> (Vec<Earlier>, Vec<Issue>) {
    let mut out: Vec<Earlier> = Vec::new();
    let mut issues = Vec::new();
    if a.objset_at.is_some() || a.mos_at.is_some() {
        issues.push(Issue::new(
            Severity::Info,
            "zfs",
            None,
            "--history needs the pool's uberblocks; not used with --objset-at or --mos-at",
        ));
        return (out, issues);
    }
    let have: std::collections::HashSet<&str> =
        current.entries.iter().map(|e| e.path.as_str()).collect();
    let active = pool.active.as_ref().map_or(u64::MAX, |u| u.txg);
    let mut ubs: Vec<_> = pool
        .uberblocks
        .iter()
        .filter(|u| u.checksum_ok && u.txg < active)
        .cloned()
        .collect();
    ubs.sort_by_key(|u| std::cmp::Reverse(u.txg));
    ubs.dedup_by_key(|u| u.txg);
    let pname = pool.name.clone();
    let mut seen = std::collections::HashSet::new();
    if let Ok(mos) = pool.mos() {
        let (sets, _) = dsl::datasets(pool, &mos, &pname);
        if let Some(d) = dsl::find(&sets, &pname, &fs.name) {
            seen.insert(d.objset_birth);
        }
    }
    let mut found = std::collections::HashSet::new();
    for u in ubs.iter().take(256) {
        if cancel() {
            break;
        }
        let Ok(mos) = pool.objset(&u.rootbp) else {
            continue;
        };
        let (sets, _) = dsl::datasets(pool, &mos, &pname);
        let Some(d) = dsl::find(&sets, &pname, &fs.name) else {
            continue;
        };
        // The same object set as a newer txg: nothing new to find.
        if d.encrypted || !seen.insert(d.objset_birth) {
            continue;
        }
        let Some(bp) = d.bp.clone() else { continue };
        let old = match pool
            .objset(&bp)
            .map_err(|e| e.to_string())
            .and_then(|os| Fs::open(pool, os, &fs.name))
        {
            Ok(f) => f,
            Err(e) => {
                issues.push(Issue::new(
                    Severity::Info,
                    "zfs",
                    None,
                    format!("txg {}: {e}", u.txg),
                ));
                continue;
            }
        };
        let opts = ListOptions {
            verify: false,
            prefix: a.path.clone(),
            deleted: false,
        };
        let Ok(l) = zpl::list(pool, &old, &opts, &mut |_, _, _| !cancel()) else {
            continue;
        };
        for e in l.entries {
            if e.kind != EntryKind::File
                || have.contains(e.path.as_str())
                || !found.insert(e.path.clone())
            {
                continue;
            }
            let size = e.size.unwrap_or(0);
            let status = if a.quick {
                FileStatus::Unchecked
            } else {
                zpl::verify_file(pool, &old, e.object, size, &mut |_, _| Ok(()))
                    .unwrap_or_else(|reason| FileStatus::Unknown { reason })
            };
            out.push(Earlier {
                path: e.path,
                size: e.size,
                mtime: e.mtime,
                txg: u.txg,
                status,
            });
        }
    }
    out.sort_by(|x, y| x.path.cmp(&y.path));
    (out, issues)
}

/// What a dataset holds.
pub enum Target {
    /// A file system.
    Fs(Fs),
    /// A volume (zvol).
    Volume(Volume),
}

fn target_of(pool: &mut Pool, os: ObjSet, name: &str) -> Result<Target, String> {
    if os.os_type == 3 {
        Volume::open(pool, os, name).map(Target::Volume)
    } else {
        Fs::open(pool, os, name).map(Target::Fs)
    }
}

/// Open the file system the arguments select.
pub fn open_fs(a: &ZfsArgs, pool: &mut Pool) -> Result<Fs, String> {
    match open_target(a, pool)? {
        Target::Fs(f) => Ok(f),
        Target::Volume(v) => Err(format!("{} is a volume, not a file system", v.name)),
    }
}

/// Open the file system or volume the arguments select.
pub fn open_target(a: &ZfsArgs, pool: &mut Pool) -> Result<Target, String> {
    if let Some((m, off)) = a.objset_at {
        let os = scan::objset_at(pool, m, off)?;
        return target_of(pool, os, &format!("objset at {m}:{off:#x}"));
    }
    let mos = mos_of(a, pool)?;
    let pname = pool.name.clone();
    let (sets, _) = dsl::datasets(pool, &mos, &pname);
    let mut want = a.dataset.clone().unwrap_or_else(|| pname.clone());
    if let Some(s) = &a.snapshot {
        want = format!("{want}@{s}");
    }
    let d = dsl::find(&sets, &pname, &want).ok_or_else(|| {
        let names: Vec<&str> = sets.iter().map(|d| d.name.as_str()).take(30).collect();
        format!(
            "no dataset '{want}' in this txg; there are: {}",
            names.join(", ")
        )
    })?;
    if d.encrypted {
        return Err(format!(
            "dataset {} is encrypted: drivesalvage lists it but does not decrypt (no keys are used)",
            d.name
        ));
    }
    let bp =
        d.bp.clone()
            .ok_or_else(|| format!("{}: no object set", d.name))?;
    let os = pool
        .objset(&bp)
        .map_err(|e| format!("{}: object set {e}", d.name))?;
    target_of(pool, os, &d.name)
}

#[derive(Serialize)]
struct VolumeOut<'a> {
    pool: &'a str,
    txg: Option<u64>,
    volume: &'a Volume,
    status: &'a FileStatus,
    reads: drivesalvage_zfs::vdev::ReadStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    extract: Option<&'a ExtractReport>,
    issues: Vec<Issue>,
}

/// `ls` and `extract` of a volume: one image file.
fn volume_cmd(
    a: &ZfsArgs,
    pool: &mut Pool,
    vol: &Volume,
    cancel: &dyn Fn() -> bool,
    live: &mut dyn Write,
) -> Done {
    let mode = a.progress;
    let mut status = FileStatus::Unchecked;
    let mut report = None;
    if a.sub == Sub::Extract {
        let Some(dir) = &a.out else {
            return Done::fail("zfs extract: missing -o <DIR>");
        };
        if matches!(mode, ProgressMode::Text) {
            let _ = writeln!(
                live,
                "zfs: copying volume {} ({})",
                vol.name,
                human_bytes(vol.size)
            );
        }
        let opts = ExtractOptions {
            include_damaged: a.include_damaged,
            force: a.force,
        };
        match extract::extract_volume(pool, vol, dir, &opts) {
            Ok(r) => {
                status =
                    r.written
                        .first()
                        .map(|w| w.status.clone())
                        .unwrap_or(FileStatus::Unknown {
                            reason: "damaged, not extracted".into(),
                        });
                report = Some(r);
            }
            Err(e) => return Done::fail(e),
        }
    } else if !a.quick {
        let size = vol.size.max(1);
        let mut last = u64::MAX;
        let r = vol.read(pool, &mut |off, _| {
            let pct = off * 20 / size;
            if pct != last {
                last = pct;
                let _ = match mode {
                    ProgressMode::Jsonl => writeln!(
                        live,
                        "{}",
                        serde_json::json!({"type": "progress", "progress": {"stage": "verify", "index": off, "total": size}})
                    ),
                    ProgressMode::Text => writeln!(live, "zfs: verifying {}%", pct * 5),
                    ProgressMode::None => Ok(()),
                };
            }
            if cancel() {
                Err("cancelled".into())
            } else {
                Ok(())
            }
        });
        match r {
            Ok(s) => status = s,
            Err(e) => return Done::fail(format!("{}: {e}", vol.name)),
        }
    }
    let out = VolumeOut {
        pool: &pool.name,
        txg: pool.active.as_ref().map(|u| u.txg),
        volume: vol,
        status: &status,
        reads: pool.devs.stats.clone(),
        extract: report.as_ref(),
        issues: pool.issues.clone(),
    };
    let failed = matches!(
        status,
        FileStatus::Damaged { .. } | FileStatus::Unknown { .. }
    );
    let text = if a.json {
        envelope(a, &out)
    } else {
        let mut s = format!(
            "Volume {}{}: {}, block size {}\n  {}\n",
            vol.name,
            out.txg.map(|t| format!(" at txg {t}")).unwrap_or_default(),
            human_bytes(vol.size),
            vol.block_size,
            status_text(&status)
        );
        if let FileStatus::Damaged {
            bad_byte_ranges, ..
        } = &status
        {
            for r in bad_byte_ranges.iter().take(20) {
                let _ = writeln!(s, "    bad bytes {}..{}", r.start, r.end);
            }
        }
        for n in &vol.notes {
            let _ = writeln!(s, "  note: {n}");
        }
        if let Some(r) = &report {
            for w in &r.written {
                let _ = writeln!(s, "Extracted to {}/{}", r.output, w.path);
            }
            for k in &r.skipped {
                let _ = writeln!(s, "  skipped {}: {}", k.path, k.reason);
            }
        }
        if !out.issues.is_empty() {
            s.push_str("Problems:\n");
            issues_text(&mut s, &out.issues);
        }
        s
    };
    Done {
        out: text,
        err: if failed {
            format!("volume {} could not be read completely", vol.name)
        } else {
            String::new()
        },
        code: u8::from(failed),
    }
}

fn status_text(s: &FileStatus) -> String {
    match s {
        FileStatus::Unchecked => "-".into(),
        FileStatus::Intact => "intact".into(),
        FileStatus::Damaged { bad_bytes, .. } => {
            format!("DAMAGED ({} bad)", human_bytes(*bad_bytes))
        }
        FileStatus::Unknown { .. } => "UNKNOWN".into(),
    }
}

fn files(a: &ZfsArgs, pool: &mut Pool, cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    let fs = match open_target(a, pool) {
        Ok(Target::Fs(f)) => f,
        Ok(Target::Volume(v)) => return volume_cmd(a, pool, &v, cancel, live),
        Err(e) => return Done::fail(e),
    };
    let mode = a.progress;
    let verify = a.sub == Sub::Ls && !a.quick;
    let mut last = 0u64;
    let listing = {
        let mut cb = |done: u64, total: u64, path: &str| {
            if total > 0 && verify {
                let _ = match mode {
                    ProgressMode::Jsonl => writeln!(
                        live,
                        "{}",
                        serde_json::json!({"type": "progress", "progress": {"stage": "verify", "index": done, "total": total, "path": path}})
                    ),
                    ProgressMode::Text if done * 20 / total != last => {
                        last = done * 20 / total;
                        writeln!(live, "zfs: verifying {done} of {total} files")
                    }
                    _ => Ok(()),
                };
            }
            !cancel()
        };
        zpl::list(
            pool,
            &fs,
            &ListOptions {
                verify,
                prefix: a.path.clone(),
                deleted: a.deleted,
            },
            &mut cb,
        )
    };
    let mut listing = match listing {
        Ok(l) => l,
        Err(e) => return Done::fail(format!("{}: {e}", fs.name)),
    };
    if a.path.is_some() && listing.entries.is_empty() {
        return Done::fail(format!(
            "{}: no file or folder {}",
            fs.name,
            a.path.as_deref().unwrap_or("")
        ));
    }
    let mut report = None;
    if a.sub == Sub::Extract {
        let Some(dir) = &a.out else {
            return Done::fail("zfs extract: missing -o <DIR>");
        };
        let mut cb = |done: u64, total: u64, path: &str| {
            let _ = match mode {
                ProgressMode::Jsonl => writeln!(
                    live,
                    "{}",
                    serde_json::json!({"type": "progress", "progress": {"stage": "extract", "index": done, "total": total, "path": path}})
                ),
                ProgressMode::Text => writeln!(live, "zfs: [{done}/{total}] {path}"),
                ProgressMode::None => Ok(()),
            };
            !cancel()
        };
        let r = extract::extract(
            pool,
            &fs,
            &listing.entries,
            dir,
            &ExtractOptions {
                include_damaged: a.include_damaged,
                force: a.force,
            },
            &mut cb,
        );
        match r {
            Ok(r) => {
                // The extraction read every file: put the result in the listing.
                for w in &r.written {
                    if let Some(e) = listing.entries.iter_mut().find(|e| e.path == w.path) {
                        e.status = w.status.clone();
                    }
                }
                for s in &r.skipped {
                    if s.reason.starts_with("damaged") {
                        if let Some(e) = listing.entries.iter_mut().find(|e| e.path == s.path) {
                            e.notes.push("not extracted: damaged".into());
                        }
                    }
                }
                listing.totals = zpl::Totals::of(&listing.entries);
                report = Some(r);
            }
            Err(e) => return Done::fail(e),
        }
    }
    let mut issues = pool.issues.clone();
    issues.extend(listing.issues.iter().cloned());
    // Reads of the txg in use only: older txgs may well be overwritten.
    let reads = pool.devs.stats.clone();
    let earlier = if a.history && a.sub == Sub::Ls {
        let (e, i) = earlier_files(a, pool, &fs, &listing, cancel);
        issues.extend(i);
        Some(e)
    } else {
        None
    };
    let out = FilesOut {
        pool: &pool.name,
        txg: pool.active.as_ref().map(|u| u.txg),
        dataset: &fs.name,
        listing: &listing,
        reads,
        extract: report.as_ref(),
        earlier: earlier.as_deref(),
        issues,
    };
    let t = &listing.totals;
    let failed = t.damaged_files + t.unknown_files + t.lost_areas;
    let text = if a.json {
        envelope(a, &out)
    } else {
        let mut s = format!(
            "Dataset {}{} (ZPL version {})\n",
            fs.name,
            out.txg.map(|t| format!(" at txg {t}")).unwrap_or_default(),
            listing.zpl_version
        );
        if a.sub == Sub::Ls {
            for e in &listing.entries {
                let size = e.size.map(human_bytes).unwrap_or_default();
                let kind = match e.kind {
                    EntryKind::Directory => "dir",
                    EntryKind::Symlink => "link",
                    EntryKind::File => "file",
                    EntryKind::Other => "other",
                    EntryKind::Lost => "LOST",
                };
                let _ = writeln!(
                    s,
                    "  {:<18} {:<5} {:>10}  {:<20}  {}{}{}",
                    status_text(&e.status),
                    kind,
                    size,
                    e.mtime.as_deref().unwrap_or(""),
                    e.path,
                    e.target
                        .as_ref()
                        .map(|t| format!(" -> {t}"))
                        .unwrap_or_default(),
                    if e.deleted { "  (deleted)" } else { "" }
                );
                if let FileStatus::Damaged {
                    bad_byte_ranges, ..
                } = &e.status
                {
                    for r in bad_byte_ranges.iter().take(5) {
                        let _ = writeln!(s, "{:>24}bad bytes {}..{}", "", r.start, r.end);
                    }
                }
            }
        }
        let _ = writeln!(
            s,
            "{} files ({}), {} folders, {} other; {} intact, {} damaged, {} unknown{}",
            t.files,
            human_bytes(t.total_bytes),
            t.directories,
            t.other,
            t.intact_files,
            t.damaged_files,
            t.unknown_files,
            if t.lost_areas > 0 {
                format!(", {} lost folder areas", t.lost_areas)
            } else {
                String::new()
            }
        );
        if let Some(list) = out.earlier {
            if list.is_empty() {
                s.push_str("Older txgs hold no file that is gone now.\n");
            } else {
                let _ = writeln!(
                    s,
                    "{} files only older txgs have (copy with zfs extract --txg N --path P):",
                    list.len()
                );
                for e in list {
                    let _ = writeln!(
                        s,
                        "  {:<18} {:>10}  txg {:<8} {}",
                        status_text(&e.status),
                        e.size.map(human_bytes).unwrap_or_default(),
                        e.txg,
                        e.path
                    );
                }
            }
        }
        let st = &out.reads;
        if st.repaired + st.parity_rebuilds + st.failed + st.unverified + st.layout_fallbacks > 0 {
            let _ = writeln!(
                s,
                "Reads: {} blocks, {} repaired from other copies or parity ({} parity rebuilds), {} unreadable, {} without a verifiable checksum{}",
                st.blocks,
                st.repaired,
                st.parity_rebuilds,
                st.failed,
                st.unverified,
                if st.layout_fallbacks > 0 {
                    format!(", {} RAID-Z column-order fallbacks", st.layout_fallbacks)
                } else {
                    String::new()
                }
            );
        }
        if let Some(r) = &report {
            let _ = writeln!(
                s,
                "Extracted to {}: {} files ({}), {} folders, {} symlinks; {} damaged files kept; {} skipped",
                r.output,
                r.written.len(),
                human_bytes(r.bytes),
                r.directories,
                r.symlinks,
                r.damaged_written,
                r.skipped.len()
            );
            for k in r.skipped.iter().take(20) {
                let _ = writeln!(s, "  skipped {}: {}", k.path, k.reason);
            }
        }
        if !out.issues.is_empty() {
            s.push_str("Problems:\n");
            issues_text(&mut s, &out.issues);
        }
        s
    };
    Done {
        out: text,
        err: if failed > 0 {
            format!("{failed} files or folders could not be read completely")
        } else {
            String::new()
        },
        code: u8::from(failed > 0),
    }
}

// ---- scan ----

#[derive(Serialize)]
struct ScanOut<'a> {
    found: &'a [Found],
}

fn scan_cmd(a: &ZfsArgs, pool: &mut Pool, cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    let mode = a.progress;
    let mut last = u64::MAX;
    let r = scan::scan(pool, a.step, &mut |done, total| {
        let _ = match mode {
            ProgressMode::Jsonl => writeln!(
                live,
                "{}",
                serde_json::json!({"type": "progress", "progress": {"stage": "scan", "done": done, "total": total}})
            ),
            ProgressMode::Text if done * 20 / total.max(1) != last => {
                last = done * 20 / total.max(1);
                writeln!(
                    live,
                    "zfs: scanned {} of {}",
                    human_bytes(done),
                    human_bytes(total)
                )
            }
            _ => Ok(()),
        };
        !cancel()
    });
    let found = match r {
        Ok(f) => f,
        Err(e) => return Done::fail(e),
    };
    let text = if a.json {
        envelope(a, &ScanOut { found: &found })
    } else {
        let mut s = format!("{} object sets found\n", found.len());
        let _ = writeln!(
            s,
            "  {:<18} {:<11} {:>8}  {:<8}  detail",
            "at", "kind", "txg", "readable"
        );
        for f in &found {
            let _ = writeln!(
                s,
                "  {:<18} {:<11} {:>8}  {:<8}  {}",
                f.at,
                f.kind,
                f.txg,
                if f.readable { "yes" } else { "no" },
                f.detail.as_deref().unwrap_or("")
            );
        }
        s.push_str("Use a MOS with: zfs datasets|ls|extract ... --mos-at AT\nUse a file system with: zfs ls|extract ... --objset-at AT\n");
        s
    };
    Done::ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn parse_commands() {
        let a = parse(&words(
            "ls a.img b.img --dataset fs --snapshot @s1 --txg 0x10 --path a/b/",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(a.sub, Sub::Ls);
        assert_eq!(a.members.len(), 2);
        assert_eq!(a.snapshot.as_deref(), Some("s1"));
        assert_eq!(a.txg, Some(16));
        assert_eq!(a.path.as_deref(), Some("/a/b"));
        assert!(parse(&words("extract a.img")).is_err());
        assert!(parse(&words("ls")).is_err());
        assert!(parse(&words("labels a --dataset x")).is_err());
        assert!(parse(&words("ls a b --map m")).is_err());
        assert!(parse(&words("ls a --objset-at 0:0x400000 --dataset x")).is_err());
        assert!(parse(&words("help")).unwrap().is_none());
        let a = parse(&words("scan a --step 4096 --progress jsonl"))
            .unwrap()
            .unwrap();
        assert_eq!((a.step, a.progress), (4096, ProgressMode::Jsonl));
    }

    #[test]
    fn devices_need_allow_device() {
        let a = parse(&words("labels /dev/null")).unwrap().unwrap();
        let e = open_pool(&a).err().unwrap();
        assert!(e.contains("not a regular file"), "{e}");
    }
}
