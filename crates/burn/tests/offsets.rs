// SPDX-License-Identifier: GPL-3.0-or-later
//! Audio write offset correction, offset-aware verification, the simulated
//! state some drives keep after a simulation, and the session count wording,
//! against the writable virtual recorder. The recorder reads back exactly
//! what it was sent, like a drive whose read and write offsets cancel (the
//! BW-16D1HT: read +6, write -6), so a plain raw verify cannot see a write
//! offset there either.
//!
//! Provenance: our own tests; generated data only.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use drivesalvage_burn::exec::{self, Event, Outcome, SIMULATED};
use drivesalvage_burn::plan::{CloseMode, Options, Strategy, WriteMode};
use drivesalvage_burn::probe;
use drivesalvage_burn::program::{Program, ProgramData, ProgramTrack, TrackKind};
use drivesalvage_burn::verify::{self, AudioOffsets, VerifyReport};
use drivesalvage_burn::Error;
use drivesalvage_core::Policy;
use drivesalvage_transport::mmc::{C2Field, MainChannel, ReadCdRequest, SectorType, Subchannel};
use drivesalvage_transport::mock::MockTransport;
use drivesalvage_transport::{MmcCommand, Transport};
use drivesalvage_vdrive::recorder::{
    BlankMedia, Disc, Faults, RecorderConfig, SharedRecorder, VirtualRecorder,
};

fn rig(m: BlankMedia, faults: Faults) -> (SharedRecorder, MockTransport) {
    let cfg = RecorderConfig {
        busy_polls: 1,
        faults,
        ..RecorderConfig::default()
    };
    let r = SharedRecorder::new(VirtualRecorder::new(cfg, Some(Disc::blank(m, None))));
    let t = r.transport();
    (r, t)
}

fn opts() -> Options {
    Options {
        poll: Duration::ZERO,
        max_polls: 50,
        ..Options::default()
    }
}

/// Generated audio: noise, so that no shift but the true one matches.
struct Noise;

