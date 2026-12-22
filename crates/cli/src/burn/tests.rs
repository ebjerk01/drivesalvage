// SPDX-License-Identifier: GPL-3.0-or-later
//! `burn` argument handling, and the dry run / confirmed write library path
//! against the writable virtual recorder.
//!
//! Provenance: our own tests; generated data only.

use super::*;
use drivesalvage_burn::program::ProgramData;
use drivesalvage_vdrive::recorder::{BlankMedia, SharedRecorder, VirtualRecorder};

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

fn args(s: &str) -> BurnArgs {
    parse(&words(s)).unwrap().unwrap()
}

#[test]
fn parses_burn_info_blank_and_format() {
    let a = args("/dev/sr0 disc.cue --write --confirm X:CD-R --mode sao --multisession --speed 16x --no-verify --json");
    assert_eq!(a.device, PathBuf::from("/dev/sr0"));
    assert_eq!(a.source, Some(PathBuf::from("disc.cue")));
    assert!(a.write && !a.verify && a.json);
    assert_eq!((a.mode, a.close), (WriteMode::Sao, CloseMode::Multisession));
    assert_eq!(args("/dev/sr0 --info").action, Action::Info);
    assert_eq!(
        args("/dev/sr0 --blank full").action,
        Action::Blank { full: true }
    );
    assert_eq!(args("/dev/sr0 --format --erase").action, Action::Format);
    // Unknown flags are mastering options for a folder, with their values.
    let a = args("/dev/sr0 dir -J --volid NAME --udf 2.01");
    assert_eq!(a.master, words("-J --volid NAME --udf 2.01"));
    assert_eq!(parse(&words("--help")).unwrap(), None);
}

#[test]
fn rejects_what_makes_no_sense() {
    for bad in [
        "",
        "/dev/sr0",
        "/dev/sr0 a b",
        "/dev/sr0 --info --format",
        "/dev/sr0 x.iso --info",
        "/dev/sr0 --blank sometimes",
        "/dev/sr0 x.iso --mode fast",
        "/dev/sr0 x.iso --yes",
        "/dev/sr0 x.iso --json --progress jsonl",
        "/dev/sr0 x.iso --simulate --erase",
        "/dev/sr0 --info -J",
        "/dev/sr0 x.iso --append-at minus",
    ] {
        assert!(parse(&words(bad)).is_err(), "{bad}");
    }
}

#[test]
fn speeds() {
    assert_eq!(speed_kbps("max", Medium::CdR).unwrap(), None);
    assert_eq!(speed_kbps("8x", Medium::CdR).unwrap(), Some(1408));
    assert_eq!(speed_kbps("4x", Medium::BdR).unwrap(), Some(17_980));
    assert_eq!(speed_kbps("5540k", Medium::DvdPlusR).unwrap(), Some(5540));
    assert!(speed_kbps("fast", Medium::CdR).is_err());
    assert!(speed_kbps("0", Medium::CdR).is_err());
}

struct Gen;

impl ProgramData for Gen {
    fn block(
        &mut self,
        _t: usize,
        rel: i64,
        out: &mut [u8],
    ) -> Result<(), drivesalvage_burn::Error> {
        out.fill(rel as u8);
        Ok(())
    }
}

fn recorder(m: BlankMedia) -> SharedRecorder {
    let mut v = VirtualRecorder::with_blank(m);
    v.config_mut().busy_polls = 0;
    SharedRecorder::new(v)
}

#[test]
fn dry_run_then_confirmed_write_and_verify() {
    let rec = recorder(BlankMedia::DvdPlusR);
    let mut t = rec.transport();
    let a = args("/dev/sr9 src.iso --write");
    let prog = Program::single_data(500, "generated");
    let (p, plan) = check_on(&a, &mut t, Some(&prog)).unwrap();
    assert!(plan.is_some());
    assert_eq!(p.identity(), "VR0000000001:DVD+R");
    assert!(confirm(&p, "VR0000000001:DVD+RW").is_err());
    confirm(&p, " VR0000000001:DVD+R\n").unwrap();
    // The dry run sent no write command.
    assert!(rec.get().stats().write_commands == 0);
    let stop = AtomicBool::new(false);
    let mut r = Report::new(&a);
    let mut events = Vec::new();
    write_on(
        &a,
        &mut t,
        &p.identity(),
        Some(&prog),
        Some(&mut Gen),
        &stop,
        &mut |e| events.push(e),
        &mut r,
    )
    .unwrap();
    let v = r.verify.as_ref().unwrap();
    assert!(v.ok, "{v:?}");
    assert_eq!(exit_code(&a, &r), 0);
    assert!(r.result.as_deref().unwrap().contains("verified"));
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Phase {
            phase: "verify",
            ..
        }
    )));
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["outcome"]["completed"], true);
}

