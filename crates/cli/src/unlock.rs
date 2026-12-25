// SPDX-License-Identifier: GPL-3.0-or-later
//! `unlock info`, `unlock test` and `unlock export`, and the key options
//! (`--unlock`, `--key-file`, `--password-stdin`, `--pim` ...) that `disk
//! parts/files/extract/info` take to read an encrypted volume (LUKS1, LUKS2,
//! VeraCrypt, TrueCrypt, BitLocker) with the user's own key.
//!
//! Provenance: original code over `drivesalvage-unlock` (written from the
//! public LUKS1/LUKS2 specifications, the VeraCrypt documentation and the
//! published BitLocker format documentation; see that crate) and
//! `drivesalvage-disk`'s image opening. Keys are read from a key file, the
//! first line of standard input or a terminal prompt without echo; never
//! from the command line or the environment. Each supplied key is tried once
//! (per key slot or protector the volume lists): no lists, no retries, no
//! guessing.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_discfs::{BadRanges, DiscImage};
use drivesalvage_diskfs::partition;
use drivesalvage_formats::container::Reader;
use drivesalvage_image::mapfile::{Block, BlockStatus, CurrentStatus, Mapfile, Phase};
use drivesalvage_image::stats::human_bytes;
pub use drivesalvage_unlock::{Info, Key, Options, Scheme, Unlocked};
use drivesalvage_unlock::{Source, View};

use crate::disk::{Opened, Select};
use crate::files::read_regular;
use crate::salvage::ProgressMode;
use crate::{to_json, Done, TOOL, VERSION};

/// Largest key file read (LUKS key files, .BEK files, VeraCrypt keyfiles).
pub const MAX_KEY_FILE: u64 = 8 << 20;
/// Largest password read from standard input.
const MAX_STDIN_PASSWORD: u64 = 64 << 10;

pub const HELP: &str = "\
drivesalvage unlock - read encrypted volumes with your own key

USAGE:
    drivesalvage unlock info <IMAGE> [--map MAPFILE] [--partition N | --offset BYTES] [--json]
    drivesalvage unlock test <IMAGE> [--map MAPFILE] [--partition N | --offset BYTES]
                       [KEY OPTIONS] [--json]
    drivesalvage unlock export <IMAGE> -o OUT.img [--map MAPFILE]
                       [--partition N | --offset BYTES] [KEY OPTIONS] [--force] [--json]
                       [--progress text|jsonl|none]

IMAGE is a disk or partition image (what `drivesalvage image` rescued, with its
mapfile), a container (VHD, qcow2, E01 ...) or a RAID volume file, as for
`disk`. The encrypted volume is the one at --partition N / --offset BYTES, or
the one at the start of the image, or the only partition with a LUKS or
BitLocker header.

    info     Which format (LUKS1, LUKS2, BitLocker), the header or metadata
             copies and whether each is intact, the key slots or protectors,
             the cipher. Needs no key and shows no secrets. VeraCrypt and
             TrueCrypt volumes look like random data: they have no header to
             show until a key opens them.
    test     Try the key once and report what it opens (key slot, cipher,
             which header copy, the file system inside). Exit 1 if it does not.
    export   Write the decrypted volume to OUT.img plus OUT.img.map (GNU
             ddrescue mapfile): sectors that were not rescued in IMAGE are
             zero in OUT.img and marked bad in the mapfile. Then use `disk`,
             `salvage` or any other tool on OUT.img. Note: OUT.img holds your
             data UNENCRYPTED.

To read the files of an encrypted volume in place, give `disk` the same key
options: drivesalvage disk files IMAGE --unlock [--partition N].

