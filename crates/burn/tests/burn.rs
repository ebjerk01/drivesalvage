// SPDX-License-Identifier: GPL-3.0-or-later
//! Every burn path against the writable virtual recorder, through the
//! allow-listed mock transport: CD TAO/SAO (data, audio, mixed mode,
//! CD-TEXT, catalog and ISRC), DVD-R incremental and disc at once, DVD+R
//! (DL), BD-R, DVD+RW, DVD-RAM, BD-RE, blanking, formatting, simulation,
//! multisession, cancellation, injected faults and refusals; then the
//! read-back verification, including files mapped from bad blocks.
//! Generated data only.
//!
//! Provenance: our own tests against the writable virtual recorder; generated
//! data only.

use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use drivesalvage_burn::cdtext;
use drivesalvage_burn::cue;
use drivesalvage_burn::exec::{self, Event, Outcome};
use drivesalvage_burn::plan::{destroys_data, CloseMode, Options, Strategy, WriteMode};
use drivesalvage_burn::probe;
use drivesalvage_burn::program::{self, Program, ProgramData, ProgramTrack, StreamData, TrackKind};
use drivesalvage_burn::verify::{self, VerifyReport};
use drivesalvage_burn::{Error, ErrorKind};
use drivesalvage_core::Policy;
use drivesalvage_transport::allow_burn;
use drivesalvage_transport::mock::MockTransport;
use drivesalvage_vdrive::recorder::{
    BlankMedia, Disc, Faults, RecorderConfig, SharedRecorder, VirtualRecorder,
};

fn rig_disc(d: Disc, faults: Faults) -> (SharedRecorder, MockTransport) {
    let cfg = RecorderConfig {
        busy_polls: 2,
        faults,
        ..RecorderConfig::default()
    };
    let r = SharedRecorder::new(VirtualRecorder::new(cfg, Some(d)));
    let t = r.transport();
    (r, t)
}

fn rig(m: BlankMedia) -> (SharedRecorder, MockTransport) {
    rig_disc(Disc::blank(m, None), Faults::default())
}

fn opts() -> Options {
    Options {
        poll: Duration::ZERO,
        max_polls: 50,
        ..Options::default()
    }
}

/// Generated blocks, distinct per track, block and byte.
struct Gen(u8);

impl ProgramData for Gen {
    fn block(&mut self, track: usize, rel: i64, out: &mut [u8]) -> Result<(), Error> {
        for (i, b) in out.iter_mut().enumerate() {
            *b = (rel as u64)
                .wrapping_mul(7)
                .wrapping_add(i as u64 * 13)
                .wrapping_add(track as u64 * 101)
                .wrapping_add(u64::from(self.0)) as u8;
        }
        Ok(())
    }
}

fn burn_with(
    t: &mut MockTransport,
    p: &Program,
    d: &mut dyn ProgramData,
    o: &Options,
    stop_at: Option<u64>,
) -> Result<Outcome, Error> {
    let stop = AtomicBool::new(false);
    let mut ev = |e: Event| {
        if let (
            Event::Progress {
                phase: "write",
                done,
                ..
            },
            Some(at),
        ) = (&e, stop_at)
        {
            if *done >= at {
                stop.store(true, Ordering::SeqCst);
            }
        }
    };
    exec::burn(t, Policy::WriteMedium, p, d, o, &stop, &mut ev)
}

fn burn_ok(t: &mut MockTransport, p: &Program, d: &mut dyn ProgramData, o: &Options) -> Outcome {
    let out = burn_with(t, p, d, o, None).expect("burn");
    assert!(out.completed, "{out:#?}");
    out
}

fn check(t: &mut MockTransport, d: &mut dyn ProgramData, out: &Outcome) -> VerifyReport {
    let stop = AtomicBool::new(false);
    verify::verify(t, d, &out.tracks, 32, &stop, &mut |_| {}).expect("verify")
}

fn data_program(blocks: u64) -> Program {
    Program::single_data(blocks, "generated")
}

fn audio(number: u8, blocks: u64) -> ProgramTrack {
    ProgramTrack {
        kind: TrackKind::Audio,
        ..ProgramTrack::data(number, blocks)
    }
}

fn status(t: &mut MockTransport) -> (u8, u8, u16) {
    let p = probe::probe(t).unwrap();
    (p.disc_status, p.last_session_state, p.sessions)
}

#[test]
fn cd_r_track_at_once_then_verify() {
    let (r, mut t) = rig(BlankMedia::CdR);
    let p = data_program(1000);
    let out = burn_ok(&mut t, &p, &mut Gen(1), &opts());
    assert_eq!(out.plan.strategy, Strategy::CdTao);
    assert_eq!(out.tracks[0].start, 0);
    assert_eq!(status(&mut t).0, 2, "finalized");
    let v = check(&mut t, &mut Gen(1), &out);
    assert!(v.ok, "{v:#?}");
    assert_eq!(v.tracks[0].source_sha256, v.tracks[0].disc_sha256);
    assert!(r.get().stats().opc >= 1, "power calibration ran");
    // A different source does not verify.
    let v = check(&mut t, &mut Gen(2), &out);
    assert!(!v.ok && v.tracks[0].mismatched == 1000);
}

