// SPDX-License-Identifier: GPL-3.0-or-later
//! CDB conformance: every reply is checked against MMC-6 and parsed back with
//! the drivesalvage-core MMC parsers the optical commands use.
//!
//! Provenance: our own tests against MMC-6.

mod common;

use common::*;
use drivesalvage_cdsector::{build_sector, Mode, Msf};
use drivesalvage_core::mmc;
use drivesalvage_formats::subq;
use drivesalvage_transport::mmc::{PageControl, TrackAddress};
use drivesalvage_transport::MmcCommand;
use drivesalvage_vdrive::{DriveConfig, MediaKind, VirtualDrive};

fn mixed_drive(tmp: &Tmp) -> (VirtualDrive, Vec<u8>, Vec<u8>, Vec<u8>) {
    let (cue, t1, t2, t3) = mixed(tmp);
    (drive(open(&cue, None)), t1, t2, t3)
}

#[test]
fn inquiry_and_vpd_pages() {
    let tmp = Tmp::new("inq");
    let (mut d, ..) = mixed_drive(&tmp);
    let data = ok(&mut d, MmcCommand::inquiry(96).cdb(), 96);
    assert_eq!(data.len(), 96);
    let inq = mmc::parse_inquiry(&data).unwrap();
    assert_eq!(inq.device_type, 5);
    assert!(inq.removable);
    assert_eq!(inq.vendor, "DSALVAGE");
    assert_eq!(inq.product, "VIRTUAL OPTICAL");
    assert_eq!(inq.revision, "VD01");
    assert_eq!(inq.vendor_specific.as_deref(), Some("drivesalvage vdrive"));
    // The allocation length truncates.
    assert_eq!(ok(&mut d, MmcCommand::inquiry(36).cdb(), 96), data[..36]);

    let p0 = ok(&mut d, MmcCommand::inquiry_vpd(0, 255).cdb(), 255);
    assert_eq!(p0, [5, 0, 0, 3, 0x00, 0x80, 0x83]);
    let p80 = ok(&mut d, MmcCommand::inquiry_vpd(0x80, 255).cdb(), 255);
    assert_eq!(
        mmc::parse_vpd_serial(&p80).unwrap().as_deref(),
        Some("VD00000001")
    );
    let p83 = ok(&mut d, MmcCommand::inquiry_vpd(0x83, 255).cdb(), 255);
    assert_eq!(&p83[4..8], &[0x02, 0x01, 0, 34]);
    assert_eq!(&p83[8..16], b"DSALVAGE");

    assert_eq!(
        fails(&mut d, &[0x12, 0x01, 0x81, 0, 255, 0], 255),
        (5, 0x24, 0)
    );
    assert_eq!(
        fails(&mut d, &[0x12, 0x00, 0x80, 0, 255, 0], 255),
        (5, 0x24, 0)
    );
    assert_eq!(
        fails(&mut d, &[0x12, 0x02, 0x00, 0, 255, 0], 255),
        (5, 0x24, 0)
    );
}

