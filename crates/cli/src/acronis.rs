// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage acronis`: Acronis True Image backups (`drivesalvage-acronis`).
//!
//! `.tibx` disk and partition images open like any other image in `disk`
//! (files, extract, parts, info) through [`open_disk`]; `acronis export`
//! writes a chosen disk or partition of a chosen version as a raw image
//! plus a GNU ddrescue mapfile (unreadable chunks as bad areas) for the
//! rest of the toolkit. `.tib` file backups are read by `unpack`.
//!
//! Provenance: original code over `drivesalvage-acronis`; GNU ddrescue manual 1.30 ch. 8 for the export mapfile (via `unlock::mapfile_for`).

use std::fmt::Write as _;
use std::fs::{File, OpenOptions as FsOpen};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use drivesalvage_acronis::tibx::{self, Archive, Info, OpenOptions, Target, VerifyReport};
use drivesalvage_acronis::{tib, Error, ErrorKind, Key};
use drivesalvage_discfs::DiscImage;
use drivesalvage_formats::container::Reader;
use drivesalvage_image::stats::human_bytes;
use serde::Serialize;

use crate::disk::Opened;
use crate::salvage::ProgressMode;
use crate::unlock::KeyArgs;
use crate::{to_json, Done, TOOL, VERSION};

pub const HELP: &str = "\
Usage:
    drivesalvage acronis info <BACKUP> [--json] [KEY]
    drivesalvage acronis verify <BACKUP.tibx> [--json] [--progress text|jsonl|none] [KEY]
    drivesalvage acronis export <BACKUP.tibx> -o <OUT.img> [--backup-version N]
                       [--backup-disk N] [--backup-part N] [--force] [--json]
                       [--progress text|jsonl|none] [KEY]

Acronis True Image backups, read-only. .tibx (True Image 2020 and later):
disk and partition images with every backup version inside (incremental
versions in the file, differential ones in NAME-000N.tibx, split volumes
next to it; all are found by name, --next adds one found elsewhere).
.tib (2015 and later) file backups: info here, files with `drivesalvage
unpack list|extract BACKUP.tib [--backup-version N]`.

info      Versions (with dates and kind), disks and partitions with sizes,
          file systems, compression and encryption.
verify    Check every page checksum and decode every chunk against its
          SHA-1; lists what is damaged or missing.
export    Write one disk or partition of one version as a raw image, with
          OUT.img.map (GNU ddrescue mapfile): bytes of damaged or missing
          chunks are zeros in the image and bad areas in the map. Default:
          the newest version; the whole disk when its partition table was
          backed up, else its first partition.

A .tibx also opens directly in `drivesalvage disk parts|files|extract|info`
with the same --backup-version/--backup-disk/--backup-part and KEY options.

Options:
    --backup-version N   the version (numbers as `info` lists them)
    --backup-disk N      the disk (default 1)
    --backup-part N      partition N of the disk (partN in `info`)
    --next FILE          another file of the backup (repeat as needed)
    -o, --output FILE    export: the image to write (created new)
    --force              export: replace OUT.img and OUT.img.map
    --json               machine-readable output
    --progress MODE      text (default), jsonl or none

KEY (encrypted backups: AES-128/192/256 with the backup's password):
    --password-stdin     the first line of standard input
    --key-file FILE      the file's bytes (one final newline is dropped)
    --ask-password       a terminal prompt (also offered when needed)
One try per password: nothing is guessed. Passwords are never accepted on
the command line. See docs/ACRONIS.md.
";

/// Which disk or partition of which version.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pick {
    /// Version id (`None`: the newest).
    pub version: Option<u32>,
    /// Disk (`None`: the first).
    pub disk: Option<u32>,
    /// Partition.
    pub part: Option<u32>,
}

/// The flags [`Pick::apply`] takes.
pub const PICK_FLAGS: &[&str] = &["--backup-version", "--backup-disk", "--backup-part"];