#[test]
fn a_changed_disc_is_not_written() {
    let rec = recorder(BlankMedia::CdR);
    let mut t = rec.transport();
    let a = args("/dev/sr9 src.iso --write");
    let prog = Program::single_data(400, "g");
    let stop = AtomicBool::new(false);
    let mut r = Report::new(&a);
    let e = write_on(
        &a,
        &mut t,
        "VR0000000001:CD-RW",
        Some(&prog),
        Some(&mut Gen),
        &stop,
        &mut |_| {},
        &mut r,
    )
    .unwrap_err();
    assert!(e.contains("changed"), "{e}");
    assert_eq!(rec.get().stats().write_commands, 0);
}

#[test]
fn blank_and_format_through_the_library_path() {
    let rec = recorder(BlankMedia::BdRe);
    let mut t = rec.transport();
    let a = args("/dev/sr9 --format --erase --write");
    let (p, _) = check_on(&a, &mut t, None).unwrap();
    let stop = AtomicBool::new(false);
    let mut r = Report::new(&a);
    write_on(
        &a,
        &mut t,
        &p.identity(),
        None,
        None,
        &stop,
        &mut |_| {},
        &mut r,
    )
    .unwrap();
    assert!(r.result.unwrap().starts_with("formatted"));
    let rec = recorder(BlankMedia::CdR);
    let mut t = rec.transport();
    let a = args("/dev/sr9 --blank quick --erase --write");
    assert!(check_on(&a, &mut t, None)
        .unwrap_err()
        .contains("cannot be blanked"));
}

#[cfg(unix)]
#[test]
fn a_source_on_the_target_is_detected() {
    let f = std::env::temp_dir().join(format!("ds-burn-cli-{}", std::process::id()));
    std::fs::write(&f, b"x").unwrap();
    assert!(on_target(&f, &f), "the same path");
    assert!(!on_target(&f, Path::new("/dev/null")));
    let _ = std::fs::remove_file(&f);
}

#[test]
fn offsets_and_reload() {
    let a = args("/dev/sr0 x.cue --write-offset -6 --read-offset 6");
    assert_eq!(a.write_offset, Some(OffsetArg::Samples(-6)));
    assert_eq!(a.read_offset, OffsetArg::Samples(6));
    let a = args("/dev/sr0 x.cue --write-offset=auto --simulate --reload");
    assert_eq!(a.write_offset, Some(OffsetArg::Auto));
    assert_eq!(a.read_offset, OffsetArg::Auto);
    assert!(a.reload);
    for bad in [
        "/dev/sr0 x.cue --write-offset 4000",
        "/dev/sr0 x.cue --write-offset six",
        "/dev/sr0 x.cue --reload",
    ] {
        assert!(parse(&words(bad)).is_err(), "{bad}");
    }
    // auto: the drive database. The virtual recorder is not in it.
    let r = SharedRecorder::new(VirtualRecorder::with_blank(BlankMedia::CdR));
    let mut t = r.transport();
    let p = probe::probe(&mut t).unwrap();
    let a = args("/dev/sr0 x.cue --write-offset auto");
    assert!(write_offset_for(&a, &p)
        .unwrap_err()
        .contains("no write offset"));
    let mut bw = p.clone();
    bw.vendor = "ASUS".into();
    bw.product = "BW-16D1HT".into();
    assert_eq!(write_offset_for(&a, &bw), Ok(-6));
    let (ro, wo, _) = db_offsets("ASUS", "BW-16D1HT").unwrap();
    assert_eq!((ro, wo), (Some(6), Some(-6)));
}