#[test]
fn every_policy_but_write_medium_is_refused_before_any_command() {
    for pol in [
        Policy::ReadOnly,
        Policy::ReadOnlyWithDriveState,
        Policy::WriteDevice,
    ] {
        let (r, mut t) = rig(BlankMedia::CdR);
        let stop = AtomicBool::new(false);
        let e = exec::burn(
            &mut t,
            pol,
            &data_program(400),
            &mut Gen(0),
            &opts(),
            &stop,
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(e.kind, ErrorKind::Refused);
        assert_eq!(t.io_count(), 0, "{pol:?}");
        assert!(r.get().disc().unwrap().is_blank());
        let e = exec::blank(&mut t, pol, false, &opts(), &mut |_| {}).unwrap_err();
        assert!(e.message.contains("BLANK"), "{e}");
        assert_eq!(t.io_count(), 0, "{pol:?} blank");
    }
}

#[test]
fn mixed_mode_session_at_once_with_cd_text_catalog_and_isrc() {
    let (r, mut t) = rig(BlankMedia::CdR);
    let mut p = Program {
        tracks: vec![ProgramTrack::data(1, 400), audio(2, 500), audio(3, 320)],
        catalog: Some("0123456789012".into()),
        title: Some("Generated album".into()),
        performer: Some("Test performer".into()),
        source: "generated".into(),
        ..Program::default()
    };
    p.tracks[1].title = Some("First song with a rather long title".into());
    p.tracks[1].isrc = Some("NOXYZ2600001".into());
    p.tracks[2].title = Some("Second".into());
    p.tracks[2].pregap = 0;
    let out = burn_ok(&mut t, &p, &mut Gen(3), &opts());
    assert_eq!(out.plan.strategy, Strategy::CdSao);
    assert!(out.plan.cdtext);
    assert_eq!(status(&mut t).0, 2);
    // Data track at 0, its 150-block post-gap, audio after a 150-block
    // pregap, the third track straight after.
    let starts: Vec<i64> = out.tracks.iter().map(|w| w.start).collect();
    assert_eq!(starts, vec![0, 400 + 150 + 150, 400 + 150 + 150 + 500]);
    let v = check(&mut t, &mut Gen(3), &out);
    assert!(v.ok, "{v:#?}");
    let rec = r.get();
    let disc = rec.disc().unwrap();
    let want = cdtext::packs(&p).unwrap();
    assert_eq!(disc.cd_text_packs(), want);
    assert!(want.iter().all(cdtext::crc_ok));
    assert!(disc
        .cue_codes
        .iter()
        .any(|e| e[0] == 0x02 && &e[1..8] == b"0123456"));
    assert!(disc
        .cue_codes
        .iter()
        .any(|e| e[0] & 0x0f == 3 && e[1] == 2 && &e[2..8] == b"NOXYZ2"));
    let toc: Vec<(u16, bool)> = disc.tracks.iter().map(|t| (t.number, t.audio)).collect();
    assert_eq!(toc, vec![(1, false), (2, true), (3, true)]);
}

#[test]
fn cue_sheets_pass_the_allow_list() {
    let mut p = Program {
        tracks: vec![audio(1, 300), audio(2, 300)],
        catalog: Some("1234567890123".into()),
        ..Program::default()
    };
    p.tracks[0].isrc = Some("AAAAA0000001".into());
    for text in [false, true] {
        let l = cue::layout(&p, text).unwrap();
        allow_burn::check_cue_sheet(&l.cue).unwrap();
        assert_eq!(l.leadout, 600);
    }
    p.tracks[0].blocks = 299;
    assert!(cue::layout(&p, false).is_err(), "shorter than 4 seconds");
}

#[test]
fn cd_text_blocks_round_trip() {
    let mut p = Program {
        tracks: vec![audio(1, 300), audio(2, 300)],
        title: Some("ÆØÅ album – dash".into()),
        ..Program::default()
    };
    p.tracks[0].performer = Some("x".repeat(40));
    let packs = cdtext::packs(&p).unwrap();
    assert!(packs.iter().all(cdtext::crc_ok));
    let types: Vec<u8> = packs.iter().map(|k| k[0]).collect();
    let mut sorted = types.clone();
    sorted.sort_unstable();
    assert_eq!(types, sorted, "pack type order");
    assert_eq!(packs.iter().filter(|k| k[0] == 0x8f).count(), 3);
    for (i, k) in packs.iter().enumerate() {
        assert_eq!(usize::from(k[2]), i, "sequence numbers");
    }
    let rw = cdtext::leadin(&packs, 5);
    assert!(rw.iter().all(|b| b & 0xc0 == 0));
    let back: Vec<[u8; 18]> = rw.chunks(96).flat_map(cdtext::decode_block).collect();
    assert_eq!(&back[..packs.len()], &packs[..]);
    // Too much text for one block is refused.
    p.tracks[1].title = Some("y".repeat(159));
    for k in 3..40 {
        let mut t = audio(k, 300);
        t.title = Some("z".repeat(159));
        p.tracks.push(t);
    }
    assert_eq!(cdtext::packs(&p).unwrap_err().kind, ErrorKind::Refused);
}

#[test]
fn dvd_and_bd_sequential_media_burn_finalize_and_verify() {
    for (m, strategy) in [
        (BlankMedia::DvdPlusR, Strategy::Sequential),
        (BlankMedia::DvdPlusRDl, Strategy::Sequential),
        (BlankMedia::BdR, Strategy::Sequential),
        (BlankMedia::DvdMinusR, Strategy::DvdIncremental),
        (BlankMedia::DvdMinusRDl, Strategy::DvdIncremental),
        (BlankMedia::DvdMinusRw, Strategy::DvdIncremental),
    ] {
        let (_r, mut t) = rig(m);
        let p = data_program(1001);
        let out = burn_ok(&mut t, &p, &mut Gen(4), &opts());
        assert_eq!(out.plan.strategy, strategy, "{m:?}");
        assert_eq!(status(&mut t).0, 2, "{m:?} finalized");
        let v = check(&mut t, &mut Gen(4), &out);
        assert!(v.ok, "{m:?} {v:#?}");
    }
}

#[test]
fn dvd_minus_r_disc_at_once() {
    let (_r, mut t) = rig(BlankMedia::DvdMinusR);
    let o = Options {
        mode: WriteMode::Sao,
        ..opts()
    };
    let out = burn_ok(&mut t, &data_program(700), &mut Gen(5), &o);
    assert_eq!(out.plan.strategy, Strategy::DvdDao);
    assert_eq!(status(&mut t).0, 2);
    assert!(check(&mut t, &mut Gen(5), &out).ok);
    // Disc at once cannot leave the disc open.
    let (_r, mut t) = rig(BlankMedia::DvdMinusR);
    let o = Options {
        mode: WriteMode::Sao,
        close: CloseMode::Multisession,
        ..opts()
    };
    assert_eq!(
        burn_with(&mut t, &data_program(700), &mut Gen(5), &o, None)
            .unwrap_err()
            .kind,
        ErrorKind::Refused
    );
}

#[test]
fn random_writable_media_are_formatted_and_need_erase_to_overwrite() {
    for m in [BlankMedia::DvdPlusRw, BlankMedia::BdRe, BlankMedia::DvdRam] {
        let (r, mut t) = rig(m);
        let out = burn_ok(&mut t, &data_program(900), &mut Gen(6), &opts());
        assert_eq!(out.plan.strategy, Strategy::Random);
        // The first format of a new disc destroys nothing (no --erase).
        assert!(!destroys_data(&out.plan), "{m:?}");
        assert!(r.get().disc().unwrap().formatted);
        assert!(check(&mut t, &mut Gen(6), &out).ok, "{m:?}");
        let e = burn_with(&mut t, &data_program(900), &mut Gen(7), &opts(), None).unwrap_err();
        assert!(e.message.contains("--erase"), "{m:?}: {e}");
        let o = Options {
            erase: true,
            ..opts()
        };
        let out = burn_ok(&mut t, &data_program(900), &mut Gen(7), &o);
        assert!(check(&mut t, &mut Gen(7), &out).ok);
    }
}

#[test]
fn rewritable_cd_and_dvd_are_blanked_only_with_erase() {
    for m in [BlankMedia::CdRw, BlankMedia::DvdMinusRw] {
        let (_r, mut t) = rig(m);
        burn_ok(&mut t, &data_program(500), &mut Gen(8), &opts());
        let e = burn_with(&mut t, &data_program(500), &mut Gen(9), &opts(), None).unwrap_err();
        assert!(e.message.contains("--erase"), "{e}");
        let o = Options {
            erase: true,
            ..opts()
        };
        let mut phases = Vec::new();
        let stop = AtomicBool::new(false);
        let out = exec::burn(
            &mut t,
            Policy::WriteMedium,
            &data_program(500),
            &mut Gen(9),
            &o,
            &stop,
            &mut |e| {
                if let Event::Phase { phase, .. } = e {
                    phases.push(phase);
                }
            },
        )
        .unwrap();
        assert!(out.completed);
        assert_eq!(phases.first(), Some(&"blank"));
        assert!(check(&mut t, &mut Gen(9), &out).ok);
        // Blank on its own.
        exec::blank(&mut t, Policy::WriteMedium, true, &opts(), &mut |_| {}).unwrap();
        assert_eq!(status(&mut t).0, 0);
    }
    // A CD-R is not erased, whatever the flags.
    let (_r, mut t) = rig(BlankMedia::CdR);
    burn_ok(&mut t, &data_program(500), &mut Gen(8), &opts());
    let o = Options {
        erase: true,
        ..opts()
    };
    let e = burn_with(&mut t, &data_program(500), &mut Gen(8), &o, None).unwrap_err();
    assert!(e.message.contains("use a blank disc"), "{e}");
}

#[test]
fn format_on_its_own() {
    let (r, mut t) = rig(BlankMedia::BdRe);
    exec::format(&mut t, Policy::WriteMedium, 0x30, &opts(), &mut |_| {}).unwrap();
    assert!(r.get().disc().unwrap().formatted);
    assert_eq!(status(&mut t).0, 3);
    let e = exec::format(&mut t, Policy::WriteMedium, 0x26, &opts(), &mut |_| {}).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Refused);
}

