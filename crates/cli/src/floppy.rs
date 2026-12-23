// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage floppy`: floppy disks from flux captures (SCP, KryoFlux,
//! HFE) and sector images (IMD, TD0) to a sector image plus mapfile.
//!
//! Provenance: original code (command line and output); the formats and
//! decoders are in `drivesalvage-flux`, which names its public sources.
//! Mapfiles are written with `drivesalvage-image` (GNU ddrescue manual).

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use drivesalvage_flux::container::{self, Container, ErrorInfo};
use drivesalvage_flux::disk::{
    known, known_order, Decoded, DiskReport, MapRange, MapStatus, KNOWN,
};
use drivesalvage_flux::vote::SectorStatus;
use drivesalvage_flux::{DecodeOptions, Encoding, Geometry};
use drivesalvage_image::mapfile::{Block, BlockStatus, CurrentStatus, Mapfile, Phase};
use serde::Serialize;

use crate::salvage::ProgressMode;
use crate::{to_json, Done, TOOL, VERSION};

pub const HELP: &str = "\
Usage:
    drivesalvage floppy info INPUT [--json] [OPTIONS]
    drivesalvage floppy decode INPUT -o OUT.img [--map OUT.map] [--force]
                           [--container raw|d64|dc42] [--error-info auto|always|never]
                           [--json] [--progress text|jsonl|none] [OPTIONS]
    drivesalvage floppy map INPUT [--json] [OPTIONS]

Floppy disk recovery from a flux capture or a sector image made by another
tool. INPUT is one of:
    a SuperCard Pro image (.scp),
    a KryoFlux stream folder, or one of its trackCC.H.raw files,
    an HxC image (.hfe, v1 or v3),
    a Commodore 1541 bit-level image (.g64),
    an ImageDisk image (.imd) or a Teledisk image (.td0, also with
    advanced compression).
The input is recognised by its contents and only read.

Flux is turned into bit cells by a software PLL that follows speed drift,
then decoded as IBM MFM (PC, Atari ST, Amstrad, MSX), IBM FM (8\" and
single density), AmigaDOS MFM, Apple II 6-and-2 GCR (DOS 3.3 or ProDOS
order) or 5-and-3 GCR (DOS 3.2, 13 sectors), Macintosh 400K/800K GCR or
Commodore 1541 GCR, whichever finds the most good sectors. The cell rate
is measured per track, so speed zones (Macintosh, Commodore) need no
setting.
Each sector is taken from the first revolution whose CRC is good; without
one, the revolutions are voted bit by bit. Sectors whose bits differ
between revolutions are reported as weak.

info      The input, the format found and, per track, the encoding,
          rotation speed, data rate and sectors good, voted, weak, bad,
          without data and missing.
decode    Write the sector image (.img/.ima/.st/.adf layout: cylinder,
          head, sector) to OUT and a GNU ddrescue mapfile to --map (default
          OUT.map): good sectors '+', bad, weak and missing ones '-' (their
          bytes are the best vote or zeros), tracks not in the input '?'.
          `drivesalvage disk files OUT` then reads the files with damage
          awareness. Existing files are not replaced without --force.
          --container d64 (default for OUT.d64; Commodore only) appends
          the D64 error bytes when a sector is not good (--error-info);
          --container dc42 (default for OUT.dc42 and OUT.image) writes a
          DiskCopy 4.2 image with the tag bytes (Macintosh 400K/800K, and
          720K/1440K MFM). The map then describes the container file.
map       One line per track, one character per sector:
          + good, v voted, W weak, - bad, n no data, . missing, ? untried.

