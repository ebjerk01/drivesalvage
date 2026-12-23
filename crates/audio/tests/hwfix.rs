// SPDX-License-Identifier: GPL-3.0-or-later
//! Rips on the virtual audio drive that model what a real hardware test
//! found (docs/HWTEST.md, "Real CD test"): a drive that refuses the
//! lead-out (the last sector must not turn "unreadable"), a drive that
//! conceals errors without C2 flags (the rip is "unverified" unless
//! AccurateRip matches), and `verify_reads`, which catches concealment that
//! changes between reads but not concealment that is the same every time.
//!
//! Provenance: our own tests; generated audio, served by the virtual audio
//! drive.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use drivesalvage_audio::accuraterip::{encode_response, ArBlock, ArEntry};
use drivesalvage_audio::disc::{drive_info, read_disc, DiscOptions};
use drivesalvage_audio::rip::{RipMode, RipOptions};
use drivesalvage_audio::session::{rip_disc, AudioFormat, OutputOptions, RipResult};
use drivesalvage_audio::wav;
use drivesalvage_transport::mock::MockTransport;
use drivesalvage_vdrive::audio::{AudioCdSpec, AudioDrive, Fault, FaultKind};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "ds-audio-hwfix-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Three tracks, the last one with sound up to its very end.
fn spec() -> AudioCdSpec {
    let mut s = AudioCdSpec::simple(3, 200, 41);
    if let Some(t) = s.tracks.last_mut() {
        t.silent_tail = 0;
    }
    s
}

fn opts(mode: RipMode, offset: i32) -> RipOptions {
    RipOptions {
        mode,
        offset,
        cache_defeat: 16,
        ..RipOptions::default()
    }
}

fn out(dir: &Path) -> OutputOptions {
    OutputOptions {
        dir: dir.to_path_buf(),
        name: "disc".into(),
        format: AudioFormat::Wav,
        per_track: true,
        image: true,
        htoa: true,
        force: false,
        only: None,
        data_files: Vec::new(),
    }
}

fn rip(
    drive: AudioDrive,
    o: &RipOptions,
    dir: &Path,
    c2_unreliable: bool,
    fetch: Option<drivesalvage_audio::session::Fetch<'_>>,
) -> RipResult {
    let mut t = MockTransport::new().with_mmc(drive);
    let mut d = drive_info(&mut t).unwrap();
    d.c2_unreliable = c2_unreliable;
    let info = read_disc(&mut t, DiscOptions::default()).unwrap();
    rip_disc(&mut t, d, info, o, &out(dir), fetch, &|| false, &mut |_| {}).unwrap()
}

fn image_pcm(dir: &Path, r: &RipResult) -> Vec<u8> {
    let b = fs::read(dir.join(r.image.as_ref().unwrap())).unwrap();
    wav::read_pcm(&mut std::io::Cursor::new(b), u64::MAX).unwrap()
}

/// Samples of the image that differ from the true PCM, outside the last
/// `skip_end` samples of the disc.
fn wrong_samples(s: &AudioCdSpec, dir: &Path, r: &RipResult, skip_end: i64) -> usize {
    let got = image_pcm(dir, r);
    let from = r.image_start * 588;
    let want = s.pcm(from, got.len() / 4);
    let end = s.audio_leadout() * 588 - skip_end;
    got.chunks(4)
        .zip(want.chunks(4))
        .enumerate()
        .filter(|(k, (g, w))| from + (*k as i64) < end && g != w)
        .count()
}

fn fault(lba: i64, kind: FaultKind) -> Fault {
    Fault {
        lba,
        bytes: 200..260,
        kind,
    }
}

#[test]
fn a_drive_that_refuses_the_lead_out_never_marks_the_last_sector_unreadable() {
    let s = spec();
    let offset = 103;
    // Refused at once, and a drive whose lead-out probe reads but whose
    // later reads into the lead-out fail (as on the real drive).
    for once in [false, true] {
        for mode in [RipMode::Burst, RipMode::TestCopy, RipMode::Paranoid] {
            let tmp = TempDir::new();
            let mut d = AudioDrive::with_medium(s.medium().unwrap()).with_offset(offset);
            d.lead_out_once = once;
            let r = rip(d, &opts(mode, offset), &tmp.0, false, None);
            let what = format!("once {once} {mode:?}");
            assert_eq!(r.status, "ok", "{what}: {:?} {:?}", r.tracks, r.notes);
            assert_eq!(r.read.failed_sectors, 0, "{what}");
            assert_eq!(r.read.padded_end, offset as u64, "{what}");
            assert!(!r.read.lead_out_read, "{what}");
            assert!(
                r.tracks.iter().all(|t| t.suspicious.is_empty()),
                "{what}: {:?}",
                r.tracks
            );
            assert!(
                r.notes
                    .iter()
                    .any(|n| n.contains("lead-out not readable on this drive")
                        && n.contains("103 samples")),
                "{what}: {:?}",
                r.notes
            );
            // Exact up to the last 103 samples, which are silence.
            assert_eq!(wrong_samples(&s, &tmp.0, &r, 103), 0, "{what}");
            let pcm = image_pcm(&tmp.0, &r);
            assert!(pcm[pcm.len() - 103 * 4..].iter().all(|&b| b == 0), "{what}");
            // Test and copy agree (the test pass did not read what the copy
            // could not).
            assert!(
                r.tracks
                    .iter()
                    .all(|t| t.test_crc.is_none()
                        || t.test_crc.as_deref() == Some(t.copy_crc.as_str())),
                "{what}: {:?}",
                r.tracks
            );
        }
    }
}

