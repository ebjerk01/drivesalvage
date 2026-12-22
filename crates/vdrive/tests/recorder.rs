// SPDX-License-Identifier: GPL-3.0-or-later
//! The writable virtual recorder against the MMC reply parsers: every media
//! kind, every write path (TAO, SAO, sequential DVD/BD, DAO, random
//! writable), blank/format, sessions, simulation, faults, and hostile CDBs.
//! Generated data only.
//!
//! Provenance: our own tests against MMC-3/MMC-6; generated data only.

use drivesalvage_core::mmc;
use drivesalvage_transport::allow_burn as b;
use drivesalvage_vdrive::recorder::{BlankMedia, Disc, Faults, VirtualRecorder};
use drivesalvage_vdrive::sense::Completion;

fn rec(m: BlankMedia) -> VirtualRecorder {
    let mut r = VirtualRecorder::with_blank(m);
    r.config_mut().busy_polls = 0;
    r
}

fn query(r: &mut VirtualRecorder, cdb: &[u8], len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    let c = r.command(cdb, &mut buf);
    assert!(c.is_good(), "{cdb:02x?}: {:?}", c.sense());
    buf.truncate(c.transferred);
    buf
}

fn ok(c: Completion) {
    assert!(c.is_good(), "{:?}", c.sense());
}

fn asc(c: Completion) -> (u8, u8, u8) {
    let s = c.sense().expect("CHECK CONDITION");
    (s.key, s.asc, s.ascq)
}

fn disc_info(r: &mut VirtualRecorder) -> mmc::DiscInfo {
    mmc::parse_disc_info(&query(r, &[0x51, 0, 0, 0, 0, 0, 0, 0, 34, 0], 34)).unwrap()
}

fn track_info(r: &mut VirtualRecorder, ty: u8, value: u32) -> mmc::TrackInfo {
    let v = value.to_be_bytes();
    mmc::parse_track_info(&query(
        r,
        &[0x52, ty, v[0], v[1], v[2], v[3], 0, 0, 48, 0],
        48,
    ))
    .unwrap()
}

fn toc(r: &mut VirtualRecorder) -> mmc::Toc {
    mmc::parse_toc(&query(r, &[0x43, 0, 0, 0, 0, 0, 0, 0x03, 0x24, 0], 804)).unwrap()
}

/// MODE SELECT of page 05h changed with `f`.
fn set_page(r: &mut VirtualRecorder, f: impl FnOnce(&mut [u8])) {
    let mut p = r.page_05().to_vec();
    f(&mut p);
    let mut data = vec![0u8; 8];
    data.extend_from_slice(&p);
    let n = (data.len() as u16).to_be_bytes();
    ok(r.command_out(&[0x55, 0x10, 0, 0, 0, 0, 0, n[0], n[1], 0], &data));
}

fn tao_mode1(r: &mut VirtualRecorder, multi: u8, test: bool) {
    set_page(r, |p| {
        p[2] = 0x40 | if test { 0x10 } else { 0 } | 0x01;
        p[3] = (multi << 6) | 0x04;
        p[4] = 8;
    });
}

