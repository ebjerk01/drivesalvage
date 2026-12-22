// SPDX-License-Identifier: GPL-3.0-or-later
//! Faithful replay: captured samples and mapfiles, off by default, repeatable.
//!
//! Provenance: our own tests; generated data only.

mod common;

use std::fs;
use std::path::Path;

use common::*;
use drivesalvage_core::mmc;
use drivesalvage_merge::{c2_set, ReadSample, SampleStore, SourceId};
use drivesalvage_transport::mmc::PageControl;
use drivesalvage_transport::MmcCommand;
use drivesalvage_vdrive::{MediaKind, Medium, Replay, SampleChoice, VirtualDrive};

const C2: u8 = 0xF8 | (0b01 << 1);
const C2_BLOCK: u8 = 0xF8 | (0b10 << 1);

fn src() -> SourceId {
    SourceId::new("test drive", 0, "read-cd-raw-c2")
}

/// `good` with bytes `range` changed, and C2 pointers flagging them if `flag`.
fn smeared(good: &[u8], range: std::ops::Range<usize>, flag: bool) -> (Vec<u8>, Vec<u8>) {
    let mut b = good.to_vec();
    let mut c2 = vec![0u8; 294];
    for i in range {
        b[i] ^= 0x5A;
        if flag {
            c2_set(&mut c2, i, true);
        }
    }
    (b, c2)
}

/// A 20-sector Mode 1 disc and a store with evidence for LBAs 3 to 7.
fn setup(tmp: &Tmp) -> (std::path::PathBuf, std::path::PathBuf, Vec<u8>) {
    let (cue, bin) = data_cue(tmp, 20, 11);
    let sector = |l: usize| &bin[l * S..(l + 1) * S];
    let path = tmp.p("s.dsm");
    let mut store = SampleStore::create(&path, S).unwrap();
    store
        .append(&ReadSample::failed(3, 1, src(), Some((3, 0x11, 5))))
        .unwrap();
    store
        .append(&ReadSample::failed(4, 1, src(), None))
        .unwrap();
    for (range, flag) in [(100..110, true), (1000..1010, true), (0..0, false)] {
        let (b, c2) = smeared(sector(5), range, flag);
        store
            .append(&ReadSample::data(5, 1, src(), b, Some(c2)))
            .unwrap();
    }
    let (b, c2) = smeared(sector(6), 16..2016, false);
    store
        .append(&ReadSample::data(6, 1, src(), b, Some(c2)))
        .unwrap();
    let (b, c2) = smeared(sector(7), 500..530, true);
    store
        .append(&ReadSample::data(7, 1, src(), b, Some(c2)))
        .unwrap();
    store.sync().unwrap();
    drop(store);
    (cue, path, bin)
}

fn replaying(cue: &Path, store: &Path, choice: SampleChoice) -> VirtualDrive {
    let mut m = open(cue, None);
    let r = Replay::open(store, m.layout(), choice).unwrap();
    m.set_replay(r).unwrap();
    drive(m)
}

#[test]
fn replay_is_off_by_default() {
    let tmp = Tmp::new("off");
    let (cue, _store, bin) = setup(&tmp);
    let mut d = drive(open(&cue, None));
    assert!(d.medium().unwrap().replay().is_none());
    assert_eq!(ok(&mut d, &read_cd(0, 20, 0, 0xF8, 0), 20 * S), bin);
    assert_eq!(
        fails(&mut d, &read_cd(5, 1, 0, C2, 0), S + 294),
        (5, 0x24, 0)
    );
    let c = mmc::parse_configuration(&ok(
        &mut d,
        MmcCommand::get_configuration(0, 0, 8192).cdb(),
        8192,
    ))
    .unwrap();
    assert!(!c.cd_read.unwrap().c2_flags);
}

