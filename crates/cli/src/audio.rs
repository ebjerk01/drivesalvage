// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage audio info|rip|verify`: secure audio CD ripping (the engine
//! is the `drivesalvage-audio` crate). Data tracks of Enhanced and mixed-mode
//! CDs are read through the existing optical data path (`optical read` into a
//! sample store, then `optical merge`) when `--data` is given.
//!
//! Provenance: original code over `drivesalvage-audio` (its modules name their
//! sources) and the optical data path of this crate.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use drivesalvage_audio::disc::{drive_info, read_disc, DiscInfo, DiscOptions, DriveInfo};
use drivesalvage_audio::rip::{Event, RipMode, RipOptions};
use drivesalvage_audio::session::{rip_disc, time, AudioFormat, OutputOptions, RipResult};
use drivesalvage_audio::verify::{verify, Verified};
use drivesalvage_transport::Transport;

use crate::{to_json, Done, TOOL, VERSION};

/// `--progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Text,
    Jsonl,
    None,
}

/// `audio info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoArgs {
    pub device: PathBuf,
    pub disc: DiscOptions,
    pub timeout_s: u32,
    pub json: bool,
}

/// Where the read offset comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffsetArg {
    /// No `--offset`: 0 (the log names the database value, if any).
    Default,
    /// `--offset N`.
    Given,
    /// `--offset auto`: the drive database (`crates/diag`, seed data).
    Auto,
}

/// `audio rip`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RipArgs {
    pub device: PathBuf,
    pub disc: DiscOptions,
    pub rip: RipOptions,
    pub offset: OffsetArg,
    pub out: OutputOptions,
    pub accuraterip: bool,
    pub data: bool,
    pub progress: Progress,
    pub timeout_s: u32,
    pub json: bool,
}

/// `audio verify`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyArgs {
    pub report: PathBuf,
    pub accuraterip: bool,
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioCmd {
    Info(InfoArgs),
    Rip(Box<RipArgs>),
    Verify(VerifyArgs),
}

pub const HELP: &str = "\
Usage:
    drivesalvage audio info <DEVICE> [--json] [--no-subchannel] [--no-cdtext]
                       [--no-pregaps] [--timeout S]
    drivesalvage audio rip <DEVICE> -o <DIR> [--name NAME]
                       [--mode burst|test-copy|paranoid] [--offset N|auto]
                       [--format wav|flac] [--no-tracks | --no-image] [--no-htoa]
                       [--tracks LIST] [--accuraterip] [--data] [--force]
                       [--max-reads N] [--confirm N] [--trust-c2] [--no-c2]
                       [--chunk N] [--retries N] [--cache-defeat N]
                       [--verify-reads N] [--release-desktop] [--no-subchannel] [--no-cdtext] [--no-pregaps]
                       [--progress text|jsonl|none] [--timeout S] [--json]
    drivesalvage audio verify <DIR/NAME.json> [--accuraterip] [--json]
    drivesalvage audio names <DEVICE> | --toc TOC | --library LIB --disc ID ...
                       (album and track names from MusicBrainz, online;
                       see drivesalvage audio names --help)
    drivesalvage audio compare <SOURCE> <RIP> [--max-shift N] [--shift N] [--json]
                       (sample-exact comparison with shift detection;
                       see drivesalvage audio compare --help)

Commands:
    info    The disc's tracks, sessions, pregaps, HTOA, pre-emphasis, MCN, ISRCs,
            CD-TEXT and AccurateRip disc ID. Reads only the TOC, CD-TEXT and the
            Q sub-channel.
    rip     Rip the audio session to one file per track (gaps appended to the
            previous track) and/or a single-file image, each with a cue sheet,
            plus NAME.log (human-readable) and NAME.json. Never overwrites
            without --force; an interrupted rip (Ctrl-C) leaves nothing behind.
    verify  Recompute the CRCs and AccurateRip checksums of a finished rip's
            files and compare them with its NAME.json.

Options:
    --mode M         burst: one read; test-copy: two reads, CRCs compared per
                     track; paranoid (default): test & copy, then re-reads of
                     sectors with C2 errors or mismatches until reads agree,
                     else a per-byte vote; what stays uncertain is reported.
                     On a clean disc paranoid costs the same as test-copy.
    --offset N       The drive's read offset correction in samples (e.g. +6,
                     -472, +667). Find it in your drive's documentation or by
                     ripping a disc in the AccurateRip database. Default 0.
                     --offset auto takes it from the drive database (seed data
                     from public sources; refused when the drive is unknown).
                     Samples beyond the disc edge are read only if the drive
                     over-reads; otherwise they are silence and the log says so.
    --format F       wav (default) or flac (built in, lossless, verified).
    --tracks LIST    Only these tracks, e.g. 1,3-5 (per-track files).
    --accuraterip    Look the disc up in the AccurateRip database (online;
                     sends only the disc ID in the URL). Off by default.
    --names          After the rip, look up album and track names in
                     MusicBrainz (online; sends only the disc ID and track
                     offsets) into NAME.names.json. Off by default.
    --data           Also read the data tracks of an Enhanced/mixed-mode CD with
                     the optical data path into NAME (track NN).bin (raw 2352).
    --max-reads N    Paranoid: reads per sector at most (default 16).
    --confirm N      Paranoid: agreeing C2-clean reads that settle a sector
                     (default 2); --trust-c2 settles on one clean read.
    --no-c2          Do not request C2 error pointers.
    --cache-defeat N Sectors read far away before each re-read round, to empty
                     the drive's cache (default 1024; 0 disables).
    --verify-reads N N more full reads after the copy (0-8, default 0); a
                     sector that reads differently is a suspect (paranoid:
                     re-read and voted). Catches a drive that conceals an error
                     differently from read to read; a drive that returns the
                     same wrong audio every time needs AccurateRip or a second
                     drive (audio compare). See docs/AUDIO.md.
    --release-desktop
                     Ask udisks and gvfs to let go of the drive first. Without
                     it, a desktop holding the drive is only reported. Either
                     way the rip waits while the system is still probing the
                     disc (udev, blkid), up to DRIVESALVAGE_PROBE_WAIT seconds
                     (default 300).

