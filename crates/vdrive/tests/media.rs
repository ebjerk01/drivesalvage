// SPDX-License-Identifier: GPL-3.0-or-later
//! Media sources (mixed-mode CUE, CloneCD with subchannel, multi-session, ISO)
//! and the tray: media change, eject, load and the lock.
//!
//! Provenance: our own tests; generated images only.

mod common;

use std::fs;

use common::*;
use drivesalvage_cdsector::synth::Rng;
use drivesalvage_cdsector::{analyze, build_sector, Mode, Msf};
use drivesalvage_core::mmc;
use drivesalvage_formats::subq;
use drivesalvage_transport::MmcCommand;
use drivesalvage_vdrive::{DriveConfig, MediaKind, VirtualDrive};

#[test]
fn mixed_mode_cue_reads() {
    let tmp = Tmp::new("mixed");
    let (cue, t1, t2, t3) = mixed(&tmp);
    let m = open(&cue, None);
    assert_eq!(m.kind(), MediaKind::CdRom);
    assert_eq!(m.capacity(), 825);
    let mut d = drive(m);
    // Cooked reads of the data track are its user data.
    let user = ok(&mut d, &read10(0, 300), 300 * 2048);
    for lba in [0usize, 150, 299] {
        assert_eq!(
            user[lba * 2048..(lba + 1) * 2048],
            t1[lba * S + 16..lba * S + 2064]
        );
    }
    // Audio is not readable with READ (10); the sense names the LBA.
    let (c, got) = cmd(&mut d, &read10(298, 4), 4 * 2048);
    let s = c.sense().unwrap();
    assert_eq!((s.key, s.asc, s.information), (5, 0x64, Some(300)));
    assert_eq!(got.len(), 2 * 2048);
    // The stored pregap of track 2 and the audio of track 3.
    assert_eq!(
        ok(&mut d, &read_cd(300, 150, 1, 0x10, 0), 150 * S),
        t2[..150 * S]
    );
    assert_eq!(ok(&mut d, &read_cd(725, 100, 1, 0xF8, 0), 100 * S), t3[..]);
    // The unstored pregap of track 3 is silence, in index 00.
    let gap = ok(&mut d, &read_cd(650, 75, 1, 0x10, 0), 75 * S);
    assert!(gap.iter().all(|&b| b == 0));
    let q = ok(&mut d, &read_cd(650, 1, 0, 0x00, 2), 16);
    assert_eq!(q[..12], subq::position_q(0, 3, 0, 74, 650));
    assert_eq!(q[15], 0x80);
}

#[test]
fn iso_as_cd_synthesizes_raw_sectors() {
    let tmp = Tmp::new("isocd");
    let (iso, data) = iso(&tmp, "s.iso", 40, 9);
    let mut d = drive(open(&iso, None));
    assert_eq!(d.medium().unwrap().kind(), MediaKind::CdRom);
    let raw = ok(&mut d, &read_cd(7, 1, 2, 0xF8, 0), S);
    let raw: [u8; S] = raw.try_into().unwrap();
    let want = build_sector(
        Mode::Mode1,
        Msf::from_lba(7).unwrap(),
        &data[7 * 2048..8 * 2048],
    )
    .unwrap();
    assert_eq!(raw, want);
    assert!(analyze(&raw).edc_ok());
    assert_eq!(
        ok(&mut d, &read_cd(7, 1, 2, 0x10, 0), S),
        data[7 * 2048..8 * 2048]
    );
    // A large ISO is a DVD by default; a CD cannot hold it.
    let big = tmp.p("big.iso");
    fs::File::create(&big)
        .unwrap()
        .set_len(360_001 * 2048)
        .unwrap(); // sparse
    assert_eq!(open(&big, None).kind(), MediaKind::DvdRom);
    assert_eq!(open(&big, Some(MediaKind::BdRom)).kind(), MediaKind::BdRom);
    // A mixed-mode disc cannot be a DVD.
    let (cue, ..) = mixed(&tmp);
    assert!(drivesalvage_vdrive::Medium::open(&cue, Some(MediaKind::DvdRom)).is_err());
}

const CCD: &str = "[CloneCD]\nVersion=3\n[Disc]\nTocEntries=4\nSessions=1\n\
    DataTracksScrambled=0\nCDTextLength=0\nCATALOG=0000000000000\n[Session 1]\nPreGapMode=1\nPreGapSubC=0\n\
    [Entry 0]\nSession=1\nPoint=0xa0\nADR=0x01\nControl=0x04\nPMin=1\nPSec=0\nPFrame=0\n\
    [Entry 1]\nSession=1\nPoint=0xa1\nADR=0x01\nControl=0x04\nPMin=1\n\
    [Entry 2]\nSession=1\nPoint=0xa2\nADR=0x01\nControl=0x04\nPMin=0\nPSec=3\nPFrame=25\n\
    [Entry 3]\nSession=1\nPoint=0x01\nADR=0x01\nControl=0x04\nPMin=0\nPSec=2\nPFrame=0\n\
    [TRACK 1]\nMODE=1\nINDEX 1=0\n";