fn blocks(n: usize, size: usize, seed: u8) -> Vec<u8> {
    (0..n * size)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn write(r: &mut VirtualRecorder, lba: i32, n: u16, data: &[u8]) -> Completion {
    r.command_out(b::write10(lba, n).cdb(), data)
}

#[test]
fn identifies_itself_and_reports_each_blank_medium() {
    for m in BlankMedia::ALL {
        let mut r = rec(m);
        let inq = mmc::parse_inquiry(&query(&mut r, &[0x12, 0, 0, 0, 96, 0], 96)).unwrap();
        assert_eq!(
            (inq.vendor.as_str(), inq.product.as_str()),
            ("DSTEST", "VIRTUAL RECORDER")
        );
        let cfg = query(&mut r, &[0x46, 0, 0, 0, 0, 0, 0, 0x10, 0, 0], 4096);
        let c = mmc::parse_configuration(&cfg).unwrap();
        assert_eq!(c.current_profile, m.profile(), "{m:?}");
        assert!(c
            .profiles
            .iter()
            .any(|p| p.current && p.number == m.profile()));
        let d = disc_info(&mut r);
        assert_eq!(d.erasable, m.erasable(), "{m:?}");
        if m.random_writable() && !m.preformatted() {
            assert_eq!(d.disc_status, 0);
        } else if m.random_writable() {
            assert_eq!(d.disc_status, 3);
        } else {
            assert_eq!((d.disc_status, d.last_session_state), (0, 0), "{m:?}");
            let t = track_info(&mut r, 1, 1);
            assert!(t.blank && t.next_writable == Some(0), "{m:?} {t:?}");
            assert_eq!(u64::from(t.free_blocks), m.capacity());
        }
    }
}

#[test]
fn tray_lock_and_change_counter() {
    let mut r = rec(BlankMedia::CdR);
    ok(r.command(&[0x1e, 0, 0, 0, 1, 0], &mut []));
    assert!(r.is_locked() && !r.request_eject() && !r.is_tray_open());
    ok(r.command(&[0x1e, 0, 0, 0, 0, 0], &mut []));
    assert!(r.request_eject() && r.is_tray_open());
    r.close_tray();
    // Closing reports a unit attention (medium may have changed).
    assert_eq!(asc(r.command(&[0, 0, 0, 0, 0, 0], &mut [])).1, 0x28);
    assert_eq!(r.stats().changes, 0);
    tao_mode1(&mut r, 0, false);
    ok(write(&mut r, 0, 2, &blocks(2, 2048, 1)));
    assert_eq!(r.stats().changes, 1, "MODE SELECT is no change, a WRITE is");
    // A refused write is not a change.
    assert!(write(&mut r, 99, 1, &blocks(1, 2048, 1)).sense().is_some());
    assert_eq!(r.stats().changes, 1);
}

#[test]
fn cd_r_track_at_once_two_tracks_then_finalize() {
    let mut r = rec(BlankMedia::CdR);
    tao_mode1(&mut r, 0, false);
    let a = blocks(400, 2048, 1);
    for (i, c) in a.chunks(2048 * 20).enumerate() {
        ok(write(&mut r, (i * 20) as i32, 20, c));
    }
    // Not at the NWA: refused.
    assert_eq!(asc(write(&mut r, 999, 1, &a[..2048])).1, 0x21);
    ok(r.command(
        b::close_track_session(false, b::CLOSE_TRACK, 1).cdb(),
        &mut [],
    ));
    let t2 = track_info(&mut r, 1, 0xff);
    assert_eq!(t2.next_writable, Some(400 + 2 + 150));
    let bb = blocks(300, 2048, 7);
    ok(write(&mut r, 552, 300, &bb));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_TRACK, 2).cdb(),
        &mut [],
    ));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_SESSION, 0).cdb(),
        &mut [],
    ));
    let d = disc_info(&mut r);
    assert_eq!((d.disc_status, d.last_session_state), (2, 3));
    let t = toc(&mut r);
    assert_eq!(t.tracks.len(), 2);
    assert_eq!(t.lead_out_lba, Some(852));
    let back = query(&mut r, &[0x28, 0, 0, 0, 0, 10, 0, 0, 5, 0], 5 * 2048);
    assert_eq!(back, a[10 * 2048..15 * 2048]);
    // The starting track: from track 2 on, and AAh for the lead-out alone
    // (how the Linux CDROMREADTOCENTRY ioctl finds the lead-out).
    let from2 = query(&mut r, &[0x43, 0, 0, 0, 0, 0, 2, 0, 100, 0], 100);
    assert_eq!((from2.len(), from2[6], from2[14]), (20, 2, 0xaa));
    let lo = query(&mut r, &[0x43, 0, 0, 0, 0, 0, 0xaa, 0, 100, 0], 100);
    assert_eq!((lo.len(), lo[6]), (12, 0xaa));
    assert_eq!(&lo[8..12], &852i32.to_be_bytes());
    let past = r.command(&[0x43, 0, 0, 0, 0, 0, 3, 0, 100, 0], &mut [0u8; 100]);
    assert_eq!(asc(past), (5, 0x24, 0));
    // A finalized disc takes nothing more.
    assert!(write(&mut r, 852, 1, &a[..2048]).sense().is_some());
}

