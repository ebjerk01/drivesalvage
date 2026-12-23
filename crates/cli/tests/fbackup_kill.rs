// SPDX-License-Identifier: GPL-3.0-or-later
//! A `backup run` killed with SIGKILL in the middle of writing packs must
//! leave every earlier snapshot intact and the repository verifiable; the
//! next run completes normally.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_drivesalvage")
}

fn ds(args: &[&str]) -> (i32, String, String) {
    let o = Command::new(exe())
        .args(args)
        .env(
            "XDG_CONFIG_HOME",
            std::env::temp_dir().join("ds-fbackup-kill-cfg"),
        )
        .output()
        .unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        out.extend_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    out.truncate(len);
    out
}

fn count_packs(repo: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = fs::read_dir(repo.join("packs")) {
        for d in rd.flatten() {
            if let Ok(rd2) = fs::read_dir(d.path()) {
                n += rd2
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "pack"))
                    .count();
            }
        }
    }
    n
}

fn tmp_files(repo: &Path) -> usize {
    fs::read_dir(repo.join("tmp")).map_or(0, |rd| rd.count())
}

#[test]
fn sigkill_mid_pack_leaves_earlier_snapshots_intact() {
    let base: PathBuf =
        std::env::temp_dir().join(format!("ds-fbackup-kill-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let small = base.join("small");
    let big = base.join("big");
    fs::create_dir_all(&small).unwrap();
    fs::create_dir_all(&big).unwrap();
    fs::write(small.join("a.txt"), b"the first snapshot").unwrap();
    fs::write(small.join("b.bin"), noise(1, 3_000_000)).unwrap();
    for i in 0..12u64 {
        fs::write(big.join(format!("f{i:02}")), noise(10 + i, 10_000_000)).unwrap();
    }
    let repo = base.join("repo");
    let r = repo.to_str().unwrap();
    assert_eq!(ds(&["backup", "init", r, "--parity", "low"]).0, 0);
    let (code, out, err) = ds(&["backup", "run", r, small.to_str().unwrap(), "--json"]);
    assert_eq!(code, 0, "{out} {err}");
    let first: serde_json::Value = serde_json::from_str(&out).unwrap();
    let first_id = first["result"]["snapshot"].as_str().unwrap().to_owned();

    // Start the big run and kill it once it has finished a pack and is
    // writing the next one.
    let mut child = Command::new(exe())
        .args([
            "backup",
            "run",
            r,
            big.to_str().unwrap(),
            "--progress",
            "none",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let t0 = Instant::now();
    let mut killed = false;
    while t0.elapsed() < Duration::from_secs(300) {
        if count_packs(&repo) >= 3 && tmp_files(&repo) > 0 {
            child.kill().unwrap(); // SIGKILL
            killed = true;
            break;
        }
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = child.wait();
    assert!(killed, "the run ended before it could be killed");
    eprintln!(
        "killed with {} pack(s) written and {} file(s) in tmp/",
        count_packs(&repo),
        tmp_files(&repo)
    );

    // Only the first snapshot exists, and it is intact.
    let (code, out, _) = ds(&["backup", "list", r, "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let snaps = v["result"]["snapshots"].as_array().unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0]["id"], first_id.as_str());
    let (code, out, err) = ds(&["backup", "verify", r, "--full", "--json"]);
    assert_eq!(code, 0, "{out} {err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(
        v["result"]["unindexed_packs"].as_u64().unwrap() >= 1,
        "{out}"
    );
    let dest = base.join("restored");
    let (code, _, err) = ds(&[
        "backup",
        "restore",
        r,
        &first_id[..12],
        "-o",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        fs::read(dest.join("small/b.bin")).unwrap(),
        noise(1, 3_000_000)
    );

    // The next run cleans up and completes. Packs are named by their
    // content, so the killed run's finished packs come out the same and
    // are simply indexed now.
    let (code, out, err) = ds(&["backup", "run", r, big.to_str().unwrap(), "--json"]);
    assert_eq!(code, 0, "{out} {err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v["result"]["tmp_cleaned"].as_u64().unwrap() >= 1, "{out}");
    assert_eq!(tmp_files(&repo), 0);
    let (code, out, _) = ds(&["backup", "prune", r, "--keep-last", "5", "--json"]);
    assert_eq!(code, 0, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["result"]["snapshots_kept"], 2, "{out}");
    let (code, out, err) = ds(&["backup", "verify", r, "--full", "--json"]);
    assert_eq!(code, 0, "{out} {err}");
    let dest2 = base.join("restored2");
    let (code, _, err) = ds(&[
        "backup",
        "restore",
        r,
        "latest",
        "-o",
        dest2.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{err}");
    for i in [0u64, 11] {
        assert_eq!(
            fs::read(dest2.join(format!("big/f{i:02}"))).unwrap(),
            noise(10 + i, 10_000_000)
        );
    }
    let _ = fs::remove_dir_all(&base);
}