Options:
    --format NAME        a known format (sets encoding and geometry), or
                         auto (the default: detect):
                         pc-160 pc-180 pc-320 pc-360 pc-720 pc-1200 pc-1440
                         pc-1680 pc-2880 atari-st-360 atari-st-800
                         atari-st-880 amstrad-data amstrad-system amiga-dd
                         amiga-hd apple2-dos apple2-prodos apple2-dos32
                         c64-1541 c64-1541-40 mac-400 mac-800 ibm-3740
                         ibm-3740-ds acorn-dfs-40 acorn-dfs-80
    --encoding E         ibm-mfm, ibm-fm, amiga-mfm, apple2-gcr,
                         apple2-gcr13, mac-gcr or c64-gcr
                         (default: try all)
    --geometry C/H/S/SIZE[/FIRST]
                         image geometry (default: inferred from the sectors
                         found; FIRST is the first sector ID, default 1)
    --revs N             use at most N revolutions of each track
    --rate KBPS          data rate in kbit/s (250 DD, 500 HD; default:
                         measured from the flux, per track)

Nothing is ever sent to a drive. See docs/FLOPPY.md.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sub {
    Info,
    Decode,
    Map,
}

impl Sub {
    fn name(self) -> &'static str {
        match self {
            Sub::Info => "floppy info",
            Sub::Decode => "floppy decode",
            Sub::Map => "floppy map",
        }
    }
}

/// Parsed `floppy` arguments.
#[derive(Debug, Clone)]
pub struct FloppyArgs {
    sub: Sub,
    pub input: PathBuf,
    pub out: Option<PathBuf>,
    pub map: Option<PathBuf>,
    pub force: bool,
    pub json: bool,
    pub progress: ProgressMode,
    pub opts: DecodeOptions,
    pub format: Option<String>,
    /// The output container (default: from OUT's extension).
    pub container: Option<Container>,
    pub error_info: ErrorInfo,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

/// Parse `floppy ...`; `Ok(None)` for help.
pub fn parse(args: &[String]) -> Result<Option<FloppyArgs>, String> {
    let mut it = args.iter();
    let sub = match it.next().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => return Ok(None),
        Some("info") => Sub::Info,
        Some("decode") => Sub::Decode,
        Some("map") => Sub::Map,
        Some(o) => {
            return Err(format!(
                "unknown floppy command '{o}' (info, decode or map)"
            ))
        }
    };
    let mut a = FloppyArgs {
        sub,
        input: PathBuf::new(),
        out: None,
        map: None,
        force: false,
        json: false,
        progress: ProgressMode::Text,
        opts: DecodeOptions::default(),
        format: None,
        container: None,
        error_info: ErrorInfo::Auto,
    };
    let mut input = None;
    let mut rate = None;
    while let Some(w) = it.next() {
        let mut value = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match w.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => a.json = true,
            "--force" => a.force = true,
            "-o" | "--output" => a.out = Some(PathBuf::from(value("-o")?)),
            "--map" => a.map = Some(PathBuf::from(value("--map")?)),
            "--format" => {
                let v = value("--format")?;
                if v == "auto" {
                    a.format = None;
                    continue;
                }
                let k = known(&v).ok_or_else(|| {
                    let names: Vec<&str> = KNOWN.iter().map(|k| k.key).collect();
                    format!(
                        "--format: unknown format '{v}' (auto or one of {})",
                        names.join(", ")
                    )
                })?;
                a.opts.encoding = Some(k.encoding);
                a.opts.geometry = Some(k.geometry);
                a.opts.order = known_order(&v);
                a.format = Some(v);
            }
            "--encoding" => {
                let v = value("--encoding")?;
                a.opts.encoding = Some(Encoding::parse(&v).ok_or_else(|| {
                    format!("--encoding: '{v}' (ibm-mfm, ibm-fm, amiga-mfm, apple2-gcr, apple2-gcr13, mac-gcr or c64-gcr)")
                })?);
            }
            "--geometry" => {
                let v = value("--geometry")?;
                a.opts.geometry = Some(Geometry::parse(&v).ok_or_else(|| {
                    format!(
                        "--geometry: '{v}' is not C/H/S/SIZE[/FIRST] (1-255 cylinders, 1 or 2 heads, size 128-16384, a power of two)"
                    )
                })?);
            }
            "--revs" => {
                let v = value("--revs")?;
                a.opts.max_revs = Some(
                    v.parse::<usize>()
                        .ok()
                        .filter(|&n| n >= 1)
                        .ok_or_else(|| format!("--revs: '{v}' is not a number of revolutions"))?,
                );
            }
            "--rate" => {
                let v = value("--rate")?;
                let r: f64 = v
                    .parse()
                    .ok()
                    .filter(|r: &f64| r.is_finite() && (50.0..=2000.0).contains(r))
                    .ok_or_else(|| {
                        format!("--rate: '{v}' is not a data rate in kbit/s (50-2000)")
                    })?;
                rate = Some(r);
            }
            "--container" => {
                let v = value("--container")?;
                a.container = Some(
                    Container::parse(&v)
                        .ok_or_else(|| format!("--container: '{v}' (raw, d64 or dc42)"))?,
                );
            }
            "--error-info" => {
                a.error_info = match value("--error-info")?.as_str() {
                    "auto" => ErrorInfo::Auto,
                    "always" => ErrorInfo::Always,
                    "never" => ErrorInfo::Never,
                    v => return Err(format!("--error-info: '{v}' (auto, always or never)")),
                };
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
            s if s.starts_with('-') && s.len() > 1 => return Err(format!("unknown option '{s}'")),
            s => {
                if input.is_some() {
                    return Err(format!("unexpected argument '{s}' (one INPUT only)"));
                }
                input = Some(PathBuf::from(s));
            }
        }
    }
    a.input = input.ok_or("floppy needs an INPUT (flux or sector image)")?;
    if let Some(r) = rate {
        // MFM and FM have two cells per data bit, GCR one.
        let gcr = a.opts.encoding.is_some_and(Encoding::is_gcr);
        a.opts.cell_ns = Some(if gcr { 1e6 / r } else { 1e6 / (2.0 * r) });
    }
    if sub == Sub::Decode && a.out.is_none() {
        return Err("floppy decode needs -o OUT".into());
    }
    if sub != Sub::Decode
        && (a.out.is_some() || a.map.is_some() || a.force || a.container.is_some())
    {
        return Err("-o, --map, --force and --container are for floppy decode".into());
    }
    Ok(Some(a))
}