#[test]
fn read_cd_returns_a_valid_mode1_sector_for_written_user_data() {
    let mut r = rec(BlankMedia::CdR);
    tao_mode1(&mut r, 0, false);
    let a = blocks(300, 2048, 3);
    ok(write(&mut r, 0, 300, &a));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_TRACK, 1).cdb(),
        &mut [],
    ));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_SESSION, 0).cdb(),
        &mut [],
    ));
    let raw = query(&mut r, &[0xbe, 0, 0, 0, 0, 5, 0, 0, 1, 0xf8, 0, 0], 2352);
    assert_eq!(&raw[16..2064], &a[5 * 2048..6 * 2048]);
    assert_eq!(
        &raw[..12],
        &[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]
    );
}

#[test]
fn cd_rw_multisession_appends_a_second_session_and_blank_erases() {
    let mut r = rec(BlankMedia::CdRw);
    tao_mode1(&mut r, 3, false);
    ok(write(&mut r, 0, 300, &blocks(300, 2048, 1)));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_TRACK, 1).cdb(),
        &mut [],
    ));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_SESSION, 0).cdb(),
        &mut [],
    ));
    let d = disc_info(&mut r);
    assert_eq!((d.disc_status, d.sessions), (1, 2));
    let t = track_info(&mut r, 1, 0xff);
    let nwa = t.next_writable.unwrap();
    assert_eq!(nwa, 300 + 6750 + 4500 + 150);
    ok(write(&mut r, nwa as i32, 300, &blocks(300, 2048, 2)));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_TRACK, 2).cdb(),
        &mut [],
    ));
    tao_mode1(&mut r, 0, false);
    ok(r.command(
        b::close_track_session(false, b::CLOSE_SESSION, 0).cdb(),
        &mut [],
    ));
    let d = disc_info(&mut r);
    assert_eq!((d.disc_status, d.sessions), (2, 2));
    let s = query(&mut r, &[0x43, 0, 1, 0, 0, 0, 0, 0, 12, 0], 12);
    assert_eq!(s[3], 2, "last complete session");
    // BLANK minimal brings it back.
    ok(r.command(b::blank(false, b::BLANK_MINIMAL, 0).cdb(), &mut []));
    assert_eq!(disc_info(&mut r).disc_status, 0);
    // CD-R cannot be blanked.
    let mut r = rec(BlankMedia::CdR);
    assert_eq!(asc(r.command(b::blank(false, 0, 0).cdb(), &mut [])).1, 0x30);
}

fn cue(entries: &[[u8; 8]]) -> Vec<u8> {
    entries.iter().flatten().copied().collect()
}