KEY OPTIONS (one key; never on the command line or in the environment):
    --password-stdin    the password, passphrase or BitLocker recovery
                        password is the first line of standard input
    --key-file FILE     a key file: LUKS key file (its whole contents), a
                        BitLocker startup key (.BEK), or the recovery key
                        text file Windows saves (the 48-digit password in it)
    --ask-password      prompt on the terminal without echo (the default when
                        no key option is given and standard input is a terminal)
    --pim N             VeraCrypt PIM (personal iterations multiplier)
    --truecrypt         the volume is TrueCrypt, not VeraCrypt
    --system            VeraCrypt/TrueCrypt system encryption (boot drive)
    --hash H            VeraCrypt: try only this PRF (sha512, sha256,
                        whirlpool, streebog, blake2s, argon2id; faster)

A BitLocker volume whose protection is suspended stores its key in the clear
and opens with any key input. The key is tried exactly once against each key
slot or protector the volume lists. There is no password list, guessing or brute-force mode, and no key
recovery. Keys are kept in memory only while needed and are never written to
reports, logs or error messages.

OPTIONS:
    --map MAPFILE, --no-map, --partition N, --offset BYTES: as for `disk`.
    -o, --output OUT.img  Where `export` writes (never overwritten without --force).
    --progress P   text lines on stderr (default), jsonl on stdout, none.
    --json         Machine-readable output.

See docs/ENCRYPTED.md.
";

/// Key options, shared with `disk`. No secret is kept here: only where the
/// key comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyArgs {
    /// `--unlock` (disk): unlock with whichever key option, or a prompt.
    pub unlock: bool,
    /// `--key-file FILE`.
    pub key_file: Option<PathBuf>,
    /// `--password-stdin`.
    pub password_stdin: bool,
    /// `--ask-password`.
    pub ask: bool,
    /// `--pim N`.
    pub pim: Option<u32>,
    /// `--truecrypt`.
    pub truecrypt: bool,
    /// `--system`.
    pub system: bool,
    /// `--hash H`.
    pub hash: Option<String>,
}

/// Flags [`KeyArgs::apply`] takes.
pub const KEY_FLAGS: &[&str] = &[
    "--unlock",
    "--key-file",
    "--password-stdin",
    "--ask-password",
    "--pim",
    "--truecrypt",
    "--system",
    "--hash",
];

/// Option words that look like a password given on the command line.
const REFUSED: &[&str] = &["--password", "--passphrase", "--key", "--recovery-password"];

impl KeyArgs {
    /// Whether a volume is to be unlocked.
    pub fn wanted(&self) -> bool {
        self.unlock || self.key_file.is_some() || self.password_stdin || self.ask
    }

    /// Take `flag` (one of [`KEY_FLAGS`]); `inline` says it came as
    /// `--flag=value`; `value` fetches its value.
    pub fn apply(
        &mut self,
        flag: &str,
        inline: bool,
        value: &mut dyn FnMut(&str) -> Result<String, String>,
    ) -> Result<(), String> {
        let switch = |name: &str| {
            if inline {
                Err(format!("{name} takes no value"))
            } else {
                Ok(true)
            }
        };
        match flag {
            "--unlock" => self.unlock = switch(flag)?,
            "--password-stdin" => self.password_stdin = switch(flag)?,
            "--ask-password" => self.ask = switch(flag)?,
            "--truecrypt" => self.truecrypt = switch(flag)?,
            "--system" => self.system = switch(flag)?,
            "--key-file" => self.key_file = Some(PathBuf::from(value(flag)?)),
            "--pim" => {
                let v = value(flag)?;
                self.pim = Some(
                    v.parse::<u32>()
                        .ok()
                        .filter(|&n| n <= 1_000_000)
                        .ok_or_else(|| format!("--pim: '{v}' is not a PIM (0 to 1000000)"))?,
                );
            }
            "--hash" => self.hash = Some(value(flag)?),
            _ => return Err(format!("unknown option '{flag}'")),
        }
        let keys = [self.key_file.is_some(), self.password_stdin, self.ask]
            .iter()
            .filter(|&&b| b)
            .count();
        if keys > 1 {
            return Err("give one key: --key-file, --password-stdin or --ask-password".into());
        }
        Ok(())
    }