/// `floppy ...` from the command line.
pub fn run(args: &[String]) -> Done {
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let cancel = || stop.load(std::sync::atomic::Ordering::Relaxed);
    let jsonl = args
        .windows(2)
        .any(|w| w[0] == "--progress" && w[1] == "jsonl");
    if jsonl {
        run_with(args, &cancel, &mut io::stdout())
    } else {
        run_with(args, &cancel, &mut io::stderr())
    }
}

/// `floppy ...` with a caller's cancel check and progress sink (desktop app).
pub fn run_with(args: &[String], cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match parse(args) {
        Ok(Some(a)) => execute(&a, cancel, live),
        Ok(None) => Done::ok(HELP.to_string()),
        Err(e) => usage(e),
    }
}

/// The files `floppy decode` wrote.
#[derive(Debug, Clone, Serialize)]
pub struct Written {
    pub image: String,
    pub map: String,
    pub bytes: u64,
    /// raw, d64 or dc42.
    pub container: Container,
    /// D64: error bytes appended.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub error_info: bool,
}

/// The outcome of a command, for the desktop app.
pub struct Outcome {
    pub decoded: Decoded,
    pub written: Option<Written>,
}

/// The default mapfile path: OUT.map.
pub fn default_map(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".map");
    PathBuf::from(s)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn create(path: &Path, force: bool) -> Result<std::fs::File, String> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true);
    if force {
        o.create(true).truncate(true);
    } else {
        o.create_new(true);
    }
    o.open(path).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            format!(
                "{} exists; choose another name or pass --force",
                path.display()
            )
        } else {
            format!("{}: {e}", path.display())
        }
    })
}