#[test]
fn session_at_once_audio_with_cd_text_and_mixed_mode() {
    let mut r = rec(BlankMedia::CdR);
    set_page(&mut r, |p| {
        p[2] = 0x40 | 0x02;
        p[3] = 0x00;
        p[4] = 0;
    });
    // Track 1 Mode 1 data 300 blocks, track 2 audio 300 blocks, lead-in
    // with CD-TEXT from the host (form 41h).
    let sheet = cue(&[
        [0x41, 0x00, 0x00, 0x41, 0, 0, 0, 0],
        [0x41, 0x01, 0x00, 0x10, 0, 0, 0, 0],
        [0x41, 0x01, 0x01, 0x10, 0, 0, 2, 0],
        [0x01, 0x02, 0x00, 0x00, 0, 0, 6, 0],
        [0x01, 0x02, 0x01, 0x00, 0, 0, 8, 0],
        [0x01, 0xaa, 0x01, 0x01, 0, 0, 12, 0],
    ]);
    ok(r.command_out(b::send_cue_sheet(sheet.len() as u32).cdb(), &sheet));
    // Lead-in: packs as 6-bit symbols, from the lead-in start to -151.
    let pack: Vec<u8> = (0..18u8)
        .map(|i| i.wrapping_mul(13).wrapping_add(0x80))
        .collect();
    let mut sym = Vec::new();
    for c in pack.chunks(3) {
        let v = (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
        for k in (0..4).rev() {
            sym.push(((v >> (6 * k)) & 0x3f) as u8);
        }
    }
    let leadin_block: Vec<u8> = sym.iter().cycle().take(96).copied().collect();
    let start = -11634i32;
    for lba in start..-150 {
        ok(write(&mut r, lba, 1, &leadin_block));
    }
    // Track 1: pregap and data (2048) from -150 to 300; track 2: pregap
    // and audio (2352) from 300 to the lead-out at 750.
    let data = blocks(450, 2048, 5);
    ok(write(&mut r, -150, 450, &data));
    let audio = blocks(450, 2352, 9);
    ok(write(&mut r, 300, 450, &audio));
    ok(r.command(b::synchronize_cache(false).cdb(), &mut []));
    let d = disc_info(&mut r);
    assert_eq!((d.disc_status, d.last_session_state), (2, 3));
    let t = toc(&mut r);
    assert_eq!(t.tracks.len(), 2);
    assert_eq!(t.lead_out_lba, Some(750));
    assert!(t.tracks[0].control.data && !t.tracks[1].control.data);
    let packs = r.disc().unwrap().cd_text_packs();
    assert_eq!(packs.len(), 1);
    assert_eq!(packs[0].to_vec(), pack);
    let t5 = query(&mut r, &[0x43, 0, 5, 0, 0, 0, 0, 0x10, 0, 0], 4096);
    assert_eq!(&t5[4..22], &pack[..]);
    // Audio reads back through READ CD.
    let raw = query(
        &mut r,
        &[0xbe, 0x04, 0, 0, 0x01, 0xc2, 0, 0, 1, 0x10, 0, 0],
        2352,
    );
    assert_eq!(raw, audio[150 * 2352..151 * 2352]);
    let user = query(&mut r, &[0x28, 0, 0, 0, 0, 7, 0, 0, 1, 0], 2048);
    assert_eq!(user, data[157 * 2048..158 * 2048]);
}

#[test]
fn session_at_once_stopped_early_leaves_a_damaged_disc() {
    let mut r = rec(BlankMedia::CdR);
    set_page(&mut r, |p| {
        p[2] = 0x42;
        p[4] = 8;
    });
    let sheet = cue(&[
        [0x41, 0x00, 0x00, 0x01, 0, 0, 0, 0],
        [0x41, 0x01, 0x00, 0x10, 0, 0, 0, 0],
        [0x41, 0x01, 0x01, 0x10, 0, 0, 2, 0],
        [0x41, 0xaa, 0x01, 0x01, 0, 0, 10, 0],
    ]);
    ok(r.command_out(b::send_cue_sheet(sheet.len() as u32).cdb(), &sheet));
    ok(write(&mut r, -150, 200, &blocks(200, 2048, 1)));
    ok(r.command(b::synchronize_cache(false).cdb(), &mut []));
    let d = disc_info(&mut r);
    assert_eq!((d.disc_status, d.last_session_state), (2, 2));
}

#[test]
fn test_write_records_nothing() {
    for m in [BlankMedia::CdR, BlankMedia::DvdMinusR] {
        let mut r = rec(m);
        if m.is_cd() {
            tao_mode1(&mut r, 0, true);
        } else {
            set_page(&mut r, |p| {
                p[2] = 0x40 | 0x10;
                p[4] = 8;
            });
        }
        ok(write(&mut r, 0, 64, &blocks(64, 2048, 1)));
        ok(write(&mut r, 64, 64, &blocks(64, 2048, 1)));
        assert_eq!(
            asc(write(&mut r, 0, 1, &[0u8; 2048])).1,
            0x21,
            "simulated NWA advances"
        );
        ok(r.command(
            b::close_track_session(false, b::CLOSE_TRACK, 1).cdb(),
            &mut [],
        ));
        ok(r.command(
            b::close_track_session(false, b::CLOSE_SESSION, 0).cdb(),
            &mut [],
        ));
        ok(r.command(b::synchronize_cache(false).cdb(), &mut []));
        assert_eq!(disc_info(&mut r).disc_status, 0, "{m:?}");
        assert!(r.disc().unwrap().sectors.is_empty());
        assert_eq!(r.disc().unwrap().simulated_blocks, 128);
    }
}

#[test]
fn dvd_plus_r_and_bd_r_sequential_tracks_then_finalize() {
    for (m, fin) in [
        (BlankMedia::DvdPlusR, b::FINALIZE_DVD_PLUS_R),
        (BlankMedia::DvdPlusRDl, b::FINALIZE_DVD_PLUS_R),
        (BlankMedia::BdR, b::FINALIZE_BD_R),
        (BlankMedia::DvdMinusR, b::CLOSE_SESSION),
    ] {
        let mut r = rec(m);
        let a = blocks(1000, 2048, 4);
        ok(write(&mut r, 0, 1000, &a));
        ok(r.command(
            b::close_track_session(false, b::CLOSE_TRACK, 1).cdb(),
            &mut [],
        ));
        let d = disc_info(&mut r);
        assert_eq!(d.disc_status, 1, "{m:?}");
        ok(r.command(b::close_track_session(false, fin, 0).cdb(), &mut []));
        let d = disc_info(&mut r);
        assert_eq!(d.disc_status, 2, "{m:?}");
        let back = query(&mut r, &[0x28, 0, 0, 0, 0x03, 0xe0, 0, 0, 8, 0], 8 * 2048);
        assert_eq!(back, a[992 * 2048..]);
        let cap =
            mmc::parse_capacity(&query(&mut r, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], 8)).unwrap();
        assert_eq!(cap.last_lba, 999);
    }
}