    /// The unlock options (no key).
    pub fn options(&self) -> Result<Options, String> {
        let hash = match self.hash.as_deref() {
            None => None,
            Some(h) => Some(drivesalvage_unlock::vera::prf_from_name(h).ok_or_else(|| {
                format!("--hash: unknown '{h}' (sha512, sha256, whirlpool, streebog, blake2s, argon2id, ripemd160)")
            })?),
        };
        Ok(Options {
            pim: self.pim,
            truecrypt: self.truecrypt,
            prf: hash,
            system: self.system,
        })
    }
}

/// A refusal for option words that would put a password on the command line.
pub fn refuse_password_flag(flag: &str) -> Option<String> {
    REFUSED.contains(&flag).then(|| {
        format!(
            "{flag}: passwords are never accepted on the command line (other users can see it, \
             and shells keep it in their history); use --password-stdin, --key-file or the prompt"
        )
    })
}

/// Read the key the options name: a key file, the first line of standard
/// input, or a terminal prompt. `what` names the volume in the prompt.
pub fn read_key(k: &KeyArgs, what: &str) -> Result<Key, String> {
    if let Some(p) = &k.key_file {
        let bytes = read_regular("key file", p, MAX_KEY_FILE)?;
        if bytes.is_empty() {
            return Err(format!("key file {} is empty", p.display()));
        }
        return Ok(Key::key_file(bytes));
    }
    if k.password_stdin {
        return read_password_from(&mut io::stdin().lock());
    }
    if !io::stdin().is_terminal() {
        return Err("no key given: standard input is not a terminal, so use \
                    --password-stdin or --key-file"
            .into());
    }
    let pw = rpassword::prompt_password(format!("Password or recovery key for {what}: "))
        .map_err(|e| format!("cannot read the password from the terminal: {e}"))?;
    if pw.is_empty() {
        return Err("empty password".into());
    }
    Ok(Key::password(pw.into_bytes()))
}

/// The first line of `r` as a password (without its line end).
pub fn read_password_from(r: &mut dyn Read) -> Result<Key, String> {
    let mut buf = Vec::new();
    r.take(MAX_STDIN_PASSWORD)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read the password from standard input: {e}"))?;
    let end = buf.iter().position(|&c| c == b'\n').unwrap_or(buf.len());
    let mut line_end = end;
    if line_end > 0 && buf[line_end - 1] == b'\r' {
        line_end -= 1;
    }
    // Zero what is not part of the password before dropping it.
    for b in &mut buf[line_end..] {
        *b = 0;
    }
    buf.truncate(line_end);
    if buf.is_empty() {
        return Err("no password on standard input".into());
    }
    Ok(Key::password(buf))
}

/// Where the encrypted volume is in the image: `(offset, length)`.
fn locate(o: &mut Opened, select: Select) -> Result<(u64, Option<u64>), String> {
    match select {
        Select::Offset(off) => Ok((off, None)),
        Select::Partition(n) => {
            let t = partition::read_with(&mut o.img, false, &mut |_, _| true);
            t.partitions
                .iter()
                .find(|p| p.number == n && !p.found_by_search)
                .map(|p| (p.offset, Some(p.length)))
                .ok_or_else(|| format!("no partition {n} (see `disk parts`)"))
        }
        Select::All => {
            if detect_at(o, 0, None).is_some() {
                return Ok((0, None));
            }
            let t = partition::read_with(&mut o.img, false, &mut |_, _| true);
            let parts: Vec<(u64, u64)> = t
                .partitions
                .iter()
                .filter(|p| !p.found_by_search && p.offset > 0)
                .map(|p| (p.offset, p.length))
                .collect();
            let hits: Vec<(u64, u64)> = parts
                .iter()
                .copied()
                .filter(|&(off, len)| detect_at(o, off, Some(len)).is_some())
                .collect();
            match hits.len() {
                1 => Ok((hits[0].0, Some(hits[0].1))),
                0 if parts.is_empty() => Ok((0, None)),
                0 => Err(
                    "no partition has a LUKS or BitLocker header; for a VeraCrypt or \
                          TrueCrypt partition give --partition N (see `disk parts`)"
                        .into(),
                ),
                _ => Err(format!(
                    "{} partitions are encrypted; choose one with --partition N",
                    hits.len()
                )),
            }
        }
    }
}