#[test]
fn configuration_profiles_and_features() {
    let tmp = Tmp::new("cfg");
    let (mut d, ..) = mixed_drive(&tmp);
    let data = ok(
        &mut d,
        MmcCommand::get_configuration(0, 0, 8192).cdb(),
        8192,
    );
    let c = mmc::parse_configuration(&data).unwrap();
    assert_eq!(c.current_profile, 0x0008);
    assert!(!c.truncated);
    let profiles: Vec<(u16, bool)> = c.profiles.iter().map(|p| (p.number, p.current)).collect();
    assert_eq!(
        profiles,
        [(0x40, false), (0x10, false), (0x09, false), (0x08, true)]
    );
    let codes: Vec<u16> = c.features.iter().map(|f| f.code).collect();
    assert_eq!(
        codes,
        [0x0000, 0x0001, 0x0002, 0x0003, 0x0010, 0x001D, 0x001E, 0x001F, 0x0040, 0x0107, 0x0108]
    );
    let cd = c.cd_read.unwrap();
    assert!(cd.current && !cd.c2_flags && cd.cd_text);
    assert!(!c.dvd_read.unwrap().current);
    assert!(!c.bd_read.unwrap().current);
    let rts = c.real_time_streaming.unwrap();
    assert!(rts.set_cd_speed && rts.mode_page_2a);
    assert_eq!(c.serial_number.as_deref(), Some("VD00000001"));
    // Data length counts everything after itself.
    assert_eq!(
        u32::from_be_bytes(data[0..4].try_into().unwrap()) as usize,
        data.len() - 4
    );

    // Allocation length 8: the header only, data length unchanged.
    let short = ok(&mut d, MmcCommand::get_configuration(0, 0, 8).cdb(), 8192);
    assert_eq!(short, data[..8]);
    // RT=10b: one feature; RT=01b: current ones from the start feature.
    let one = ok(
        &mut d,
        MmcCommand::get_configuration(2, 0x001E, 64).cdb(),
        64,
    );
    assert_eq!(one.len(), 8 + 8);
    assert_eq!(&one[8..10], &[0x00, 0x1E]);
    let cur = ok(
        &mut d,
        MmcCommand::get_configuration(1, 0x0010, 8192).cdb(),
        8192,
    );
    let cur = mmc::parse_configuration(&cur).unwrap();
    assert!(cur.features.iter().all(|f| f.current && f.code >= 0x10));
    assert!(cur.dvd_read.is_none());
    assert_eq!(
        fails(&mut d, MmcCommand::get_configuration(3, 0, 8).cdb(), 8),
        (5, 0x24, 0)
    );

    // No medium: no current profile.
    let mut empty = VirtualDrive::new(DriveConfig::default());
    let c = mmc::parse_configuration(&ok(
        &mut empty,
        MmcCommand::get_configuration(0, 0, 8192).cdb(),
        8192,
    ))
    .unwrap();
    assert_eq!(c.current_profile, 0);
    assert!(c.profiles.iter().all(|p| !p.current));
    assert!(!c.cd_read.unwrap().current);

    // DVD and BD media.
    let (iso, _) = iso(&tmp, "x.iso", 64, 1);
    for (kind, profile) in [(MediaKind::DvdRom, 0x10), (MediaKind::BdRom, 0x40)] {
        let mut d = drive(open(&iso, Some(kind)));
        let c = mmc::parse_configuration(&ok(
            &mut d,
            MmcCommand::get_configuration(0, 0, 8192).cdb(),
            8192,
        ))
        .unwrap();
        assert_eq!(c.current_profile, profile);
        assert_eq!(c.dvd_read.unwrap().current, kind == MediaKind::DvdRom);
        assert_eq!(c.bd_read.unwrap().current, kind == MediaKind::BdRom);
        assert!(!c.cd_read.unwrap().current);
    }
}

