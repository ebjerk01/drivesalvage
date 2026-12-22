// SPDX-License-Identifier: GPL-3.0-or-later
//! `cd check`: walk a raw CD image of 2352-byte sectors (a BIN file) and classify
//! every sector with `drivesalvage-cdsector`.
//!
//! Provenance: original code over `drivesalvage-cdsector` (written from ECMA-130 and
//! MMC-6; see that crate's docs). Read-only: the image must be a regular file (a
//! device path is refused before it is opened) and is never written; repairs are
//! tried on a copy of each sector only, to count what is repairable.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use serde_json::json;

use drivesalvage_cdsector::{analyze, repair, Mode, RepairOutcome, SECTOR_SIZE};

use crate::args::Command;
use crate::files::regular_input;
use crate::{to_json, Done, TOOL, VERSION};

/// How many sector indexes of each problem kind are listed.
const LIST_LIMIT: usize = 32;

/// `cd check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckArgs {
    pub image: PathBuf,
    pub json: bool,
}

/// Parses the words after `cd`.
pub fn parse(args: &[String]) -> Result<Command, String> {
    let mut it = args.iter().map(String::as_str);
    match it.next() {
        Some("check") => {}
        Some("-h" | "--help") => return Ok(Command::Help),
        Some(s) => return Err(format!("cd: unknown subcommand '{s}' (expected check)")),
        None => return Err("cd: missing subcommand (check)".into()),
    }
    let (mut image, mut json, mut only_positional) = (None, false, false);
    for a in it {
        match a {
            "--" if !only_positional => only_positional = true,
            "-h" | "--help" if !only_positional => return Ok(Command::Help),
            "--json" if !only_positional => json = true,
            s if s.starts_with('-') && s.len() > 1 && !only_positional => {
                return Err(format!("cd check: unknown option '{s}'"))
            }
            s => {
                if image.replace(PathBuf::from(s)).is_some() {
                    return Err("cd check: too many arguments (expected <IMAGE>)".into());
                }
            }
        }
    }
    let image = image.ok_or("cd check: missing <IMAGE>")?;
    Ok(Command::CdCheck(CheckArgs { image, json }))
}

/// Per-image counts.
#[derive(Debug, Default, PartialEq, Eq)]
struct Summary {
    sectors: u64,
    by_mode: BTreeMap<&'static str, u64>,
    clean: u64,
    repairable: u64,
    unrepairable: u64,
    unverifiable: u64,
    trailing_bytes: u64,
    first_repairable: Vec<u64>,
    first_unrepairable: Vec<u64>,
}

fn note(list: &mut Vec<u64>, index: u64) {
    if list.len() < LIST_LIMIT {
        list.push(index);
    }
}