fn detect_at(o: &mut Opened, off: u64, len: Option<u64>) -> Option<Scheme> {
    let bad = o.img.bad().clone();
    let mut s = Source::new(o.img.inner_mut(), off, len, &bad).ok()?;
    drivesalvage_unlock::detect(&mut s)
}

/// What `unlock info` found in one place.
#[derive(Debug, Clone, Serialize)]
pub struct Found {
    /// Byte offset of the volume in the image.
    pub offset: u64,
    /// Partition number, when it is a partition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition: Option<u32>,
    /// What it is.
    pub info: Info,
}

/// Every encrypted volume with a header in the image (or the selected one).
pub fn info(o: &mut Opened, select: Select) -> Result<Vec<Found>, String> {
    let mut places: Vec<(u64, Option<u64>, Option<u32>)> = Vec::new();
    match select {
        Select::All => {
            places.push((0, None, None));
            let t = partition::read_with(&mut o.img, false, &mut |_, _| true);
            for p in t
                .partitions
                .iter()
                .filter(|p| !p.found_by_search && p.offset > 0)
            {
                places.push((p.offset, Some(p.length), Some(p.number)));
            }
        }
        s => {
            let (off, len) = locate(o, s)?;
            let n = match s {
                Select::Partition(n) => Some(n),
                _ => None,
            };
            places.push((off, len, n));
        }
    }
    let bad = o.img.bad().clone();
    let mut out = Vec::new();
    for (off, len, number) in places {
        let mut s = Source::new(o.img.inner_mut(), off, len, &bad)
            .map_err(|e| format!("cannot read the image: {e}"))?;
        if let Some(i) = drivesalvage_unlock::info(&mut s) {
            out.push(Found {
                offset: off,
                partition: number,
                info: i,
            });
        }
    }
    Ok(out)
}

/// An unlocked volume, opened like an image.
pub struct UnlockedImage {
    /// The decrypted volume (byte 0 = first decrypted byte) with its bad
    /// ranges, ready for `disk::scan` / `disk::extract`.
    pub opened: Opened,
    /// What was unlocked.
    pub unlocked: Unlocked,
    /// Where the encrypted volume starts in the image.
    pub offset: u64,
}

/// Unlock the encrypted volume `select` picks in `o` with `key`. The result
/// replaces `o`: a decrypted view with the source's unreadable sectors still
/// unreadable.
pub fn open_volume(
    mut o: Opened,
    select: Select,
    key: &Key,
    opts: &Options,
) -> Result<UnlockedImage, String> {
    let (off, len) = locate(&mut o, select)?;
    let bad = o.img.bad().clone();
    let reader = o.img.into_inner();
    let src =
        Source::new(reader, off, len, &bad).map_err(|e| format!("cannot read the image: {e}"))?;
    let view: View<Reader> =
        drivesalvage_unlock::open(src, key, opts).map_err(|(e, _)| e.to_string())?;
    let unlocked = view.info().clone();
    let pbad = view.bad().clone();
    let size = view.size();
    let rescued = size.saturating_sub(pbad.total_below(size));
    let img = DiscImage::new(Box::new(view) as Reader, 0, pbad)
        .map_err(|e| format!("cannot read the decrypted volume: {e}"))?;
    Ok(UnlockedImage {
        opened: Opened {
            img,
            map: o.map,
            map_found: o.map_found,
            container: Some(unlocked.scheme.name()),
            size,
            rescued_bytes: o.rescued_bytes.map(|_| rescued),
        },
        unlocked,
        offset: off,
    })
}