#[test]
fn mode_sense_pages() {
    let tmp = Tmp::new("mode");
    let (mut d, ..) = mixed_drive(&tmp);
    let data = ok(
        &mut d,
        MmcCommand::mode_sense10(PageControl::Current, 0x2A, 256).cdb(),
        256,
    );
    let pages = mmc::parse_mode_sense10(&data).unwrap();
    assert_eq!(pages.len(), 1);
    let caps = mmc::parse_capabilities_page(&pages[0].bytes).unwrap();
    assert!(caps.cd_r_read && caps.dvd_rom_read && caps.multi_session && caps.mode2_form1);
    assert!(caps.cdda_commands && caps.cdda_accurate && caps.isrc && caps.upc);
    assert!(!caps.c2_pointers, "no C2 without replayed evidence");
    assert!(!caps.cd_r_write && !caps.dvd_r_write);
    assert_eq!(caps.loading_mechanism, 1);
    assert!(caps.eject && !caps.lock_state);

    let data = ok(
        &mut d,
        MmcCommand::mode_sense10(PageControl::Current, 0x01, 64).cdb(),
        64,
    );
    let pages = mmc::parse_mode_sense10(&data).unwrap();
    let er = mmc::parse_error_recovery_page(&pages[0].bytes).unwrap();
    assert!(!er.rc && !er.per && !er.dcr);

    let all = ok(
        &mut d,
        MmcCommand::mode_sense10(PageControl::Current, 0x3F, 512).cdb(),
        512,
    );
    let codes: Vec<u8> = mmc::parse_mode_sense10(&all)
        .unwrap()
        .iter()
        .map(|p| p.code)
        .collect();
    assert_eq!(codes, [0x01, 0x2A]);
    assert_eq!(u16::from_be_bytes([all[0], all[1]]) as usize, all.len() - 2);

    // Changeable values: nothing can be changed.
    let ch = ok(
        &mut d,
        MmcCommand::mode_sense10(PageControl::Changeable, 0x2A, 256).cdb(),
        256,
    );
    assert!(ch[8 + 2..].iter().all(|&b| b == 0));
    assert_eq!(
        fails(
            &mut d,
            MmcCommand::mode_sense10(PageControl::Saved, 0x2A, 256).cdb(),
            256
        ),
        (5, 0x39, 0)
    );
    assert_eq!(
        fails(
            &mut d,
            MmcCommand::mode_sense10(PageControl::Current, 0x05, 256).cdb(),
            256
        ),
        (5, 0x24, 0)
    );
    // MODE SENSE (6): 4-byte header, truncated by the allocation length.
    let six = ok(&mut d, &[0x1A, 0x08, 0x2A, 0, 255, 0], 255);
    assert_eq!(six[0] as usize, six.len() - 1);
    assert_eq!(&six[4..6], &[0x2A, 0x18]);
    assert_eq!(ok(&mut d, &[0x1A, 0x08, 0x2A, 0, 6, 0], 255), six[..6]);

    // The lock shows in page 2Ah.
    ok(&mut d, &[0x1E, 0, 0, 0, 1, 0], 0);
    let data = ok(
        &mut d,
        MmcCommand::mode_sense10(PageControl::Current, 0x2A, 256).cdb(),
        256,
    );
    let caps =
        mmc::parse_capabilities_page(&mmc::parse_mode_sense10(&data).unwrap()[0].bytes).unwrap();
    assert!(caps.lock_state);
}

#[test]
fn capacity_and_cooked_reads() {
    let tmp = Tmp::new("cap");
    let (iso, data) = iso(&tmp, "a.iso", 1000, 3);
    let mut d = drive(open(&iso, None));
    let cap = mmc::parse_capacity(&ok(&mut d, MmcCommand::read_capacity().cdb(), 8)).unwrap();
    assert_eq!((cap.last_lba, cap.block_len), (999, 2048));
    assert_eq!(
        ok(&mut d, &read10(10, 4), 4 * 2048),
        data[10 * 2048..14 * 2048]
    );
    assert_eq!(
        ok(&mut d, MmcCommand::read12(998, 2).cdb(), 2 * 2048),
        data[998 * 2048..]
    );
    assert_eq!(ok(&mut d, &read10(5, 0), 0), Vec::<u8>::new());
    assert_eq!(fails(&mut d, &read10(999, 2), 4096), (5, 0x21, 0));
    assert_eq!(fails(&mut d, &read10(1000, 1), 2048), (5, 0x21, 0));
    let mut rdprotect = read10(0, 1);
    rdprotect[1] = 0x20;
    assert_eq!(fails(&mut d, &rdprotect, 2048), (5, 0x24, 0));
    // FUA and DPO are accepted.
    let mut fua = read10(0, 1);
    fua[1] = 0x18;
    assert_eq!(ok(&mut d, &fua, 2048), data[..2048]);
    // A short buffer gets the sectors that fit.
    let (c, got) = cmd(&mut d, &read10(0, 3), 5000);
    assert!(c.is_good());
    assert_eq!(got, data[..4096]);
}