/// The mapfile text of a decoded image (written raw).
pub fn mapfile_text(d: &Decoded, input: &Path) -> Option<String> {
    let img = d.image.as_ref()?;
    mapfile_text_for(d, &img.map, input)
}

/// The mapfile text of a file laid out as `map` says.
pub fn mapfile_text_for(d: &Decoded, map: &[MapRange], input: &Path) -> Option<String> {
    let blocks: Vec<Block> = map
        .iter()
        .map(|m| Block {
            pos: m.pos,
            size: m.size,
            status: match m.status {
                MapStatus::Good => BlockStatus::Finished,
                MapStatus::Bad => BlockStatus::BadSector,
                MapStatus::Untried => BlockStatus::NonTried,
            },
        })
        .collect();
    let mut mf = Mapfile::from_blocks(
        CurrentStatus {
            pos: 0,
            phase: Phase::Finished,
            pass: None,
        },
        blocks,
    )
    .ok()?;
    mf.comments = vec![
        format!("# Mapfile. Created by drivesalvage {VERSION} (floppy decode)"),
        format!("# Source: {}", input.display()),
        format!(
            "# Layout: {}",
            d.layout.as_ref().map(|l| l.name.as_str()).unwrap_or("?")
        ),
    ];
    Some(mf.to_canonical_string())
}

/// Decode (and with `-o`, write) as the arguments say.
pub fn floppy(
    a: &FloppyArgs,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Outcome, String> {
    let map_path = a
        .out
        .as_ref()
        .map(|o| a.map.clone().unwrap_or_else(|| default_map(o)));
    if let (Some(out), Some(map)) = (&a.out, &map_path) {
        for p in [out, map] {
            if same_file(p, &a.input) {
                return Err(format!(
                    "{} is the input: choose another output name",
                    p.display()
                ));
            }
        }
        if out == map {
            return Err("the image and the mapfile need different names".into());
        }
        if !a.force {
            for p in [out, map] {
                if p.exists() {
                    return Err(format!(
                        "{} exists; choose another name or pass --force",
                        p.display()
                    ));
                }
            }
        }
    }
    let input = drivesalvage_flux::open(&a.input).map_err(|e| e.0)?;
    let decoded = drivesalvage_flux::decode(&input, &a.opts, cancel, progress).map_err(|e| e.0)?;
    let mut written = None;
    if let (Some(out), Some(map)) = (&a.out, &map_path) {
        if !decoded.disk.complete {
            return Err("cancelled; nothing written".into());
        }
        let img = decoded.image.as_ref().ok_or_else(|| {
            "no sectors were found, so the disk geometry is unknown; nothing written (pass --format or --geometry to write an image anyway)".to_string()
        })?;
        let kind = a.container.unwrap_or_else(|| {
            Container::from_extension(out.extension().and_then(|e| e.to_str()).unwrap_or(""))
        });
        let encoding = decoded
            .layout
            .as_ref()
            .map_or(Encoding::IbmMfm, |l| l.encoding);
        let name = out.file_stem().and_then(|s| s.to_str()).unwrap_or("floppy");
        let file = container::write(img, encoding, kind, a.error_info, name).map_err(|e| e.0)?;
        let text = mapfile_text_for(&decoded, &file.map, &a.input)
            .ok_or("internal error: the map is not contiguous")?;
        let mut f = create(out, a.force)?;
        f.write_all(&file.bytes)
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("{}: {e}", out.display()))?;
        let mut m = create(map, a.force)?;
        m.write_all(text.as_bytes())
            .and_then(|()| m.sync_all())
            .map_err(|e| format!("{}: {e}", map.display()))?;
        written = Some(Written {
            image: out.display().to_string(),
            map: map.display().to_string(),
            bytes: file.bytes.len() as u64,
            container: kind,
            error_info: file.error_info,
        });
    }
    Ok(Outcome { decoded, written })
}