impl Pick {
    /// Take one of [`PICK_FLAGS`] and its value.
    pub fn apply(&mut self, flag: &str, v: &str) -> Result<(), String> {
        let n: u32 = v
            .parse()
            .map_err(|_| format!("{flag}: '{v}' is not a number"))?;
        match flag {
            "--backup-version" => self.version = Some(n),
            "--backup-disk" => self.disk = Some(n),
            "--backup-part" => self.part = Some(n),
            _ => return Err(format!("unknown option '{flag}'")),
        }
        Ok(())
    }

    /// Whether anything was chosen.
    pub fn any(&self) -> bool {
        *self != Pick::default()
    }

    /// The view target.
    pub fn target(&self) -> Target {
        match (self.disk, self.part) {
            (d, Some(p)) => Target::Partition(d.unwrap_or(1), p),
            (Some(d), None) => Target::Disk(d),
            (None, None) => Target::Auto,
        }
    }
}

/// Whether `path` is a `.tibx` archive (by content).
pub fn is_tibx(path: &Path) -> bool {
    drivesalvage_acronis::detect(path) == Some(drivesalvage_acronis::Kind::Tibx)
}

/// The key the options name, ready for an Acronis password: a key file's
/// final newline (`\n` or `\r\n`) is dropped. `None` without key options.
pub fn read_key(k: &KeyArgs, what: &str) -> Result<Option<Key>, String> {
    if !(k.key_file.is_some() || k.password_stdin || k.ask) {
        return Ok(None);
    }
    let key = crate::unlock::read_key(k, what)?;
    Ok(Some(password_of(&key, k)))
}

/// The Acronis password for a key read by the `disk` options: a key file's
/// final newline is dropped (as [`read_key`] does).
pub fn password_of(k: &Key, opts: &KeyArgs) -> Key {
    let mut b = k.expose().to_vec();
    if opts.key_file.is_some() && b.ends_with(b"\n") {
        b.pop();
        if b.ends_with(b"\r") {
            b.pop();
        }
    }
    Key::password(b)
}

fn err_text(e: &Error) -> String {
    match e.kind {
        ErrorKind::NeedPassword => format!(
            "{}\n(give the password with --password-stdin, --key-file or --ask-password)",
            e.msg
        ),
        _ => e.msg.clone(),
    }
}