#[test]
fn dvd_plus_r_close_session_leaves_it_appendable() {
    let mut r = rec(BlankMedia::DvdPlusR);
    ok(write(&mut r, 0, 100, &blocks(100, 2048, 1)));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_TRACK, 1).cdb(),
        &mut [],
    ));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_SESSION, 0).cdb(),
        &mut [],
    ));
    let d = disc_info(&mut r);
    assert_eq!((d.disc_status, d.sessions), (1, 2));
    assert!(track_info(&mut r, 1, 2).next_writable.unwrap() >= 100);
}

#[test]
fn dvd_minus_r_disc_at_once_needs_the_whole_reservation() {
    let mut r = rec(BlankMedia::DvdMinusR);
    set_page(&mut r, |p| {
        p[2] = 0x42;
        p[4] = 8;
    });
    ok(r.command(b::reserve_track(512).cdb(), &mut []));
    ok(write(&mut r, 0, 512, &blocks(512, 2048, 1)));
    ok(r.command(b::synchronize_cache(false).cdb(), &mut []));
    assert_eq!(disc_info(&mut r).disc_status, 2);

    let mut r = rec(BlankMedia::DvdMinusR);
    set_page(&mut r, |p| {
        p[2] = 0x42;
        p[4] = 8;
    });
    ok(r.command(b::reserve_track(512).cdb(), &mut []));
    ok(write(&mut r, 0, 100, &blocks(100, 2048, 1)));
    ok(r.command(b::synchronize_cache(false).cdb(), &mut []));
    let d = disc_info(&mut r);
    assert_eq!(
        (d.disc_status, d.last_session_state),
        (2, 2),
        "stopped DAO is damaged"
    );
}

