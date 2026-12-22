// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage audio names`: album and track names from MusicBrainz
//! (opt-in; docs/AUDIO.md, "Names from MusicBrainz"), and `audio rip
//! --names`.
//!
//! Provenance: original code over `drivesalvage_audio::{discid,
//! musicbrainz}` and the disc library (`drivesalvage-archive`).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use drivesalvage_archive::model::DiscRecord;
use drivesalvage_archive::Library;
use drivesalvage_audio::discid::Toc;
use drivesalvage_audio::musicbrainz::{Client, Names};
use serde_json::json;

use crate::{to_json, Done, TOOL, VERSION};

/// Where a library disc's names are kept.
pub const NAMES_FILE: &str = "musicbrainz.json";

pub const HELP: &str = "\
drivesalvage audio names: album and track names from MusicBrainz (online)

    drivesalvage audio names <DEVICE> [OPTIONS]
    drivesalvage audio names --toc 'FIRST LAST LEADOUT OFFSET...' [OPTIONS]
    drivesalvage audio names --library LIB --disc ID [--save] [OPTIONS]
    drivesalvage audio names --library LIB --review [--json]

Looks the audio CD up in MusicBrainz by its disc ID (and its TOC, for a
fuzzy match). Only the disc ID and the track offsets are sent. Nothing is
looked up unless you run this command, or rip with `audio rip --names`.

Options:
    --release N|MBID  choose a match (its number in the list, or its release ID);
                      with one match it is chosen without asking
    --cover           also fetch the front cover from the Cover Art Archive
    --save            (library) keep the names in the disc folder
                      (musicbrainz.json, cover.jpg); several matches and no
                      --release are kept as \"needs a name\" for later
    -o FILE           keep the names in FILE (a new file)
    --force           replace names that were chosen before
    --review          list the library discs that still need a name
    --server URL, --cover-server URL   other servers (a mirror)
    --timeout S       SCSI command timeout for DEVICE (default 30)
    --json";

#[derive(Debug, Clone, Default)]
struct Args {
    device: Option<PathBuf>,
    toc: Option<String>,
    library: Option<PathBuf>,
    disc: Option<String>,
    release: Option<String>,
    cover: bool,
    save: bool,
    out: Option<PathBuf>,
    force: bool,
    review: bool,
    server: Option<String>,
    cover_server: Option<String>,
    timeout_s: u32,
    json: bool,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

fn parse(args: &[String]) -> Result<Option<Args>, String> {
    let mut a = Args {
        timeout_s: 30,
        ..Default::default()
    };
    let mut it = args.iter();
    while let Some(w) = it.next() {
        let mut val = |f: &str| it.next().cloned().ok_or(format!("{f} needs a value"));
        match w.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => a.json = true,
            "--toc" => a.toc = Some(val("--toc")?),
            "--library" => a.library = Some(PathBuf::from(val("--library")?)),
            "--disc" => a.disc = Some(val("--disc")?),
            "--release" => a.release = Some(val("--release")?),
            "--cover" => a.cover = true,
            "--save" => a.save = true,
            "-o" | "--output" => a.out = Some(PathBuf::from(val("-o")?)),
            "--force" => a.force = true,
            "--review" => a.review = true,
            "--server" => a.server = Some(val("--server")?),
            "--cover-server" => a.cover_server = Some(val("--cover-server")?),
            "--timeout" => {
                let v = val("--timeout")?;
                a.timeout_s = v.parse().map_err(|_| format!("--timeout: '{v}'"))?;
            }
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            s if a.device.is_none() => a.device = Some(PathBuf::from(s)),
            s => return Err(format!("unexpected '{s}'")),
        }
    }
    let sources = [a.device.is_some(), a.toc.is_some(), a.library.is_some()]
        .iter()
        .filter(|x| **x)
        .count();
    if sources == 0 {
        return Ok(None);
    }
    if sources > 1 {
        return Err("give one of DEVICE, --toc or --library".into());
    }
    if a.library.is_some() && !a.review && a.disc.is_none() {
        return Err("--library needs --disc ID (or --review)".into());
    }
    if a.save && a.library.is_none() {
        return Err("--save keeps names in a library disc folder; use -o FILE otherwise".into());
    }
    Ok(Some(a))
}