#[test]
fn toc_formats() {
    let tmp = Tmp::new("toc");
    let (mut d, ..) = mixed_drive(&tmp);
    let data = ok(&mut d, &read_toc(0, false, 0, 804), 804);
    assert_eq!(u16::from_be_bytes([data[0], data[1]]), 2 + 4 * 8);
    let toc = mmc::parse_toc(&data).unwrap();
    assert_eq!((toc.first_track, toc.last_track), (1, 3));
    let starts: Vec<(u8, i64, u8)> = toc
        .tracks
        .iter()
        .map(|t| (t.number, t.start_lba, t.control.raw))
        .collect();
    assert_eq!(starts, [(1, 0, 4), (2, 450, 2), (3, 725, 0)]);
    assert_eq!(toc.lead_out_lba, Some(825));
    assert!(toc.tracks.iter().all(|t| t.adr == 1));

    // MSF addresses: track 2 at 00:08:00, lead-out at 00:13:00.
    let msf = ok(&mut d, &read_toc(0, true, 2, 804), 804);
    assert_eq!(msf.len(), 4 + 3 * 8);
    assert_eq!(&msf[4..12], &[0, 0x12, 2, 0, 0, 0, 8, 0]);
    assert_eq!(&msf[20..28], &[0, 0x10, 0xAA, 0, 0, 0, 13, 0]);
    // Lead-out only; a track past the last is invalid.
    assert_eq!(ok(&mut d, &read_toc(0, false, 0xAA, 804), 804).len(), 12);
    assert_eq!(
        fails(&mut d, &read_toc(0, false, 4, 804), 804),
        (5, 0x24, 0)
    );
    // The allocation length truncates but the length field does not change.
    let short = ok(&mut d, &read_toc(0, false, 0, 12), 804);
    assert_eq!(short, data[..12]);
    // The older format field in the control byte.
    let mut old = read_toc(0, false, 0, 12);
    old[9] = 0x40;
    assert_eq!(ok(&mut d, &old, 12).len(), 12);

    let s = mmc::parse_session_info(&ok(&mut d, &read_toc(1, false, 0, 12), 12)).unwrap();
    assert_eq!(
        (s.first_session, s.last_session, s.first_track_last_session),
        (1, 1, 1)
    );
    assert_eq!(s.last_session_start_lba, 0);

    let raw = mmc::parse_raw_toc(&ok(&mut d, &read_toc(2, true, 1, 4096), 4096)).unwrap();
    assert_eq!((raw.first_session, raw.last_session), (1, 1));
    let sess = raw.sessions();
    assert_eq!(sess.len(), 1);
    assert_eq!(
        (
            sess[0].first_track,
            sess[0].last_track,
            sess[0].lead_out_lba
        ),
        (Some(1), Some(3), Some(825))
    );
    let points: Vec<u8> = raw.entries.iter().map(|e| e.point).collect();
    assert_eq!(points, [0xA0, 0xA1, 0xA2, 1, 2, 3]);
    let t2 = raw.entries.iter().find(|e| e.point == 2).unwrap();
    assert_eq!((t2.pmin, t2.psec, t2.pframe, t2.control), (0, 8, 0, 2));

    // CD-TEXT: none recorded, header only. PMA and ATIP: not on this medium.
    assert_eq!(ok(&mut d, &read_toc(5, false, 0, 256), 256), [0, 2, 0, 0]);
    assert_eq!(
        fails(&mut d, &read_toc(3, false, 0, 256), 256),
        (5, 0x24, 0)
    );
    assert_eq!(
        fails(&mut d, &read_toc(4, false, 0, 256), 256),
        (5, 0x24, 0)
    );
}

#[test]
fn dvd_and_bd_toc_is_fabricated() {
    let tmp = Tmp::new("dvdtoc");
    let (iso, _) = iso(&tmp, "x.iso", 100, 2);
    let mut d = drive(open(&iso, Some(MediaKind::DvdRom)));
    let toc = mmc::parse_toc(&ok(&mut d, &read_toc(0, false, 0, 804), 804)).unwrap();
    assert_eq!(toc.tracks.len(), 1);
    assert_eq!((toc.tracks[0].start_lba, toc.tracks[0].control.raw), (0, 4));
    assert_eq!(toc.lead_out_lba, Some(100));
    let msf = ok(&mut d, &read_toc(0, true, 0, 804), 804);
    assert_eq!(&msf[8..12], &[0, 0, 2, 0]);
    assert_eq!(
        fails(&mut d, &read_toc(2, false, 1, 804), 804),
        (5, 0x24, 0)
    );
    assert_eq!(
        fails(&mut d, &read_toc(0, false, 2, 804), 804),
        (5, 0x24, 0)
    );
    let s = mmc::parse_session_info(&ok(&mut d, &read_toc(1, false, 0, 12), 12)).unwrap();
    assert_eq!((s.last_session, s.first_track_last_session), (1, 1));
    let mut bd = drive(open(&iso, Some(MediaKind::BdRom)));
    assert_eq!(
        fails(&mut bd, &read_toc(0, false, 0xAA, 804), 804),
        (5, 0x24, 0)
    );
    let di = mmc::parse_disc_info(&ok(
        &mut bd,
        MmcCommand::read_disc_information(34).cdb(),
        34,
    ))
    .unwrap();
    assert_eq!((di.disc_type, di.sessions), (0, 1));
    let ti = mmc::parse_track_info(&ok(
        &mut bd,
        MmcCommand::read_track_information(TrackAddress::Track, 1, 48).cdb(),
        48,
    ))
    .unwrap();
    assert_eq!((ti.start_lba, ti.size, ti.data_mode), (0, 100, 1));
    // No READ CD on DVD or BD media.
    assert_eq!(
        fails(&mut bd, &read_cd(0, 1, 0, 0x10, 0), 2048),
        (5, 0x64, 0)
    );
}