#[derive(Serialize)]
struct Output<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    input: String,
    report: &'a DiskReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    written: Option<&'a Written>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sectors: Option<Vec<SlotOut>>,
}

/// One sector slot of the image (for `floppy map --json`).
#[derive(Serialize)]
struct SlotOut {
    cyl: u16,
    head: u8,
    sector: u16,
    status: SectorStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    weak_bits: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<usize>,
}

fn slots(d: &Decoded) -> Vec<SlotOut> {
    let Some(img) = &d.image else {
        return Vec::new();
    };
    let g = img.geometry;
    let mut out = Vec::with_capacity(img.slots.len());
    for (c, h, base, n) in g.track_list() {
        for s in 0..n {
            let Some(&status) = img.slots.get(base + s) else {
                continue;
            };
            let id = u16::from(g.first_sector) + s as u16;
            let found = d.disk.sectors.iter().find(|x| {
                u16::from(x.cyl) == c
                    && x.phys_head == h
                    && u16::from(x.sector) == id
                    && x.status == status
            });
            out.push(SlotOut {
                cyl: c,
                head: h,
                sector: id,
                status,
                weak_bits: found.map(|x| x.weak_bits).filter(|&w| w > 0),
                rev: found.and_then(|x| x.rev),
            });
        }
    }
    out
}

fn status_char(s: SectorStatus) -> char {
    match s {
        SectorStatus::Good => '+',
        SectorStatus::Voted => 'v',
        SectorStatus::Weak => 'W',
        SectorStatus::Bad => '-',
        SectorStatus::NoData => 'n',
        SectorStatus::Missing => '.',
        SectorStatus::Untried => '?',
    }
}

fn summary_text(a: &FloppyArgs, o: &Outcome, r: &DiskReport) -> String {
    let mut t = String::new();
    let _ = writeln!(
        t,
        "{:<12}{} ({})",
        "Input:",
        a.input.display(),
        r.input_format
    );
    let details: Vec<String> = r.details.iter().map(|(k, v)| format!("{k} {v}")).collect();
    if !details.is_empty() {
        let _ = writeln!(t, "{:<12}{}", "", details.join(", "));
    }
    match (&r.layout, &r.totals) {
        (Some(l), Some(x)) => {
            let g = l.geometry;
            let _ = writeln!(
                t,
                "{:<12}{} ({}, {} cylinders x {} heads x {} sectors x {} bytes, first sector {})",
                "Format:",
                l.name,
                l.encoding.name(),
                g.cyls,
                g.heads,
                g.sectors_text(),
                g.size,
                g.first_sector
            );
            let _ = writeln!(
                t,
                "{:<12}{} of {} good ({} by voting); {} weak, {} bad, {} without data, {} missing, {} not in the input",
                "Sectors:",
                x.good + x.voted,
                x.sectors,
                x.voted,
                x.weak,
                x.bad,
                x.no_data,
                x.missing,
                x.untried
            );
            let _ = writeln!(
                t,
                "{:<12}{} good, {} bad, {} untried",
                "Bytes:", x.bytes_good, x.bytes_bad, x.bytes_untried
            );
            if r.extra_sectors > 0 {
                let _ = writeln!(
                    t,
                    "{:<12}{} sectors found outside this layout (not in the image)",
                    "", r.extra_sectors
                );
            }
        }
        _ => {
            let _ = writeln!(
                t,
                "{:<12}unknown: no sectors found (unformatted, unreadable or an unsupported format)",
                "Format:"
            );
        }
    }
    for w in &r.warnings {
        let _ = writeln!(t, "{:<12}{w}", "Warning:");
    }
    if !r.complete {
        let _ = writeln!(t, "{:<12}cancelled: not every track was decoded", "Note:");
    }
    if let Some(w) = &o.written {
        let what = match w.container {
            Container::Raw => "raw".to_string(),
            Container::D64 if w.error_info => "D64 with error bytes".to_string(),
            Container::D64 => "D64".to_string(),
            Container::Dc42 => "DiskCopy 4.2".to_string(),
        };
        let _ = writeln!(t, "{:<12}{} ({what}, {} bytes)", "Image:", w.image, w.bytes);
        let _ = writeln!(t, "{:<12}{}", "Mapfile:", w.map);
    }
    t
}