/// A one-line description of an unlocked volume, for people.
pub fn describe(u: &UnlockedImage) -> String {
    let x = &u.unlocked;
    let mut s = format!(
        "unlocked {} volume at byte {} with key slot {} ({}, {}-bit, {} header{})",
        x.scheme.name(),
        u.offset,
        x.keyslot.as_deref().unwrap_or("-"),
        x.cipher,
        x.key_bits,
        x.header,
        x.kdf
            .as_deref()
            .map(|k| format!(", {k}"))
            .unwrap_or_default()
    );
    let bad = u.opened.img.bad().total_below(u.opened.size);
    if bad > 0 {
        let _ = write!(s, "; {} unreadable", human_bytes(bad));
    }
    s
}

/// Which subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sub {
    Info,
    Test,
    Export,
}

/// Parsed `unlock` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlockArgs {
    pub sub: Sub,
    pub image: PathBuf,
    pub map: Option<PathBuf>,
    pub no_map: bool,
    pub select: Select,
    pub key: KeyArgs,
    pub out: Option<PathBuf>,
    pub force: bool,
    pub json: bool,
    pub progress: ProgressMode,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

/// Parse the words after `unlock`. `Ok(None)`: help.
pub fn parse(args: &[String]) -> Result<Option<UnlockArgs>, String> {
    let mut it = args.iter().map(String::as_str);
    let sub = match it.next() {
        Some("info") => Sub::Info,
        Some("test") => Sub::Test,
        Some("export") => Sub::Export,
        Some("-h" | "--help" | "help") | None => return Ok(None),
        Some(s) => {
            return Err(format!(
                "unlock: unknown subcommand '{s}' (expected info, test or export)"
            ))
        }
    };
    let mut a = UnlockArgs {
        sub,
        image: PathBuf::new(),
        map: None,
        no_map: false,
        select: Select::All,
        key: KeyArgs::default(),
        out: None,
        force: false,
        json: false,
        progress: ProgressMode::Text,
    };
    let mut image = None;
    let mut only_positional = false;
    while let Some(w) = it.next() {
        if only_positional || !w.starts_with('-') || w == "-" {
            if image.replace(PathBuf::from(w)).is_some() {
                return Err("unlock: only one <IMAGE> may be given".into());
            }
            continue;
        }
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v)),
            _ => (w, None),
        };
        if let Some(e) = refuse_password_flag(flag) {
            return Err(e);
        }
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
        let keyed = sub != Sub::Info;
        match flag {
            "--" => only_positional = true,
            "-h" | "--help" => return Ok(None),
            "--json" => a.json = switch("--json")?,
            "--map" => a.map = Some(PathBuf::from(value("--map")?)),
            "--no-map" => a.no_map = switch("--no-map")?,
            "--partition" => {
                let v = value("--partition")?;
                let n = v
                    .parse::<u32>()
                    .map_err(|_| format!("--partition: '{v}' is not a partition number"))?;
                if a.select != Select::All {
                    return Err("unlock: give --partition or --offset, not both".into());
                }
                a.select = Select::Partition(n);
            }
            "--offset" => {
                let n = crate::args::parse_u64("--offset", &value("--offset")?)?;
                if a.select != Select::All {
                    return Err("unlock: give --partition or --offset, not both".into());
                }
                a.select = Select::Offset(n);
            }
            "-o" | "--output" if sub == Sub::Export => a.out = Some(PathBuf::from(value("-o")?)),
            "--force" if sub == Sub::Export => a.force = switch("--force")?,
            "--progress" if sub == Sub::Export => {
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
            f if keyed && KEY_FLAGS.contains(&f) && f != "--unlock" => {
                a.key.apply(f, inline.is_some(), &mut value)?
            }
            f => return Err(format!("unlock: unknown option '{f}'")),
        }
    }
    a.image = image.ok_or("unlock: missing <IMAGE>")?;
    if sub == Sub::Export && a.out.is_none() {
        return Err("unlock export: missing -o OUT.img".into());
    }
    if a.map.is_some() && a.no_map {
        return Err("unlock: give --map or --no-map, not both".into());
    }
    if keyed_sub(sub) {
        a.key.unlock = true;
    }
    Ok(Some(a))
}