#[test]
fn disc_and_track_information() {
    let tmp = Tmp::new("info");
    let (mut d, ..) = mixed_drive(&tmp);
    let di =
        mmc::parse_disc_info(&ok(&mut d, MmcCommand::read_disc_information(34).cdb(), 34)).unwrap();
    assert_eq!((di.disc_status, di.last_session_state), (2, 3));
    assert!(!di.erasable && di.unrestricted_use);
    assert_eq!((di.first_track, di.sessions), (1, 1));
    assert_eq!(
        (di.first_track_last_session, di.last_track_last_session),
        (1, 3)
    );
    assert_eq!(di.disc_type, 0);
    let mut bad = MmcCommand::read_disc_information(34).cdb().to_vec();
    bad[1] = 1;
    assert_eq!(fails(&mut d, &bad, 34), (5, 0x24, 0));

    let ti = |d: &mut VirtualDrive, kind, v| {
        mmc::parse_track_info(&ok(
            d,
            MmcCommand::read_track_information(kind, v, 48).cdb(),
            48,
        ))
        .unwrap()
    };
    let t2 = ti(&mut d, TrackAddress::Track, 2);
    assert_eq!(
        (t2.track, t2.session, t2.start_lba, t2.size),
        (2, 1, 450, 275)
    );
    assert_eq!((t2.track_mode, t2.data_mode), (2, 0x0F));
    assert!(!t2.blank && !t2.packet && t2.next_writable.is_none());
    let t1 = ti(&mut d, TrackAddress::Track, 1);
    assert_eq!(
        (t1.start_lba, t1.size, t1.track_mode, t1.data_mode),
        (0, 450, 4, 1)
    );
    assert_eq!(ti(&mut d, TrackAddress::Lba, 310).track, 2);
    assert_eq!(ti(&mut d, TrackAddress::Lba, 824).track, 3);
    assert_eq!(ti(&mut d, TrackAddress::Track, 3).size, 100);
    assert_eq!(ti(&mut d, TrackAddress::Session, 1).track, 1);
    let cdb = |kind, v| {
        MmcCommand::read_track_information(kind, v, 48)
            .cdb()
            .to_vec()
    };
    assert_eq!(
        fails(&mut d, &cdb(TrackAddress::Lba, 825), 48),
        (5, 0x21, 0)
    );
    assert_eq!(
        fails(&mut d, &cdb(TrackAddress::Track, 4), 48),
        (5, 0x24, 0)
    );
    assert_eq!(
        fails(&mut d, &cdb(TrackAddress::Track, 0), 48),
        (5, 0x24, 0)
    );
    assert_eq!(
        fails(&mut d, &cdb(TrackAddress::Session, 2), 48),
        (5, 0x24, 0)
    );
    let mut open_bit = cdb(TrackAddress::Track, 1);
    open_bit[1] |= 0x04;
    assert_eq!(fails(&mut d, &open_bit, 48), (5, 0x24, 0));
}