fn tracks_text(r: &DiskReport) -> String {
    let mut t = String::new();
    let _ = writeln!(
        t,
        "\nTrack  Encoding   Revs  RPM     kbit/s  Found  Good  Voted  Weak  Bad  NoData  Missing"
    );
    for x in &r.tracks {
        let _ = writeln!(
            t,
            "{:>3}.{}  {:<9}  {:>4}  {:>6}  {:>6}  {:>5}  {:>4}  {:>5}  {:>4}  {:>3}  {:>6}  {:>7}{}",
            x.cyl,
            x.head,
            x.encoding.map_or("-", Encoding::name),
            x.revolutions,
            x.rpm.map_or("-".into(), |v| format!("{v:.1}")),
            x.data_rate_kbps.map_or("-".into(), |v| format!("{v:.1}")),
            x.sectors,
            x.good,
            x.voted,
            x.weak,
            x.bad,
            x.no_data,
            x.missing,
            x.note.as_ref().map_or(String::new(), |n| format!("  ({n})"))
        );
    }
    t
}

fn map_text(d: &Decoded) -> String {
    let mut t = String::new();
    let Some(img) = &d.image else {
        return "No layout: no sectors were found.\n".into();
    };
    for (c, h, base, n) in img.geometry.track_list() {
        let row = img.slots.get(base..base + n).unwrap_or(&[]);
        let line: String = row.iter().map(|&s| status_char(s)).collect();
        let _ = writeln!(t, "{c:>3}.{h}  {line}");
    }
    t.push_str("\n+ good  v voted  W weak  - bad  n no data  . missing  ? not in the input\n");
    t
}