#[test]
fn a_concealing_drive_is_unverified_unless_accuraterip_matches() {
    let s = spec();
    // The same wrong samples on every read, no C2: nothing can catch it.
    let concealing = || {
        AudioDrive::with_medium(s.medium().unwrap())
            .with_fault(fault(300, FaultKind::Concealed { reads: u32::MAX }))
    };
    let o = opts(RipMode::Paranoid, 0);
    // Without the database flag the rip looks fine: that is the problem.
    let tmp = TempDir::new();
    let r = rip(concealing(), &o, &tmp.0, false, None);
    assert_eq!(r.status, "ok");
    assert!(r.warnings.is_empty());
    assert!(wrong_samples(&s, &tmp.0, &r, 0) > 0);
    // With it: a warning, and every track unverified.
    let tmp = TempDir::new();
    let r = rip(concealing(), &o, &tmp.0, true, None);
    assert_eq!(r.status, "unverified", "{:?}", r.tracks);
    assert!(r.tracks.iter().all(|t| t.status == "unverified"));
    assert!(
        r.warnings[0].contains("verify with AccurateRip or a second drive"),
        "{:?}",
        r.warnings
    );
    let log = fs::read_to_string(tmp.0.join("disc.log")).unwrap();
    assert!(
        log.contains("WARNING:") && log.contains("not verified"),
        "{log}"
    );
    let json = fs::read_to_string(tmp.0.join("disc.json")).unwrap();
    assert!(json.contains("\"warnings\"") && json.contains("\"unverified\""));
    // Verify reads do not change that: the drive conceals the same way on
    // every read (documented in docs/AUDIO.md).
    let tmp = TempDir::new();
    let mut ov = o.clone();
    ov.verify_reads = 2;
    let r = rip(concealing(), &ov, &tmp.0, true, None);
    assert_eq!(r.read.verify_passes, 2);
    assert_eq!(r.read.verify_mismatched_sectors, 0);
    assert_eq!(r.status, "unverified");
    assert!(wrong_samples(&s, &tmp.0, &r, 0) > 0);

    // AccurateRip matching a track makes it "ok"; the damaged track (track 2
    // holds LBA 300) does not match.
    let clean_tmp = TempDir::new();
    let clean = rip(
        AudioDrive::with_medium(s.medium().unwrap()),
        &o,
        &clean_tmp.0,
        false,
        None,
    );
    let id = clean.accuraterip.id;
    let crc = |t: &drivesalvage_audio::session::TrackResult| {
        u32::from_str_radix(t.accuraterip_v2.as_deref().unwrap(), 16).unwrap()
    };
    let body = encode_response(&[ArBlock {
        tracks: id.tracks,
        id1: id.id1,
        id2: id.id2,
        cddb: id.cddb,
        entries: clean
            .tracks
            .iter()
            .map(|t| ArEntry {
                confidence: 5,
                crc: crc(t),
                crc450: 0,
            })
            .collect(),
    }]);
    let fetch = move |_: &str| -> Result<Option<Vec<u8>>, String> { Ok(Some(body.clone())) };
    let tmp = TempDir::new();
    let r = rip(concealing(), &o, &tmp.0, true, Some(&fetch));
    let st: Vec<(u8, &str)> = r
        .tracks
        .iter()
        .map(|t| (t.number, t.status.as_str()))
        .collect();
    let damaged = r
        .tracks
        .iter()
        .find(|t| (t.start..t.end).contains(&300))
        .unwrap()
        .number;
    for (n, status) in &st {
        if *n == damaged {
            assert_eq!(*status, "unverified", "{st:?}");
        } else {
            assert_eq!(*status, "ok", "{st:?}");
        }
    }
    assert_eq!(r.status, "unverified");
}

#[test]
fn verify_reads_catch_concealment_that_changes_between_reads() {
    let s = spec();
    // Test and copy are concealed identically; the third read is right.
    let drive = || {
        AudioDrive::with_medium(s.medium().unwrap())
            .with_fault(fault(250, FaultKind::Concealed { reads: 2 }))
    };
    // Paranoid without verify reads: wrong and "ok".
    let tmp = TempDir::new();
    let r = rip(drive(), &opts(RipMode::Paranoid, 0), &tmp.0, false, None);
    assert_eq!(r.status, "ok");
    assert!(wrong_samples(&s, &tmp.0, &r, 0) > 0);
    // With one verify read: the sector differs, is re-read and voted right.
    let tmp = TempDir::new();
    let mut o = opts(RipMode::Paranoid, 0);
    o.verify_reads = 1;
    let r = rip(drive(), &o, &tmp.0, false, None);
    assert_eq!(r.read.verify_mismatched_sectors, 1, "{:?}", r.read.notes);
    assert_eq!(r.status, "ok", "{:?}", r.tracks);
    assert_eq!(wrong_samples(&s, &tmp.0, &r, 0), 0);
    assert!(r.read.settled_sectors >= 1);
    // Burst with a verify read: reported, not repaired.
    let tmp = TempDir::new();
    let mut o = opts(RipMode::Burst, 0);
    o.verify_reads = 1;
    let d = AudioDrive::with_medium(s.medium().unwrap())
        .with_fault(fault(250, FaultKind::Concealed { reads: 1 }));
    let r = rip(d, &o, &tmp.0, false, None);
    assert_eq!(r.status, "suspicious");
    let why: Vec<&str> = r
        .tracks
        .iter()
        .flat_map(|t| t.suspicious.iter().map(|x| x.reason.as_str()))
        .collect();
    assert_eq!(why, vec!["a verify re-read differed"]);
    // Out of range.
    let mut bad = opts(RipMode::Burst, 0);
    bad.verify_reads = 9;
    assert!(bad.check().is_err());
}