Exit status: 0 when no error was found (status ok, or unverified: the drive
database says this drive can conceal errors and AccurateRip did not confirm
every track; the log and JSON carry a warning), 1 when tracks are suspicious
or the rip stopped, 2 for usage errors.
";

fn num<T: std::str::FromStr>(flag: &str, v: Option<&String>) -> Result<T, String> {
    let v = v.ok_or(format!("{flag} needs a value"))?;
    v.trim_start_matches('+')
        .parse()
        .map_err(|_| format!("{flag}: '{v}' is not a valid number"))
}

/// `1,3-5,9`.
pub fn parse_tracks(s: &str) -> Result<Vec<u8>, String> {
    let mut v = Vec::new();
    for part in s.split(',').filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let p = |x: &str| -> Result<u8, String> {
            x.trim()
                .parse::<u8>()
                .ok()
                .filter(|n| (1..=99).contains(n))
                .ok_or(format!("--tracks: '{x}' is not a track number (1-99)"))
        };
        let (a, b) = (p(a)?, p(b)?);
        if a > b {
            return Err(format!("--tracks: '{part}' is backwards"));
        }
        v.extend(a..=b);
    }
    if v.is_empty() {
        return Err("--tracks needs at least one track".into());
    }
    v.sort_unstable();
    v.dedup();
    Ok(v)
}

/// Parses the arguments after `audio`; `Ok(None)` for help.
pub fn parse(args: &[String]) -> Result<Option<AudioCmd>, String> {
    let sub = match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => return Ok(None),
        Some(s @ ("info" | "rip" | "verify")) => s,
        Some(o) => return Err(format!("unknown audio command '{o}' (info, rip or verify)")),
    };
    let mut pos: Vec<PathBuf> = Vec::new();
    let mut disc = DiscOptions::default();
    let mut rip = RipOptions::default();
    let mut offset = OffsetArg::Default;
    let mut out_dir = None;
    let mut name = None;
    let mut format = AudioFormat::Wav;
    let (mut per_track, mut image, mut htoa, mut force) = (true, true, true, false);
    let mut only = None;
    let (mut ar, mut data, mut json) = (false, false, false);
    let mut progress = Progress::Text;
    let mut timeout_s = 60u32;
    let rip_only = sub == "rip";
    let drive = sub != "verify";
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (a.clone(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next().cloned());
        match flag.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => json = true,
            "--accuraterip" if sub != "info" => ar = true,
            "--timeout" if drive => timeout_s = num("--timeout", value().as_ref())?,
            "--no-subchannel" if drive => disc.subchannel = false,
            "--no-cdtext" if drive => disc.cdtext = false,
            "--no-pregaps" if drive => disc.pregaps = false,
            "-o" | "--output" if rip_only => out_dir = value().map(PathBuf::from),
            "--name" if rip_only => name = Some(value().ok_or("--name needs a value")?),
            "--mode" if rip_only => {
                let v = value().ok_or("--mode needs a value")?;
                rip.mode = RipMode::parse(&v)
                    .ok_or(format!("--mode: '{v}' (burst, test-copy or paranoid)"))?;
            }
            "--offset" if rip_only => {
                let v = value().ok_or("--offset needs a value")?;
                if v == "auto" {
                    offset = OffsetArg::Auto;
                } else {
                    rip.offset = num("--offset", Some(&v))?;
                    offset = OffsetArg::Given;
                }
            }
            "--format" if rip_only => {
                let v = value().ok_or("--format needs a value")?;
                format = AudioFormat::parse(&v).ok_or(format!("--format: '{v}' (wav or flac)"))?;
            }
            "--no-tracks" if rip_only => per_track = false,
            "--no-image" if rip_only => image = false,
            "--no-htoa" if rip_only => htoa = false,
            "--tracks" if rip_only => {
                only = Some(parse_tracks(&value().ok_or("--tracks needs a value")?)?)
            }
            "--data" if rip_only => data = true,
            "--force" if rip_only => force = true,
            "--max-reads" if rip_only => rip.max_reads = num("--max-reads", value().as_ref())?,
            "--confirm" if rip_only => rip.confirm = num("--confirm", value().as_ref())?,
            "--trust-c2" if rip_only => rip.trust_c2 = true,
            "--no-c2" if rip_only => rip.use_c2 = false,
            "--chunk" if rip_only => rip.chunk = num("--chunk", value().as_ref())?,
            "--retries" if rip_only => rip.retries = num("--retries", value().as_ref())?,
            "--cache-defeat" if rip_only => {
                rip.cache_defeat = num("--cache-defeat", value().as_ref())?
            }
            "--verify-reads" if rip_only => {
                rip.verify_reads = num("--verify-reads", value().as_ref())?
            }
            "--progress" if rip_only => {
                progress = match value().as_deref() {
                    Some("text") => Progress::Text,
                    Some("jsonl") => Progress::Jsonl,
                    Some("none") => Progress::None,
                    v => return Err(format!("--progress: {v:?} (text, jsonl or none)")),
                }
            }
            s if s.starts_with('-') && s.len() > 1 => {
                return Err(format!("unknown option '{s}' for audio {sub}"))
            }
            _ => pos.push(PathBuf::from(a)),
        }
    }
    let one = |what: &str| -> Result<PathBuf, String> {
        match pos.as_slice() {
            [p] => Ok(p.clone()),
            [] => Err(format!("audio {sub} needs {what}")),
            _ => Err(format!("audio {sub} takes one {what}")),
        }
    };
    Ok(Some(match sub {
        "info" => AudioCmd::Info(InfoArgs {
            device: one("a device")?,
            disc,
            timeout_s,
            json,
        }),
        "verify" => AudioCmd::Verify(VerifyArgs {
            report: one("the rip's JSON report")?,
            accuraterip: ar,
            json,
        }),
        _ => {
            rip.check()?;
            if !per_track && !image {
                return Err("--no-tracks and --no-image together write nothing".into());
            }
            if only.is_some() && !per_track {
                return Err("--tracks selects per-track files; drop --no-tracks".into());
            }
            let dir = out_dir.ok_or("audio rip needs an output directory (-o DIR)")?;
            let name = name.unwrap_or_else(|| "disc".into());
            if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
                return Err(format!("--name '{name}': a plain file name, please"));
            }
            AudioCmd::Rip(Box::new(RipArgs {
                device: one("a device")?,
                disc,
                rip,
                offset,
                out: OutputOptions {
                    dir,
                    name,
                    format,
                    per_track,
                    image,
                    htoa,
                    force,
                    only,
                    data_files: Vec::new(),
                },
                accuraterip: ar,
                data,
                progress,
                timeout_s,
                json,
            }))
        }
    }))
}

