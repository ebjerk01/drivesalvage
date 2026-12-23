// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests of `drivesalvage backup` on generated folders.

use super::*;
use crate::testutil::TempDir;

fn s(a: &[&str]) -> Vec<String> {
    a.iter().map(|x| x.to_string()).collect()
}

fn ok(a: &[&str]) -> Done {
    let d = run_with(&s(a), &|| false, &mut Vec::new());
    assert_eq!(d.code, 0, "{a:?}: {} {}", d.out, d.err);
    d
}

fn json(a: &[&str]) -> Value {
    let mut v = s(a);
    v.push("--json".into());
    let d = run_with(&v, &|| false, &mut Vec::new());
    serde_json::from_str(&d.out).unwrap_or_else(|e| panic!("{a:?}: {e}: {} {}", d.out, d.err))
}

#[test]
fn commands_end_to_end() {
    let t = TempDir::new("fbackup");
    let src = t.join("photos");
    std::fs::create_dir_all(src.join("2026")).unwrap();
    std::fs::write(src.join("2026/a.jpg"), vec![1u8; 300_000]).unwrap();
    std::fs::write(src.join("notes.txt"), b"hello").unwrap();
    std::fs::write(src.join("skip.tmp"), b"x").unwrap();
    let repo = t.join("repo");
    let (r, p) = (repo.to_str().unwrap(), src.to_str().unwrap());
    let v = json(&["init", r, "--parity", "low", "--chunk-size", "64K"]);
    assert_eq!(v["command"], "backup init");
    assert_eq!(v["result"]["config"]["parity"]["roots"], 16);
    // A second init of the same folder is refused.
    let d = run_with(&s(&["init", r]), &|| false, &mut Vec::new());
    assert_eq!(d.code, 1);
    // Run with progress as JSON Lines.
    let mut live = Vec::new();
    let d = run_with(
        &s(&[
            "run",
            r,
            p,
            "--exclude",
            "*.tmp",
            "--progress",
            "jsonl",
            "--json",
        ]),
        &|| false,
        &mut live,
    );
    assert_eq!(d.code, 0, "{}", d.err);
    let v: Value = serde_json::from_str(&d.out).unwrap();
    assert_eq!(v["result"]["stats"]["files"], 2);
    let first = v["result"]["short_id"].as_str().unwrap().to_owned();
    let lines = String::from_utf8(live).unwrap();
    assert!(lines
        .lines()
        .all(|l| serde_json::from_str::<Value>(l).is_ok()));
    assert!(lines.contains("\"progress\""));
    std::fs::write(src.join("notes.txt"), b"hello again").unwrap();
    ok(&["run", r, p]);
    let v = json(&["list", r]);
    assert_eq!(v["result"]["snapshots"].as_array().unwrap().len(), 2);
    let d = ok(&["ls", r, "latest", "-r", "-l"]);
    assert!(d.out.contains("photos/2026/a.jpg"), "{}", d.out);
    assert!(
        d.out.contains("skip.tmp"),
        "the second run had no --exclude"
    );
    let d = ok(&["ls", r, &first, "-r"]);
    assert!(!d.out.contains("skip.tmp"), "{}", d.out);
    let v = json(&["diff", r, &first, "latest"]);
    assert_eq!(v["result"]["diff"]["modified"], 1);
    let mut out = Vec::new();
    let d = cat(&s(&[r, "latest", "photos/notes.txt"]), &mut out);
    assert_eq!(d.code, 0);
    assert_eq!(out, b"hello again");
    // Restore into a new folder; an existing one needs --force.
    let dest = t.join("restored");
    let v = json(&["restore", r, &first, "-o", dest.to_str().unwrap()]);
    assert_eq!(v["result"]["report"]["files_intact"], 2);
    assert_eq!(
        std::fs::read(dest.join("photos/notes.txt")).unwrap(),
        b"hello"
    );
    let d = run_with(
        &s(&["restore", r, "latest", "-o", dest.to_str().unwrap()]),
        &|| false,
        &mut Vec::new(),
    );
    assert_eq!(d.code, 1);
    assert!(d.err.contains("--force"), "{}", d.err);
    let v = json(&["verify", r, "--full"]);
    assert_eq!(v["result"]["problems"].as_array().unwrap().len(), 0);
    let d = ok(&["info", r]);
    assert!(d.out.contains("2 snapshot(s)"), "{}", d.out);
    let v = json(&["prune", r, "--keep-last", "1", "--dry-run"]);
    assert_eq!(v["result"]["snapshots_removed"], 1);
    assert_eq!(
        json(&["list", r])["result"]["snapshots"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    ok(&["prune", r, "--keep-last", "1"]);
    assert_eq!(
        json(&["list", r])["result"]["snapshots"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // Usage errors exit 2.
    for bad in [
        &["run", r][..],
        &["prune", r],
        &["restore", r, "latest"],
        &["frobnicate"],
        &["init", r, "--parity", "lots"],
        &["run", r, p, "--exclude", "[x"],
    ] {
        let d = run_with(&s(bad), &|| false, &mut Vec::new());
        assert_eq!(d.code, 2, "{bad:?}: {}", d.err);
    }
    // Not a repository: an actionable error.
    let d = run_with(&s(&["list", p]), &|| false, &mut Vec::new());
    assert_eq!(d.code, 1);
    assert!(d.err.contains("backup init"), "{}", d.err);
    assert!(run_with(&s(&["--help"]), &|| false, &mut Vec::new())
        .out
        .contains("schedule install"));
}

#[test]
fn parsing_helpers() {
    assert_eq!(size("64K").unwrap(), 65536);
    assert_eq!(size("1MiB").unwrap(), 1 << 20);
    assert!(size("lots").is_err());
    assert_eq!(parity("none").unwrap(), None);
    assert_eq!(parity("normal").unwrap(), Some(32));
    let w = words(
        &s(&[
            "a",
            "--keep-daily=7",
            "--keep-within",
            "30d",
            "-r",
            "--",
            "--x",
        ]),
        &["--recursive"],
        &KEEP,
    )
    .unwrap();
    assert_eq!(w.pos, vec!["a", "--x"]);
    assert!(w.has("--recursive"));
    let p = policy(&w).unwrap();
    assert_eq!((p.daily, p.within_days), (7, Some(30)));
    assert!(words(&s(&["--nope"]), &[], &[]).is_err());
    assert_eq!(
        mode_string(drivesalvage_fbackup::tree::NodeKind::Dir, 0o755),
        "drwxr-xr-x"
    );
}