#[test]
fn read_cd_fields_types_and_msf() {
    let tmp = Tmp::new("readcd");
    let (mut d, t1, t2, _) = mixed_drive(&tmp);
    // Everything, any type, LBA and MSF addressing agree.
    let raw2 = ok(&mut d, &read_cd(0, 2, 0, 0xF8, 0), 2 * S);
    assert_eq!(raw2, t1[..2 * S]);
    assert_eq!(ok(&mut d, &read_cd_msf(0, 2, 0, 0xF8, 0), 2 * S), raw2);
    assert_eq!(
        ok(&mut d, &read_cd_msf(5, 5, 0, 0xF8, 0), S),
        Vec::<u8>::new()
    );
    assert_eq!(
        fails(&mut d, &read_cd_msf(6, 5, 0, 0xF8, 0), S),
        (5, 0x24, 0)
    );
    // Field selections on a Mode 1 sector.
    assert_eq!(ok(&mut d, &read_cd(0, 1, 2, 0x10, 0), S), t1[16..2064]);
    assert_eq!(ok(&mut d, &read_cd(0, 1, 0, 0x20, 0), S), t1[12..16]);
    assert_eq!(ok(&mut d, &read_cd(0, 1, 0, 0xA0, 0), S), t1[..16]);
    assert_eq!(ok(&mut d, &read_cd(0, 1, 0, 0x18, 0), S), t1[16..S]);
    assert_eq!(ok(&mut d, &read_cd(0, 1, 0, 0x08, 0), S), t1[2064..S]);
    assert_eq!(ok(&mut d, &read_cd(0, 1, 0, 0x40, 0), S), Vec::<u8>::new());
    assert_eq!(fails(&mut d, &read_cd(0, 1, 0, 0x28, 0), S), (5, 0x24, 0));
    // Expected sector type.
    assert_eq!(fails(&mut d, &read_cd(0, 1, 1, 0x10, 0), S), (5, 0x64, 0));
    assert_eq!(fails(&mut d, &read_cd(0, 1, 4, 0x10, 0), S), (5, 0x64, 0));
    assert_eq!(fails(&mut d, &read_cd(0, 1, 6, 0x10, 0), S), (5, 0x24, 0));
    // Audio: any selection returns all 2352 bytes.
    let a = &t2[150 * S..151 * S];
    assert_eq!(ok(&mut d, &read_cd(450, 1, 1, 0x10, 0), S), a);
    assert_eq!(ok(&mut d, &read_cd(450, 1, 0, 0x08, 0), S), a);
    assert_eq!(
        ok(&mut d, &read_cd(450, 1, 0, 0x00, 0), S),
        Vec::<u8>::new()
    );
    // Any type across the data/audio boundary: the data sector, then 64h.
    let (c, got) = cmd(&mut d, &read_cd(299, 2, 0, 0xF8, 0), 2 * S);
    assert_eq!(c.sense().map(|s| (s.key, s.asc)), Some((5, 0x64)));
    assert_eq!(got, t1[299 * S..]);
    // C2 without replayed evidence is not supported.
    assert_eq!(
        fails(&mut d, &read_cd(0, 1, 0, 0xFA, 0), S + 294),
        (5, 0x24, 0)
    );
    // Range.
    assert_eq!(
        fails(&mut d, &read_cd(824, 2, 0, 0xF8, 0), 2 * S),
        (5, 0x21, 0)
    );
    assert_eq!(
        fails(&mut d, &read_cd(-151, 1, 0, 0xF8, 0), S),
        (5, 0x21, 0)
    );
    // The pregap before track 1 is an empty Mode 1 sector.
    let gap = build_sector(Mode::Mode1, Msf::from_lba(-150).unwrap(), &[0u8; 2048]).unwrap();
    assert_eq!(ok(&mut d, &read_cd(-150, 1, 2, 0xF8, 0), S), gap);
}