#[test]
fn simulation_records_nothing() {
    let (r, mut t) = rig(BlankMedia::CdR);
    let o = Options {
        simulate: true,
        ..opts()
    };
    let p = Program {
        tracks: vec![ProgramTrack::data(1, 400), ProgramTrack::data(2, 350)],
        ..Program::default()
    };
    let out = burn_ok(&mut t, &p, &mut Gen(1), &o);
    assert!(out.simulated && out.state.contains("nothing was recorded"));
    assert!(r.get().disc().unwrap().is_blank());
    assert_eq!(status(&mut t).0, 0);
    let p = Program {
        tracks: vec![audio(1, 400), audio(2, 300)],
        title: Some("t".into()),
        ..Program::default()
    };
    let out = burn_ok(&mut t, &p, &mut Gen(1), &o);
    assert_eq!(out.plan.strategy, Strategy::CdSao);
    assert!(r.get().disc().unwrap().is_blank());
    assert!(r.get().disc().unwrap().simulated_blocks > 1000);
    // No test write on DVD+R.
    let (_r, mut t) = rig(BlankMedia::DvdPlusR);
    assert_eq!(
        burn_with(&mut t, &data_program(100), &mut Gen(1), &o, None)
            .unwrap_err()
            .kind,
        ErrorKind::Refused
    );
}

