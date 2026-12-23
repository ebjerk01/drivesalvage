// SPDX-License-Identifier: GPL-3.0-or-later
//! `raid`: multi-disk volumes, read-only.
//!
//! - `raid examine MEMBER...`: md superblocks and LVM labels on each member
//!   (and on its partitions), the md arrays they form and their state, the
//!   LVM volume groups and logical volumes.
//! - `raid assemble MEMBER... -o OUT.img` or `--volume OUT.dsvol`: the array
//!   (from md superblocks, or `--layout`), or an LVM LV (`--lv VG/LV`), as a
//!   plain image (with `OUT.img.map` listing what could not be read or
//!   rebuilt) or as a volume file that `disk parts/files/extract/info` open
//!   directly.
//! - `raid lvm MEMBER...`: volume groups, with `--history` every metadata
//!   copy still on the PVs (`--seqno N` reads an older one).
//! - `raid guess MEMBER...`: level, rotation, chunk, order and data offset
//!   without metadata, ranked.
//!
//! Members are image files (their ddrescue mapfile beside them is used) or
//! block devices, opened read-only. Outputs are new files (`--force` to
//! replace), never a member.
//!
//! Provenance: original code over `drivesalvage-raid`.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use drivesalvage_discfs::ByteRange;
use drivesalvage_formats::fsio::{self, Outputs};
use drivesalvage_image::mapfile::{Block, BlockStatus, CurrentStatus, Mapfile, Phase};
use drivesalvage_raid::geometry::{fmt_size, parse_size};
use drivesalvage_raid::guess::{GuessOptions, GuessReport};
use drivesalvage_raid::lvm::{Lv, PvLabel};
use drivesalvage_raid::md::MdSuper;
use drivesalvage_raid::scan::{self, MdSet, ScanOptions};
use drivesalvage_raid::volume::{self, RaidChoice, VolumeSpec};
use drivesalvage_raid::{LayoutSpec, Level, Shared};
use serde::Serialize;

use crate::{to_json, Done, TOOL, VERSION};

/// Help for `drivesalvage raid`.
pub const HELP: &str = "\
drivesalvage raid: multi-disk volumes (Linux md RAID, LVM2, hardware RAID
without metadata), read-only.

USAGE:
    drivesalvage raid examine MEMBER... [--include-stale] [--json]
    drivesalvage raid assemble MEMBER... (-o OUT.img | --volume OUT.dsvol)
          [--layout SPEC | --array NAME] [--lv VG/LV [--seqno N]]
          [--include-stale] [--force] [--progress text|jsonl|none] [--json]
    drivesalvage raid lvm MEMBER... [--history] [--seqno N] [--json]
    drivesalvage raid guess MEMBER... [--disks N] [--level L]... [--chunk SIZE]...
          [--offset SIZE]... [--scan SIZE] [--top N] [--json]
    (every subcommand: [--allow-device-members])

MEMBER is an image file (its ddrescue mapfile IMAGE.map is used when it is
beside it) or, with --allow-device-members, a block device read directly.
Members are only read. Image a failing disk first (drivesalvage image).

examine    md superblocks (0.90, 1.0, 1.1, 1.2) and LVM labels on each member
           and its partitions; the arrays they form (level, layout, chunk,
           slots, missing and stale members) and the LVM volume groups.
assemble   The array as md recorded it (members with fewer events than the
           newest are stale and left out; --include-stale uses them), or as
           --layout gives it, or an LVM logical volume inside (--lv VG/LV).
           Missing members and members' unreadable areas are rebuilt from
           parity (RAID-4/5: one per row; RAID-6: two) or another copy.
           -o OUT.img writes the volume; what cannot be rebuilt is zeros and
           listed as bad in OUT.img.map (a ddrescue mapfile), so `disk files`
           shows which files it damages. --volume OUT.dsvol writes a small
           volume file instead: `drivesalvage disk parts|files|extract|info
           OUT.dsvol` reads the volume through the members, nothing copied.
lvm        Volume groups, PVs (found or missing), LVs with type, size and
           snapshots; --history lists every metadata copy still in the PVs'
           metadata areas (seqno, the command that wrote it), --seqno N reads
           the volume group as that copy describes it (to reach an LV that was
           removed or shrunk later). Linear, striped, mirror, zero and error
           LVs can be read; thin, snapshot, cache and RAID LVs are listed.