#[test]
fn read_cd_subchannel() {
    let tmp = Tmp::new("sub");
    let (mut d, ..) = mixed_drive(&tmp);
    // Formatted Q: index 01 of track 2, no P.
    let q = ok(&mut d, &read_cd(450, 1, 0, 0x00, 2), 16);
    assert_eq!(q[..12], subq::position_q(2, 2, 1, 0, 450));
    assert_eq!(q[12..], [0, 0, 0, 0]);
    // In the pregap (index 00) P is set and the relative time counts down.
    let q = ok(&mut d, &read_cd(300, 1, 0, 0x00, 2), 16);
    assert_eq!(q[..12], subq::position_q(2, 2, 0, 149, 300));
    assert_eq!(q[15], 0x80);
    // Raw P-W follows the main channel and interleaves the generated subchannel.
    let both = ok(&mut d, &read_cd(10, 1, 0, 0xF8, 1), S + 96);
    let sub: [u8; 96] = both[S..].try_into().unwrap();
    let de = subq::deinterleave(&sub);
    assert_eq!(subq::q_of(&de), subq::position_q(4, 1, 1, 10, 10));
    assert!(subq::q_crc_ok(&subq::q_of(&de)));
    // R-W only: the low six bits.
    let rw = ok(&mut d, &read_cd(10, 1, 0, 0x00, 4), 96);
    assert_eq!(rw, sub.iter().map(|b| b & 0x3F).collect::<Vec<u8>>());
    assert_eq!(fails(&mut d, &read_cd(10, 1, 0, 0x00, 3), 96), (5, 0x24, 0));
}

#[test]
fn read_subchannel_command() {
    let tmp = Tmp::new("rsc");
    let (mut d, ..) = mixed_drive(&tmp);
    let rsc = |format: u8, track: u8, msf: bool| {
        [
            0x42,
            if msf { 2 } else { 0 },
            0x40,
            format,
            0,
            0,
            track,
            0,
            48,
            0,
        ]
    };
    let mcn = ok(&mut d, &rsc(2, 0, false), 48);
    assert_eq!(mcn.len(), 24);
    assert_eq!(&mcn[2..4], &[0, 20]);
    assert_eq!(mcn[8], 0x80);
    assert_eq!(&mcn[9..22], b"1234567890123");
    let isrc = ok(&mut d, &rsc(3, 2, false), 48);
    assert_eq!(isrc[8], 0x80);
    assert_eq!(&isrc[9..21], b"USABC9912345");
    assert_eq!(fails(&mut d, &rsc(3, 9, false), 48), (5, 0x24, 0));
    let none = ok(&mut d, &rsc(3, 1, false), 48);
    assert_eq!(none[8], 0);
    // Position after reading LBA 460 (track 2, index 01, 10 frames in).
    ok(&mut d, &read_cd(460, 1, 0, 0x10, 0), S);
    let pos = ok(&mut d, &rsc(1, 0, false), 48);
    assert_eq!(&pos[4..8], &[1, 0x12, 2, 1]);
    assert_eq!(&pos[8..12], &460i32.to_be_bytes());
    assert_eq!(&pos[12..16], &10i32.to_be_bytes());
    let pos = ok(&mut d, &rsc(1, 0, true), 48);
    assert_eq!(&pos[8..12], &[0, 0, 8, 10]);
    // SUBQ=0: header only.
    assert_eq!(
        ok(&mut d, &[0x42, 0, 0, 1, 0, 0, 0, 0, 48, 0], 48),
        [0, 0, 0, 0]
    );
}

