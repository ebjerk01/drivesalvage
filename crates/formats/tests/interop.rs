// SPDX-License-Identifier: GPL-3.0-or-later
//! Interoperability: images written by this crate must be read the same way by
//! independent tools, when installed: libcdio's `cd-info` (cue sheets), `isoinfo`
//! (ISO 9660 after a round trip through BIN/CUE and CloneCD) and `cdrdao`
//! (cue sheets). Ignored by default:
//! `cargo test -p drivesalvage-formats -- --ignored`. Images are built at test time
//! and never committed. A missing tool skips its test with a message.
//!
//! Provenance: our own tests; cd-info (libcdio), isoinfo and cdrdao are run as
//! black-box oracles.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use drivesalvage_cdsector::synth::{random_sector, Rng};
use drivesalvage_cdsector::Mode;
use drivesalvage_discfs::testkit::{build, noise, Spec, TestFile};
use drivesalvage_formats::{convert, open, ConvertOptions};

fn tool(name: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {name}"))
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run(cmd: &str, args: &[&str]) -> String {
    run_in(None, cmd, args)
}

/// Runs `cmd` (in `dir`, if given) and returns its output; fails on an error exit.
fn run_in(dir: Option<&Path>, cmd: &str, args: &[&str]) -> String {
    let mut c = Command::new(cmd);
    c.args(args);
    if let Some(d) = dir {
        c.current_dir(d);
    }
    let o = c.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(o.status.success(), "{cmd} {args:?} failed:\n{text}");
    text
}

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p =
            std::env::temp_dir().join(format!("ds-formats-interop-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    fn p(&self, n: &str) -> PathBuf {
        self.0.join(n)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// Mode 1 data (0..300), audio with a stored 2 s pregap (index 01 at 450), audio
/// with an unstored 1 s pregap (index 01 at 725); lead-out 825. Written by our
/// cue writer as a single BIN.
///
/// With `unstored_pregap` false, track 3's pregap is stored (INDEX 00) instead:
/// libcdio 2.2.0's image driver (cd-info) does not add an unstored PREGAP to the
/// addresses (observed: track 3 at 650, lead-out 750), while the CDRWIN meaning,
/// which this crate follows, puts those sectors on the disc.
fn mixed_cue(tmp: &Tmp, unstored_pregap: bool) -> PathBuf {
    let mut rng = Rng::new(1);
    let t1: Vec<u8> = (0..300)
        .flat_map(|l| random_sector(&mut rng, Mode::Mode1, l))
        .collect();
    fs::write(tmp.p("t1.bin"), t1).unwrap();
    fs::write(tmp.p("t2.bin"), noise(2, 350 * 2352)).unwrap();
    let (t3_len, t3) = if unstored_pregap {
        (100, "  PREGAP 00:01:00\n  INDEX 01 00:00:00\n")
    } else {
        (175, "  INDEX 00 00:00:00\n  INDEX 01 00:01:00\n")
    };
    fs::write(tmp.p("t3.bin"), noise(3, t3_len * 2352)).unwrap();
    fs::write(
        tmp.p("in.cue"),
        format!(
            "FILE \"t1.bin\" BINARY\n TRACK 01 MODE1/2352\n  INDEX 01 00:00:00\n\
             FILE \"t2.bin\" BINARY\n TRACK 02 AUDIO\n  FLAGS DCP\n  INDEX 00 00:00:00\n  \
             INDEX 01 00:02:00\nFILE \"t3.bin\" BINARY\n TRACK 03 AUDIO\n{t3}"
        ),
    )
    .unwrap();
    let out = tmp.p("our disc.cue");
    convert(
        &open(&tmp.p("in.cue")).unwrap(),
        &out,
        &ConvertOptions::default(),
    )
    .unwrap();
    out
}

#[test]
#[ignore = "needs cd-info (libcdio-utils); run with --ignored"]
fn cd_info_reads_our_cue_sheet() {
    if !tool("cd-info") {
        eprintln!("cd-info not installed; skipped");
        return;
    }
    let tmp = Tmp::new("cdinfo");
    let cue = mixed_cue(&tmp, false);
    let out = run(
        "cd-info",
        &[
            "--no-device-info",
            "--no-cddb",
            "--no-disc-mode",
            "--cue-file",
            s(&cue),
        ],
    );
    // Track list: LSNs of the starts (index 01) and the lead-out.
    for want in ["000000", "000450", "000725", "000825", "leadout"] {
        assert!(out.contains(want), "{want} missing:\n{out}");
    }
    assert!(out.contains("audio") && out.contains("data"), "{out}");
}

#[test]
#[ignore = "needs cdrdao; run with --ignored"]
fn cdrdao_reads_our_cue_sheet() {
    if !tool("cdrdao") {
        eprintln!("cdrdao not installed; skipped");
        return;
    }
    let tmp = Tmp::new("cdrdao");
    let cue = mixed_cue(&tmp, true);
    // cdrdao resolves FILE names relative to its working directory.
    let out = run_in(Some(&tmp.0), "cdrdao", &["show-toc", s(&cue)]);
    // cdrdao 1.2.x prints e.g. "TRACK  2  Mode AUDIO:", "START  00:06:00(   450)".
    for want in [
        "Mode MODE1_RAW",
        "Mode AUDIO",
        "COPY PERMITTED",
        "(   450)",
        "PREGAP 00:01:00(    75)",
        "(   725)",
        "(   825)",
    ] {
        assert!(out.contains(want), "{want} missing:\n{out}");
    }
}

#[test]
#[ignore = "needs isoinfo (genisoimage) and cd-info; run with --ignored"]
fn iso_survives_bin_cue_and_clonecd_round_trips() {
    if !tool("isoinfo") {
        eprintln!("isoinfo not installed; skipped");
        return;
    }
    let tmp = Tmp::new("isoinfo");
    let spec = Spec {
        files: vec![
            TestFile::new("readme.txt", noise(4, 1234)),
            TestFile::new("dir/data.bin", noise(5, 70_000)),
        ],
        volume_id: "DSFORMATS".into(),
        ..Spec::default()
    };
    let iso = build(&spec).image;
    fs::write(tmp.p("a.iso"), &iso).unwrap();
    let opts = ConvertOptions::default();
    convert(&open(&tmp.p("a.iso")).unwrap(), &tmp.p("b.cue"), &opts).unwrap();
    convert(&open(&tmp.p("b.cue")).unwrap(), &tmp.p("c.ccd"), &opts).unwrap();
    convert(&open(&tmp.p("c.ccd")).unwrap(), &tmp.p("d.iso"), &opts).unwrap();
    assert_eq!(fs::read(tmp.p("d.iso")).unwrap(), iso);
    let d = run("isoinfo", &["-d", "-i", s(&tmp.p("d.iso"))]);
    assert!(d.contains("DSFORMATS"), "{d}");
    let f = run("isoinfo", &["-f", "-i", s(&tmp.p("d.iso"))]);
    assert!(f.to_ascii_uppercase().contains("DATA.BIN"), "{f}");
    if tool("cd-info") {
        // libcdio reads the ISO 9660 volume through our raw Mode 1 BIN/CUE.
        let out = run(
            "cd-info",
            &[
                "--no-device-info",
                "--no-cddb",
                "--cue-file",
                s(&tmp.p("b.cue")),
            ],
        );
        assert!(out.contains("DSFORMATS"), "{out}");
    }
}