#[test]
fn multisession_append_needs_the_next_writable_address() {
    for m in [
        BlankMedia::CdR,
        BlankMedia::DvdPlusR,
        BlankMedia::DvdMinusR,
        BlankMedia::BdR,
    ] {
        let (_r, mut t) = rig(m);
        let o = Options {
            close: CloseMode::Multisession,
            ..opts()
        };
        let first = burn_ok(&mut t, &data_program(400), &mut Gen(1), &o);
        let pr = probe::probe(&mut t).unwrap();
        assert!(pr.is_appendable(), "{m:?} {pr:?}");
        let nwa = pr.next_writable.unwrap();
        let e = burn_with(&mut t, &data_program(400), &mut Gen(2), &opts(), None).unwrap_err();
        assert!(e.message.contains(&format!("--append-at {nwa}")), "{e}");
        let wrong = Options {
            append_at: Some(nwa + 1),
            ..opts()
        };
        assert!(burn_with(&mut t, &data_program(400), &mut Gen(2), &wrong, None).is_err());
        let o = Options {
            append_at: Some(nwa),
            ..opts()
        };
        let second = burn_ok(&mut t, &data_program(400), &mut Gen(2), &o);
        assert_eq!(second.tracks[0].start, i64::from(nwa));
        let (st, _, sessions) = status(&mut t);
        assert_eq!((st, sessions), (2, 2), "{m:?}");
        assert!(check(&mut t, &mut Gen(1), &first).ok);
        let v = check(&mut t, &mut Gen(2), &second);
        assert!(v.ok, "{m:?}");
        assert!(v.notes.iter().any(|n| n.contains("appended")));
    }
}

#[test]
fn track_at_once_leaving_the_session_open() {
    let (_r, mut t) = rig(BlankMedia::CdR);
    let o = Options {
        close: CloseMode::NoClose,
        ..opts()
    };
    burn_ok(&mut t, &data_program(300), &mut Gen(1), &o);
    let (st, state, _) = status(&mut t);
    assert_eq!((st, state), (1, 1), "appendable, last session incomplete");
}

#[test]
fn stopping_leaves_a_defined_disc_and_says_so() {
    // Track at once: the partial track is closed, the disc appendable.
    let (_r, mut t) = rig(BlankMedia::CdR);
    let out = burn_with(&mut t, &data_program(1000), &mut Gen(1), &opts(), Some(256)).unwrap();
    assert!(out.cancelled && !out.completed);
    assert_eq!(out.tracks[0].written, 256);
    assert!(
        out.state.contains("stopped after 256 of 1000"),
        "{}",
        out.state
    );
    let d = out.disc.as_ref().unwrap();
    assert!(d.appendable && d.last_session_state != 2, "{d:?}");
    // DVD+R likewise.
    let (_r, mut t) = rig(BlankMedia::DvdPlusR);
    let out = burn_with(&mut t, &data_program(1000), &mut Gen(1), &opts(), Some(320)).unwrap();
    assert!(out.cancelled && out.disc.as_ref().unwrap().appendable);
    // Session at once: the drive leaves the disc damaged, and the outcome
    // says it is not usable.
    let (_r, mut t) = rig(BlankMedia::CdRw);
    let p = Program {
        tracks: vec![audio(1, 900)],
        ..Program::default()
    };
    let out = burn_with(&mut t, &p, &mut Gen(1), &opts(), Some(300)).unwrap();
    assert!(out.cancelled);
    assert_eq!(out.disc.as_ref().unwrap().last_session_state, 2);
    assert!(
        out.state.contains("not usable") && out.state.contains("--blank"),
        "{}",
        out.state
    );
    // DVD-R disc at once likewise.
    let (_r, mut t) = rig(BlankMedia::DvdMinusR);
    let o = Options {
        mode: WriteMode::Sao,
        ..opts()
    };
    let out = burn_with(&mut t, &data_program(1000), &mut Gen(1), &o, Some(320)).unwrap();
    assert_eq!(out.disc.as_ref().unwrap().last_session_state, 2);
    // Random writable: a partial image.
    let (_r, mut t) = rig(BlankMedia::BdRe);
    let out = burn_with(&mut t, &data_program(1000), &mut Gen(1), &opts(), Some(320)).unwrap();
    assert!(
        out.cancelled && out.state.contains("partial image"),
        "{}",
        out.state
    );
    // A stop before the first write leaves the disc unchanged.
    let (r, mut t) = rig(BlankMedia::CdR);
    let stop = AtomicBool::new(true);
    let e = exec::burn(
        &mut t,
        Policy::WriteMedium,
        &data_program(400),
        &mut Gen(1),
        &opts(),
        &stop,
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Cancelled);
    assert!(r.get().disc().unwrap().is_blank());
}