fn client(a: &Args) -> Client {
    let mut c = Client::default();
    if let Some(s) = &a.server {
        c.server = s.clone();
    }
    if let Some(s) = &a.cover_server {
        c.cover_server = s.clone();
    }
    c
}

/// The TOC of an archived audio disc, from its record.
pub fn toc_of_record(r: &DiscRecord) -> Result<Toc, String> {
    let tracks: Vec<(u8, i64, bool, u8)> = r
        .tracks
        .iter()
        .map(|t| (t.number, t.start, !t.data, t.session))
        .collect();
    let last_audio = r.tracks.iter().filter(|t| !t.data).max_by_key(|t| t.number);
    let leadout = last_audio
        .and_then(|t| r.sessions.iter().find(|s| s.number == t.session))
        .map(|s| s.end)
        .unwrap_or(r.sectors as i64);
    Toc::from_tracks(&tracks, leadout).map_err(|e| format!("disc {}: {e}", r.id))
}

/// The names kept for a library disc, if any.
pub fn names_of(folder: &Path) -> Option<Names> {
    let b = std::fs::read(folder.join(NAMES_FILE)).ok()?;
    serde_json::from_slice(&b).ok()
}

/// Library discs whose names are waiting for a choice.
pub fn needs_a_name(lib: &Library) -> Result<Vec<(DiscRecord, Names)>, String> {
    Ok(lib
        .records()?
        .into_iter()
        .filter_map(|(f, r)| {
            names_of(&f)
                .filter(|n| n.status == "needs-a-name")
                .map(|n| (r, n))
        })
        .collect())
}

/// Looks a library disc up and keeps the result in its folder
/// (`musicbrainz.json`, and `cover.jpg`/`cover.png` with `cover`). Several
/// matches without `choice` are kept as `needs-a-name` for review. Names
/// chosen earlier are replaced only with `force`. The hook for a batch: call
/// it after an audio CD is archived when the user switched names on.
pub fn name_library_disc(
    lib: &Library,
    id: &str,
    c: &Client,
    choice: Option<&str>,
    cover: bool,
    force: bool,
) -> Result<Names, String> {
    let (folder, r) = lib.find(id)?;
    if let Some(old) = names_of(&folder) {
        if old.status == "named" && !force {
            return Err(format!(
                "disc {} already has names ({}); add --force to replace them",
                r.id,
                old.release
                    .as_ref()
                    .map(|x| x.summary())
                    .unwrap_or_default()
            ));
        }
    }
    let toc = toc_of_record(&r)?;
    let lookup = c.lookup(&toc)?;
    let mut n = Names::from_lookup(&lookup, choice, drivesalvage_archive::clock::now_rfc3339())?;
    if cover {
        fetch_cover(c, &mut n, &folder)?;
    }
    drivesalvage_archive::fsutil::write_json(&folder.join(NAMES_FILE), &n)?;
    Ok(n)
}

fn fetch_cover(c: &Client, n: &mut Names, dir: &Path) -> Result<(), String> {
    let Some(rel) = n.release.as_ref().filter(|r| !r.id.is_empty()) else {
        return Ok(());
    };
    if let Some(img) = c.front_cover(&rel.id)? {
        let name = if img.starts_with(b"\x89PNG") {
            "cover.png"
        } else {
            "cover.jpg"
        };
        drivesalvage_archive::fsutil::write_atomic(&dir.join(name), &img)?;
        n.cover = Some(name.into());
    }
    Ok(())
}