#[test]
fn random_writable_media_need_formatting_first() {
    for (m, ty) in [(BlankMedia::DvdPlusRw, 0x26), (BlankMedia::BdRe, 0x30)] {
        let mut r = rec(m);
        assert_eq!(
            asc(write(&mut r, 0, 1, &[0u8; 2048])).1,
            0x30,
            "{m:?} unformatted"
        );
        let fc = query(&mut r, &[0x23, 0, 0, 0, 0, 0, 0, 0x01, 0, 0], 256);
        assert!(
            fc[4 + 8..].chunks(8).any(|d| d[4] >> 2 == ty),
            "{m:?} offers {ty:02x}"
        );
        let list = b::format_list(false, 0, ty, 0);
        ok(r.command_out(b::format_unit().cdb(), &list));
        assert_eq!(disc_info(&mut r).disc_status, 3);
        let a = blocks(32, 2048, 6);
        ok(write(&mut r, 1000, 32, &a));
        ok(write(&mut r, 0, 32, &a));
        let back = query(&mut r, &[0x28, 0, 0, 0, 0x03, 0xe8, 0, 0, 32, 0], 32 * 2048);
        assert_eq!(back, a);
        // Wrong format type for the medium.
        let list = b::format_list(false, 0, 0x00, 0);
        assert!(r
            .command_out(b::format_unit().cdb(), &list)
            .sense()
            .is_some());
    }
    let mut r = rec(BlankMedia::DvdRam);
    ok(write(&mut r, 5, 1, &[7u8; 2048]));
}

#[test]
fn immediate_operations_report_progress_then_become_ready() {
    let mut r = VirtualRecorder::with_blank(BlankMedia::CdRw);
    r.config_mut().busy_polls = 4;
    ok(r.command(b::blank(true, b::BLANK_FULL, 0).cdb(), &mut []));
    let mut polls = 0;
    loop {
        let c = r.command(&[0, 0, 0, 0, 0, 0], &mut []);
        if c.is_good() {
            break;
        }
        assert_eq!(asc(c), (0x02, 0x04, 0x07));
        let s = query(&mut r, &[0x03, 0, 0, 0, 18, 0], 18);
        assert_eq!(s[15] & 0x80, 0x80, "SKSV progress");
        polls += 1;
        assert!(polls < 10);
    }
    assert!(polls > 0);
}

#[test]
fn faults_write_error_underrun_eject_and_opc() {
    // A write error after some blocks.
    let mut r = rec(BlankMedia::DvdPlusR);
    r.config_mut().faults = Faults {
        fail_write_at: Some(40),
        ..Faults::default()
    };
    ok(write(&mut r, 0, 32, &blocks(32, 2048, 1)));
    assert_eq!(
        asc(write(&mut r, 32, 32, &blocks(32, 2048, 1))),
        (0x03, 0x0c, 0x00)
    );
    assert_eq!(track_info(&mut r, 1, 1).next_writable, Some(40));

    // Under-run: fatal without BUFE, counted with it.
    let mut r = rec(BlankMedia::CdR);
    r.config_mut().faults.underrun_at = Some(10);
    set_page(&mut r, |p| {
        p[2] = 0x01;
        p[4] = 8;
    });
    assert_eq!(
        asc(write(&mut r, 0, 20, &blocks(20, 2048, 1))),
        (0x03, 0x0c, 0x09)
    );
    let mut r = rec(BlankMedia::CdR);
    r.config_mut().faults.underrun_at = Some(10);
    tao_mode1(&mut r, 0, false);
    ok(write(&mut r, 0, 20, &blocks(20, 2048, 1)));
    assert_eq!(r.stats().underruns_recovered, 1);

    // The tray opens mid-burn.
    let mut r = rec(BlankMedia::DvdPlusR);
    r.config_mut().faults.eject_after_writes = Some(1);
    ok(write(&mut r, 0, 16, &blocks(16, 2048, 1)));
    assert_eq!(
        asc(write(&mut r, 16, 16, &blocks(16, 2048, 1))),
        (0x02, 0x3a, 0x02)
    );

    let mut r = rec(BlankMedia::CdR);
    r.config_mut().faults.opc_fails = true;
    assert_eq!(asc(r.command(b::send_opc().cdb(), &mut [])).1, 0x73);
}