#[test]
fn faults_are_reported_with_the_disc_state() {
    // A write error part way: the outcome carries it; the track is closed.
    let (_r, mut t) = rig_disc(
        Disc::blank(BlankMedia::DvdPlusR, None),
        Faults {
            fail_write_at: Some(100),
            ..Faults::default()
        },
    );
    let out = burn_with(&mut t, &data_program(1000), &mut Gen(1), &opts(), None).unwrap();
    assert!(!out.completed && !out.cancelled);
    assert!(
        out.error.as_deref().unwrap().contains("WRITE (10)"),
        "{out:?}"
    );
    assert!(out.state.contains("failed"));
    // Under-run: protected with BUFE, fatal without.
    let under = Faults {
        underrun_at: Some(50),
        ..Faults::default()
    };
    let (r, mut t) = rig_disc(Disc::blank(BlankMedia::CdR, None), under.clone());
    burn_ok(&mut t, &data_program(400), &mut Gen(1), &opts());
    assert_eq!(r.get().stats().underruns_recovered, 1);
    let (_r, mut t) = rig_disc(Disc::blank(BlankMedia::CdR, None), under);
    let o = Options {
        bufe: false,
        ..opts()
    };
    let out = burn_with(&mut t, &data_program(400), &mut Gen(1), &o, None).unwrap();
    assert!(
        out.error.as_deref().unwrap().contains("0Ch")
            || out.error.as_deref().unwrap().contains("0c"),
        "{out:?}"
    );
    // The tray opens mid-burn.
    let (_r, mut t) = rig_disc(
        Disc::blank(BlankMedia::DvdPlusR, None),
        Faults {
            eject_after_writes: Some(3),
            ..Faults::default()
        },
    );
    let out = burn_with(&mut t, &data_program(1000), &mut Gen(1), &opts(), None).unwrap();
    assert!(
        out.disc.as_ref().unwrap().description.contains("unknown"),
        "{out:?}"
    );
    // Power calibration fails: nothing is written.
    let (r, mut t) = rig_disc(
        Disc::blank(BlankMedia::CdR, None),
        Faults {
            opc_fails: true,
            ..Faults::default()
        },
    );
    let e = burn_with(&mut t, &data_program(400), &mut Gen(1), &opts(), None).unwrap_err();
    assert!(e.message.contains("nothing was written"), "{e}");
    assert!(r.get().disc().unwrap().is_blank());
}

#[test]
fn refusals_name_the_way_out() {
    // Too big.
    let (_r, mut t) = rig_disc(Disc::blank(BlankMedia::CdR, Some(2000)), Faults::default());
    let e = burn_with(&mut t, &data_program(5000), &mut Gen(1), &opts(), None).unwrap_err();
    assert!(e.message.contains("needs 5000 blocks"), "{e}");
    // Audio on a DVD.
    let (_r, mut t) = rig(BlankMedia::DvdPlusR);
    let p = Program {
        tracks: vec![audio(1, 400)],
        ..Program::default()
    };
    assert!(burn_with(&mut t, &p, &mut Gen(1), &opts(), None)
        .unwrap_err()
        .message
        .contains("CD"));
    // No disc.
    let r = SharedRecorder::new(VirtualRecorder::new(RecorderConfig::default(), None));
    let mut t = r.transport();
    let e = burn_with(&mut t, &data_program(10), &mut Gen(1), &opts(), None).unwrap_err();
    assert!(e.message.contains("no disc"), "{e}");
}