/// `audio rip --names`: runs [`after_rip`] and reports it in the rip's
/// output (a `musicbrainz` member in `--json`, a line otherwise, an event in
/// the live JSON Lines). A failed lookup does not fail the rip.
pub fn add_to_rip(
    mut d: Done,
    device: &Path,
    dir: &Path,
    name: &str,
    timeout_s: u32,
    json: bool,
    live: &mut dyn std::io::Write,
) -> Done {
    let r = after_rip(device, dir, name, timeout_s);
    let v = match &r {
        Ok((p, n)) => {
            json!({"status": n.status, "file": p, "release": n.release.as_ref().map(|r| r.summary())})
        }
        Err(e) => json!({"status": "error", "error": e}),
    };
    let _ = writeln!(
        live,
        "{}",
        json!({"type": "event", "event": "musicbrainz", "result": v})
    );
    if json {
        if let Ok(mut o) = serde_json::from_str::<serde_json::Value>(&d.out) {
            o["musicbrainz"] = v;
            d.out = to_json(&o);
        }
    } else {
        let line = match &r {
            Ok((p, n)) => match &n.release {
                Some(rel) => format!("Names: {} ({})", rel.summary(), p.display()),
                None if n.status == "needs-a-name" => format!(
                    "Names: {} matches in MusicBrainz; choose one with `audio names {} --release N`",
                    n.candidates.len(),
                    device.display()
                ),
                None => "Names: the disc is not in MusicBrainz".into(),
            },
            Err(e) => format!("Names: the lookup failed: {e}"),
        };
        d.out = format!("{}\n{line}", d.out.trim_end());
    }
    d
}

/// The TOC of the disc in a drive.
#[cfg(target_os = "linux")]
fn toc_of_device(path: &Path, timeout_s: u32) -> Result<Toc, String> {
    let mut d = crate::optical::open_device(path, timeout_s)?;
    let o = drivesalvage_audio::DiscOptions {
        pregaps: false,
        subchannel: false,
        cdtext: false,
    };
    let info = drivesalvage_audio::read_disc(&mut d, o)?;
    Toc::from_disc(&info)
}

#[cfg(not(target_os = "linux"))]
fn toc_of_device(path: &Path, _: u32) -> Result<Toc, String> {
    Err(format!(
        "{}: device access is only implemented on Linux",
        path.display()
    ))
}

fn human(n: &Names, saved: Option<&Path>) -> String {
    let mut s = format!("Disc ID {} ", n.disc_id);
    match n.status.as_str() {
        "not-found" => s.push_str("is not in MusicBrainz.\n"),
        "needs-a-name" => {
            let _ = writeln!(s, "matches {} releases:", n.candidates.len());
            for (i, r) in n.candidates.iter().enumerate() {
                let _ = writeln!(s, "  {:>2}. {}  [{}]", i + 1, r.summary(), r.id);
            }
            s.push_str("Choose one with --release N.\n");
        }
        _ => {
            if let Some(r) = &n.release {
                let _ = writeln!(s, "\n{}", r.summary());
                for t in &r.tracks {
                    let len = t
                        .length_ms
                        .map(|ms| format!("  {}:{:02}", ms / 60000, ms / 1000 % 60))
                        .unwrap_or_default();
                    let artist = if t.artist != r.artist && !t.artist.is_empty() {
                        format!(" ({})", t.artist)
                    } else {
                        String::new()
                    };
                    let _ = writeln!(s, "  {:>2}  {}{artist}{len}", t.number, t.title);
                }
            }
        }
    }
    if let Some(c) = &n.cover {
        let _ = writeln!(s, "Cover: {c}");
    }
    if let Some(p) = saved {
        let _ = writeln!(s, "Saved in {}", p.display());
    }
    s
}

fn envelope(result: serde_json::Value) -> String {
    to_json(&json!({"tool": TOOL, "version": VERSION, "command": "audio names", "result": result}))
}

/// `audio names ...` (the words after `names`).
pub fn run(args: &[String]) -> Done {
    let a = match parse(args) {
        Ok(Some(a)) => a,
        Ok(None) => return Done::ok(HELP.into()),
        Err(e) => return usage(e),
    };
    match execute(&a) {
        Ok(d) => d,
        Err(e) => Done::fail(e),
    }
}