#[test]
fn mode_select_changes_only_changeable_bytes() {
    let mut r = rec(BlankMedia::CdR);
    let mut p = r.page_05().to_vec();
    p[6] = 9; // reserved, not changeable
    let mut data = vec![0u8; 8];
    data.extend_from_slice(&p);
    let n = (data.len() as u16).to_be_bytes();
    let c = r.command_out(&[0x55, 0x10, 0, 0, 0, 0, 0, n[0], n[1], 0], &data);
    assert_eq!(asc(c).1, 0x26);
    let ch = query(&mut r, &[0x5a, 0, 0x45, 0, 0, 0, 0, 0, 64, 0], 64);
    assert_eq!(ch[8 + 2], 0xff);
    assert_eq!(ch[8 + 6], 0x00);
}

#[test]
fn write_speeds_and_set_speed() {
    let mut r = rec(BlankMedia::BdR);
    let p = query(&mut r, b::get_write_speeds(8).cdb(), 8 + 16 * 8);
    assert_eq!((p.len() - 8) / 16, 3);
    ok(r.command(b::set_write_speed(0xffff, 18_000).cdb(), &mut []));
    assert_eq!(r.write_speed(), Some(18_000));
}

#[test]
fn unit_attention_after_a_media_change_and_no_medium() {
    let mut r = rec(BlankMedia::CdR);
    r.take();
    assert_eq!(
        asc(r.command(&[0, 0, 0, 0, 0, 0], &mut [])),
        (0x02, 0x3a, 0x02)
    );
    r.insert(Disc::blank(BlankMedia::DvdPlusRw, None));
    assert_eq!(asc(r.command(&[0, 0, 0, 0, 0, 0], &mut [])).0, 0x06);
    ok(r.command(&[0, 0, 0, 0, 0, 0], &mut []));
}

#[test]
fn hostile_cdbs_and_data_never_panic() {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let ops = [
        0x00u8, 0x03, 0x04, 0x12, 0x1b, 0x1e, 0x23, 0x25, 0x28, 0x2a, 0x35, 0x43, 0x46, 0x4a, 0x51,
        0x52, 0x53, 0x54, 0x55, 0x5a, 0x5b, 0x5c, 0x5d, 0xa1, 0xa8, 0xaa, 0xac, 0xb6, 0xbb, 0xbe,
    ];
    for m in BlankMedia::ALL {
        let mut r = rec(m);
        for _ in 0..3000 {
            let op = ops[(next() % ops.len() as u64) as usize];
            let len = match op >> 5 {
                0 => 6,
                5 => 12,
                _ => 10,
            };
            let mut cdb: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            cdb[0] = op;
            cdb[len - 1] = 0;
            let dlen = (next() % 5000) as usize;
            let data: Vec<u8> = (0..dlen).map(|_| next() as u8).collect();
            let mut buf = vec![0u8; (next() % 70_000) as usize];
            let c = if next() % 2 == 0 {
                r.command_out(&cdb, &data)
            } else {
                r.command(&cdb, &mut buf)
            };
            assert!(c.transferred <= buf.len().max(dlen));
        }
    }
}