fn keyed_sub(s: Sub) -> bool {
    s != Sub::Info
}

/// `unlock ...` from the command line.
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
    let cancel = || stop.load(std::sync::atomic::Ordering::Relaxed);
    let key = if keyed_sub(a.sub) {
        match read_key(&a.key, &a.image.display().to_string()) {
            Ok(k) => Some(k),
            Err(e) => return Done::fail(e),
        }
    } else {
        None
    };
    if a.progress == ProgressMode::Jsonl {
        execute(&a, key.as_ref(), &cancel, &mut io::stdout())
    } else {
        execute(&a, key.as_ref(), &cancel, &mut io::stderr())
    }
}

/// `unlock ...` in the caller's process (the app): the key can only come
/// from `--key-file` (no terminal; standard input is the caller's).
pub fn run_with(args: &[String], cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    let a = match parse(args) {
        Ok(Some(a)) => a,
        Ok(None) => return Done::ok(HELP.to_string()),
        Err(e) => return usage(e),
    };
    let key = if keyed_sub(a.sub) {
        if a.key.key_file.is_none() {
            return Done::fail(
                "unlock: give the key with --key-file here (no prompt or standard input)",
            );
        }
        match read_key(&a.key, "") {
            Ok(k) => Some(k),
            Err(e) => return Done::fail(e),
        }
    } else {
        None
    };
    execute(&a, key.as_ref(), cancel, live)
}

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

/// What `unlock test` reports.
#[derive(Debug, Clone, Serialize)]
pub struct Tested {
    /// Where the volume starts in the image.
    pub offset: u64,
    /// What was unlocked.
    pub unlocked: Unlocked,
    /// Decrypted bytes that are unreadable.
    pub unreadable_bytes: u64,
    /// The file system found at the start of the decrypted volume.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_system: Option<&'static str>,
}

/// What `unlock export` reports.
#[derive(Debug, Clone, Serialize)]
pub struct Exported {
    /// The decrypted image.
    pub output: PathBuf,
    /// Its mapfile.
    pub mapfile: PathBuf,
    /// Bytes written.
    pub bytes: u64,
    /// Bytes that were unreadable (zero in the output, bad in the mapfile).
    pub unreadable_bytes: u64,
    /// What was unlocked.
    pub unlocked: Unlocked,
    /// Stopped before the end.
    pub cancelled: bool,
}