fn summarize(mut r: impl Read) -> io::Result<Summary> {
    let mut s = Summary::default();
    for m in Mode::ALL {
        s.by_mode.insert(m.name(), 0);
    }
    s.by_mode.insert("unknown", 0);
    let mut buf = [0u8; SECTOR_SIZE];
    loop {
        let mut filled = 0;
        while filled < SECTOR_SIZE {
            match r.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if filled < SECTOR_SIZE {
            s.trailing_bytes = filled as u64;
            return Ok(s);
        }
        let index = s.sectors;
        s.sectors += 1;
        let mode = analyze(&buf).mode;
        *s.by_mode
            .entry(mode.map_or("unknown", Mode::name))
            .or_default() += 1;
        // Repair a copy only: the image is read-only here.
        let mut copy = buf;
        match repair(&mut copy, None) {
            RepairOutcome::Clean => s.clean += 1,
            RepairOutcome::Repaired { .. } => {
                s.repairable += 1;
                note(&mut s.first_repairable, index);
            }
            RepairOutcome::Unrepairable { .. } => {
                s.unrepairable += 1;
                note(&mut s.first_unrepairable, index);
            }
            RepairOutcome::Unverifiable { .. } => s.unverifiable += 1,
        }
    }
}

fn render_text(path: &Path, s: &Summary) -> String {
    let mut out = format!("Image:                {}\n", path.display());
    out += &format!("Sectors:              {}\n", s.sectors);
    for (mode, n) in &s.by_mode {
        if *n > 0 {
            out += &format!("  {mode:<20}{n}\n");
        }
    }
    out += &format!("EDC/ECC good:         {}\n", s.clean);
    out += &format!("Repairable:           {}\n", s.repairable);
    out += &format!("Unrepairable:         {}\n", s.unrepairable);
    out += &format!(
        "Unverifiable:         {} (audio, Mode 2 formless, Form 2 without EDC)\n",
        s.unverifiable
    );
    if s.trailing_bytes > 0 {
        out += &format!(
            "Trailing bytes:       {} (not a whole 2352-byte sector)\n",
            s.trailing_bytes
        );
    }
    let list = |v: &[u64]| v.iter().map(u64::to_string).collect::<Vec<_>>().join(" ");
    if !s.first_unrepairable.is_empty() {
        out += &format!("First unrepairable:   {}\n", list(&s.first_unrepairable));
    }
    if !s.first_repairable.is_empty() {
        out += &format!("First repairable:     {}\n", list(&s.first_repairable));
    }
    out
}

fn render_json(path: &Path, s: &Summary) -> String {
    to_json(&json!({
        "tool": TOOL,
        "version": VERSION,
        "command": "cd check",
        "image": path.display().to_string(),
        "sector_size": SECTOR_SIZE,
        "sectors": s.sectors,
        "by_mode": s.by_mode,
        "clean": s.clean,
        "repairable": s.repairable,
        "unrepairable": s.unrepairable,
        "unverifiable": s.unverifiable,
        "trailing_bytes": s.trailing_bytes,
        "first_repairable": s.first_repairable,
        "first_unrepairable": s.first_unrepairable,
    }))
}

/// `cd check <IMAGE> [--json]`. Sector indexes count from the start of the file.
pub fn check(a: &CheckArgs) -> Done {
    if let Err(e) = regular_input("image", &a.image) {
        return Done::fail(e);
    }
    let file = match File::open(&a.image) {
        Ok(f) => f,
        Err(e) => return Done::fail(format!("cannot open image {}: {e}", a.image.display())),
    };
    match summarize(BufReader::with_capacity(SECTOR_SIZE * 64, file)) {
        Ok(s) if a.json => Done::ok(render_json(&a.image, &s)),
        Ok(s) => Done::ok(render_text(&a.image, &s)),
        Err(e) => Done::fail(format!("cannot read image {}: {e}", a.image.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use drivesalvage_cdsector::synth::{corrupt_random, random_sector, Rng};

    fn p(s: &[&str]) -> Result<Command, String> {
        parse(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn parses_cd_check() {
        assert_eq!(
            p(&["check", "disc.bin", "--json"]),
            Ok(Command::CdCheck(CheckArgs {
                image: "disc.bin".into(),
                json: true
            }))
        );
        assert_eq!(
            p(&["check", "--", "-odd.bin"]),
            Ok(Command::CdCheck(CheckArgs {
                image: "-odd.bin".into(),
                json: false
            }))
        );
        assert_eq!(p(&["--help"]), Ok(Command::Help));
        assert!(p(&[]).unwrap_err().contains("missing subcommand"));
        assert!(p(&["repair", "x"])
            .unwrap_err()
            .contains("unknown subcommand"));
        assert!(p(&["check"]).unwrap_err().contains("missing <IMAGE>"));
        assert!(p(&["check", "a", "b"]).unwrap_err().contains("too many"));
        assert!(p(&["check", "a", "--fix"])
            .unwrap_err()
            .contains("unknown option"));
    }

    #[test]
    fn checks_a_synthetic_image() {
        let mut rng = Rng::new(7);
        let mut image = Vec::new();
        // 0: clean Mode 1, 1: one error, 2: 400 errors, 3: Form 2, 4: audio.
        image.extend(random_sector(&mut rng, Mode::Mode1, 0));
        let mut s = random_sector(&mut rng, Mode::Mode1, 1);
        s[500] ^= 0xFF;
        image.extend(s);
        let mut s = random_sector(&mut rng, Mode::Mode1, 2);
        corrupt_random(&mut s, &mut rng, 400, 16..SECTOR_SIZE);
        image.extend(s);
        image.extend(random_sector(&mut rng, Mode::Mode2Form2, 3));
        let mut audio = [0u8; SECTOR_SIZE];
        rng.fill(&mut audio);
        image.extend(audio);
        image.extend([0u8; 100]);

        let tmp = TempDir::new("cd-check");
        let path = tmp.join("disc.raw");
        std::fs::write(&path, &image).unwrap();
        let before = std::fs::read(&path).unwrap();

        let done = check(&CheckArgs {
            image: path.clone(),
            json: true,
        });
        assert_eq!(done.code, 0, "{}", done.err);
        let v: serde_json::Value = serde_json::from_str(&done.out).unwrap();
        assert_eq!(v["command"], "cd check");
        assert_eq!(v["sectors"], 5);
        assert_eq!(v["by_mode"]["mode1"], 3);
        assert_eq!(v["by_mode"]["mode2_form2"], 1);
        assert_eq!(v["by_mode"]["unknown"], 1);
        assert_eq!(v["clean"], 2);
        assert_eq!(v["repairable"], 1);
        assert_eq!(v["unrepairable"], 1);
        assert_eq!(v["unverifiable"], 1);
        assert_eq!(v["trailing_bytes"], 100);
        assert_eq!(v["first_repairable"], json!([1]));
        assert_eq!(v["first_unrepairable"], json!([2]));

        let text = check(&CheckArgs {
            image: path.clone(),
            json: false,
        })
        .out;
        assert!(text.contains("Repairable:           1"), "{text}");
        assert!(text.contains("mode2_form2"), "{text}");
        // Never written.
        assert_eq!(std::fs::read(&path).unwrap(), before);

        let err = check(&CheckArgs {
            image: tmp.path().to_path_buf(),
            json: false,
        });
        assert_eq!(err.code, 1);
        assert!(err.err.contains("not a regular file"), "{}", err.err);
    }
}