/// What independent burners send, as seen through the kernel (wodim,
/// libburn, growisofs, udev); each was refused before and broke their burn.
#[test]
fn commands_other_burners_send() {
    // cdrecord/wodim track at once: WRITE, SYNCHRONIZE CACHE, CLOSE SESSION,
    // with no CLOSE TRACK: the flush completes the track.
    let mut r = rec(BlankMedia::CdR);
    tao_mode1(&mut r, 0, false);
    ok(write(&mut r, 0, 20, &blocks(20, 2048, 3)));
    ok(r.command(&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], &mut []));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_SESSION, 0).cdb(),
        &mut [],
    ));
    assert_eq!(disc_info(&mut r).disc_status, 2);
    assert_eq!(toc(&mut r).lead_out_lba, Some(300), "padded to 4 s");
    // Then a MODE SELECT of the block descriptor alone (2048-byte blocks).
    let mut bd = vec![0u8; 16];
    bd[7] = 8;
    bd[14] = 0x08;
    ok(r.command_out(&[0x55, 0x10, 0, 0, 0, 0, 0, 0, 16, 0], &bd));
    bd[14] = 0x02; // 512-byte blocks
    assert_eq!(
        asc(r.command_out(&[0x55, 0x10, 0, 0, 0, 0, 0, 0, 16, 0], &bd)),
        (5, 0x26, 0)
    );

    // libburn and growisofs: page 05h with Link Size and Host Application
    // Code 0.
    let mut r = rec(BlankMedia::CdR);
    set_page(&mut r, |p| {
        p[2] = 0x02;
        p[3] = 0;
        p[4] = 0;
        p[5] = 0;
        p[7] = 0;
    });
    assert_eq!(r.page_05()[2], 0x02);
    // Reserved byte 6 stays refused.
    let mut data = vec![0u8; 8];
    data.extend_from_slice(r.page_05());
    data[8 + 6] = 1;
    assert_eq!(
        asc(r.command_out(&[0x55, 0x10, 0, 0, 0, 0, 0, 0, 64, 0], &data)),
        (5, 0x26, 0)
    );

    // libburn on DVD+R: READ TRACK INFORMATION of track FFh, the invisible
    // track, with its free blocks.
    let mut r = rec(BlankMedia::DvdPlusR);
    let t = track_info(&mut r, 1, 0xff);
    assert_eq!(t.track, 1);
    assert!(t.free_blocks > 2_000_000, "{t:?}");
    let mut r = rec(BlankMedia::BdRe);
    assert_eq!(track_info(&mut r, 1, 0xff).track, 1);

    // libburn on DVD+R and BD-R: RESERVE TRACK, then write the reserved
    // track from its start while the invisible track waits after it.
    for m in [BlankMedia::DvdPlusR, BlankMedia::BdR] {
        let mut r = rec(m);
        ok(r.command(&[0x53, 0, 0, 0, 0, 0, 0, 0x0a, 0xe0, 0], &mut []));
        let next = track_info(&mut r, 1, 0xff);
        assert_eq!(next.track, 2, "{m:?}");
        ok(write(&mut r, 0, 16, &blocks(16, 2048, 9)));
        assert_eq!(track_info(&mut r, 1, 1).next_writable, Some(16), "{m:?}");
        assert_eq!(asc(write(&mut r, 99, 1, &blocks(1, 2048, 9))).1, 0x21);
    }
    // libcdio pads 10-byte commands to 12 bytes (ATAPI packets): accepted
    // when the padding is zero.
    let mut r = rec(BlankMedia::CdR);
    let mut buf = [0u8; 8];
    ok(r.command(&[0x5a, 0, 0x2a, 0, 0, 0, 0, 0, 8, 0, 0, 0], &mut buf));
    assert_eq!(
        asc(r.command(&[0x5a, 0, 0x2a, 0, 0, 0, 0, 0, 8, 0, 0, 7], &mut buf)),
        (5, 0x24, 0)
    );

    // udev's ATA PASS-THROUGH (12) shares opcode A1h with BLANK: its
    // reserved bits make it invalid, and a CD-RW is not blanked by it.
    let mut r = rec(BlankMedia::CdRw);
    tao_mode1(&mut r, 0, false);
    ok(write(&mut r, 0, 300, &blocks(300, 2048, 5)));
    ok(r.command(
        b::close_track_session(false, b::CLOSE_TRACK, 1).cdb(),
        &mut [],
    ));
    let ata = [0xa1, 0x08, 0x0e, 0, 1, 0, 0, 0, 0x40, 0xec, 0, 0];
    assert_eq!(asc(r.command(&ata, &mut [0u8; 512])), (5, 0x24, 0));
    assert!(!r.disc().unwrap().is_blank());
}