guess      For members without metadata (hardware RAID, lost superblocks):
           finds file system superblocks, boot sectors, partition tables and
           MFT records on the members, tests parity and mirroring, and ranks
           every level, parity rotation, chunk size, data offset and member
           order by how many of them land where they belong; the best are
           assembled and checked. --disks N with fewer members tries layouts
           with members missing. Prints layouts for assemble --layout.

--layout SPEC: tokens separated by ':'. Level linear, raid0, raid1, raid4,
raid5, raid6, raid10; rotation ls, la, rs, ra, parity-first, parity-last
(q-last for the RAID-6 '-6' variants); raid10 n2, f2, o2; chunk=SIZE,
offset=SIZE (data offset on each member), size=SIZE (bytes used per member),
order=I,J,... (which member, numbered from 0 as given, sits in each slot;
'-' for a missing one). SIZE: bytes or with s (512-byte sectors), k, m, g.
Example: raid5:ls:chunk=64k:offset=1m:order=2,0,-,1

See docs/RAID.md.
";

/// Progress display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Progress {
    /// A line per second on stderr.
    #[default]
    Text,
    /// JSON Lines on stdout, then the result line.
    Jsonl,
    /// Nothing.
    None,
}

/// Which subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sub {
    /// `examine`.
    Examine,
    /// `assemble`.
    Assemble,
    /// `lvm`.
    Lvm,
    /// `guess`.
    Guess,
}