impl ProgramData for Noise {
    fn block(&mut self, track: usize, rel: i64, out: &mut [u8]) -> Result<(), Error> {
        let mut x = (track as u64 * 1_000_003) ^ (rel as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for b in out.iter_mut() {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            *b = (x >> 56) as u8;
        }
        Ok(())
    }
}

fn audio(number: u8, blocks: u64) -> ProgramTrack {
    ProgramTrack {
        kind: TrackKind::Audio,
        ..ProgramTrack::data(number, blocks)
    }
}

fn album() -> Program {
    Program {
        tracks: vec![audio(1, 400), audio(2, 350), audio(3, 300)],
        title: Some("Generated".into()),
        ..Program::default()
    }
}

fn burn(t: &mut MockTransport, p: &Program, o: &Options) -> Outcome {
    let stop = AtomicBool::new(false);
    let out = exec::burn(
        t,
        Policy::WriteMedium,
        p,
        &mut Noise,
        o,
        &stop,
        &mut |_: Event| {},
    )
    .expect("burn");
    assert!(out.completed, "{out:#?}");
    out
}

fn check(t: &mut MockTransport, out: &Outcome, o: AudioOffsets) -> VerifyReport {
    let stop = AtomicBool::new(false);
    verify::verify_with(t, &mut Noise, &out.tracks, 32, &stop, &mut |_| {}, &o).expect("verify")
}

fn read_cd(t: &mut MockTransport, lba: i64) -> Vec<u8> {
    let mut b = vec![0u8; 2352];
    let c = MmcCommand::read_cd(
        lba as i32,
        1,
        ReadCdRequest {
            sector_type: SectorType::CdDa,
            main: MainChannel::UserData,
            c2: C2Field::None,
            sub: Subchannel::None,
        },
    );
    t.mmc_in(&c, &mut b).unwrap();
    b
}

fn source(track: usize, rel: i64) -> Vec<u8> {
    let mut b = vec![0u8; 2352];
    Noise.block(track, rel, &mut b).unwrap();
    b
}

#[test]
fn uncorrected_burn_hides_the_write_offset_from_a_raw_verify() {
    // What the real-drive test found: burned without correction, the raw
    // verify on the same drive passes; an offset-corrected comparison shows
    // the audio 6 samples early.
    let (_r, mut t) = rig(BlankMedia::CdR, Faults::default());
    let out = burn(&mut t, &album(), &opts());
    assert_eq!(out.plan.strategy, Strategy::CdSao);
    assert_eq!(out.plan.write_offset, 0);
    let plain = check(&mut t, &out, AudioOffsets::default());
    assert!(plain.ok, "{plain:#?}");
    let s = plain.audio_shift.unwrap();
    assert_eq!(
        (s.raw_samples, s.detected, s.corrected_samples),
        (0, true, None)
    );
    // With the drive's read offset (+6) and no write offset known: the
    // audio is found at raw 0 even though 6 was expected, and after read
    // offset correction it is 6 samples early.
    let o = AudioOffsets {
        read_offset: Some(6),
        ..AudioOffsets::default()
    };
    let v = check(&mut t, &out, o);
    assert!(v.ok, "{v:#?}");
    let s = v.audio_shift.unwrap();
    assert_eq!(s.expected_raw_samples, 6);
    assert_eq!((s.raw_samples, s.corrected_samples), (0, Some(-6)));
    assert!(
        v.notes.iter().any(|n| n.contains("--write-offset -6")),
        "{:?}",
        v.notes
    );
}

#[test]
fn session_at_once_write_offset_shifts_the_session_as_one_stream() {
    let (_r, mut t) = rig(BlankMedia::CdR, Faults::default());
    let o = Options {
        write_offset: -6,
        ..opts()
    };
    let out = burn(&mut t, &album(), &o);
    assert_eq!(out.plan.write_offset, -6);
    assert!(out.plan.notes.iter().any(|n| n.contains("shifted by -6")));
    // Track 1's first block: 6 samples later than the source. The pregap
    // before it is silence, so its first 24 bytes are zeros.
    let d0 = read_cd(&mut t, 0);
    assert_eq!(d0[24..], source(0, 0)[..2328]);
    assert!(d0[..24].iter().all(|&b| b == 0));
    // Across the track boundary the stream continues: track 2's first
    // block starts with the last 6 samples of track 1.
    let d = read_cd(&mut t, out.tracks[1].start);
    assert_eq!(d[..24], source(0, 399)[2328..]);
    assert_eq!(d[24..], source(1, 0)[..2328]);
    // The session's last 6 samples are not on the disc.
    let end = out.tracks[2].start + 299;
    assert_eq!(read_cd(&mut t, end)[24..], source(2, 299)[..2328]);
    // Verify with the drive's offsets: raw shift +6, sample-exact after
    // read offset correction.
    let v = check(
        &mut t,
        &out,
        AudioOffsets {
            read_offset: Some(6),
            write_offset_applied: -6,
            drive_write_offset: Some(-6),
            ..AudioOffsets::default()
        },
    );
    assert!(v.ok, "{v:#?}");
    let s = v.audio_shift.unwrap();
    assert_eq!(
        (s.raw_samples, s.corrected_samples, s.detected),
        (6, Some(0), true)
    );
    // The last 6 samples of the session were shifted out.
    assert_eq!(s.edge_samples, 6);
    assert!(!v.notes.iter().any(|n| n.contains("--write-offset")));
}

#[test]
fn track_at_once_write_offset_shifts_each_track() {
    let (_r, mut t) = rig(BlankMedia::CdR, Faults::default());
    let o = Options {
        mode: WriteMode::Tao,
        write_offset: 30,
        ..opts()
    };
    let p = Program {
        tracks: vec![audio(1, 400), audio(2, 350)],
        ..Program::default()
    };
    let out = burn(&mut t, &p, &o);
    assert_eq!(out.plan.strategy, Strategy::CdTao);
    // +30: the source's samples from 30 on; the track's end padded.
    let d = read_cd(&mut t, out.tracks[1].start);
    assert_eq!(d[..2352 - 120], source(1, 0)[120..]);
    let last = read_cd(&mut t, out.tracks[1].start + 349);
    assert!(last[2352 - 120..].iter().all(|&b| b == 0));
    let v = check(
        &mut t,
        &out,
        AudioOffsets {
            read_offset: Some(0),
            write_offset_applied: 30,
            drive_write_offset: Some(30),
            tracks_apart: true,
        },
    );
    assert!(v.ok, "{v:#?}");
    assert_eq!(v.audio_shift.unwrap().raw_samples, -30);
}

#[test]
fn write_offset_is_bounded_and_ignored_without_audio() {
    let (_r, mut t) = rig(BlankMedia::CdR, Faults::default());
    let pr = probe::probe(&mut t).unwrap();
    let bad = Options {
        write_offset: 4000,
        ..opts()
    };
    assert!(drivesalvage_burn::plan::plan(&pr, &album(), &bad).is_err());
    let o = Options {
        write_offset: -6,
        ..opts()
    };
    let pl = drivesalvage_burn::plan::plan(&pr, &Program::single_data(400, "x"), &o).unwrap();
    assert_eq!(pl.write_offset, 0);
    assert!(pl.notes.iter().any(|n| n.contains("audio tracks only")));
}

#[test]
fn bad_audio_blocks_are_counted_at_the_shift() {
    let (r, mut t) = rig(BlankMedia::CdR, Faults::default());
    let o = Options {
        write_offset: -6,
        ..opts()
    };
    let out = burn(&mut t, &album(), &o);
    // Corrupt one block of track 2 on the disc.
    let lba = out.tracks[1].start + 100;
    r.get_mut()
        .disc_mut()
        .unwrap()
        .sectors
        .insert(lba, vec![0x55; 2352]);
    let v = check(
        &mut t,
        &out,
        AudioOffsets {
            read_offset: Some(6),
            write_offset_applied: -6,
            drive_write_offset: Some(-6),
            ..AudioOffsets::default()
        },
    );
    assert!(!v.ok);
    // The bad disc block overlaps two source blocks at a 6-sample shift.
    assert_eq!(v.tracks[1].mismatched, 2, "{:#?}", v.tracks[1]);
}

#[test]
fn a_simulation_never_reports_the_simulated_state_as_the_result() {
    let faults = Faults {
        sticky_simulation: true,
        ..Faults::default()
    };
    let (r, mut t) = rig(BlankMedia::CdR, faults);
    let o = Options {
        simulate: true,
        close: CloseMode::Multisession,
        ..opts()
    };
    let out = burn(&mut t, &album(), &o);
    assert!(out.simulated && out.reload_advised, "{out:#?}");
    assert!(
        out.state.contains("until the disc is reloaded"),
        "{}",
        out.state
    );
    assert!(!out.state.contains("appendable"), "{}", out.state);
    let d = out.disc.as_ref().unwrap();
    assert!(d.description.starts_with(SIMULATED), "{}", d.description);
    // The drive shows the simulated layout until the tray is reloaded.
    assert!(probe::probe(&mut t).unwrap().is_appendable());
    {
        let mut g = r.get_mut();
        assert!(g.request_eject());
        g.close_tray();
    }
    let mut none = [0u8; 0];
    let _ = t.mmc_in(&MmcCommand::test_unit_ready(), &mut none);
    let p = probe::probe(&mut t).unwrap();
    assert!(p.is_blank(), "{}", p.describe());
    // Without the quirk the result says what the drive reports.
    let (_r, mut t) = rig(BlankMedia::CdR, Faults::default());
    let out = burn(&mut t, &album(), &o);
    assert!(!out.reload_advised);
    assert!(out.state.contains("blank"), "{}", out.state);
}

#[test]
fn session_count_says_closed_and_open() {
    let (_r, mut t) = rig(BlankMedia::CdR, Faults::default());
    let p = probe::probe(&mut t).unwrap();
    assert_eq!((p.sessions_closed, p.open_session), (0, true));
    let o = Options {
        close: CloseMode::Multisession,
        ..opts()
    };
    burn(&mut t, &album(), &o);
    let p = probe::probe(&mut t).unwrap();
    // MMC counts the empty next session: 2. One is closed.
    assert_eq!(p.sessions, 2);
    assert_eq!((p.sessions_closed, p.open_session), (1, true));
    assert!(
        p.describe()
            .contains("appendable (1 session, next session open)"),
        "{}",
        p.describe()
    );
    assert_eq!(probe::session_counts(2, 3, 2), (2, false));
    assert_eq!(probe::session_counts(1, 1, 3), (2, true));
    assert_eq!(probe::session_counts(0, 0, 1), (0, true));
}