#[test]
fn clonecd_with_subchannel() {
    let tmp = Tmp::new("ccd");
    let mut rng = Rng::new(5);
    let img = raw_track(&mut rng, Mode::Mode1, 0, 100);
    // A subchannel with a recognisable R-W pattern and Q as recorded.
    let mut sub = Vec::with_capacity(100 * 96);
    for lba in 0..100i64 {
        let mut s = [0u8; 96];
        s[12..24].copy_from_slice(&subq::position_q(4, 1, 1, lba as u32, lba));
        for (i, b) in s[24..].iter_mut().enumerate() {
            *b = (lba as u8).wrapping_mul(31) ^ i as u8;
        }
        sub.extend_from_slice(&s);
    }
    fs::write(tmp.p("c.img"), &img).unwrap();
    fs::write(tmp.p("c.sub"), &sub).unwrap();
    fs::write(tmp.p("c.ccd"), CCD).unwrap();
    let mut d = drive(open(&tmp.p("c.ccd"), None));
    assert_eq!(d.medium().unwrap().capacity(), 100);
    for lba in [0usize, 42, 99] {
        let got = ok(&mut d, &read_cd(lba as i32, 1, 0, 0xF8, 1), S + 96);
        assert_eq!(got[..S], img[lba * S..(lba + 1) * S]);
        let stored: [u8; 96] = sub[lba * 96..(lba + 1) * 96].try_into().unwrap();
        assert_eq!(got[S..], subq::interleave(&stored));
        let q = ok(&mut d, &read_cd(lba as i32, 1, 0, 0x00, 2), 16);
        assert_eq!(q[..12], stored[12..24]);
        let rw = ok(&mut d, &read_cd(lba as i32, 1, 0, 0x00, 4), 96);
        assert_eq!(
            rw,
            subq::interleave(&stored)
                .iter()
                .map(|b| b & 0x3F)
                .collect::<Vec<u8>>()
        );
    }
    // The raw TOC is the one recorded.
    let raw = mmc::parse_raw_toc(&ok(&mut d, &read_toc(2, false, 0, 4096), 4096)).unwrap();
    assert_eq!(raw.entries.len(), 4);
    assert_eq!(raw.sessions()[0].lead_out_lba, Some(100));
}

const MULTI_CCD: &str = "[CloneCD]\nVersion=3\n[Disc]\nTocEntries=9\nSessions=2\n\
    DataTracksScrambled=0\nCDTextLength=0\n[Session 1]\nPreGapMode=0\nPreGapSubC=0\n\
    [Session 2]\nPreGapMode=2\nPreGapSubC=0\n\
    [Entry 0]\nSession=1\nPoint=0xa0\nADR=0x01\nControl=0x00\nPMin=1\nPSec=0\nPFrame=0\n\
    [Entry 1]\nSession=1\nPoint=0xa1\nADR=0x01\nControl=0x00\nPMin=1\n\
    [Entry 2]\nSession=1\nPoint=0xa2\nADR=0x01\nControl=0x00\nPMin=0\nPSec=3\nPFrame=25\n\
    [Entry 3]\nSession=1\nPoint=0x01\nADR=0x01\nControl=0x00\nPMin=0\nPSec=2\nPFrame=0\n\
    [Entry 4]\nSession=1\nPoint=0xb0\nADR=0x05\nControl=0x00\nAMin=0\nASec=4\nAFrame=0\nPMin=79\nPSec=59\nPFrame=74\n\
    [Entry 5]\nSession=2\nPoint=0xa0\nADR=0x01\nControl=0x04\nPMin=2\nPSec=32\nPFrame=0\n\
    [Entry 6]\nSession=2\nPoint=0xa1\nADR=0x01\nControl=0x04\nPMin=2\n\
    [Entry 7]\nSession=2\nPoint=0xa2\nADR=0x01\nControl=0x04\nPMin=0\nPSec=4\nPFrame=50\n\
    [Entry 8]\nSession=2\nPoint=0x02\nADR=0x01\nControl=0x04\nPMin=0\nPSec=4\nPFrame=0\n\
    [TRACK 1]\nMODE=0\nINDEX 1=0\n[TRACK 2]\nMODE=2\nINDEX 1=150\n";