#[test]
fn store_replay_returns_captured_reads() {
    let tmp = Tmp::new("store");
    let (cue, store, bin) = setup(&tmp);
    let sector = |l: usize| bin[l * S..(l + 1) * S].to_vec();
    let mut d = replaying(&cue, &store, SampleChoice::Rotate);
    let summary = d.medium().unwrap().replay().unwrap().summary();
    assert!(summary.contains("7 samples of 5 LBAs"), "{summary}");

    // The drive now reports C2 support, and nothing else about it changed.
    let c = mmc::parse_configuration(&ok(
        &mut d,
        MmcCommand::get_configuration(0, 0, 8192).cdb(),
        8192,
    ))
    .unwrap();
    assert!(c.cd_read.unwrap().c2_flags);
    let page = ok(
        &mut d,
        MmcCommand::mode_sense10(PageControl::Current, 0x2A, 256).cdb(),
        256,
    );
    let caps =
        mmc::parse_capabilities_page(&mmc::parse_mode_sense10(&page).unwrap()[0].bytes).unwrap();
    assert!(caps.c2_pointers);
    let mut plain = drive(open(&cue, None));
    assert_eq!(
        ok(&mut d, MmcCommand::inquiry(96).cdb(), 96),
        ok(&mut plain, MmcCommand::inquiry(96).cdb(), 96)
    );

    // Failed samples: the captured sense, or UNRECOVERED READ ERROR.
    let (cmd3, _) = cmd(&mut d, &read_cd(2, 3, 0, C2, 0), 3 * (S + 294));
    let s = cmd3.sense().unwrap();
    assert_eq!((s.key, s.asc, s.ascq, s.information), (3, 0x11, 5, Some(3)));
    assert_eq!(cmd3.transferred, S + 294, "LBA 2 came through first");
    assert_eq!(fails(&mut d, &read10(4, 1), 2048), (3, 0x11, 0));

    // LBA 5 rotates through its three samples, C2 included.
    let mut seen = Vec::new();
    for _ in 0..4 {
        let got = ok(&mut d, &read_cd(5, 1, 0, C2, 0), S + 294);
        seen.push(got);
    }
    let want = |range, flag| {
        let (b, c2) = smeared(&sector(5), range, flag);
        [b, c2].concat()
    };
    assert_eq!(seen[0], want(100..110, true));
    assert_eq!(seen[1], want(1000..1010, true));
    assert_eq!(seen[2], want(0..0, false));
    assert_eq!(seen[3], seen[0]);
    // The block error byte: the OR of the pointers, then a pad byte.
    let got = ok(&mut d, &read_cd(5, 1, 0, C2_BLOCK, 0), S + 296);
    assert_ne!(got[S], 0);
    assert_eq!(got[S + 1], 0);
    assert_eq!(got[S + 2..], want(1000..1010, true)[S..]);

    // Cooked reads decode like a drive: flagged errors are corrected, too much
    // damage is L-EC UNCORRECTABLE.
    assert_eq!(ok(&mut d, &read10(7, 1), 2048), sector(7)[16..2064]);
    assert_eq!(ok(&mut d, &read10(5, 1), 2048), sector(5)[16..2064]);
    let (c, _) = cmd(&mut d, &read10(6, 1), 2048);
    let s = c.sense().unwrap();
    assert_eq!((s.key, s.asc, s.ascq, s.information), (3, 0x11, 5, Some(6)));
    // ...while READ CD hands the damaged bytes over as captured.
    let raw6 = ok(&mut d, &read_cd(6, 1, 0, C2, 0), S + 294);
    assert_eq!(raw6[..S], smeared(&sector(6), 16..2016, false).0[..]);
    // LBAs without samples read from the image.
    assert_eq!(
        ok(&mut d, &read_cd(10, 2, 0, 0xF8, 0), 2 * S),
        bin[10 * S..12 * S]
    );
}