fn execute(a: &FloppyArgs, cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    let mode = a.progress;
    let mut last = usize::MAX;
    let mut progress = |done: usize, total: usize| {
        let pct = (done.min(total) * 100).checked_div(total).unwrap_or(100);
        match mode {
            ProgressMode::Jsonl => {
                let _ = writeln!(
                    live,
                    "{}",
                    serde_json::json!({"type": "progress", "progress": {"stage": "decode", "done": done, "total": total}})
                );
            }
            ProgressMode::Text => {
                if a.sub == Sub::Decode && pct / 10 != last {
                    last = pct / 10;
                    let _ = writeln!(live, "floppy: {pct}% ({done} of {total} tracks)");
                }
            }
            ProgressMode::None => {}
        }
    };
    let o = match floppy(a, cancel, &mut progress) {
        Ok(o) => o,
        Err(e) => return Done::fail(e),
    };
    let r = o.decoded.report();
    let out = if a.json || mode == ProgressMode::Jsonl {
        let env = Output {
            tool: TOOL,
            version: VERSION,
            command: a.sub.name(),
            input: a.input.display().to_string(),
            report: &r,
            written: o.written.as_ref(),
            sectors: (a.sub == Sub::Map).then(|| slots(&o.decoded)),
        };
        if mode == ProgressMode::Jsonl && !a.json {
            serde_json::json!({"type": "result", "result": env}).to_string()
        } else {
            to_json(&env)
        }
    } else {
        match a.sub {
            Sub::Info => summary_text(a, &o, &r) + &tracks_text(&r),
            Sub::Decode => summary_text(a, &o, &r),
            Sub::Map => summary_text(a, &o, &r) + "\n" + &map_text(&o.decoded),
        }
    };
    let incomplete = !r.complete;
    Done {
        out,
        err: if incomplete {
            "cancelled".into()
        } else {
            String::new()
        },
        code: u8::from(incomplete),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_flux::synth::{self, Noise, Rng, SynthSector};

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn parses() {
        let a = parse(&words("decode d.scp -o d.img --format pc-1440 --revs 3"))
            .unwrap()
            .unwrap();
        assert_eq!(a.sub, Sub::Decode);
        assert_eq!(a.opts.max_revs, Some(3));
        assert_eq!(a.opts.geometry.unwrap().sectors, 18);
        assert!(parse(&words("decode d.scp")).is_err());
        assert!(parse(&words("info d.scp -o x")).is_err());
        assert!(parse(&words("info d.scp --format nope")).is_err());
        assert!(parse(&words("info d.scp --geometry 1/2/3")).is_err());
        assert!(parse(&words("info d.scp --rate 0")).is_err());
        assert!(parse(&words("frob")).is_err());
        assert!(parse(&words("")).unwrap().is_none());
        let a = parse(&words("info d.scp --format auto")).unwrap().unwrap();
        assert!(a.opts.geometry.is_none() && a.opts.encoding.is_none());
        let a = parse(&words("info d.scp --encoding c64 --rate 250"))
            .unwrap()
            .unwrap();
        assert_eq!(a.opts.cell_ns, Some(4000.0));
        let a = parse(&words(
            "decode d.scp -o x --container dc42 --error-info never",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(a.container, Some(Container::Dc42));
        assert_eq!(a.error_info, ErrorInfo::Never);
        assert!(parse(&words("decode d.scp -o x --container zip")).is_err());
        assert!(parse(&words("info d.scp --container raw")).is_err());
    }

    #[test]
    fn c64_g64_to_d64() {
        use drivesalvage_flux::c64;
        let dir = std::env::temp_dir().join(format!("ds-floppy-d64-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let geo = known("c64-1541").unwrap().geometry;
        let data = Rng(9).bytes(geo.bytes() as usize);
        let tracks: Vec<(u8, Vec<u8>, u8)> = (1..=35u8)
            .map(|t| {
                let base = geo.track_base(u16::from(t - 1), 0);
                let secs: Vec<SynthSector> = (0..geo.sectors_on(u16::from(t - 1)))
                    .map(|s| {
                        let k = base + usize::from(s);
                        SynthSector {
                            cyl: t - 1,
                            sector: s,
                            size_code: 1,
                            data: data[k * 256..(k + 1) * 256].to_vec(),
                            bad_crc: (t, s) == (18, 1),
                            ..Default::default()
                        }
                    })
                    .collect();
                let ct = synth::c64_track(&secs, [0x30, 0x30], synth::c64_cells_per_rev(t));
                ((t - 1) * 2, ct.cells, c64::zone(t))
            })
            .collect();
        let g = dir.join("disk.g64");
        std::fs::write(&g, synth::write_g64(&tracks)).unwrap();
        let out = dir.join("disk.d64");
        let d = run_with(
            &words(&format!(
                "decode {} -o {} --json",
                g.display(),
                out.display()
            )),
            &|| false,
            &mut Vec::new(),
        );
        assert_eq!(d.code, 0, "{}", d.err);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["written"]["container"], "d64");
        assert_eq!(v["written"]["error_info"], true);
        assert_eq!(v["report"]["totals"]["bad"], 1);
        let img = std::fs::read(&out).unwrap();
        assert_eq!(img.len(), 175_531);
        let bad = geo.track_base(17, 0) + 1;
        assert_eq!(img[174_848 + bad], 5);
        assert_eq!(img[..bad * 256], data[..bad * 256]);
        let map = Mapfile::load(&default_map(&out)).unwrap();
        let total: u64 = map.blocks.iter().map(|b| b.size).sum();
        assert_eq!(total, 175_531);
        // The map view draws zoned tracks.
        let m = run_with(
            &words(&format!("map {}", g.display())),
            &|| false,
            &mut Vec::new(),
        );
        assert!(m.out.contains(" 17.0  +-+++++++++++++++++\n"), "{}", m.out);
        assert!(m.out.contains(" 34.0  +++++++++++++++++\n"), "{}", m.out);
        // A D64 cannot hold a PC disk, nor DiskCopy a 1541 disk.
        let d = run_with(
            &words(&format!(
                "decode {} -o {} --container dc42",
                g.display(),
                dir.join("x.img").display()
            )),
            &|| false,
            &mut Vec::new(),
        );
        assert_eq!(d.code, 1);
        assert!(d.err.contains("DiskCopy"), "{}", d.err);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A 720K disk as SCP, one bad sector.
    fn fixture(dir: &Path) -> (PathBuf, Vec<u8>) {
        let mut rng = Rng(42);
        let mut tracks = Vec::new();
        let mut data = Vec::new();
        for c in 0..80u8 {
            for h in 0..2u8 {
                let secs: Vec<SynthSector> = (1..=9u8)
                    .map(|s| {
                        let d = rng.bytes(512);
                        data.extend_from_slice(&d);
                        SynthSector {
                            cyl: c,
                            head: h,
                            sector: s,
                            size_code: 2,
                            data: d,
                            bad_crc: (c, h, s) == (3, 1, 4),
                            ..Default::default()
                        }
                    })
                    .collect();
                let ct = synth::ibm_track(
                    Encoding::IbmMfm,
                    &secs,
                    84,
                    synth::cells_per_rev(250.0, 300.0),
                );
                tracks.push(synth::cells_to_flux(
                    &ct,
                    2000.0,
                    2,
                    &Noise::default(),
                    c,
                    h,
                ));
            }
        }
        let p = dir.join("disk.scp");
        std::fs::write(&p, synth::write_scp(&tracks)).unwrap();
        (p, data)
    }

    #[test]
    fn decode_writes_image_and_map() {
        let dir = std::env::temp_dir().join(format!("ds-floppy-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (scp, data) = fixture(&dir);
        let out = dir.join("disk.img");
        let args = vec![
            "decode".to_string(),
            scp.display().to_string(),
            "-o".into(),
            out.display().to_string(),
            "--json".into(),
        ];
        let mut live = Vec::new();
        let d = run_with(&args, &|| false, &mut live);
        assert_eq!(d.code, 0, "{}", d.err);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["report"]["totals"]["good"], 1439);
        assert_eq!(v["report"]["totals"]["bad"], 1);
        let img = std::fs::read(&out).unwrap();
        assert_eq!(img.len(), data.len());
        let bad = ((3 * 2 + 1) * 9 + 3) * 512;
        assert_eq!(img[..bad], data[..bad]);
        assert_eq!(img[bad + 512..], data[bad + 512..]);
        let map = Mapfile::load(&default_map(&out)).unwrap();
        let bads: Vec<&Block> = map
            .blocks
            .iter()
            .filter(|b| b.status != BlockStatus::Finished)
            .collect();
        assert_eq!(bads.len(), 1);
        assert_eq!((bads[0].pos, bads[0].size), (bad as u64, 512));
        // No overwrite without --force.
        let d = run_with(&args, &|| false, &mut live);
        assert_eq!(d.code, 1);
        assert!(d.err.contains("exists"), "{}", d.err);
        let mut f = args.clone();
        f.push("--force".into());
        assert_eq!(run_with(&f, &|| false, &mut live).code, 0);
        // The map view and info.
        let m = run_with(
            &words(&format!("map {}", scp.display())),
            &|| false,
            &mut live,
        );
        assert_eq!(m.code, 0);
        assert!(m.out.contains("  3.1  +++-+++++"), "{}", m.out);
        let i = run_with(
            &words(&format!("info {}", scp.display())),
            &|| false,
            &mut live,
        );
        assert!(i.out.contains("PC 720K"), "{}", i.out);
        // Cancelled: nothing written.
        let out2 = dir.join("c.img");
        let c = run_with(
            &words(&format!("decode {} -o {}", scp.display(), out2.display())),
            &|| true,
            &mut live,
        );
        assert_eq!(c.code, 1);
        assert!(!out2.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