/// `unlock ...` with a key already read, a cancel check and a progress sink
/// (for the app and tests).
pub fn execute(
    a: &UnlockArgs,
    key: Option<&Key>,
    cancel: &dyn Fn() -> bool,
    live: &mut dyn Write,
) -> Done {
    let mut o = match crate::disk::open(&a.image, a.map.as_deref(), !a.no_map) {
        Ok(o) => o,
        Err(e) => return Done::fail(e),
    };
    let jsonl = a.progress == ProgressMode::Jsonl;
    let as_json = a.json || jsonl;
    match a.sub {
        Sub::Info => match info(&mut o, a.select) {
            Ok(found) => {
                if as_json {
                    return Done::ok(emit("unlock info", jsonl, &found));
                }
                Done::ok(info_text(&found))
            }
            Err(e) => Done::fail(e),
        },
        Sub::Test | Sub::Export => {
            let Some(key) = key else {
                return Done::fail("no key given");
            };
            let opts = match a.key.options() {
                Ok(x) => x,
                Err(e) => return usage(e),
            };
            let mut u = match open_volume(o, a.select, key, &opts) {
                Ok(u) => u,
                Err(e) => return Done::fail(e),
            };
            if a.sub == Sub::Test {
                let fs = drivesalvage_diskfs::probe_volume(&mut u.opened.img).map(|k| k.name());
                let t = Tested {
                    offset: u.offset,
                    unlocked: u.unlocked.clone(),
                    unreadable_bytes: u.opened.img.bad().total_below(u.opened.size),
                    file_system: fs,
                };
                if as_json {
                    return Done::ok(emit("unlock test", jsonl, &t));
                }
                let mut s = describe(&u);
                let _ = write!(
                    s,
                    "\ndecrypted size {}; file system inside: {}",
                    human_bytes(u.opened.size),
                    fs.unwrap_or("none recognised")
                );
                for n in &u.unlocked.notes {
                    let _ = write!(s, "\nnote: {n}");
                }
                return Done::ok(s);
            }
            let out = a.out.clone().unwrap_or_default();
            match export(&mut u, &out, a.force, a.progress, cancel, live) {
                Ok(r) => {
                    let code = if r.cancelled { 1 } else { 0 };
                    let text = if as_json {
                        emit("unlock export", jsonl, &r)
                    } else {
                        format!(
                            "{}\nwrote {} to {} (mapfile {}){}; {} unreadable\n\
                             {} holds the volume UNENCRYPTED: store it accordingly.",
                            describe(&u),
                            human_bytes(r.bytes),
                            r.output.display(),
                            r.mapfile.display(),
                            if r.cancelled { ", CANCELLED" } else { "" },
                            human_bytes(r.unreadable_bytes),
                            r.output.display()
                        )
                    };
                    Done {
                        out: text,
                        err: String::new(),
                        code,
                    }
                }
                Err(e) => Done::fail(e),
            }
        }
    }
}

fn info_text(found: &[Found]) -> String {
    if found.is_empty() {
        return "no LUKS or BitLocker header found. VeraCrypt and TrueCrypt volumes have no \
                recognisable header (they look like random data): try `drivesalvage unlock \
                test IMAGE` with the key."
            .into();
    }
    let mut s = String::new();
    for f in found {
        let i = &f.info;
        let _ = write!(s, "{} volume at byte {}", i.scheme.name(), f.offset);
        if let Some(n) = f.partition {
            let _ = write!(s, " (partition {n})");
        }
        s.push('\n');
        let mut line = |k: &str, v: String| {
            let _ = writeln!(s, "  {k:<12} {v}");
        };
        if let Some(u) = &i.uuid {
            line("uuid", u.clone());
        }
        if let Some(l) = &i.label {
            line("label", l.clone());
        }
        if let Some(c) = &i.cipher {
            line(
                "cipher",
                format!(
                    "{c}{}",
                    i.key_bits
                        .map(|b| format!(", {b}-bit key"))
                        .unwrap_or_default()
                ),
            );
        }
        if let Some(ss) = i.sector_size {
            line("sector size", format!("{ss} bytes"));
        }
        if let (Some(o), Some(n)) = (i.data_offset, i.data_size) {
            line("data", format!("{} from byte {o}", human_bytes(n)));
        }
        for h in &i.headers {
            line(
                "header",
                format!(
                    "{} at byte {}: {}{}",
                    h.name,
                    h.offset,
                    h.state,
                    h.seqid.map(|q| format!(" (seqid {q})")).unwrap_or_default()
                ),
            );
        }
        for k in &i.keyslots {
            line(
                "key slot",
                format!(
                    "{}: {} ({}){}",
                    k.id,
                    k.state,
                    k.kind,
                    k.kdf
                        .as_deref()
                        .map(|d| format!(", {d}"))
                        .unwrap_or_default()
                ),
            );
        }
        for n in &i.notes {
            line("note", n.clone());
        }
    }
    s
}

