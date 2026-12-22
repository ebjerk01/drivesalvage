// SPDX-License-Identifier: GPL-3.0-or-later
//! `compare`: rips against their sources, shifted, damaged, split into
//! tracks, FLAC-encoded and as BIN/CUE.
//!
//! Provenance: our own tests; generated audio only.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use drivesalvage_audio::compare::{compare, open, InputKind, Options};
use drivesalvage_audio::{flac, wav};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "ds-compare-test-{}-{}",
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

/// `n` samples: `silence` of digital silence, then pseudo-random audio.
fn audio(n: usize, silence: usize, seed: u64) -> Vec<u8> {
    let mut z = seed;
    let mut v = Vec::with_capacity(n * 4);
    for i in 0..n {
        if i < silence {
            v.extend_from_slice(&[0; 4]);
            continue;
        }
        z = z
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        v.extend_from_slice(&((z >> 32) as u32).to_le_bytes());
    }
    v
}

/// The source moved by `shift` samples (positive: later), zero-filled, same
/// length.
fn shifted(src: &[u8], shift: i64) -> Vec<u8> {
    let n = src.len() as i64 / 4;
    let mut out = vec![0u8; src.len()];
    for q in 0..n {
        let p = q - shift;
        if (0..n).contains(&p) {
            out[q as usize * 4..q as usize * 4 + 4]
                .copy_from_slice(&src[p as usize * 4..p as usize * 4 + 4]);
        }
    }
    out
}

fn write_wav(p: &Path, pcm: &[u8]) {
    let mut b = wav::header(pcm.len() as u32).to_vec();
    b.extend_from_slice(pcm);
    fs::write(p, b).unwrap();
}

fn write_flac(p: &Path, pcm: &[u8]) {
    let mut e = flac::Encoder::new(Cursor::new(Vec::new()), "test", &[]).unwrap();
    e.write_pcm(pcm).unwrap();
    fs::write(p, e.finish().unwrap().into_inner()).unwrap();
}

fn run(src: &Path, rip: &Path) -> drivesalvage_audio::compare::Comparison {
    compare(open(src).unwrap(), open(rip).unwrap(), Options::default()).unwrap()
}

#[test]
fn a_shifted_rip_is_identical_after_the_shift() {
    let t = TempDir::new();
    let src = audio(3 * 44_100, 5_000, 1);
    write_wav(&t.0.join("src.wav"), &src);
    for shift in [6i64, -6, 667, -1164, 0] {
        let rip = t.0.join(format!("rip{shift}.raw"));
        fs::write(&rip, shifted(&src, shift)).unwrap();
        let c = run(&t.0.join("src.wav"), &rip);
        assert!(c.shift_found, "{shift}");
        assert_eq!(c.shift_samples, shift);
        assert!(c.identical, "{shift}: {c:?}");
        assert_eq!(c.source.kind, InputKind::Wav);
        assert_eq!(c.rip.kind, InputKind::Raw);
        let a = shift.unsigned_abs();
        assert_eq!(c.compared_samples, 3 * 44_100 - a);
        if shift > 0 {
            assert_eq!((c.rip.uncompared.lead, c.source.uncompared.tail), (a, a));
        } else if shift < 0 {
            assert_eq!((c.source.uncompared.lead, c.rip.uncompared.tail), (a, a));
        }
    }
}

#[test]
fn damage_is_counted_in_source_positions() {
    let t = TempDir::new();
    let src = audio(2 * 44_100, 0, 2);
    let mut rip = shifted(&src, -30);
    // A dropout of 200 samples at rip sample 50 000 (source 50 030) and one
    // changed sample at rip 70 000 (source 70 030).
    rip[50_000 * 4..50_200 * 4].fill(0);
    rip[70_000 * 4] ^= 0x55;
    write_wav(&t.0.join("src.wav"), &src);
    write_flac(&t.0.join("rip.flac"), &rip);
    let c = run(&t.0.join("src.wav"), &t.0.join("rip.flac"));
    assert_eq!(c.shift_samples, -30);
    assert_eq!(c.rip.kind, InputKind::Flac);
    assert!(!c.identical);
    assert_eq!(c.mismatched_samples, 201);
    assert_eq!(c.zeroed_samples, 200);
    assert_eq!(c.mismatch_ranges, vec![[50_030, 50_230], [70_030, 70_031]]);
}

#[test]
fn folders_and_bin_cue() {
    let t = TempDir::new();
    let a = audio(44_100 + 588 * 10, 1_000, 3);
    let b = audio(588 * 50, 0, 4);
    let src = t.0.join("tracks");
    fs::create_dir(&src).unwrap();
    write_wav(&src.join("01.wav"), &a);
    write_flac(&src.join("02.flac"), &b);
    fs::write(src.join("notes.txt"), "ignored").unwrap();
    // A burn read back: one BIN, two audio tracks and a data track.
    let mut bin = [a.clone(), b.clone()].concat();
    bin.extend(vec![0x11u8; 2352 * 20]);
    fs::write(t.0.join("disc.bin"), &bin).unwrap();
    let t2 = a.len() / 2352;
    let t3 = t2 + b.len() / 2352;
    let msf = |l: usize| format!("{:02}:{:02}:{:02}", l / 4500, l / 75 % 60, l % 75);
    fs::write(
        t.0.join("disc.cue"),
        format!(
            "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 \
             AUDIO\n    INDEX 01 {}\n  TRACK 03 MODE1/2352\n    INDEX 01 {}\n",
            msf(t2),
            msf(t3)
        ),
    )
    .unwrap();
    let c = run(&src, &t.0.join("disc.cue"));
    assert_eq!(c.source.kind, InputKind::Folder);
    assert_eq!(c.source.files, 2);
    assert_eq!(c.rip.kind, InputKind::Image);
    assert_eq!(c.shift_samples, 0);
    assert!(c.identical, "{c:?}");
    assert_eq!(c.compared_samples as usize, (a.len() + b.len()) / 4);
    assert_eq!(c.rip.uncompared.tail, 0, "the data track is not audio");
}

#[test]
fn unrelated_audio_does_not_align() {
    let t = TempDir::new();
    fs::write(t.0.join("a.raw"), audio(44_100, 0, 5)).unwrap();
    fs::write(t.0.join("b.raw"), audio(44_100, 0, 6)).unwrap();
    let c = run(&t.0.join("a.raw"), &t.0.join("b.raw"));
    assert!(!c.shift_found);
    assert!(!c.identical);
    assert_eq!(c.shift_samples, 0);
    // A given shift is used as is.
    let c = compare(
        open(&t.0.join("a.raw")).unwrap(),
        open(&t.0.join("a.raw")).unwrap(),
        Options {
            shift: Some(0),
            ..Options::default()
        },
    )
    .unwrap();
    assert!(c.identical);
    assert!(open(&t.0.join("missing.wav")).is_err());
}