#[test]
fn multi_session_clonecd() {
    let tmp = Tmp::new("multi");
    let mut rng = Rng::new(44);
    let mut img = noise(&mut rng, 150 * S);
    let form1 = raw_track(&mut rng, Mode::Mode2Form1, 150, 50);
    img.extend_from_slice(&form1);
    fs::write(tmp.p("m.img"), &img).unwrap();
    fs::write(tmp.p("m.ccd"), MULTI_CCD).unwrap();
    let mut d = drive(open(&tmp.p("m.ccd"), None));

    let raw = mmc::parse_raw_toc(&ok(&mut d, &read_toc(2, false, 0, 4096), 4096)).unwrap();
    assert_eq!((raw.first_session, raw.last_session), (1, 2));
    let s = raw.sessions();
    assert_eq!(s.len(), 2);
    assert_eq!(
        (s[1].first_track, s[1].disc_type, s[1].lead_out_lba),
        (Some(2), Some(0x20), Some(200))
    );
    // Session 1's B0 pointer comes back as recorded, after its tracks.
    let points: Vec<(u8, u8)> = raw.entries.iter().map(|e| (e.session, e.point)).collect();
    assert_eq!(
        points,
        [
            (1, 0xA0),
            (1, 0xA1),
            (1, 0xA2),
            (1, 1),
            (1, 0xB0),
            (2, 0xA0),
            (2, 0xA1),
            (2, 0xA2),
            (2, 2)
        ]
    );
    // From session 2 on.
    let raw2 = mmc::parse_raw_toc(&ok(&mut d, &read_toc(2, false, 2, 4096), 4096)).unwrap();
    assert!(raw2.entries.iter().all(|e| e.session == 2));
    assert_eq!(
        fails(&mut d, &read_toc(2, false, 3, 4096), 4096),
        (5, 0x24, 0)
    );

    let si = mmc::parse_session_info(&ok(&mut d, &read_toc(1, false, 0, 12), 12)).unwrap();
    assert_eq!(
        (
            si.last_session,
            si.first_track_last_session,
            si.last_session_start_lba
        ),
        (2, 2, 150)
    );
    let di =
        mmc::parse_disc_info(&ok(&mut d, MmcCommand::read_disc_information(34).cdb(), 34)).unwrap();
    assert_eq!(
        (
            di.sessions,
            di.first_track_last_session,
            di.last_track_last_session
        ),
        (2, 2, 2)
    );
    let cap = mmc::parse_capacity(&ok(&mut d, MmcCommand::read_capacity().cdb(), 8)).unwrap();
    assert_eq!(cap.last_lba, 199);
    // Form 1 sectors read cooked; the area between the sessions does not read.
    assert_eq!(ok(&mut d, &read10(150, 1), 2048), form1[24..2072]);
    assert_eq!(ok(&mut d, &read_cd(150, 1, 4, 0xF8, 0), S), form1[..S]);
    assert_eq!(fails(&mut d, &read10(120, 1), 2048), (5, 0x21, 0));
    // Session 1 is audio: its track size runs to its own lead-out.
    let ti = mmc::parse_track_info(&ok(
        &mut d,
        MmcCommand::read_track_information(drivesalvage_transport::mmc::TrackAddress::Track, 1, 48)
            .cdb(),
        48,
    ))
    .unwrap();
    assert_eq!((ti.session, ti.size), (1, 100));
}

#[test]
fn media_change_reports_unit_attention() {
    let tmp = Tmp::new("ua");
    let (iso_a, a) = iso(&tmp, "a.iso", 20, 1);
    let (iso_b, b) = iso(&tmp, "b.iso", 30, 2);
    let mut d = drive(open(&iso_a, None));
    ok(&mut d, &TUR, 0);
    assert_eq!(ok(&mut d, &read10(0, 1), 2048), a[..2048]);

    let old = d.insert(open(&iso_b, None)).unwrap();
    assert_eq!(old.capacity(), 20);
    // INQUIRY, GET CONFIGURATION and GESN neither report nor clear the UA.
    ok(&mut d, MmcCommand::inquiry(96).cdb(), 96);
    ok(&mut d, MmcCommand::get_configuration(0, 0, 8).cdb(), 8);
    assert_eq!(ok(&mut d, &gesn(0x10, 8), 8), [0, 6, 4, 0x12, 2, 2, 0, 0]);
    assert_eq!(
        ok(&mut d, &gesn(0x10, 8), 8)[4],
        0,
        "the event was consumed"
    );
    // The next other command reports it, once.
    assert_eq!(fails(&mut d, &read10(0, 1), 2048), (6, 0x28, 0));
    ok(&mut d, &TUR, 0);
    assert_eq!(ok(&mut d, &read10(0, 1), 2048), b[..2048]);
    let cap = mmc::parse_capacity(&ok(&mut d, MmcCommand::read_capacity().cdb(), 8)).unwrap();
    assert_eq!(cap.last_lba, 29);

    // REQUEST SENSE returns and clears a pending UA.
    d.insert(open(&iso_a, None));
    let s = ok(&mut d, MmcCommand::request_sense(18, false).cdb(), 18);
    assert_eq!((s[2], s[12]), (6, 0x28));
    ok(&mut d, &TUR, 0);

    // Power-on reset when configured.
    let mut p = VirtualDrive::new(DriveConfig {
        power_on_reset: true,
        ..DriveConfig::default()
    });
    assert_eq!(fails(&mut p, &TUR, 0), (6, 0x29, 0));
    assert_eq!(fails(&mut p, &TUR, 0), (2, 0x3A, 1));
}