fn usage(e: String) -> Done {
    Done {
        out: String::new(),
        err: format!("{e}\n(see drivesalvage audio --help)"),
        code: 2,
    }
}

/// The command line: Ctrl-C stops a rip; progress goes to standard error
/// (text) or standard output (`--progress jsonl`).
pub fn run(args: &[String]) -> Done {
    if args.first().map(String::as_str) == Some("names") {
        return crate::audio_names::run(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("compare") {
        return crate::audio_compare::run(&args[1..]);
    }
    let (plain, _) = crate::audio_names::take_names_flag(args);
    let (plain, _) = crate::desktop::take_flag(&plain);
    if matches!(parse(&plain), Ok(Some(AudioCmd::Rip(_)))) {
        #[cfg(target_os = "linux")]
        let _ = drivesalvage_transport::linux::catch_sigint();
    }
    let jsonl =
        matches!(parse(&plain), Ok(Some(AudioCmd::Rip(ref a))) if a.progress == Progress::Jsonl);
    let mut live = std::io::stdout();
    let mut err = std::io::stderr();
    let sink: &mut dyn Write = if jsonl { &mut live } else { &mut err };
    run_with(args, &sigint, sink)
}

/// Any `audio` command in process: `stop` ends a rip cleanly (nothing is
/// kept), `live` receives its progress. For the desktop app (`api`).
pub fn run_with(args: &[String], stop: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    if args.first().map(String::as_str) == Some("names") {
        return crate::audio_names::run(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("compare") {
        return crate::audio_compare::run(&args[1..]);
    }
    let (args, names) = crate::audio_names::take_names_flag(args);
    let (args, release) = crate::desktop::take_flag(&args);
    match parse(&args) {
        Ok(None) => Done::ok(HELP.into()),
        Ok(Some(AudioCmd::Info(a))) => device(&a.device, a.timeout_s, |d| info_with(d, &a)),
        Ok(Some(AudioCmd::Rip(a))) => {
            crate::desktop::check_devices(std::slice::from_ref(&a.device), release);
            let d = device(&a.device, a.timeout_s, |d| {
                rip_with(d, &a, stop, online_fetch(a.accuraterip).as_deref(), live)
            });
            if names && d.code == 0 {
                crate::audio_names::add_to_rip(
                    d,
                    &a.device,
                    &a.out.dir,
                    &a.out.name,
                    a.timeout_s,
                    a.json,
                    live,
                )
            } else {
                d
            }
        }
        Ok(Some(AudioCmd::Verify(a))) => {
            let f = online_fetch(a.accuraterip);
            verify_cmd(&a, f.as_deref())
        }
        Err(e) => usage(e),
    }
}

/// The read offset the drive database (`crates/diag`, seed data from public
/// sources) gives for this drive: (offset, drive name).
pub fn db_offset(drive: &DriveInfo) -> Option<(i32, String)> {
    db_drive(drive, None).and_then(|d| d.read_offset.map(|o| (o, d.name)))
}

/// What the drive database knows about a drive, for ripping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbDrive {
    pub id: String,
    pub name: String,
    pub read_offset: Option<i32>,
    pub c2_unreliable: bool,
    /// How the entry was matched (own INQUIRY, enclosure USB ID or INQUIRY).
    pub matched_by: String,
    /// Matched only by an enclosure's generic INQUIRY strings, which other
    /// enclosures report with other drives inside.
    pub guess: bool,
}

/// The drive database entry for `drive`, by its INQUIRY or by the USB ID of
/// its enclosure (`usb_id`, from sysfs; see `optical::usb_id_of`).
pub fn db_drive(drive: &DriveInfo, usb_id: Option<&str>) -> Option<DbDrive> {
    let m = drivesalvage_diag::engine::optical_drive_match(
        &drive.vendor,
        &drive.product,
        usb_id,
        drivesalvage_diag::Db::builtin(),
    )?;
    Some(DbDrive {
        id: m.drive.id.clone(),
        name: m.drive.name.clone(),
        read_offset: m.drive.read_offset,
        c2_unreliable: m.drive.c2_unreliable,
        matched_by: m.describe(),
        guess: m.is_guess(),
    })
}

fn sigint() -> bool {
    #[cfg(target_os = "linux")]
    {
        drivesalvage_transport::linux::sigint_received()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

type FetchFn = dyn Fn(&str) -> Result<Option<Vec<u8>>, String>;

fn online_fetch(on: bool) -> Option<Box<FetchFn>> {
    on.then(|| {
        Box::new(|url: &str| drivesalvage_audio::accuraterip_fetch(url, Duration::from_secs(20)))
            as Box<FetchFn>
    })
}

#[cfg(target_os = "linux")]
fn device(path: &Path, timeout_s: u32, f: impl FnOnce(&mut dyn Transport) -> Done) -> Done {
    match crate::optical::open_device(path, timeout_s) {
        Ok(mut d) => f(&mut d),
        Err(e) => Done::fail(e),
    }
}

#[cfg(not(target_os = "linux"))]
fn device(path: &Path, _: u32, _: impl FnOnce(&mut dyn Transport) -> Done) -> Done {
    Done::fail(format!(
        "{}: device access is only implemented on Linux",
        path.display()
    ))
}

// ---------------------------------------------------------------------- info

#[derive(Serialize)]
struct InfoOut<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    device: String,
    drive: &'a DriveInfo,
    disc: &'a DiscInfo,
    accuraterip_url: String,
}

fn yes(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

fn msf(l: i64) -> String {
    let l = l.max(0);
    format!("{:02}:{:02}:{:02}", l / 4500, l / 75 % 60, l % 75)
}

/// Human-readable `audio info`.
pub fn render_info(device: &Path, drive: &DriveInfo, d: &DiscInfo) -> String {
    use std::fmt::Write as _;
    let mut o = String::new();
    let _ = writeln!(o, "Device:       {}", device.display());
    let _ = writeln!(o, "Drive:        {}", drive.name());
    let _ = writeln!(o, "C2 pointers:  {}", yes(drive.c2));
    if let Some(p) = &d.performer {
        let _ = writeln!(o, "Performer:    {p}");
    }
    if let Some(t) = &d.title {
        let _ = writeln!(o, "Title:        {t}");
    }
    if let Some(m) = &d.mcn {
        let _ = writeln!(o, "MCN:          {m}");
    }
    let _ = writeln!(o, "Sessions:     {}", d.sessions);
    let _ = writeln!(o, "Lead-out:     LBA {} ({})", d.leadout, msf(d.leadout));
    let _ = writeln!(
        o,
        "AccurateRip:  {}",
        d.accuraterip.file_name().trim_end_matches(".bin")
    );
    if d.htoa_sectors > 0 {
        let _ = writeln!(
            o,
            "HTOA:         {} sectors before track 1 ({}); rip writes them if not silent",
            d.htoa_sectors,
            time(d.htoa_sectors * 588)
        );
    }
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "  #  S Type   Start      Length     Pregap   Flags  ISRC          Title"
    );
    for t in &d.tracks {
        let mut flags = String::new();
        if t.pre_emphasis {
            flags.push_str("PRE ");
        }
        if t.copy_permitted {
            flags.push_str("DCP ");
        }
        if t.four_channel {
            flags.push_str("4CH");
        }
        let _ = writeln!(
            o,
            " {:2}  {} {:5}  {}  {}  {:>7}  {:5}  {:12}  {}{}",
            t.number,
            t.session,
            if t.audio { "audio" } else { "data" },
            msf(t.start),
            msf(t.sectors()),
            if t.pregap() > 0 {
                msf(t.pregap())
            } else {
                "-".into()
            },
            flags.trim(),
            t.isrc
                .as_deref()
                .filter(|x| drivesalvage_audio::disc::assigned(x))
                .unwrap_or("-"),
            t.title.as_deref().unwrap_or(""),
            t.performer
                .as_deref()
                .map(|p| format!(" / {p}"))
                .unwrap_or_default()
        );
    }
    for n in &d.notes {
        let _ = writeln!(o, "Note: {n}");
    }
    o
}

pub fn info_with<T: Transport + ?Sized>(dev: &mut T, a: &InfoArgs) -> Done {
    let drive = match drive_info(dev) {
        Ok(d) => d,
        Err(e) => return Done::fail(e),
    };
    let disc = match read_disc(dev, a.disc) {
        Ok(d) => d,
        Err(e) => return Done::fail(e),
    };
    if a.json {
        Done::ok(to_json(&InfoOut {
            tool: TOOL,
            version: VERSION,
            command: "audio info",
            device: a.device.display().to_string(),
            drive: &drive,
            accuraterip_url: disc.accuraterip.url(),
            disc: &disc,
        }))
    } else {
        Done::ok(render_info(&a.device, &drive, &disc))
    }
}

// ----------------------------------------------------------------------- rip

fn event_line(e: &Event) -> Option<String> {
    Some(match e {
        Event::PassStart { pass, sectors } => format!("== {pass}: {sectors} sectors"),
        Event::Progress {
            pass,
            done,
            total,
            lba,
        } => format!(
            "{pass}: {done}/{total} sectors ({:.0} %), LBA {lba}",
            *done as f64 * 100.0 / (*total).max(1) as f64
        ),
        Event::ReadFailed { pass, lba, sense } => match sense {
            Some((k, a, q)) => format!("{pass}: LBA {lba} failed (sense {k:x}h/{a:02x}h/{q:02x}h)"),
            None => format!("{pass}: LBA {lba} failed"),
        },
        Event::Note { message } => format!("note: {message}"),
    })
}

#[derive(Serialize)]
struct RipOut<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    device: String,
    dir: String,
    result: &'a RipResult,
}

fn render_rip(dir: &Path, r: &RipResult) -> String {
    use std::fmt::Write as _;
    let mut o = String::new();
    for t in &r.tracks {
        let ar = match &t.accuraterip {
            Some(m) => match m.confidence() {
                Some(c) => format!("AccurateRip {c}"),
                None => "AccurateRip: no match".into(),
            },
            None => String::new(),
        };
        let _ = writeln!(
            o,
            "Track {:02}  CRC {}  {:<10} {} {}",
            t.number,
            t.copy_crc,
            t.status,
            ar,
            t.file.as_deref().unwrap_or("")
        );
        for s in &t.suspicious {
            let _ = writeln!(
                o,
                "          suspicious {} - {}: {}",
                s.from, s.to, s.reason
            );
        }
    }
    if let Some(h) = r.htoa.as_ref().and_then(|h| h.file.as_ref()) {
        let _ = writeln!(o, "HTOA      {h}");
    }
    if let Some(i) = &r.image {
        let _ = writeln!(o, "Image     {i}");
    }
    for c in &r.cue_sheets {
        let _ = writeln!(o, "Cue       {c}");
    }
    let _ = writeln!(o, "Log       {} and {}", r.log, r.report);
    for w in &r.warnings {
        let _ = writeln!(o, "WARNING: {w}");
    }
    if let Some(e) = &r.accuraterip.error {
        let _ = writeln!(o, "AccurateRip lookup failed: {e}");
    } else if r.accuraterip.looked_up && !r.accuraterip.found {
        let _ = writeln!(o, "AccurateRip: the disc is not in the database");
    }
    for n in &r.notes {
        let _ = writeln!(o, "Note: {n}");
    }
    let _ = writeln!(
        o,
        "{} in {}",
        match r.status.as_str() {
            "ok" => "Ripped with no errors detected".to_string(),
            "unverified" =>
                "Ripped with no errors detected, but NOT VERIFIED (see the warning)".to_string(),
            "stopped" => "Stopped; nothing was kept".to_string(),
            _ => "Ripped WITH ERRORS (see the suspicious tracks and the log)".to_string(),
        },
        dir.display()
    );
    o
}

/// Reads the data tracks with the optical data path into
/// `NAME (track NN).bin` (raw 2352-byte sectors) and its mapfile.
fn read_data<T: Transport + ?Sized>(
    dev: &mut T,
    info: &DiscInfo,
    a: &RipArgs,
    stop: &dyn Fn() -> bool,
    notes: &mut Vec<String>,
) -> Result<Vec<(u8, String)>, String> {
    let mut files = Vec::new();
    for t in info.tracks.iter().filter(|t| !t.audio) {
        let base = format!("{} (track {:02})", a.out.name, t.number);
        let bin = a.out.dir.join(format!("{base}.bin"));
        let map = a.out.dir.join(format!("{base}.map"));
        let store = a.out.dir.join(format!("{base}.dsm"));
        if !a.out.force {
            for p in [&bin, &map] {
                if p.exists() {
                    return Err(format!("{} exists (use --force)", p.display()));
                }
            }
        }
        let s = |p: &Path| p.display().to_string();
        let read = vec![
            "read".to_string(),
            s(&a.device),
            "--store".into(),
            s(&store),
            "--mode".into(),
            "raw".into(),
            "--range".into(),
            format!("{}..{}", t.start, t.end),
            "--timeout".into(),
            a.timeout_s.to_string(),
        ];
        let Ok(Some(crate::optical::OpticalCmd::Read(ra))) = crate::optical::parse(&read) else {
            return Err("internal error: data read arguments".into());
        };
        let d = crate::optical::read_with(dev, &ra, None, stop, &mut |_| {});
        if d.code != 0 {
            return Err(format!("data track {}: {}", t.number, d.err.trim()));
        }
        let mut merge = vec![
            "merge".to_string(),
            "--store".into(),
            s(&store),
            "-o".into(),
            s(&bin),
            "--map".into(),
            s(&map),
        ];
        merge.extend(["--range".into(), format!("{}..{}", t.start, t.end)]);
        let Ok(Some(crate::optical::OpticalCmd::Merge(ma))) = crate::optical::parse(&merge) else {
            return Err("internal error: data merge arguments".into());
        };
        let d = crate::optical::merge(&ma);
        if d.code != 0 {
            return Err(format!("data track {}: {}", t.number, d.err.trim()));
        }
        notes.push(format!(
            "data track {} read with the optical data path into {} (mapfile {}; sample store {})",
            t.number,
            bin.file_name().unwrap_or_default().to_string_lossy(),
            map.file_name().unwrap_or_default().to_string_lossy(),
            store.file_name().unwrap_or_default().to_string_lossy()
        ));
        files.push((t.number, format!("{base}.bin")));
    }
    Ok(files)
}

/// `audio rip` on an open device.
pub fn rip_with<T: Transport + ?Sized>(
    dev: &mut T,
    a: &RipArgs,
    stop: &dyn Fn() -> bool,
    fetch: Option<&FetchFn>,
    live: &mut dyn Write,
) -> Done {
    let mut drive = match drive_info(dev) {
        Ok(d) => d,
        Err(e) => return Done::fail(e),
    };
    let usb = crate::optical::usb_id_of(&a.device);
    let db = db_drive(&drive, usb.as_deref());
    if let Some(d) = &db {
        drive.c2_unreliable = d.c2_unreliable;
        drive.db_entry = Some(d.matched_by.clone());
    }
    let info = match read_disc(dev, a.disc) {
        Ok(d) => d,
        Err(e) => return Done::fail(e),
    };
    let mut out = a.out.clone();
    let mut notes = Vec::new();
    let mut ropts = a.rip.clone();
    let db_off = db
        .as_ref()
        .and_then(|d| d.read_offset.map(|o| (o, d.name.clone())));
    match (a.offset, db_off) {
        (OffsetArg::Auto, Some((o, name))) if db.as_ref().is_some_and(|d| d.guess) => {
            return Done::fail(format!(
                "--offset auto: {} was matched only by its enclosure's INQUIRY ({}), which \
                 other enclosures report with other drives inside; give --offset N ({name} \
                 is {o:+})",
                drive.name(),
                db.as_ref().map_or("", |d| d.matched_by.as_str())
            ))
        }
        (OffsetArg::Auto, Some((o, name))) => {
            ropts.offset = o;
            notes.push(format!(
                "read offset {o:+} from the drive database ({name}; seed data from public sources)"
            ));
        }
        (OffsetArg::Auto, None) => {
            return Done::fail(format!(
                "{} is not in the drive database with a read offset; give --offset N",
                drive.name()
            ))
        }
        (OffsetArg::Default, Some((o, name))) => notes.push(format!(
            "no --offset given: ripped with 0; the drive database lists {o:+} for {name} (--offset auto uses it)"
        )),
        (OffsetArg::Given, Some((o, name))) if o != ropts.offset => notes.push(format!(
            "--offset {:+} differs from the drive database's {o:+} for {name}",
            ropts.offset
        )),
        _ => {}
    }
    if info.has_data() {
        if a.data {
            if let Err(e) = std::fs::create_dir_all(&out.dir) {
                return Done::fail(format!("cannot create {}: {e}", out.dir.display()));
            }
            match read_data(dev, &info, a, stop, &mut notes) {
                Ok(f) => out.data_files = f,
                Err(e) => return Done::fail(e),
            }
        } else {
            notes.push("the disc has data tracks; add --data to read them as well".to_string());
        }
    }
    let mode = a.progress;
    let mut events = |e: Event| {
        let _ = match mode {
            Progress::Jsonl => {
                let v = match &e {
                    Event::Progress { .. } => {
                        serde_json::json!({"type": "progress", "progress": e})
                    }
                    _ => serde_json::json!({"type": "event", "event": e}),
                };
                writeln!(live, "{v}")
            }
            Progress::Text => match event_line(&e) {
                Some(l) => writeln!(live, "{l}"),
                None => Ok(()),
            },
            Progress::None => Ok(()),
        };
        let _ = live.flush();
    };
    let mut r = match rip_disc(dev, drive, info, &ropts, &out, fetch, stop, &mut events) {
        Ok(r) => r,
        Err(e) => return Done::fail(e),
    };
    r.notes.extend(notes);
    let code = match r.status.as_str() {
        // Unverified: no error found; the warning is in the log and JSON.
        "ok" | "unverified" => 0,
        _ => 1,
    };
    let o = RipOut {
        tool: TOOL,
        version: VERSION,
        command: "audio rip",
        device: a.device.display().to_string(),
        dir: out.dir.display().to_string(),
        result: &r,
    };
    let text = if mode == Progress::Jsonl {
        let mut v = serde_json::to_value(&o).unwrap_or_default();
        v["type"] = "result".into();
        v.to_string()
    } else if a.json {
        to_json(&o)
    } else {
        render_rip(&out.dir, &r)
    };
    Done {
        out: text,
        err: String::new(),
        code,
    }
}

// -------------------------------------------------------------------- verify

#[derive(Serialize)]
struct VerifyOut<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    result: &'a Verified,
}

pub fn verify_cmd(a: &VerifyArgs, fetch: Option<&FetchFn>) -> Done {
    let v = match verify(&a.report, fetch) {
        Ok(v) => v,
        Err(e) => return Done::fail(e),
    };
    let code = u8::from(!v.ok);
    let out = if a.json {
        to_json(&VerifyOut {
            tool: TOOL,
            version: VERSION,
            command: "audio verify",
            result: &v,
        })
    } else {
        use std::fmt::Write as _;
        let mut o = String::new();
        for c in &v.checked {
            let what = match c.track {
                Some(0) => "HTOA    ".to_string(),
                Some(n) => format!("Track {n:02}"),
                None => "Image   ".to_string(),
            };
            let ar = c
                .accuraterip
                .as_ref()
                .map(|m| match m.confidence() {
                    Some(n) => format!("  AccurateRip {n}"),
                    None => "  AccurateRip: no match".into(),
                })
                .unwrap_or_default();
            let _ = writeln!(
                o,
                "{what}  {}  {}{}{}",
                if c.ok { "OK      " } else { "MISMATCH" },
                c.file,
                c.error
                    .as_ref()
                    .map(|e| format!("  ({e})"))
                    .unwrap_or_default(),
                ar
            );
        }
        if let Some(e) = &v.lookup_error {
            let _ = writeln!(o, "AccurateRip: {e}");
        }
        let _ = writeln!(
            o,
            "{}",
            if v.ok {
                "All files match the rip report."
            } else {
                "Some files do NOT match the rip report."
            }
        );
        o
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use drivesalvage_transport::mock::MockTransport;
    use drivesalvage_vdrive::audio::{AudioCdSpec, AudioDrive};

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses() {
        assert_eq!(parse(&args(&[])).unwrap(), None);
        assert_eq!(parse_tracks("1,3-5,3").unwrap(), vec![1, 3, 4, 5]);
        assert!(parse_tracks("0").is_err() && parse_tracks("5-3").is_err());
        let Some(AudioCmd::Rip(r)) = parse(&args(&[
            "rip",
            "/dev/sr1",
            "-o",
            "out",
            "--offset",
            "+667",
            "--mode=paranoid",
            "--format",
            "flac",
            "--tracks",
            "2-3",
            "--accuraterip",
            "--progress",
            "jsonl",
        ]))
        .unwrap() else {
            panic!()
        };
        assert_eq!(r.rip.offset, 667);
        assert_eq!(r.offset, OffsetArg::Given);
        assert_eq!(r.rip.mode, RipMode::Paranoid);
        assert_eq!(r.out.format, AudioFormat::Flac);
        assert_eq!(r.out.only, Some(vec![2, 3]));
        assert!(r.accuraterip);
        assert_eq!(r.progress, Progress::Jsonl);
        let Some(AudioCmd::Rip(r)) =
            parse(&args(&["rip", "/dev/sr1", "-o", "o", "--offset=auto"])).unwrap()
        else {
            panic!()
        };
        assert_eq!(r.offset, OffsetArg::Auto);
        assert_eq!(r.rip.mode, RipMode::Paranoid);
        for bad in [
            &["rip", "/dev/sr1"][..],
            &["rip", "/dev/sr1", "-o", "x", "--mode", "fast"],
            &["rip", "/dev/sr1", "-o", "x", "--no-image", "--no-tracks"],
            &["rip", "/dev/sr1", "-o", "x", "--name", "../y"],
            &["info", "/dev/sr1", "--offset", "6"],
            &["verify"],
            &["eject"],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    fn drive() -> (AudioCdSpec, MockTransport) {
        let mut s = AudioCdSpec::simple(2, 120, 5);
        s.title = Some("T".into());
        let d = AudioDrive::with_medium(s.medium().unwrap()).with_offset(30);
        (s, MockTransport::new().with_mmc(d))
    }

    #[test]
    fn info_rip_verify_in_process() {
        let (spec, mut t) = drive();
        let Some(AudioCmd::Info(i)) = parse(&args(&["info", "/dev/x", "--json"])).unwrap() else {
            panic!()
        };
        let d = info_with(&mut t, &i);
        assert_eq!(d.code, 0, "{}", d.err);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["disc"]["title"], "T");
        assert!(v["accuraterip_url"]
            .as_str()
            .unwrap()
            .starts_with("http://www.accuraterip.com/"));

        let tmp = TempDir::new("audio");
        let dir = tmp.path().display().to_string();
        let Some(AudioCmd::Rip(r)) = parse(&args(&[
            "rip",
            "/dev/x",
            "-o",
            &dir,
            "--offset",
            "30",
            "--progress",
            "jsonl",
        ]))
        .unwrap() else {
            panic!()
        };
        let mut live = Vec::new();
        let d = rip_with(&mut t, &r, &|| false, None, &mut live);
        assert_eq!(d.code, 0, "{}", d.err);
        let res: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(res["type"], "result");
        assert_eq!(res["result"]["status"], "ok");
        let live = String::from_utf8(live).unwrap();
        let lines: Vec<serde_json::Value> = live
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(lines.iter().any(|l| l["type"] == "progress"));
        assert!(lines.iter().any(|l| l["type"] == "event"));
        // Track 1 is exact (the end is padded: no over-read, positive offset).
        let b = std::fs::read(tmp.join("01 - Track 01.wav")).unwrap();
        assert_eq!(&b[44..], &spec.pcm(0, (b.len() - 44) / 4)[..]);

        let Some(AudioCmd::Verify(v)) = parse(&args(&[
            "verify",
            &tmp.join("disc.json").display().to_string(),
        ]))
        .unwrap() else {
            panic!()
        };
        let d = verify_cmd(&v, None);
        assert_eq!(d.code, 0, "{}", d.out);
        assert!(d.out.contains("All files match"));
        // The virtual drive is not in the drive database: auto is refused.
        let mut auto = (*r).clone();
        auto.offset = OffsetArg::Auto;
        let d = rip_with(&mut t, &auto, &|| false, None, &mut Vec::new());
        assert_eq!(d.code, 1);
        assert!(d.err.contains("--offset N"), "{}", d.err);
        // Again into the same directory: refused, nothing read.
        let d = rip_with(&mut t, &r, &|| false, None, &mut Vec::new());
        assert_eq!(d.code, 1);
        assert!(d.err.contains("exists"), "{}", d.err);
    }

    /// Answers INQUIRY with another vendor and product (an enclosure's).
    struct Inq<D: drivesalvage_transport::mock::MmcDevice>(D, &'static str, &'static str);

    impl<D: drivesalvage_transport::mock::MmcDevice> drivesalvage_transport::mock::MmcDevice
        for Inq<D>
    {
        fn execute(
            &mut self,
            cdb: &[u8],
            buf: &mut [u8],
        ) -> drivesalvage_transport::mock::MmcReply {
            let r = self.0.execute(cdb, buf);
            if cdb[0] == 0x12 && cdb[1] & 1 == 0 && buf.len() >= 32 {
                buf[8..16].copy_from_slice(format!("{:<8}", self.1).as_bytes());
                buf[16..32].copy_from_slice(format!("{:<16}", self.2).as_bytes());
            }
            r
        }

        fn execute_out(
            &mut self,
            cdb: &[u8],
            data: &[u8],
        ) -> drivesalvage_transport::mock::MmcReply {
            self.0.execute_out(cdb, data)
        }
    }

    #[test]
    fn a_drive_that_conceals_errors_rips_unverified_with_a_warning() {
        let s = AudioCdSpec::simple(2, 120, 9);
        let d = AudioDrive::with_medium(s.medium().unwrap()).with_offset(103);
        // The Buffalo enclosure's generic INQUIRY; no sysfs USB ID for /dev/x.
        let mut t = MockTransport::new().with_mmc(Inq(d, "BUFFALO", "Optical Drive"));
        let tmp = TempDir::new("audio-c2u");
        let dir = tmp.path().display().to_string();
        let Some(AudioCmd::Rip(r)) =
            parse(&args(&["rip", "/dev/x", "-o", &dir, "--offset", "auto"])).unwrap()
        else {
            panic!()
        };
        // A guess by the INQUIRY alone: auto is refused, naming the value.
        let d = rip_with(&mut t, &r, &|| false, None, &mut Vec::new());
        assert_eq!(d.code, 1);
        assert!(
            d.err.contains("other enclosures") && d.err.contains("+103"),
            "{}",
            d.err
        );
        let Some(AudioCmd::Rip(r)) = parse(&args(&[
            "rip",
            "/dev/x",
            "-o",
            &dir,
            "--offset",
            "103",
            "--json",
            "--verify-reads",
            "1",
        ]))
        .unwrap() else {
            panic!()
        };
        assert_eq!(r.rip.verify_reads, 1);
        let d = rip_with(&mut t, &r, &|| false, None, &mut Vec::new());
        assert_eq!(d.code, 0, "{}", d.err);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["result"]["status"], "unverified");
        assert!(v["result"]["warnings"][0]
            .as_str()
            .unwrap()
            .contains("audio compare"));
        assert_eq!(v["result"]["drive"]["c2_unreliable"], true);
        assert!(v["result"]["drive"]["db_entry"]
            .as_str()
            .unwrap()
            .contains("panasonic-uj272"));
        assert_eq!(v["result"]["read"]["verify_passes"], 1);
        let log = std::fs::read_to_string(tmp.join("disc.log")).unwrap();
        assert!(
            log.starts_with("drivesalvage") && log.contains("WARNING:"),
            "{log}"
        );
        assert!(parse(&args(&["rip", "/dev/x", "-o", "o", "--verify-reads", "9"])).is_err());
    }
}