/// Parsed `raid` arguments.
#[derive(Debug, Clone)]
pub struct RaidArgs {
    /// Subcommand.
    pub sub: Sub,
    /// Members.
    pub members: Vec<PathBuf>,
    /// `--layout`.
    pub layout: Option<LayoutSpec>,
    /// `--array`.
    pub array: Option<String>,
    /// `--lv`.
    pub lv: Option<String>,
    /// `--seqno`.
    pub seqno: Option<u64>,
    /// `--include-stale`.
    pub include_stale: bool,
    /// `--history`.
    pub history: bool,
    /// `-o`.
    pub out: Option<PathBuf>,
    /// `--volume`.
    pub volume: Option<PathBuf>,
    /// `--force`.
    pub force: bool,
    /// `--json`.
    pub json: bool,
    /// `--progress`.
    pub progress: Progress,
    /// `guess` options.
    pub guess: GuessOptions,
    /// `--allow-device-members`.
    pub allow_devices: bool,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

fn level_family(v: &str) -> Result<Vec<Level>, String> {
    use drivesalvage_raid::geometry::{Parity, R10};
    Ok(match v {
        "raid0" | "0" => vec![Level::Raid0],
        "raid1" | "1" => vec![Level::Raid1],
        "raid4" | "4" => vec![Level::Raid4],
        "raid5" | "5" => Parity::ALL
            .iter()
            .map(|&p| Level::Raid5 { parity: p })
            .collect(),
        "raid6" | "6" => Parity::ALL
            .iter()
            .map(|&p| Level::Raid6 {
                parity: p,
                q_last: false,
            })
            .collect(),
        "raid10" | "10" => [(2, 1, false), (1, 2, false), (1, 2, true)]
            .iter()
            .map(|&(near, far, offset)| Level::Raid10 {
                copies: R10 { near, far, offset },
            })
            .collect(),
        other => {
            // A full layout word (raid5:la) narrows it to one.
            vec![LayoutSpec::parse(other)?.level]
        }
    })
}

/// Parses the words after `raid`. `Ok(None)` means help.
pub fn parse(args: &[String]) -> Result<Option<RaidArgs>, String> {
    let sub = match args.first().map(String::as_str) {
        Some("examine") => Sub::Examine,
        Some("assemble") => Sub::Assemble,
        Some("lvm") => Sub::Lvm,
        Some("guess") => Sub::Guess,
        Some("-h" | "--help" | "help") | None => return Ok(None),
        Some(s) => {
            return Err(format!(
                "raid: unknown subcommand '{s}' (expected examine, assemble, lvm or guess)"
            ))
        }
    };
    let cmd = match sub {
        Sub::Examine => "raid examine",
        Sub::Assemble => "raid assemble",
        Sub::Lvm => "raid lvm",
        Sub::Guess => "raid guess",
    };
    let mut a = RaidArgs {
        sub,
        members: Vec::new(),
        layout: None,
        array: None,
        lv: None,
        seqno: None,
        include_stale: false,
        history: false,
        out: None,
        volume: None,
        force: false,
        json: false,
        progress: Progress::Text,
        guess: GuessOptions::default(),
        allow_devices: false,
    };
    let pos = crate::convert::scan(cmd, &args[1..], |f, value| {
        match (f, sub) {
            ("--json", _) => a.json = true,
            ("--allow-device-members", _) => a.allow_devices = true,
            ("--include-stale", Sub::Examine | Sub::Assemble) => a.include_stale = true,
            ("--layout", Sub::Assemble) => a.layout = Some(LayoutSpec::parse(&value()?)?),
            ("--array", Sub::Assemble) => a.array = Some(value()?),
            ("--lv", Sub::Assemble) => {
                let v = value()?;
                if !v.contains('/') {
                    return Err(format!("--lv '{v}': give VG/LV"));
                }
                a.lv = Some(v)
            }
            ("--seqno", Sub::Assemble | Sub::Lvm) => {
                let v = value()?;
                a.seqno = Some(
                    v.parse()
                        .map_err(|_| format!("--seqno '{v}' is not a number"))?,
                )
            }
            ("--history", Sub::Lvm) => a.history = true,
            ("-o" | "--output", Sub::Assemble) => a.out = Some(PathBuf::from(value()?)),
            ("--volume", Sub::Assemble) => a.volume = Some(PathBuf::from(value()?)),
            ("--force", Sub::Assemble) => a.force = true,
            ("--progress", Sub::Assemble | Sub::Guess) => {
                a.progress = match value()?.as_str() {
                    "text" => Progress::Text,
                    "jsonl" => Progress::Jsonl,
                    "none" => Progress::None,
                    v => {
                        return Err(format!(
                            "unknown --progress '{v}' (expected text, jsonl or none)"
                        ))
                    }
                }
            }
            ("--disks", Sub::Guess) => {
                let v = value()?;
                a.guess.disks = Some(
                    v.parse()
                        .map_err(|_| format!("--disks '{v}' is not a number"))?,
                )
            }
            ("--level", Sub::Guess) => a.guess.levels.extend(level_family(&value()?)?),
            ("--chunk", Sub::Guess) => a.guess.chunks.push(parse_size(&value()?)?),
            ("--offset", Sub::Guess) => a.guess.offsets.push(parse_size(&value()?)?),
            ("--scan", Sub::Guess) => a.guess.scan_bytes = parse_size(&value()?)?,
            ("--top", Sub::Guess) => {
                let v = value()?;
                a.guess.top = v
                    .parse()
                    .map_err(|_| format!("--top '{v}' is not a number"))?
            }
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let Some(pos) = pos else { return Ok(None) };
    a.members = pos.into_iter().map(PathBuf::from).collect();
    if a.members.is_empty() {
        return Err(format!("{cmd}: give the members (images or devices)"));
    }
    if a.members.len() > 256 {
        return Err(format!("{cmd}: more than 256 members"));
    }
    if sub == Sub::Assemble {
        match (&a.out, &a.volume) {
            (None, None) => {
                return Err("raid assemble: give -o OUT.img or --volume OUT.dsvol".into())
            }
            (Some(_), Some(_)) => return Err("raid assemble: give -o or --volume, not both".into()),
            _ => {}
        }
        if a.layout.is_some() && a.array.is_some() {
            return Err("raid assemble: give --layout or --array, not both".into());
        }
        if a.seqno.is_some() && a.lv.is_none() {
            return Err("raid assemble: --seqno applies to an LV (--lv VG/LV)".into());
        }
    }
    Ok(Some(a))
}

// ---- reports ----

/// One place on a member that holds metadata.
#[derive(Debug, Clone, Serialize)]
pub struct Found {
    /// `a.img` or `a.img partition 2`.
    pub label: String,
    /// Bytes.
    pub size: u64,
    /// md superblocks.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub md: Vec<MdSuper>,
    /// LVM label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lvm: Option<PvLabel>,
}

/// A volume group, for reports.
#[derive(Debug, Clone, Serialize)]
pub struct VgReport {
    /// Name.
    pub name: String,
    /// UUID.
    pub id: String,
    /// Metadata seqno used.
    pub seqno: u64,
    /// Extent bytes.
    pub extent_size: u64,
    /// PV key -> where found.
    pub pvs_found: std::collections::BTreeMap<String, String>,
    /// PV keys missing.
    pub pvs_missing: Vec<String>,
    /// LVs (internal ones too).
    pub lvs: Vec<Lv>,
    /// Metadata copies seen (seqno, description, written).
    pub copies: Vec<(u64, String, Option<i64>)>,
}

/// `raid examine` / `raid lvm`.
#[derive(Debug, Clone, Serialize)]
pub struct ExamineReport {
    /// Members as given.
    pub members: Vec<String>,
    /// Metadata found.
    pub found: Vec<Found>,
    /// md arrays.
    pub arrays: Vec<MdSet>,
    /// Volume groups.
    pub volume_groups: Vec<VgReport>,
}

/// `raid examine` and `raid lvm` as a library call.
pub fn examine(
    members: &[PathBuf],
    opts: ScanOptions,
    allow_devices: bool,
) -> Result<ExamineReport, String> {
    let inputs = volume::open_members(members, allow_devices)?;
    let sc = scan::scan(&inputs, opts);
    Ok(ExamineReport {
        members: members.iter().map(|p| p.display().to_string()).collect(),
        found: sc
            .candidates
            .iter()
            .filter(|c| !c.md.is_empty() || c.lvm.is_some())
            .map(|c| Found {
                label: c.label.clone(),
                size: c.source.size(),
                md: c.md.clone(),
                lvm: c.lvm.clone(),
            })
            .collect(),
        arrays: sc.md.iter().map(|(s, _)| s.clone()).collect(),
        volume_groups: sc
            .vgs
            .iter()
            .map(|v| VgReport {
                name: v.vg.name.clone(),
                id: v.vg.id.clone(),
                seqno: v.vg.seqno,
                extent_size: v.vg.extent_size,
                pvs_found: v.found.clone(),
                pvs_missing: v.missing.clone(),
                lvs: v.vg.lvs.clone(),
                copies: v.copies.clone(),
            })
            .collect(),
    })
}

/// `raid assemble -o`.
#[derive(Debug, Clone, Serialize)]
pub struct AssembleReport {
    /// What was assembled.
    pub volume: String,
    /// The image written.
    pub output: String,
    /// Bytes written.
    pub bytes: u64,
    /// Bytes that could not be read or rebuilt (zeros in the output).
    pub bad_bytes: u64,
    /// The mapfile listing them, when there are any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mapfile: Option<String>,
    /// Observations.
    pub notes: Vec<String>,
}

/// `raid assemble --volume`.
#[derive(Debug, Clone, Serialize)]
pub struct VolumeReport {
    /// What the volume file opens.
    pub volume: String,
    /// The volume file.
    pub output: String,
    /// Bytes of the volume.
    pub bytes: u64,
    /// Bytes that cannot be read or rebuilt.
    pub bad_bytes: u64,
    /// Observations.
    pub notes: Vec<String>,
}

fn spec_of(a: &RaidArgs) -> VolumeSpec {
    let members = a
        .members
        .iter()
        // Absolute, but symlinks kept (/dev/disk/by-id names stay stable
        // where /dev/sdX may not).
        .map(|p| {
            if p.is_absolute() {
                p.clone()
            } else {
                std::env::current_dir().map_or_else(|_| p.clone(), |d| d.join(p))
            }
        })
        .collect();
    VolumeSpec {
        members,
        raid: match (&a.layout, &a.array) {
            (Some(l), _) => RaidChoice::Layout(l.clone()),
            (None, Some(n)) => RaidChoice::Auto(Some(n.clone())),
            (None, None) => RaidChoice::Auto(None),
        },
        lv: a.lv.clone(),
        seqno: a.seqno,
        include_stale: a.include_stale,
        allow_devices: a.allow_devices,
    }
}

/// Writes the volume `spec` describes to the new image `out` (and
/// `OUT.map` when some bytes cannot be had). `progress(done, total)` returns
/// false to cancel (nothing is kept then).
pub fn assemble_image(
    spec: &VolumeSpec,
    out: &Path,
    force: bool,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<AssembleReport, String> {
    let v = volume::open(spec)?;
    let mut map_path = out.as_os_str().to_owned();
    map_path.push(".map");
    let map_path = PathBuf::from(map_path);
    fsio::check_outputs(&[out.to_path_buf(), map_path.clone()], &spec.members, force)
        .map_err(|e| e.to_string())?;
    let size = v.source.size();
    let mut bad: Vec<ByteRange> = v.source.bad().intersect(0, size);
    let mut outs = Outputs::new(force);
    let mut w = outs.create(out).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0u64;
    while done < size {
        let n = (size - done).min(buf.len() as u64) as usize;
        if v.source.read_at(done, &mut buf[..n]).is_err() {
            // A member read failed where no mapfile foresaw it: try smaller
            // pieces, keep what reads, list the rest.
            for k in (0..n).step_by(4096) {
                let m = (n - k).min(4096);
                if v.source
                    .read_at(done + k as u64, &mut buf[k..k + m])
                    .is_err()
                {
                    buf[k..k + m].fill(0);
                    bad.push(ByteRange::new(done + k as u64, done + (k + m) as u64));
                }
            }
        }
        w.write_all(&buf[..n])
            .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
        done += n as u64;
        if !progress(done, size) {
            return Err(format!(
                "cancelled at byte {done} of {size}; nothing was kept"
            ));
        }
    }
    Outputs::finish(w, out).map_err(|e| e.to_string())?;
    let bad = drivesalvage_discfs::BadRanges::from_ranges(bad);
    let bad_bytes = bad.total_below(size);
    let mapfile = if bad_bytes > 0 {
        let mut blocks = Vec::new();
        let mut pos = 0u64;
        for r in bad.ranges() {
            if r.start > pos {
                blocks.push(Block {
                    pos,
                    size: r.start - pos,
                    status: BlockStatus::Finished,
                });
            }
            blocks.push(Block {
                pos: r.start,
                size: r.end.min(size) - r.start,
                status: BlockStatus::BadSector,
            });
            pos = r.end.min(size);
        }
        if pos < size {
            blocks.push(Block {
                pos,
                size: size - pos,
                status: BlockStatus::Finished,
            });
        }
        blocks.retain(|b| b.size > 0);
        let mut mf = Mapfile::from_blocks(
            CurrentStatus {
                pos: 0,
                phase: Phase::Finished,
                pass: None,
            },
            blocks,
        )
        .map_err(|e| format!("mapfile: {e}"))?;
        mf.comments.push(format!(
            "# drivesalvage raid assemble: '-' marks bytes of {} no member or parity could give",
            v.description
        ));
        let mut mw = outs.create(&map_path).map_err(|e| e.to_string())?;
        mw.write_all(mf.to_string().as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", map_path.display()))?;
        Outputs::finish(mw, &map_path).map_err(|e| e.to_string())?;
        Some(map_path.display().to_string())
    } else {
        None
    };
    outs.commit().map_err(|e| e.to_string())?;
    Ok(AssembleReport {
        volume: v.description,
        output: out.display().to_string(),
        bytes: size,
        bad_bytes,
        mapfile,
        notes: v.notes,
    })
}

/// Checks `spec` opens, then writes it as a volume file.
pub fn write_volume(spec: &VolumeSpec, out: &Path, force: bool) -> Result<VolumeReport, String> {
    let v = volume::open(spec)?;
    volume::write_file(out, spec, force)?;
    Ok(VolumeReport {
        volume: v.description,
        output: out.display().to_string(),
        bytes: v.source.size(),
        bad_bytes: v.source.bad().total_below(v.source.size()),
        notes: v.notes,
    })
}

/// `raid guess` as a library call.
pub fn guess(
    members: &[PathBuf],
    opts: &GuessOptions,
    allow_devices: bool,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<GuessReport, String> {
    let inputs = volume::open_members(members, allow_devices)?;
    let names: Vec<String> = inputs.iter().map(|(n, _)| n.clone()).collect();
    let srcs: Vec<Shared> = inputs.into_iter().map(|(_, s)| s).collect();
    drivesalvage_raid::guess::guess(&srcs, &names, opts, progress)
}

// ---- running ----

#[derive(Serialize)]
struct Envelope<'a, T: Serialize> {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    result: &'a T,
}

fn emit<T: Serialize>(command: &'static str, jsonl: bool, r: &T) -> String {
    let e = Envelope {
        kind: jsonl.then_some("result"),
        tool: TOOL,
        version: VERSION,
        command,
        result: r,
    };
    if jsonl {
        serde_json::to_string(&e).unwrap_or_default()
    } else {
        to_json(&e)
    }
}

/// `raid ...` from the command line.
pub fn run(args: &[String]) -> Done {
    let a = match parse(args) {
        Ok(Some(a)) => a,
        Ok(None) => return Done::ok(HELP.to_string()),
        Err(e) => return usage(e),
    };
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let cancel = || stop.load(Ordering::Relaxed);
    if a.progress == Progress::Jsonl {
        execute(&a, &cancel, &mut io::stdout())
    } else {
        execute(&a, &cancel, &mut io::stderr())
    }
}

/// `raid ...` with a caller's cancel check and progress sink (for the app).
pub fn run_with(args: &[String], cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match parse(args) {
        Ok(Some(a)) => execute(&a, cancel, live),
        Ok(None) => Done::ok(HELP.to_string()),
        Err(e) => usage(e),
    }
}

fn execute(a: &RaidArgs, cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    let command: &'static str = match a.sub {
        Sub::Examine => "raid examine",
        Sub::Assemble => "raid assemble",
        Sub::Lvm => "raid lvm",
        Sub::Guess => "raid guess",
    };
    let mode = a.progress;
    let mut last: Option<Instant> = None;
    let mut progress = |done: u64, total: u64| -> bool {
        let now = Instant::now();
        if last.is_none_or(|l| now - l >= Duration::from_secs(1)) || done >= total {
            last = Some(now);
            match mode {
                Progress::Text => {
                    let pct = if total > 0 {
                        done as f64 * 100.0 / total as f64
                    } else {
                        100.0
                    };
                    let _ = writeln!(
                        live,
                        "drivesalvage {command}: {done} of {total} ({pct:.1}%)"
                    );
                }
                Progress::Jsonl => {
                    let _ = writeln!(
                        live,
                        "{}",
                        serde_json::json!({"type": "progress", "command": command, "done": done, "total": total})
                    );
                    let _ = live.flush();
                }
                Progress::None => {}
            }
        }
        !cancel()
    };
    let jsonl = mode == Progress::Jsonl;
    let as_json = a.json || jsonl;
    match a.sub {
        Sub::Examine | Sub::Lvm => {
            let opts = ScanOptions {
                include_stale: a.include_stale,
                seqno: a.seqno,
                history: a.history,
            };
            match examine(&a.members, opts, a.allow_devices) {
                Ok(r) if as_json => Done::ok(emit(command, jsonl, &r)),
                Ok(r) if a.sub == Sub::Lvm => {
                    if r.volume_groups.is_empty() {
                        let mut d = Done::ok(render_lvm(&r, a.history));
                        d.code = 1;
                        return d;
                    }
                    Done::ok(render_lvm(&r, a.history))
                }
                Ok(r) => Done::ok(render_examine(&r)),
                Err(e) => Done::fail(e),
            }
        }
        Sub::Assemble => {
            let spec = spec_of(a);
            if let Some(v) = &a.volume {
                match write_volume(&spec, v, a.force) {
                    Ok(r) if as_json => Done::ok(emit(command, jsonl, &r)),
                    Ok(r) => {
                        let mut s = format!(
                            "Wrote volume file {} for {}: {} bytes",
                            r.output, r.volume, r.bytes
                        );
                        if r.bad_bytes > 0 {
                            let _ =
                                write!(s, ", {} of them unreadable (not rebuildable)", r.bad_bytes);
                        }
                        s.push('\n');
                        for n in &r.notes {
                            let _ = writeln!(s, "  note: {n}");
                        }
                        let _ = writeln!(
                            s,
                            "Read it with: drivesalvage disk parts|files|extract {}",
                            r.output
                        );
                        Done::ok(s)
                    }
                    Err(e) => Done::fail(e),
                }
            } else {
                let out = a.out.clone().unwrap_or_default();
                match assemble_image(&spec, &out, a.force, &mut progress) {
                    Ok(r) if as_json => {
                        let mut d = Done::ok(emit(command, jsonl, &r));
                        d.code = u8::from(r.bad_bytes > 0);
                        d
                    }
                    Ok(r) => {
                        let mut s = format!(
                            "Assembled {} into {}: {} bytes\n",
                            r.volume, r.output, r.bytes
                        );
                        if let Some(m) = &r.mapfile {
                            let _ = writeln!(
                                s,
                                "{} bytes could not be read or rebuilt: zeros in the image, listed as bad in {m}",
                                r.bad_bytes
                            );
                        } else {
                            s.push_str("Every byte was read or rebuilt.\n");
                        }
                        for n in &r.notes {
                            let _ = writeln!(s, "  note: {n}");
                        }
                        let mut d = Done::ok(s);
                        d.code = u8::from(r.bad_bytes > 0);
                        d
                    }
                    Err(e) => Done::fail(e),
                }
            }
        }
        Sub::Guess => match guess(&a.members, &a.guess, a.allow_devices, &mut progress) {
            Ok(r) if as_json => Done::ok(emit(command, jsonl, &r)),
            Ok(r) => Done::ok(render_guess(&r)),
            Err(e) => Done::fail(e),
        },
    }
}

fn when(t: u64) -> String {
    if t == 0 {
        return "-".into();
    }
    // UTC date from Unix seconds (civil-from-days).
    let days = (t / 86400) as i64;
    let secs = t % 86400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        secs / 3600,
        (secs / 60) % 60
    )
}

fn human(b: u64) -> String {
    const U: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn render_examine(r: &ExamineReport) -> String {
    let mut s = String::new();
    if r.found.is_empty() {
        s.push_str("No md superblock or LVM label on the members (or their partitions).\nWithout metadata, try: drivesalvage raid guess MEMBER...\n");
        return s;
    }
    s.push_str("Metadata on the members:\n");
    for f in &r.found {
        for m in &f.md {
            let role = match m.role {
                drivesalvage_raid::md::Role::Active(k) => format!("slot {k}"),
                drivesalvage_raid::md::Role::Spare => "spare".into(),
                drivesalvage_raid::md::Role::Faulty => "faulty".into(),
                drivesalvage_raid::md::Role::Journal => "journal".into(),
            };
            let _ = writeln!(
                s,
                "  {}: md {} {} {}, {}, events {}, data at {}{}",
                f.label,
                m.version,
                if m.name.is_empty() {
                    &m.array_uuid
                } else {
                    &m.name
                },
                m.level_name(),
                role,
                m.events,
                m.data_offset,
                if m.checksum_ok { "" } else { ", CHECKSUM BAD" }
            );
        }
        if let Some(l) = &f.lvm {
            let _ = writeln!(
                s,
                "  {}: LVM2 PV {}{}",
                f.label,
                l.uuid,
                if l.crc_ok { "" } else { " (label CRC bad)" }
            );
        }
    }
    for set in &r.arrays {
        let _ = writeln!(
            s,
            "\nmd array {} (UUID {}): {}, metadata {}, {} slots{}",
            if set.name.is_empty() { "-" } else { &set.name },
            set.uuid,
            set.level,
            set.version,
            set.raid_disks,
            if set.chunk > 0 && !set.level.starts_with("raid1") && set.level != "linear" {
                format!(", chunk {}", fmt_size(set.chunk))
            } else {
                String::new()
            }
        );
        for (i, l) in set.slot_labels.iter().enumerate() {
            let _ = writeln!(s, "  slot {i}: {}", l.as_deref().unwrap_or("MISSING"));
        }
        for (l, e) in &set.stale {
            let _ = writeln!(s, "  stale (left out): {l}, events {e} < {}", set.events);
        }
        for o in &set.others {
            let _ = writeln!(s, "  also: {o}");
        }
        match (&set.state, &set.error) {
            (Some(st), _) => {
                let _ = writeln!(
                    s,
                    "  -> {} ({}), {}{}",
                    human(set.size),
                    set.size,
                    if st.missing.is_empty() {
                        "complete".to_string()
                    } else if st.redundancy_left >= 0 {
                        format!(
                            "degraded: {} missing, rebuilt from redundancy",
                            st.missing.len()
                        )
                    } else {
                        format!(
                            "{} missing: more than the redundancy, data lost",
                            st.missing.len()
                        )
                    },
                    if st.bad_bytes > 0 {
                        format!(", {} bytes unreadable", st.bad_bytes)
                    } else {
                        String::new()
                    }
                );
            }
            (None, Some(e)) => {
                let _ = writeln!(s, "  -> cannot be assembled: {e}");
            }
            _ => {}
        }
        for n in &set.notes {
            let _ = writeln!(s, "  note: {n}");
        }
    }
    if !r.volume_groups.is_empty() {
        s.push('\n');
        s.push_str(&render_lvm(r, false));
    }
    s
}

fn render_lvm(r: &ExamineReport, history: bool) -> String {
    let mut s = String::new();
    if r.volume_groups.is_empty() {
        s.push_str("No LVM volume group found on the members, their partitions or the md arrays they form.\n");
        return s;
    }
    for vg in &r.volume_groups {
        let _ = writeln!(
            s,
            "LVM volume group {} (metadata seqno {}, extent {})",
            vg.name,
            vg.seqno,
            fmt_size(vg.extent_size)
        );
        for (k, w) in &vg.pvs_found {
            let _ = writeln!(s, "  PV {k}: {w}");
        }
        for k in &vg.pvs_missing {
            let _ = writeln!(s, "  PV {k}: MISSING (its extents are unreadable)");
        }
        for lv in vg
            .lvs
            .iter()
            .filter(|l| l.visible && l.snapshot_of.is_none())
        {
            let _ = writeln!(
                s,
                "  LV {:<20} {:>10}  {}{}",
                lv.name,
                human(lv.size),
                lv.kind,
                if lv.readable { "" } else { " (listed only)" }
            );
        }
        for lv in vg.lvs.iter().filter(|l| l.snapshot_of.is_some()) {
            let cow = lv
                .segments
                .iter()
                .find_map(|x| x.extra.get("cow_store").cloned())
                .unwrap_or_default();
            let _ = writeln!(
                s,
                "  snapshot {} of {} ({}, copy-on-write store {cow}; listed only)",
                if cow.is_empty() {
                    lv.name.as_str()
                } else {
                    cow.as_str()
                },
                lv.snapshot_of.as_deref().unwrap_or("?"),
                human(lv.size)
            );
        }
        if history || vg.copies.len() > 1 {
            let _ = writeln!(s, "  metadata copies on the PVs:");
            for (q, d, w) in &vg.copies {
                let _ = writeln!(
                    s,
                    "    seqno {q:>4}  {}  {d}",
                    w.map_or_else(|| "-".into(), |t| when(t.max(0) as u64))
                );
            }
            if !history {
                s.push_str("    (raid lvm --seqno N reads an older copy)\n");
            }
        }
        let _ = writeln!(
            s,
            "  read an LV: drivesalvage raid assemble MEMBERS... --lv {}/LV --volume OUT.dsvol",
            vg.name
        );
    }
    s
}

fn render_guess(r: &GuessReport) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Scanned the first {} of {} member(s): {}",
        human(r.scanned),
        r.members.len(),
        if r.anchors.is_empty() {
            "no self-locating structures".to_string()
        } else {
            r.anchors
                .iter()
                .map(|(k, n)| format!("{n} {k}"))
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    let _ = writeln!(
        s,
        "Parity test: {} sampled blocks, {} identical on all members, {} with XOR zero",
        r.parity.sampled, r.parity.identical, r.parity.xor_zero
    );
    for n in &r.notes {
        let _ = writeln!(s, "note: {n}");
    }
    let _ = writeln!(s, "{} layouts evaluated. Best:", r.evaluated);
    for (i, g) in r.candidates.iter().enumerate() {
        let _ = writeln!(
            s,
            "{:>2}. score {:>5}  --layout {}\n      {} anchors agree, {} on parity; parity copies {} explained, {} not{}{}",
            i + 1,
            g.score,
            g.layout,
            g.anchors_agree,
            g.anchors_against,
            g.copies_agree,
            g.copies_against,
            if g.ties > 0 {
                format!("; {} other layouts score the same", g.ties)
            } else {
                String::new()
            },
            if g.checks.is_empty() {
                String::new()
            } else {
                format!("\n      checks: {}", g.checks.join("; "))
            }
        );
    }
    if let Some(g) = r.candidates.first() {
        let _ = writeln!(
            s,
            "Try it: drivesalvage raid assemble {} --layout {} --volume guess.dsvol",
            r.members.join(" "),
            g.layout
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parsing() {
        assert!(parse(&s(&[])).unwrap().is_none());
        assert!(parse(&s(&["bogus"])).is_err());
        assert!(parse(&s(&["assemble", "a.img"])).is_err());
        assert!(parse(&s(&["assemble", "a.img", "-o", "x", "--volume", "y"])).is_err());
        let a = parse(&s(&[
            "assemble",
            "a",
            "b",
            "--layout",
            "raid5:la:chunk=64k",
            "-o",
            "x.img",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(a.members.len(), 2);
        assert_eq!(a.layout.unwrap().chunk, Some(65536));
        let g = parse(&s(&[
            "guess", "a", "b", "c", "--level", "raid5", "--chunk", "64k", "--disks", "4",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(g.guess.levels.len(), 6);
        assert_eq!(g.guess.chunks, vec![65536]);
        assert_eq!(g.guess.disks, Some(4));
        assert!(parse(&s(&["lvm", "a", "--layout", "raid0"])).is_err());
        assert_eq!(when(1_797_983_422), "2026-12-22 23:50 UTC");
    }
}