#[test]
fn sense_codes_and_read_only_medium() {
    let tmp = Tmp::new("sense");
    let (mut d, ..) = mixed_drive(&tmp);
    assert_eq!(
        fails(&mut d, &[0xD8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0),
        (5, 0x20, 0)
    );
    assert_eq!(
        fails(&mut d, &[0xA4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0),
        (5, 0x20, 0)
    );
    // Writing, blanking and formatting: write protected.
    assert_eq!(
        fails(&mut d, &[0x2A, 0, 0, 0, 0, 0, 0, 0, 1, 0], 0),
        (7, 0x27, 0)
    );
    assert_eq!(
        fails(&mut d, &[0xA1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0),
        (7, 0x27, 0)
    );
    assert_eq!(fails(&mut d, &[0x04, 0, 0, 0, 0, 0], 0), (7, 0x27, 0));
    // NACA or LINK in the control byte; a short CDB.
    assert_eq!(fails(&mut d, &[0, 0, 0, 0, 0, 0x04], 0), (5, 0x24, 0));
    assert_eq!(fails(&mut d, &[0x28, 0, 0, 0, 0, 0], 2048), (5, 0x24, 0));
    assert_eq!(fails(&mut d, &[], 0), (5, 0x20, 0));
    // REQUEST SENSE without anything pending; descriptor format on request.
    let s = ok(&mut d, MmcCommand::request_sense(18, false).cdb(), 18);
    assert_eq!((s[0], s[2], s[12]), (0x70, 0, 0));
    let s = ok(&mut d, MmcCommand::request_sense(18, true).cdb(), 18);
    assert_eq!(s[0], 0x72);
    // SET CD SPEED, SYNCHRONIZE CACHE, SEEK: accepted.
    ok(
        &mut d,
        &[0xBB, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0],
        0,
    );
    ok(&mut d, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0);
    ok(&mut d, &[0x2B, 0, 0, 0, 0, 100, 0, 0, 0, 0], 0);
    assert_eq!(d.position(), 100);
    assert_eq!(
        fails(&mut d, &[0x2B, 0, 0, 0, 0x10, 0, 0, 0, 0, 0], 0),
        (5, 0x21, 0)
    );

    // No medium.
    let mut empty = VirtualDrive::new(DriveConfig::default());
    for cdb in [
        TUR.to_vec(),
        MmcCommand::read_capacity().cdb().to_vec(),
        read_toc(0, false, 0, 804).to_vec(),
        read10(0, 1).to_vec(),
        read_cd(0, 1, 0, 0xF8, 0).to_vec(),
        MmcCommand::read_disc_information(34).cdb().to_vec(),
        vec![0x2A, 0, 0, 0, 0, 0, 0, 0, 1, 0],
    ] {
        assert_eq!(fails(&mut empty, &cdb, 4096), (2, 0x3A, 1), "{cdb:02x?}");
    }
    // Commands that do not report NOT READY.
    ok(&mut empty, MmcCommand::inquiry(96).cdb(), 96);
    ok(
        &mut empty,
        MmcCommand::mode_sense10(PageControl::Current, 0x2A, 256).cdb(),
        256,
    );
    ok(&mut empty, &[0x1E, 0, 0, 0, 0, 0], 0);
    let s = ok(&mut empty, MmcCommand::request_sense(18, false).cdb(), 18);
    assert_eq!((s[2], s[12], s[13]), (2, 0x3A, 1));
}

#[test]
fn performance_and_events() {
    let tmp = Tmp::new("perf");
    let (mut d, ..) = mixed_drive(&tmp);
    let perf = |except: u8, max: u16| {
        let mut c = [0u8; 12];
        c[0] = 0xAC;
        c[1] = except;
        c[8..10].copy_from_slice(&max.to_be_bytes());
        c
    };
    let p = ok(&mut d, &perf(0, 8), 256);
    assert_eq!(p.len(), 8 + 16);
    assert_eq!(u32::from_be_bytes(p[0..4].try_into().unwrap()), 20);
    assert_eq!(&p[8..12], &0u32.to_be_bytes());
    assert_eq!(&p[16..20], &824u32.to_be_bytes());
    assert_eq!(ok(&mut d, &perf(0, 0), 256).len(), 8);
    assert_eq!(ok(&mut d, &perf(1, 8), 256)[4], 0x01);
    assert_eq!(ok(&mut d, &perf(1, 8), 256).len(), 8);
    let mut other = perf(0, 8);
    other[10] = 0x03;
    assert_eq!(fails(&mut d, &other, 256), (5, 0x24, 0));

    // GESN: media class, nothing pending, medium present.
    assert_eq!(
        ok(&mut d, &gesn(0x10, 8), 8),
        [0, 6, 0x04, 0x12, 0, 0x02, 0, 0]
    );
    // Header only for an allocation length of 4 (what the allow-list permits).
    assert_eq!(
        ok(&mut d, MmcCommand::get_event_status_header(0x10).cdb(), 4),
        [0, 6, 0x04, 0x12]
    );
    // Operational change has priority when nothing is pending.
    assert_eq!(
        ok(&mut d, &gesn(0x12, 8), 8),
        [0, 6, 0x01, 0x12, 0, 0, 0, 0]
    );
    // No supported class requested.
    assert_eq!(ok(&mut d, &gesn(0x04, 8), 8), [0, 2, 0x80, 0x12]);
    // Asynchronous operation is not supported.
    let mut not_polled = gesn(0x10, 8);
    not_polled[1] = 0;
    assert_eq!(fails(&mut d, &not_polled, 8), (5, 0x24, 0));
}