#[test]
fn write_speed_is_asked_for() {
    let (r, mut t) = rig(BlankMedia::BdR);
    let o = Options {
        speed_kbps: Some(20_000),
        ..opts()
    };
    let out = burn_ok(&mut t, &data_program(64), &mut Gen(1), &o);
    assert_eq!(out.plan.speed_kbps, Some(18_000));
    assert_eq!(r.get().write_speed(), Some(18_000));
    let (r, mut t) = rig(BlankMedia::CdR);
    let o = Options {
        speed_kbps: Some(1_500),
        ..opts()
    };
    burn_ok(&mut t, &data_program(300), &mut Gen(1), &o);
    assert_eq!(r.get().write_speed(), Some(1_411));
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-burn-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn folder_mastered_on_the_fly_and_bad_blocks_mapped_to_files() {
    use drivesalvage_master as master;
    let dir = scratch("folder");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(dir.join("big.bin"), &big).unwrap();
    std::fs::write(dir.join("sub/small.txt"), b"hello burn\n").unwrap();
    let scan = master::Tree::from_dir(&dir, &master::ScanOptions::default()).unwrap();
    let opts_m = master::Options::new(master::Time::from_unix(1_700_000_000));
    let plan = master::plan(&scan.tree, &opts_m).unwrap();
    let mut img = Vec::new();
    plan.reader().read_to_end(&mut img).unwrap();
    let mut src = StreamData::new(Cursor::new(img.clone())).unwrap();
    let p = data_program(src.blocks());
    let (r, mut t) = rig(BlankMedia::DvdPlusR);
    let out = burn_ok(&mut t, &p, &mut src, &opts());
    let v = check(&mut t, &mut src, &out);
    assert!(v.ok, "{v:#?}");
    assert_eq!(v.files_checked, 2);
    // Corrupt one block of big.bin on the disc: the file is named.
    let mut cur = drivesalvage_discfs::DiscImage::new(
        Cursor::new(img),
        0,
        drivesalvage_discfs::BadRanges::new(),
    )
    .unwrap();
    let rep = drivesalvage_discfs::analyze(&mut cur);
    let e = rep
        .entries
        .iter()
        .find(|e| e.path.to_lowercase().contains("big.bin"))
        .unwrap();
    let lba = e.extents[0].start_sector.unwrap() + 3;
    r.get_mut()
        .disc_mut()
        .unwrap()
        .sectors
        .insert(lba as i64, vec![0xee; 2048]);
    let v = check(&mut t, &mut src, &out);
    assert!(!v.ok);
    assert_eq!(v.tracks[0].mismatched, 1);
    assert_eq!(v.tracks[0].bad, vec![lba as i64]);
    assert_eq!(v.bad_files.len(), 1);
    assert!(
        v.bad_files[0].to_lowercase().contains("big.bin"),
        "{:?}",
        v.bad_files
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cue_bin_image_with_text_codes_and_unstored_pregap() {
    let dir = scratch("cue");
    let data: Vec<u8> = (0..300 * 2048u32).map(|i| (i % 253) as u8).collect();
    let aud: Vec<u8> = (0..400 * 2352u32).map(|i| (i % 241) as u8).collect();
    std::fs::write(dir.join("data.bin"), &data).unwrap();
    std::fs::write(dir.join("audio.bin"), &aud).unwrap();
    std::fs::write(
        dir.join("disc.cue"),
        "CATALOG 1234567890123\nTITLE \"Album\"\nPERFORMER \"Band\"\nFILE \"data.bin\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\nFILE \"audio.bin\" BINARY\n  TRACK 02 AUDIO\n    TITLE \"Song\"\n    ISRC ABCDE2612345\n    PREGAP 00:02:00\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    let img = drivesalvage_formats::open(&dir.join("disc.cue")).unwrap();
    let (p, mut d) = program::from_image(&img).unwrap();
    assert_eq!(p.tracks.len(), 2);
    assert_eq!(p.catalog.as_deref(), Some("1234567890123"));
    assert_eq!(p.tracks[1].isrc.as_deref(), Some("ABCDE2612345"));
    let (r, mut t) = rig(BlankMedia::CdR);
    let out = burn_ok(&mut t, &p, &mut d, &opts());
    assert_eq!(out.plan.strategy, Strategy::CdSao);
    let v = check(&mut t, &mut d, &out);
    assert!(v.ok, "{v:#?}");
    assert_eq!(
        r.get().disc().unwrap().cd_text_packs(),
        cdtext::packs(&p).unwrap()
    );
    // The audio track's bytes are the BIN file's, unchanged.
    let start = out.tracks[1].start;
    assert_eq!(
        r.get().disc().unwrap().sectors[&start],
        aud[..2352].to_vec()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn identity_names_drive_and_medium() {
    let (_r, mut t) = rig(BlankMedia::BdR);
    let p = probe::probe(&mut t).unwrap();
    assert_eq!(p.identity(), "VR0000000001:BD-R");
    assert!(p.describe().contains("DSTEST"));
    assert!(p.is_blank());
    assert!(!p.write_speeds.is_empty());
}

mod saved {
    //! The recorder's saved disc (what `vdrive mount --recorder --save`
    //! leaves behind) reads back as the program that was burned.
    use super::*;
    use drivesalvage_formats::open::open;
    use drivesalvage_vdrive::recorder::save;

    fn block(g: &mut Gen, track: usize, rel: i64, len: usize) -> Vec<u8> {
        let mut b = vec![0u8; len];
        g.block(track, rel, &mut b).unwrap();
        b
    }

    #[test]
    fn mixed_mode_cd_saves_as_cue_bin_iso_and_json() {
        let (r, mut t) = rig(BlankMedia::CdR);
        let mut p = Program {
            tracks: vec![ProgramTrack::data(1, 400), audio(2, 500), audio(3, 320)],
            catalog: Some("0123456789012".into()),
            title: Some("Generated album".into()),
            performer: Some("Test performer".into()),
            source: "generated".into(),
            ..Program::default()
        };
        p.tracks[1].title = Some("First song".into());
        p.tracks[1].isrc = Some("NOXYZ2600001".into());
        p.tracks[2].pregap = 0;
        let out = burn_ok(&mut t, &p, &mut Gen(3), &opts());
        // READ SUB-CHANNEL reports the catalog and ISRC (cd-info asks).
        {
            let mut rec = r.get_mut();
            let mut b = [0u8; 24];
            let c = rec.command(&[0x42, 0, 0x40, 2, 0, 0, 0, 0, 24, 0], &mut b);
            assert!(c.is_good());
            assert_eq!((b[4], b[8], &b[9..22]), (2, 0x80, &b"0123456789012"[..]));
            let c = rec.command(&[0x42, 0, 0x40, 3, 0, 0, 2, 0, 24, 0], &mut b);
            assert!(c.is_good());
            assert_eq!(
                (b[4], b[6], b[8], &b[9..21]),
                (3, 2, 0x80, &b"NOXYZ2600001"[..])
            );
            let c = rec.command(&[0x42, 0, 0x40, 3, 0, 0, 3, 0, 24, 0], &mut b);
            assert!(c.is_good() && b[8] == 0, "track 3 has no ISRC");
        }
        let dir = scratch("save-sao");
        let base = dir.join("disc");
        let s = save::save(r.get().disc().unwrap(), &base).unwrap();
        assert_eq!(s.files.len(), 4, "{s:?}");
        assert!(s.notes.is_empty(), "{s:?}");

        let cue = std::fs::read_to_string(dir.join("disc.cue")).unwrap();
        for want in [
            "CATALOG 0123456789012",
            "TITLE \"Generated album\"",
            "PERFORMER \"Test performer\"",
            "TRACK 02 AUDIO",
            "ISRC NOXYZ2600001",
            "TITLE \"First song\"",
        ] {
            assert!(cue.contains(want), "{want} missing:\n{cue}");
        }
        // The sheet opens with every track where the recorder put it.
        let img = open(&dir.join("disc.cue")).unwrap();
        let starts: Vec<i64> = img.layout.tracks.iter().map(|t| t.start()).collect();
        let want: Vec<i64> = out.tracks.iter().map(|w| w.start).collect();
        assert_eq!(starts, want);
        assert_eq!(img.layout.catalog.as_deref(), Some("0123456789012"));

        // Audio as sent; the data track as Mode 1 sectors around the data.
        let bin = std::fs::read(dir.join("disc.bin")).unwrap();
        let a = want[1] as usize * 2352;
        assert_eq!(bin[a..a + 2352], block(&mut Gen(3), 1, 0, 2352)[..]);
        assert_eq!(&bin[16..2064], &block(&mut Gen(3), 0, 0, 2048)[..]);
        assert_eq!(
            &bin[..12],
            &[0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0]
        );

        // The ISO holds the data track's user data.
        let iso = std::fs::read(dir.join("disc.iso")).unwrap();
        for rel in [0i64, 1, 399] {
            let o = rel as usize * 2048;
            assert_eq!(iso[o..o + 2048], block(&mut Gen(3), 0, rel, 2048)[..]);
        }

        let j: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("disc.json")).unwrap()).unwrap();
        assert_eq!(j["media"], "CD-R");
        assert_eq!(j["catalog"], "0123456789012");
        assert_eq!(j["isrc"][0][1], "NOXYZ2600001");
        assert_eq!(j["disc"]["finalized"], true);
        assert!(j["cd_text"]["blocks"][0]["fields"].is_array());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn index_02_and_up_are_burned_and_saved() {
        let dir = scratch("indexes");
        let aud: Vec<u8> = (0..900 * 2352u32).map(|i| (i % 239) as u8).collect();
        std::fs::write(dir.join("audio.bin"), &aud).unwrap();
        std::fs::write(
            dir.join("src.cue"),
            "FILE \"audio.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n    INDEX 02 00:02:00\n    INDEX 03 00:04:00\n  TRACK 02 AUDIO\n    INDEX 00 00:06:00\n    INDEX 01 00:08:00\n    INDEX 02 00:10:00\n",
        )
        .unwrap();
        let img = open(&dir.join("src.cue")).unwrap();
        let (p, mut d) = program::from_image(&img).unwrap();
        assert_eq!(p.tracks[0].indexes, vec![150, 300]);
        assert_eq!(p.tracks[1].indexes, vec![150]);
        // The cue sheet carries them as ADR 1 entries after INDEX 01.
        let l = cue::layout(&p, false).unwrap();
        allow_burn::check_cue_sheet(&l.cue).unwrap();
        let idx: Vec<(u8, u8)> = l
            .cue
            .chunks(8)
            .filter(|e| e[0] & 0x0f == 1 && e[1] != 0 && e[1] != 0xaa)
            .map(|e| (e[1], e[2]))
            .collect();
        assert_eq!(
            idx,
            vec![(1, 0), (1, 1), (1, 2), (1, 3), (2, 0), (2, 1), (2, 2)]
        );

        let (r, mut t) = rig(BlankMedia::CdR);
        let out = burn_ok(&mut t, &p, &mut d, &opts());
        assert_eq!(out.plan.strategy, Strategy::CdSao);
        let base = dir.join("disc");
        save::save(r.get().disc().unwrap(), &base).unwrap();
        let saved = std::fs::read_to_string(dir.join("disc.cue")).unwrap();
        assert!(saved.contains("INDEX 02"), "{saved}");
        assert!(saved.contains("INDEX 03"), "{saved}");
        let img = open(&dir.join("disc.cue")).unwrap();
        let got: Vec<Vec<(u8, i64)>> = img
            .layout
            .tracks
            .iter()
            .map(|t| {
                t.indexes
                    .iter()
                    .filter(|i| i.number >= 1)
                    .map(|i| (i.number, i.lba - t.start()))
                    .collect()
            })
            .collect();
        assert_eq!(
            got,
            vec![vec![(1, 0), (2, 150), (3, 300)], vec![(1, 0), (2, 150)]]
        );
        // Out-of-order or out-of-track indexes are refused.
        let mut bad = p.clone();
        bad.tracks[0].indexes = vec![300, 150];
        assert!(cue::layout(&bad, false).is_err());
        bad.tracks[0].indexes = vec![bad.tracks[0].blocks];
        assert!(cue::layout(&bad, false).is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_multisession_cd_keeps_its_track_addresses() {
        let (r, mut t) = rig(BlankMedia::CdR);
        let o = Options {
            close: CloseMode::Multisession,
            ..opts()
        };
        let first = burn_ok(&mut t, &data_program(400), &mut Gen(1), &o);
        let nwa = probe::probe(&mut t).unwrap().next_writable.unwrap();
        let o = Options {
            append_at: Some(nwa),
            ..opts()
        };
        let second = burn_ok(&mut t, &data_program(300), &mut Gen(2), &o);
        let dir = scratch("save-multi");
        let base = dir.join("disc");
        let s = save::save(r.get().disc().unwrap(), &base).unwrap();
        assert!(s.notes.is_empty(), "{s:?}");
        let cue = std::fs::read_to_string(dir.join("disc.cue")).unwrap();
        assert!(cue.contains("REM SESSION 02"), "{cue}");
        let img = open(&dir.join("disc.cue")).unwrap();
        let starts: Vec<(u8, i64)> = img
            .layout
            .tracks
            .iter()
            .map(|t| (t.session, t.start()))
            .collect();
        assert_eq!(
            starts,
            vec![(1, first.tracks[0].start), (2, second.tracks[0].start)]
        );
        // The ISO spans both sessions at their real addresses.
        let iso = std::fs::read(dir.join("disc.iso")).unwrap();
        let o = second.tracks[0].start as usize * 2048;
        assert_eq!(iso[o..o + 2048], block(&mut Gen(2), 0, 0, 2048)[..]);
        assert_eq!(iso[..2048], block(&mut Gen(1), 0, 0, 2048)[..]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn dvd_and_bd_save_an_iso_equal_to_the_source() {
        for m in [BlankMedia::DvdPlusR, BlankMedia::BdR, BlankMedia::DvdPlusRw] {
            let (r, mut t) = rig(m);
            let o = Options {
                erase: true,
                ..opts()
            };
            burn_ok(&mut t, &data_program(600), &mut Gen(4), &o);
            let dir = scratch("save-dvd");
            let base = dir.join("disc");
            // A stale CUE/BIN of the same name goes away.
            std::fs::write(dir.join("disc.cue"), b"old").unwrap();
            let s = save::save(r.get().disc().unwrap(), &base).unwrap();
            assert_eq!(s.files.len(), 2, "{m:?} {s:?}");
            assert!(!dir.join("disc.cue").exists());
            let iso = std::fs::read(dir.join("disc.iso")).unwrap();
            let mut want = Vec::new();
            for rel in 0..600 {
                want.extend(block(&mut Gen(4), 0, rel, 2048));
            }
            // Sequential media pad the track to their block alignment.
            assert!(
                iso.len() >= want.len() && iso.len().is_multiple_of(16 * 2048),
                "{m:?}"
            );
            assert!(iso[..want.len()] == want[..], "{m:?}");
            assert!(iso[want.len()..].iter().all(|&b| b == 0), "{m:?}");
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn an_untouched_disc_saves_only_its_summary() {
        let (r, _t) = rig(BlankMedia::BdRe);
        let dir = scratch("save-blank");
        let s = save::save(r.get().disc().unwrap(), &dir.join("disc")).unwrap();
        assert_eq!(s.files, vec![dir.join("disc.json")]);
        let j: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("disc.json")).unwrap()).unwrap();
        assert_eq!(
            (j["blank"].as_bool(), j["media"].as_str()),
            (Some(true), Some("BD-RE"))
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