fn execute(a: &Args) -> Result<Done, String> {
    let c = client(a);
    if let Some(lib) = &a.library {
        let l = Library::open(lib, false)?;
        if a.review {
            let v = needs_a_name(&l)?;
            if a.json {
                let rows: Vec<_> = v
                    .iter()
                    .map(|(r, n)| json!({"disc": r.id, "label": r.label, "names": n}))
                    .collect();
                return Ok(Done::ok(envelope(json!(rows))));
            }
            if v.is_empty() {
                return Ok(Done::ok("No disc is waiting for a name.".into()));
            }
            let mut s = String::new();
            for (r, n) in &v {
                let _ = writeln!(s, "{} ({}): {} matches", r.id, r.label, n.candidates.len());
                for (i, x) in n.candidates.iter().enumerate() {
                    let _ = writeln!(s, "  {:>2}. {}", i + 1, x.summary());
                }
            }
            s.push_str("Choose with: audio names --library LIB --disc ID --release N --save");
            return Ok(Done::ok(s));
        }
        let id = a.disc.as_deref().unwrap_or_default();
        let n = if a.save {
            name_library_disc(&l, id, &c, a.release.as_deref(), a.cover, a.force)?
        } else {
            let (_, r) = l.find(id)?;
            let lookup = c.lookup(&toc_of_record(&r)?)?;
            Names::from_lookup(
                &lookup,
                a.release.as_deref(),
                drivesalvage_archive::clock::now_rfc3339(),
            )?
        };
        let saved = a
            .save
            .then(|| l.find(id).map(|(f, _)| f.join(NAMES_FILE)).ok())
            .flatten();
        return Ok(Done::ok(if a.json {
            envelope(json!(n))
        } else {
            human(&n, saved.as_deref())
        }));
    }
    let toc = match (&a.toc, &a.device) {
        (Some(t), _) => Toc::parse(t)?,
        (None, Some(d)) => toc_of_device(d, a.timeout_s)?,
        _ => unreachable!("parse checks the source"),
    };
    if let Some(out) = a.out.as_ref().filter(|o| o.exists() && !a.force) {
        return Err(format!(
            "{} exists; add --force to replace it",
            out.display()
        ));
    }
    let lookup = c.lookup(&toc)?;
    let mut n = Names::from_lookup(
        &lookup,
        a.release.as_deref(),
        drivesalvage_archive::clock::now_rfc3339(),
    )?;
    if let Some(out) = &a.out {
        if a.cover {
            if let Some(dir) = out.parent() {
                fetch_cover(
                    &c,
                    &mut n,
                    if dir.as_os_str().is_empty() {
                        Path::new(".")
                    } else {
                        dir
                    },
                )?;
            }
        }
        drivesalvage_archive::fsutil::write_json(out, &n)?;
    }
    Ok(Done::ok(if a.json {
        envelope(json!(n))
    } else {
        human(&n, a.out.as_deref())
    }))
}

/// Removes `--names` from `audio rip` arguments; true when it was there.
pub fn take_names_flag(args: &[String]) -> (Vec<String>, bool) {
    let on = args.first().map(String::as_str) == Some("rip") && args.iter().any(|a| a == "--names");
    (
        args.iter()
            .filter(|a| !on || *a != "--names")
            .cloned()
            .collect(),
        on,
    )
}