/// Write the decrypted volume of `u` to `out` plus `out.map`.
pub fn export(
    u: &mut UnlockedImage,
    out: &Path,
    force: bool,
    progress: ProgressMode,
    cancel: &dyn Fn() -> bool,
    live: &mut dyn Write,
) -> Result<Exported, String> {
    let mut map_path = out.as_os_str().to_owned();
    map_path.push(".map");
    let map_path = PathBuf::from(map_path);
    let create = |p: &Path| -> Result<File, String> {
        let r = if force {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(p)
        } else {
            OpenOptions::new().write(true).create_new(true).open(p)
        };
        r.map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                format!("{} exists (use --force to replace it)", p.display())
            } else {
                format!("cannot create {}: {e}", p.display())
            }
        })
    };
    let size = u.opened.size;
    let bad = u.opened.img.bad().clone();
    let mut f = create(out)?;
    let inner = u.opened.img.inner_mut();
    inner
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("cannot read the decrypted volume: {e}"))?;
    let mut buf = vec![0u8; 4 << 20];
    let mut done = 0u64;
    let mut cancelled = false;
    let mut last_pct = u64::MAX;
    while done < size {
        if cancel() {
            cancelled = true;
            break;
        }
        let n = (size - done).min(buf.len() as u64) as usize;
        inner
            .read_exact(&mut buf[..n])
            .map_err(|e| format!("cannot read the decrypted volume at byte {done}: {e}"))?;
        f.write_all(&buf[..n])
            .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
        done += n as u64;
        let pct = done * 100 / size.max(1);
        if pct != last_pct {
            last_pct = pct;
            let _ = match progress {
                ProgressMode::Text if pct % 5 == 0 => writeln!(
                    live,
                    "unlock export: {} of {} ({pct}%)",
                    human_bytes(done),
                    human_bytes(size)
                ),
                ProgressMode::Jsonl => writeln!(
                    live,
                    "{}",
                    serde_json::json!({"type": "progress", "command": "unlock export",
                                       "done": done, "total": size})
                ),
                _ => Ok(()),
            };
        }
    }
    f.sync_all()
        .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    let map = mapfile_for(&bad, done, size);
    let mut mf = create(&map_path)?;
    mf.write_all(map.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", map_path.display()))?;
    Ok(Exported {
        output: out.to_path_buf(),
        mapfile: map_path,
        bytes: done,
        unreadable_bytes: bad.total_below(done),
        unlocked: u.unlocked.clone(),
        cancelled,
    })
}

/// A ddrescue mapfile for a decrypted image of `size` bytes whose first
/// `done` were written: `bad` and anything not written are `-`.
pub fn mapfile_for(bad: &BadRanges, done: u64, size: u64) -> String {
    let mut blocks = Vec::new();
    let mut push = |pos: u64, end: u64, status: BlockStatus| {
        if end > pos {
            blocks.push(Block {
                pos,
                size: end - pos,
                status,
            });
        }
    };
    let mut p = 0;
    for r in bad.intersect(0, done) {
        push(p, r.start, BlockStatus::Finished);
        push(r.start, r.end, BlockStatus::BadSector);
        p = r.end;
    }
    push(p, done, BlockStatus::Finished);
    push(done, size, BlockStatus::NonTried);
    if blocks.is_empty() {
        blocks.push(Block {
            pos: 0,
            size: 1,
            status: BlockStatus::NonTried,
        });
    }
    let current = CurrentStatus {
        pos: 0,
        phase: Phase::Finished,
        pass: None,
    };
    match Mapfile::from_blocks(current, blocks) {
        Ok(mut m) => {
            m.comments = vec![format!(
                "# Mapfile. Created by {TOOL} {VERSION} (unlock export: decrypted volume)"
            )];
            m.to_canonical_string()
        }
        Err(e) => format!("# invalid mapfile: {e}\n"),
    }
}

#[cfg(test)]
mod tests;