#[test]
fn eject_load_and_lock() {
    let tmp = Tmp::new("tray");
    let (iso_a, _) = iso(&tmp, "a.iso", 20, 1);
    let mut d = drive(open(&iso_a, None));
    let eject = [0x1B, 0, 0, 0, 0x02, 0];
    let load = [0x1B, 0, 0, 0, 0x03, 0];
    let lock = [0x1E, 0, 0, 0, 0x01, 0];
    let unlock = [0x1E, 0, 0, 0, 0x00, 0];

    // Locked: the host cannot eject, the button only raises an event.
    ok(&mut d, &lock, 0);
    assert!(d.is_locked());
    assert_eq!(fails(&mut d, &eject, 0), (5, 0x53, 2));
    assert!(!d.request_eject());
    assert_eq!(ok(&mut d, &gesn(0x10, 8), 8)[4..6], [1, 2]);
    ok(&mut d, &unlock, 0);

    ok(&mut d, &eject, 0);
    assert!(d.is_tray_open());
    assert_eq!(fails(&mut d, &TUR, 0), (2, 0x3A, 2));
    assert_eq!(ok(&mut d, &gesn(0x10, 8), 8)[4..6], [3, 1]);
    // Ejecting again is not an error.
    ok(&mut d, &eject, 0);
    ok(&mut d, &load, 0);
    assert_eq!(fails(&mut d, &TUR, 0), (6, 0x28, 0));
    ok(&mut d, &TUR, 0);
    assert_eq!(ok(&mut d, &gesn(0x10, 8), 8)[4..6], [2, 2]);

    // Power conditions ignore LoEj; format layers do not exist.
    ok(&mut d, &[0x1B, 0, 0, 0, 0x22, 0], 0);
    assert!(!d.is_tray_open());
    assert_eq!(fails(&mut d, &[0x1B, 0, 0, 0, 0x06, 0], 0), (5, 0x24, 0));
    // Stop and start.
    ok(&mut d, &[0x1B, 0, 0, 0, 0x00, 0], 0);
    ok(&mut d, &[0x1B, 0, 0, 0, 0x01, 0], 0);

    // Taking the medium out leaves an empty open tray; closing it: no medium.
    assert!(d.take_medium().is_some());
    d.close_tray();
    assert_eq!(fails(&mut d, &TUR, 0), (2, 0x3A, 1));
    assert_eq!(fails(&mut d, &[0x1B, 0, 0, 0, 0x01, 0], 0), (2, 0x3A, 1));
    ok(&mut d, &eject, 0);
    ok(&mut d, &lock, 0);
    assert_eq!(fails(&mut d, &eject, 0), (2, 0x53, 2));
}

#[test]
fn dvd_copyright_information() {
    let tmp = Tmp::new("cpst");
    let (iso_path, _) = iso(&tmp, "v.iso", 40, 3);
    // READ DISC STRUCTURE, Media Type 0 (DVD), layer 0, Format 01h, 8 bytes.
    let rds = |format: u8| [0xAD, 0, 0, 0, 0, 0, 0, format, 0, 8, 0, 0];
    let mut m = open(&iso_path, Some(MediaKind::DvdRom));
    assert_eq!(m.dvd_copyright(), (0, 0));
    m.set_dvd_copyright(0x01, 0xFE).unwrap();
    let mut d = drive(m);
    assert_eq!(ok(&mut d, &rds(0x01), 8), [0, 6, 0, 0, 0x01, 0xFE, 0, 0]);
    assert_eq!(fails(&mut d, &rds(0x02), 8), (5, 0x24, 0));
    // Unprotected by default.
    let mut d = drive(open(&iso_path, Some(MediaKind::DvdRom)));
    assert_eq!(ok(&mut d, &rds(0x01), 8)[4], 0);
    // A CD has no DVD structures; the field cannot be set on one.
    let mut cd = open(&iso_path, Some(MediaKind::CdRom));
    assert!(cd.set_dvd_copyright(1, 0).is_err());
    let mut d = drive(cd);
    assert_eq!(fails(&mut d, &rds(0x01), 8), (5, 0x30, 0x02));
}