/// After `audio rip --names`: looks the ripped disc up and writes
/// `NAME.names.json` next to the rip (several matches: `needs-a-name`).
/// Returns a line for the rip's output.
pub fn after_rip(
    device: &Path,
    dir: &Path,
    name: &str,
    timeout_s: u32,
) -> Result<(PathBuf, Names), String> {
    let toc = toc_of_device(device, timeout_s)?;
    let lookup = Client::default().lookup(&toc)?;
    let n = Names::from_lookup(&lookup, None, drivesalvage_archive::clock::now_rfc3339())?;
    let p = dir.join(format!("{name}.names.json"));
    drivesalvage_archive::fsutil::write_json(&p, &n)?;
    Ok((p, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(a: &[&str]) -> Vec<String> {
        a.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_rules_and_flag() {
        assert!(parse(&s(&[])).unwrap().is_none());
        assert!(parse(&s(&["/dev/sr0", "--toc", "1 1 300 150"])).is_err());
        assert!(parse(&s(&["--library", "L"])).is_err());
        assert!(parse(&s(&["--toc", "1 1 300 150", "--save"])).is_err());
        assert!(parse(&s(&["--library", "L", "--review"]))
            .unwrap()
            .is_some());
        let (a, on) = take_names_flag(&s(&["rip", "/dev/sr0", "--names", "-o", "d"]));
        assert!(on);
        assert_eq!(a, s(&["rip", "/dev/sr0", "-o", "d"]));
        assert!(!take_names_flag(&s(&["info", "--names"])).1);
    }

    #[test]
    fn toc_from_a_library_record() {
        use drivesalvage_archive::fingerprint::{Fingerprint, TocTrack};
        use drivesalvage_archive::model::{Damage, Session, State, FORMAT};
        let tracks: Vec<TocTrack> = [0i64, 15213, 32164, 46442, 63264, 80339]
            .iter()
            .enumerate()
            .map(|(i, s)| TocTrack {
                number: i as u8 + 1,
                session: 1,
                start: *s,
                data: false,
            })
            .collect();
        let fp = Fingerprint::new("cd", 95312, &tracks, &[95312], None, None);
        let r = DiscRecord {
            format: FORMAT,
            id: "x".into(),
            fingerprint: fp,
            label: "CD".into(),
            title: None,
            notes: None,
            protection: None,
            medium: "cd".into(),
            profile: None,
            content: "audio".into(),
            sectors: 95312,
            sector_size: 2352,
            size_bytes: 0,
            sessions: vec![Session {
                number: 1,
                start: 0,
                end: 95312,
            }],
            tracks,
            volume: None,
            archived: String::new(),
            updated: String::new(),
            drives: vec![],
            state: State::Complete,
            verdict: String::new(),
            damage: Damage::default(),
            runs: 1,
            read_seconds: 0.0,
            copy_of: None,
            export: None,
            image: None,
            image_sha256: None,
        };
        assert_eq!(
            toc_of_record(&r).unwrap().disc_id(),
            "49HHV7Eb8UKF3aQiNmu1GR8vKTY-"
        );
    }

    #[test]
    fn lookup_by_toc_from_a_local_server() {
        use std::io::{Read, Write};
        let toc = Toc::parse("1 2 20150 150 10150").unwrap();
        let id = toc.disc_id();
        let body = json!({"id": id, "releases": [{"id": "aaaa-bbbb", "title": "Album",
            "artist-credit": [{"name": "Artist"}],
            "media": [{"position": 1, "discs": [{"id": id}],
                "tracks": [{"position": 1, "title": "First", "length": 61000}, {"position": 2, "title": "Second"}]}]}]})
        .to_string();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 4096];
            let _ = c.read(&mut b).unwrap();
            c.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        });
        let t = crate::testutil::TempDir::new("mbnames");
        let out = t.join("names.json");
        let d = run(&s(&[
            "--toc",
            "1 2 20150 150 10150",
            "--server",
            &format!("http://127.0.0.1:{port}"),
            "-o",
            out.to_str().unwrap(),
        ]));
        h.join().unwrap();
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(
            d.out.contains("Artist - Album") && d.out.contains("1  First  1:01"),
            "{}",
            d.out
        );
        let n: Names = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(n.status, "named");
        // The file exists now: refused without --force (no lookup made).
        let d = run(&s(&[
            "--toc",
            "1 2 20150 150 10150",
            "--server",
            "http://127.0.0.1:1",
            "-o",
            out.to_str().unwrap(),
        ]));
        assert_eq!(d.code, 1);
        assert!(d.err.contains("exists"), "{}", d.err);
    }
}