#[test]
fn replay_is_deterministic() {
    let tmp = Tmp::new("seed");
    let (cue, store, _) = setup(&tmp);
    let run = |choice| {
        let mut d = replaying(&cue, &store, choice);
        (0..12)
            .map(|_| ok(&mut d, &read_cd(5, 1, 0, C2, 0), S + 294))
            .collect::<Vec<_>>()
    };
    let a = run(SampleChoice::Seeded(42));
    assert_eq!(a, run(SampleChoice::Seeded(42)));
    let distinct: std::collections::HashSet<_> = a.iter().collect();
    assert!(distinct.len() > 1, "twelve seeded draws from three samples");
    assert_eq!(run(SampleChoice::Rotate), run(SampleChoice::Rotate));
    let fixed = run(SampleChoice::Fixed(1));
    assert!(fixed.iter().all(|x| *x == fixed[0]));
    assert_eq!(fixed[0], run(SampleChoice::Rotate)[1]);
    // Rewinding starts the sequence again.
    let mut d = replaying(&cue, &store, SampleChoice::Rotate);
    let first = ok(&mut d, &read_cd(5, 1, 0, C2, 0), S + 294);
    ok(&mut d, &read_cd(5, 1, 0, C2, 0), S + 294);
    d.medium_mut().unwrap().replay_mut().unwrap().rewind();
    assert_eq!(ok(&mut d, &read_cd(5, 1, 0, C2, 0), S + 294), first);
}

#[test]
fn mapfile_replay_fails_unfinished_blocks() {
    let tmp = Tmp::new("map");
    let (iso, data) = iso(&tmp, "m.iso", 50, 4);
    let map = tmp.p("m.map");
    fs::write(
        &map,
        "# test\n0x00000000 + 1\n0x00000000 0x00005000 +\n0x00005000 0x00001800 -\n\
         0x00006800 0x00000400 /\n0x00006C00 0x00012400 +\n",
    )
    .unwrap();
    let mut m = open(&iso, None);
    let r = Replay::open(&map, m.layout(), SampleChoice::Rotate).unwrap();
    assert_eq!(r.bad_ranges(), vec![10..14]);
    assert!(r.summary().contains("4 unreadable sectors"));
    m.set_replay(r).unwrap();
    let mut d = drive(m);
    let (c, got) = cmd(&mut d, &read10(8, 8), 8 * 2048);
    let s = c.sense().unwrap();
    assert_eq!(
        (s.key, s.asc, s.ascq, s.information),
        (3, 0x11, 0, Some(10))
    );
    assert_eq!(got, data[8 * 2048..10 * 2048]);
    assert_eq!(fails(&mut d, &read10(13, 1), 2048), (3, 0x11, 0));
    assert_eq!(ok(&mut d, &read10(14, 36), 36 * 2048), data[14 * 2048..]);
    // No C2 from a mapfile.
    assert_eq!(
        fails(&mut d, &read_cd(0, 1, 0, C2, 0), S + 294),
        (5, 0x24, 0)
    );
}

#[test]
fn raw_store_needs_a_cd() {
    let tmp = Tmp::new("rawdvd");
    let (cue, store, _) = setup(&tmp);
    let (iso, _) = iso(&tmp, "d.iso", 20, 1);
    let mut dvd = Medium::open(&iso, Some(MediaKind::DvdRom)).unwrap();
    let r = Replay::open(&store, dvd.layout(), SampleChoice::Rotate).unwrap();
    assert!(dvd.set_replay(r).is_err());
    assert!(Replay::open(&cue, dvd.layout(), SampleChoice::Rotate).is_err());
}

#[test]
fn replay_refuses_non_regular_files() {
    let tmp = Tmp::new("nonreg");
    let (cue, _store, _) = setup(&tmp);
    let m = open(&cue, None);
    // A directory and a character device: refused before anything is opened.
    let dir = tmp.p("subdir");
    fs::create_dir(&dir).unwrap();
    for p in [dir.as_path(), Path::new("/dev/null")] {
        let err = Replay::open(p, m.layout(), SampleChoice::Rotate).unwrap_err();
        assert!(
            err.to_string().contains("not a regular file"),
            "{p:?}: {err}"
        );
    }
}