/// Open a `.tibx` for the `disk` commands: the chosen view as an image.
/// `check`: read every page of the chunks it uses first (page checksums),
/// so files touching damaged chunks are rated damaged up front; without
/// it, a damaged chunk found while reading is a read error (never zeros).
pub fn open_disk(
    image: &Path,
    map: Option<&Path>,
    pick: &Pick,
    key: Option<&Key>,
    check: bool,
) -> Result<Opened, String> {
    if map.is_some() {
        return Err(format!(
            "--map applies to a raw image; {} is an Acronis backup (its chunk checksums show \
             the damage)",
            image.display()
        ));
    }
    let a = Archive::open(
        image,
        &OpenOptions {
            key,
            extra: Vec::new(),
        },
    )
    .map_err(|e| format!("{}: {}", image.display(), err_text(&e)))?;
    let mut v = a
        .view(pick.version, pick.target())
        .map_err(|e| format!("{}: {}", image.display(), err_text(&e)))?;
    if check {
        v.check(false, &mut |_, _| true);
    }
    v.zeros_for_known_bad();
    let bad = v.bad().clone();
    let size = v.size();
    let rescued = size.saturating_sub(bad.total_below(size));
    let reader: Reader = Box::new(v);
    let img = DiscImage::new(reader, 0, bad)
        .map_err(|e| format!("cannot read backup {}: {e}", image.display()))?;
    Ok(Opened {
        img,
        map: None,
        map_found: false,
        container: Some("tibx"),
        size,
        rescued_bytes: Some(rescued),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sub {
    Info,
    Verify,
    Export,
}

impl Sub {
    fn name(self) -> &'static str {
        match self {
            Sub::Info => "acronis info",
            Sub::Verify => "acronis verify",
            Sub::Export => "acronis export",
        }
    }
}

/// Parsed `acronis` arguments.
#[derive(Debug, Clone)]
pub struct AcronisArgs {
    sub: Sub,
    backup: PathBuf,
    out: Option<PathBuf>,
    force: bool,
    json: bool,
    progress: ProgressMode,
    pick: Pick,
    next: Vec<PathBuf>,
    key: KeyArgs,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

/// Parse the words after `acronis`. `Ok(None)`: help.
pub fn parse(args: &[String]) -> Result<Option<AcronisArgs>, String> {
    let mut it = args.iter().map(String::as_str);
    let sub = match it.next() {
        Some("info") => Sub::Info,
        Some("verify") => Sub::Verify,
        Some("export") => Sub::Export,
        Some("-h" | "--help" | "help") | None => return Ok(None),
        Some(s) => {
            return Err(format!(
                "acronis: unknown subcommand '{s}' (expected info, verify or export)"
            ))
        }
    };
    let cmd = sub.name();
    let mut a = AcronisArgs {
        sub,
        backup: PathBuf::new(),
        out: None,
        force: false,
        json: false,
        progress: ProgressMode::Text,
        pick: Pick::default(),
        next: Vec::new(),
        key: KeyArgs::default(),
    };
    let mut backup = None;
    let mut only_positional = false;
    while let Some(w) = it.next() {
        if only_positional || !w.starts_with('-') || w == "-" {
            if backup.replace(PathBuf::from(w)).is_some() {
                return Err(format!("{cmd}: only one <BACKUP> may be given"));
            }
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
        let export = sub == Sub::Export;
        match flag {
            "--" => only_positional = true,
            "-h" | "--help" => return Ok(None),
            "--json" if inline.is_none() => a.json = true,
            "--force" if export && inline.is_none() => a.force = true,
            "-o" | "--output" if export => a.out = Some(PathBuf::from(value("-o")?)),
            "--next" => a.next.push(PathBuf::from(value("--next")?)),
            "--progress" if sub != Sub::Info => {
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
            f if export && PICK_FLAGS.contains(&f) => a.pick.apply(f, &value(f)?)?,
            f @ ("--password-stdin" | "--key-file" | "--ask-password") => {
                a.key.apply(f, inline.is_some(), &mut value)?
            }
            f => {
                if let Some(e) = crate::unlock::refuse_password_flag(f) {
                    return Err(e);
                }
                return Err(format!("{cmd}: unknown option '{f}'"));
            }
        }
    }
    a.backup = backup.ok_or_else(|| format!("{cmd}: missing <BACKUP>"))?;
    if sub == Sub::Export && a.out.is_none() {
        return Err("acronis export: missing -o <OUT.img>".into());
    }
    Ok(Some(a))
}

/// `acronis ...` from the command line (signals cancel; a prompt for the
/// password of an encrypted backup when none was given).
pub fn run(args: &[String]) -> Done {
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let cancel = || stop.load(std::sync::atomic::Ordering::Relaxed);
    match parse(args) {
        Ok(Some(a)) => {
            let tty = io::stdin().is_terminal();
            if a.progress == ProgressMode::Jsonl {
                execute(&a, tty, &cancel, &mut io::stdout())
            } else {
                execute(&a, tty, &cancel, &mut io::stderr())
            }
        }
        Ok(None) => Done::ok(HELP.to_string()),
        Err(e) => usage(e),
    }
}

/// `acronis ...` with a caller's cancel check and progress sink (desktop
/// app): no prompt and no standard input, so a password comes from
/// `--key-file` only.
pub fn run_with(args: &[String], cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match parse(args) {
        Ok(Some(a)) => {
            if a.key.password_stdin || a.key.ask {
                return Done::fail("acronis: give the password with --key-file here");
            }
            execute(&a, false, cancel, live)
        }
        Ok(None) => Done::ok(HELP.to_string()),
        Err(e) => usage(e),
    }
}

#[derive(Serialize)]
struct Output<'a, T: Serialize> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    backup: String,
    #[serde(flatten)]
    result: &'a T,
}

fn envelope<T: Serialize>(a: &AcronisArgs, r: &T) -> String {
    to_json(&Output {
        tool: TOOL,
        version: VERSION,
        command: a.sub.name(),
        backup: a.backup.display().to_string(),
        result: r,
    })
}

/// Open a `.tibx`, asking for the password on a terminal when it is
/// encrypted and none was given (`prompt`).
fn open_tibx(a: &AcronisArgs, prompt: bool, need_key: bool) -> Result<Archive, String> {
    let what = a.backup.display().to_string();
    let mut key = read_key(&a.key, &what)?;
    loop {
        let o = OpenOptions {
            key: key.as_ref(),
            extra: a.next.clone(),
        };
        let ar = Archive::open(&a.backup, &o).map_err(|e| format!("{what}: {}", err_text(&e)))?;
        if ar.info().locked && need_key && key.is_none() && prompt {
            let k = KeyArgs {
                ask: true,
                ..KeyArgs::default()
            };
            key = read_key(&k, &what)?;
            continue;
        }
        return Ok(ar);
    }
}

fn execute(a: &AcronisArgs, prompt: bool, cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    if let Err(e) = crate::files::regular_input("backup", &a.backup) {
        return Done::fail(e);
    }
    let kind = drivesalvage_acronis::detect(&a.backup);
    match (a.sub, kind) {
        (_, None) => Done::fail(format!(
            "{}: not an Acronis backup (.tibx, or .tib of True Image 2015 and later)",
            a.backup.display()
        )),
        (Sub::Info, Some(drivesalvage_acronis::Kind::Tib)) => tib_info(a),
        (_, Some(drivesalvage_acronis::Kind::Tib)) => Done::fail(format!(
            "{}: a .tib file backup: read its files with `drivesalvage unpack list|extract`",
            a.backup.display()
        )),
        (Sub::Info, _) => match open_tibx(a, prompt, false) {
            Ok(ar) => {
                let i = ar.info();
                if a.json {
                    Done::ok(envelope(
                        a,
                        &serde_json::json!({ "kind": "tibx", "info": i }),
                    ))
                } else {
                    Done::ok(describe(i))
                }
            }
            Err(e) => Done::fail(e),
        },
        (Sub::Verify, _) => match open_tibx(a, prompt, true) {
            Ok(ar) => verify(a, &ar, cancel, live),
            Err(e) => Done::fail(e),
        },
        (Sub::Export, _) => match open_tibx(a, prompt, true) {
            Ok(ar) => export(a, &ar, cancel, live),
            Err(e) => Done::fail(e),
        },
    }
}

fn describe(i: &Info) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "Acronis .tibx archive (format {})", i.format_version);
    if let Some(p) = &i.product {
        let _ = writeln!(s, "  made by    {p}");
    }
    if let Some(c) = &i.computer {
        let _ = writeln!(s, "  computer   {c}");
    }
    let _ = writeln!(
        s,
        "  encryption {}{}",
        i.encryption,
        if i.locked {
            " (locked: no password given)"
        } else {
            ""
        }
    );
    for f in &i.files {
        let _ = writeln!(
            s,
            "  file       {}{}",
            f.path,
            if f.present {
                format!(" ({})", human_bytes(f.bytes))
            } else {
                " MISSING".into()
            }
        );
    }
    for v in &i.versions {
        let _ = writeln!(
            s,
            "version {} ({}{}), {}",
            v.rec.id,
            v.rec.kind.name(),
            if v.visible { "" } else { ", internal" },
            v.rec.started.as_deref().unwrap_or("no date")
        );
        for d in &v.disks {
            let _ = writeln!(
                s,
                "  {} {}{}",
                d.name,
                human_bytes(d.bytes),
                d.desc
                    .model
                    .as_deref()
                    .map(|m| format!(", {m}"))
                    .unwrap_or_default()
            );
            for p in &d.partitions {
                let _ = writeln!(
                    s,
                    "    part{} {}{}{}{}",
                    p.index,
                    human_bytes(p.bytes),
                    p.offset.map(|o| format!(" at {o}")).unwrap_or_default(),
                    p.filesystem
                        .as_deref()
                        .map(|f| format!(", {f}"))
                        .unwrap_or_default(),
                    p.desc
                        .mount
                        .as_deref()
                        .or(p.desc.label.as_deref())
                        .map(|m| format!(", {m}"))
                        .unwrap_or_default()
                );
            }
        }
    }
    for n in &i.notes {
        let _ = writeln!(s, "note: {n}");
    }
    s
}

fn tib_info(a: &AcronisArgs) -> Done {
    let ar = match tib::Archive::open(&a.backup) {
        Ok(x) => x,
        Err(e) => return Done::fail(format!("{}: {}", a.backup.display(), e.msg)),
    };
    let mut counts = Vec::new();
    for s in &ar.slices {
        counts.push(ar.entries(Some(s.number)).map(|(e, _)| e.len()).ok());
    }
    if a.json {
        return Done::ok(envelope(
            a,
            &serde_json::json!({
                "kind": "tib", "slices": ar.slices, "entries": counts, "notes": ar.notes
            }),
        ));
    }
    let mut s = String::from("Acronis .tib file backup\n");
    for (sl, n) in ar.slices.iter().zip(&counts) {
        let _ = writeln!(
            s,
            "version {} ({}), {}{}{}",
            sl.number,
            sl.kind,
            sl.created.as_deref().unwrap_or("no date"),
            n.map(|n| format!(", {n} entries")).unwrap_or_default(),
            sl.problem
                .as_deref()
                .map(|p| format!(": {p}"))
                .unwrap_or_default()
        );
        if let Some(p) = &sl.product {
            let _ = writeln!(s, "  made by {p}");
        }
        for f in &sl.files {
            let _ = writeln!(s, "  file {f}");
        }
        for m in &sl.missing {
            let _ = writeln!(s, "  MISSING {m}");
        }
    }
    for n in &ar.notes {
        let _ = writeln!(s, "note: {n}");
    }
    s.push_str("Files: drivesalvage unpack list|extract BACKUP.tib [--backup-version N]\n");
    Done::ok(s)
}

fn say(mode: ProgressMode, live: &mut dyn Write, cmd: &str, done: u64, total: u64, unit: &str) {
    let _ = match mode {
        ProgressMode::Text => writeln!(live, "{cmd}: {done} of {total} {unit}"),
        ProgressMode::Jsonl => writeln!(
            live,
            "{}",
            serde_json::json!({"type": "progress", "command": cmd, "done": done, "total": total})
        ),
        ProgressMode::None => Ok(()),
    };
}

fn verify(a: &AcronisArgs, ar: &Archive, cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    let mut last = u64::MAX;
    let r: Result<VerifyReport, Error> = ar.verify(&mut |d, t| {
        let step = d * 20 / t.max(1);
        if step != last {
            last = step;
            say(a.progress, live, "acronis verify", d, t, "pages and chunks");
        }
        !cancel()
    });
    let r = match r {
        Ok(r) => r,
        Err(e) => return Done::fail(format!("{}: {}", a.backup.display(), err_text(&e))),
    };
    let mut d = if a.json {
        Done::ok(envelope(a, &r))
    } else {
        let mut s = format!(
            "{} pages, {} bad; {} chunks, {} bad; {} extents{}\n",
            r.pages,
            r.bad_pages,
            r.chunks,
            r.bad_chunks,
            r.extents,
            if r.missing_chunk_refs > 0 {
                format!(", {} naming missing chunks", r.missing_chunk_refs)
            } else {
                String::new()
            }
        );
        for (p, e) in r.page_errors.iter().take(20) {
            let _ = writeln!(s, "  page {p}: {e}");
        }
        for (c, e) in r.chunk_errors.iter().take(20) {
            let _ = writeln!(s, "  chunk {c}: {e}");
        }
        for m in &r.map_damage {
            let _ = writeln!(s, "  {m}");
        }
        if r.map_recovered > 0 {
            let _ = writeln!(
                s,
                "  {} map entries found again by scanning the archive",
                r.map_recovered
            );
        }
        for f in &r.missing_files {
            let _ = writeln!(s, "  missing file: {f}");
        }
        s.push_str(if r.cancelled {
            "stopped before the end\n"
        } else if r.ok {
            "the backup is intact\n"
        } else {
            "the backup is damaged: `acronis export` and `disk` mark the affected bytes\n"
        });
        Done::ok(s)
    };
    if !r.ok {
        d.code = 1;
    }
    d
}

#[derive(Serialize)]
struct Exported {
    view: String,
    output: String,
    mapfile: String,
    bytes: u64,
    unreadable_bytes: u64,
    cancelled: bool,
    notes: Vec<String>,
}

fn create(p: &Path, force: bool) -> Result<File, String> {
    let r = if force {
        FsOpen::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(p)
    } else {
        FsOpen::new().write(true).create_new(true).open(p)
    };
    r.map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            format!("{} exists (use --force to replace it)", p.display())
        } else {
            format!("cannot create {}: {e}", p.display())
        }
    })
}

fn export(a: &AcronisArgs, ar: &Archive, cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    let out = a.out.clone().unwrap_or_default();
    let mut mp = out.as_os_str().to_owned();
    mp.push(".map");
    let map_path = PathBuf::from(mp);
    if !a.force {
        for p in [&out, &map_path] {
            if p.exists() {
                return Done::fail(format!(
                    "{} exists (use --force to replace it)",
                    p.display()
                ));
            }
        }
    }
    let mut v = match ar.view(a.pick.version, a.pick.target()) {
        Ok(v) => v,
        Err(e) => return Done::fail(format!("{}: {}", a.backup.display(), err_text(&e))),
    };
    let mut f = match create(&out, a.force) {
        Ok(f) => f,
        Err(e) => return Done::fail(e),
    };
    let size = v.size();
    let mut last = u64::MAX;
    let mut cancelled = false;
    let mut w = io::BufWriter::with_capacity(4 << 20, &mut f);
    let r = v.copy_to(&mut w, &mut |d, t| {
        let step = d * 20 / t.max(1);
        if step != last {
            last = step;
            say(a.progress, live, "acronis export", d, t, "bytes");
        }
        if cancel() {
            cancelled = true;
        }
        !cancelled
    });
    let (done, bad) = match r.and_then(|x| w.flush().map(|()| x)) {
        Ok(x) => x,
        Err(e) => return Done::fail(format!("cannot write {}: {e}", out.display())),
    };
    drop(w);
    if let Err(e) = f.sync_all() {
        return Done::fail(format!("cannot write {}: {e}", out.display()));
    }
    let map = crate::unlock::mapfile_for(&bad, done, size).replacen(
        "(unlock export: decrypted volume)",
        "(acronis export)",
        1,
    );
    let res = create(&map_path, a.force).and_then(|mut m| {
        m.write_all(map.as_bytes())
            .and_then(|()| m.sync_all())
            .map_err(|e| format!("cannot write {}: {e}", map_path.display()))
    });
    if let Err(e) = res {
        return Done::fail(e);
    }
    let x = Exported {
        view: v.label.clone(),
        output: out.display().to_string(),
        mapfile: map_path.display().to_string(),
        bytes: done,
        unreadable_bytes: bad.total_below(done),
        cancelled,
        notes: v.notes.clone(),
    };
    let mut d = if a.json {
        Done::ok(envelope(a, &x))
    } else {
        let mut s = format!(
            "{}: {} written to {} (map {})\n",
            x.view,
            human_bytes(x.bytes),
            x.output,
            x.mapfile
        );
        if x.unreadable_bytes > 0 {
            let _ = writeln!(
                s,
                "{} unreadable (damaged or missing chunks): zeros in the image, bad in the map",
                human_bytes(x.unreadable_bytes)
            );
        }
        for n in &x.notes {
            let _ = writeln!(s, "note: {n}");
        }
        if cancelled {
            s.push_str("stopped before the end: the map marks the rest as not tried\n");
        }
        Done::ok(s)
    };
    if cancelled {
        d.code = 1;
    }
    d
}

/// The archive info for other callers (the desktop app).
pub fn info(path: &Path, key: Option<&Key>, next: &[PathBuf]) -> Result<Info, String> {
    let a = tibx::Archive::open(
        path,
        &OpenOptions {
            key,
            extra: next.to_vec(),
        },
    )
    .map_err(|e| format!("{}: {}", path.display(), err_text(&e)))?;
    Ok(a.info().clone())
}

#[cfg(test)]
mod tests;
