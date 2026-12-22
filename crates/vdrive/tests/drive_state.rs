// SPDX-License-Identifier: GPL-3.0-or-later
//! The volatile drive settings: SET CD SPEED, SET STREAMING and MODE SELECT (10)
//! of page 01h, as seen through MODE SENSE, GET PERFORMANCE and reads.
//!
//! Provenance: our own tests against MMC-6.

mod common;

use common::*;
use drivesalvage_core::mmc;
use drivesalvage_transport::mmc::{PageControl, StreamingRequest};
use drivesalvage_transport::MmcCommand;
use drivesalvage_vdrive::{
    ConditionalSector, DriveConfig, DriveStateModel, MediaKind, VirtualDrive,
};

fn out_ok(d: &mut VirtualDrive, cdb: &[u8], data: &[u8]) {
    let c = d.command_out(cdb, data);
    assert!(c.is_good(), "{cdb:02x?}: {:?}", c.sense());
}

fn out_fails(d: &mut VirtualDrive, cdb: &[u8], data: &[u8]) -> (u8, u8, u8) {
    let c = d.command_out(cdb, data);
    let s = c
        .sense()
        .unwrap_or_else(|| panic!("{cdb:02x?} did not fail"));
    (s.key, s.asc, s.ascq)
}

/// Page 01h current values.
fn page01(d: &mut VirtualDrive, pc: PageControl) -> Vec<u8> {
    let r = ok(d, MmcCommand::mode_sense10(pc, 0x01, 265).cdb(), 265);
    let p = mmc::parse_mode_sense10(&r).unwrap();
    p[0].bytes.clone()
}

/// Page 2Ah current read speed (bytes 14-15, obsolete but still filled).
fn page2a_speed(d: &mut VirtualDrive) -> u16 {
    let r = ok(
        d,
        MmcCommand::mode_sense10(PageControl::Current, 0x2A, 256).cdb(),
        256,
    );
    let p = &mmc::parse_mode_sense10(&r).unwrap()[0].bytes;
    u16::from_be_bytes([p[14], p[15]])
}

fn performance(d: &mut VirtualDrive) -> u32 {
    let r = ok(d, MmcCommand::get_performance_read(4).cdb(), 8 + 64);
    let p = mmc::parse_performance(&r).unwrap();
    p[0].end_kbps
}

fn select(d: &mut VirtualDrive, count: u8) -> (MmcCommand, Vec<u8>) {
    let mut page = page01(d, PageControl::Current);
    page[0] &= 0x3F;
    page[3] = count;
    let mut data = vec![0u8; 8];
    data.extend_from_slice(&page);
    (MmcCommand::mode_select10(data.len() as u16), data)
}

#[test]
fn set_cd_speed_selects_and_reports_a_speed() {
    let tmp = Tmp::new("speed");
    let (cue, _) = data_cue(&tmp, 40, 1);
    let mut d = drive(open(&cue, None));
    assert_eq!(performance(&mut d), 7_056);
    assert_eq!(page2a_speed(&mut d), 7_056);
    assert_eq!(d.selected_read_speed(), None);

    // 1x (176 kB/s): the slowest supported speed at or above it, 4x.
    ok(&mut d, MmcCommand::set_cd_speed(176).cdb(), 0);
    assert_eq!(d.selected_read_speed(), Some(706));
    assert_eq!(performance(&mut d), 706);
    assert_eq!(page2a_speed(&mut d), 706);
    // Through the data-out entry point as well.
    out_ok(&mut d, MmcCommand::set_cd_speed(2_000).cdb(), &[]);
    assert_eq!(d.read_speed(), 2_822);
    // FFFFh: optimal, the default.
    ok(&mut d, MmcCommand::set_cd_speed(0xFFFF).cdb(), 0);
    assert_eq!(d.selected_read_speed(), None);
    assert_eq!(performance(&mut d), 7_056);

    // Reserved rotational control.
    let mut c = MmcCommand::set_cd_speed(706).cdb().to_vec();
    c[1] = 0x02;
    assert_eq!(fails(&mut d, &c, 0), (5, 0x24, 0));

    // The speed lasts until the medium is removed.
    ok(&mut d, MmcCommand::set_cd_speed(706).cdb(), 0);
    assert!(d.request_eject());
    assert_eq!(d.selected_read_speed(), None);
    d.close_tray();
    assert_eq!(fails(&mut d, &TUR, 0), (6, 0x28, 0));
    assert_eq!(performance(&mut d), 7_056);
    // No medium: NOT READY.
    d.take_medium();
    assert_eq!(
        fails(&mut d, MmcCommand::set_cd_speed(706).cdb(), 0),
        (2, 0x3A, 2)
    );
}

#[test]
fn set_streaming_on_dvd() {
    let tmp = Tmp::new("stream");
    let (iso, _) = iso(&tmp, "d.iso", 64, 2);
    let mut d = drive(open(&iso, Some(MediaKind::DvdRom)));
    assert_eq!(performance(&mut d), 22_160);
    let c = MmcCommand::set_streaming_performance();
    let req = |kbps| {
        StreamingRequest::Read {
            start_lba: 0,
            end_lba: 63,
            kbps,
        }
        .to_bytes()
    };
    out_ok(&mut d, c.cdb(), &req(5_540));
    assert_eq!(performance(&mut d), 5_540);
    assert_eq!(page2a_speed(&mut d), 5_540);
    out_ok(&mut d, c.cdb(), &req(1_385));
    assert_eq!(d.read_speed(), 2_770);
    // Exact with a speed the drive does not have.
    let mut exact = req(3_000);
    exact[0] = 0x02;
    assert_eq!(out_fails(&mut d, c.cdb(), &exact), (5, 0x26, 0));
    assert_eq!(d.read_speed(), 2_770);
    // Start after end, zero read time.
    let mut bad = req(2_770);
    bad[4] = 1;
    assert_eq!(out_fails(&mut d, c.cdb(), &bad), (5, 0x26, 0));
    let mut bad = req(2_770);
    bad[16..20].fill(0);
    assert_eq!(out_fails(&mut d, c.cdb(), &bad), (5, 0x26, 0));
    // Short parameter list; another type.
    assert_eq!(out_fails(&mut d, c.cdb(), &req(2_770)[..20]), (5, 0x1A, 0));
    let mut t5 = c.cdb().to_vec();
    t5[8] = 5;
    assert_eq!(out_fails(&mut d, &t5, &req(2_770)), (5, 0x24, 0));
    // RDD: back to the default.
    out_ok(
        &mut d,
        c.cdb(),
        &StreamingRequest::RestoreDefaults.to_bytes(),
    );
    assert_eq!(d.selected_read_speed(), None);
    assert_eq!(performance(&mut d), 22_160);
}

#[test]
fn mode_select_read_retry_count() {
    let tmp = Tmp::new("modesel");
    let (iso, _) = iso(&tmp, "d.iso", 32, 3);
    let cfg = DriveConfig {
        drive_state: DriveStateModel {
            default_read_retry_count: 32,
            ..DriveStateModel::default()
        },
        ..DriveConfig::default()
    };
    let mut d = VirtualDrive::with_medium(cfg, open(&iso, None));
    assert_eq!(page01(&mut d, PageControl::Current)[3], 32);
    // Changeable mask: the Read Retry Count only.
    let mask = page01(&mut d, PageControl::Changeable);
    assert_eq!(mask[3], 0xFF);
    assert!(mask[2..].iter().enumerate().all(|(i, &b)| i == 1 || b == 0));
    // Default values do not change.
    assert_eq!(page01(&mut d, PageControl::Default)[3], 32);

    let (c, data) = select(&mut d, 4);
    out_ok(&mut d, c.cdb(), &data);
    assert_eq!(d.read_retry_count(), 4);
    assert_eq!(page01(&mut d, PageControl::Current)[3], 4);
    // Saved values are not supported.
    assert_eq!(
        fails(
            &mut d,
            MmcCommand::mode_sense10(PageControl::Saved, 0x01, 265).cdb(),
            265
        ),
        (5, 0x39, 0)
    );

    // SP = 1: saving is not supported; PF = 0.
    let (c, data) = select(&mut d, 9);
    let mut sp = c.cdb().to_vec();
    sp[1] = 0x11;
    assert_eq!(out_fails(&mut d, &sp, &data), (5, 0x24, 0));
    let mut pf = c.cdb().to_vec();
    pf[1] = 0x00;
    assert_eq!(out_fails(&mut d, &pf, &data), (5, 0x24, 0));
    // A field that is not changeable (RC), another page, PS set, a block
    // descriptor, a wrong page length: INVALID FIELD IN PARAMETER LIST.
    for (i, v) in [(10, 0x10), (8, 0x08), (8, 0x81), (7, 8), (9, 0x06)] {
        let mut bad = data.clone();
        bad[i] = v;
        assert_eq!(out_fails(&mut d, c.cdb(), &bad), (5, 0x26, 0), "byte {i}");
    }
    // A list shorter than its length.
    assert_eq!(out_fails(&mut d, c.cdb(), &data[..12]), (5, 0x1A, 0));
    assert_eq!(d.read_retry_count(), 4, "nothing applied");
    // Not changeable at all in this model.
    let mut fixed = VirtualDrive::with_medium(
        DriveConfig {
            drive_state: DriveStateModel {
                retry_count_changeable: false,
                ..DriveStateModel::default()
            },
            ..DriveConfig::default()
        },
        open(&iso, None),
    );
    assert_eq!(page01(&mut fixed, PageControl::Changeable)[3], 0);
    let (c, data) = select(&mut fixed, 5);
    assert_eq!(out_fails(&mut fixed, c.cdb(), &data), (5, 0x26, 0));

    // Power cycle: back to the defaults, POWER ON reported.
    ok(&mut d, MmcCommand::set_cd_speed(1_400).cdb(), 0);
    d.power_cycle();
    assert_eq!(fails(&mut d, &TUR, 0), (6, 0x29, 0));
    assert_eq!(d.read_retry_count(), 32);
    assert_eq!(d.selected_read_speed(), None);
}

#[test]
fn conditional_sectors_need_low_speed_or_retries() {
    let tmp = Tmp::new("cond");
    let (cue, bin) = data_cue(&tmp, 20, 4);
    let cfg = DriveConfig {
        drive_state: DriveStateModel {
            conditional: vec![
                ConditionalSector {
                    lbas: 5..6,
                    max_speed_kbps: Some(1_411),
                    min_retry_count: None,
                },
                ConditionalSector {
                    lbas: 9..10,
                    max_speed_kbps: None,
                    min_retry_count: Some(16),
                },
            ],
            ..DriveStateModel::default()
        },
        ..DriveConfig::default()
    };
    let mut d = VirtualDrive::with_medium(cfg, open(&cue, None));
    let raw = |l: i32| read_cd(l, 1, 0, 0xF8, 0);
    assert_eq!(fails(&mut d, &raw(5), S), (3, 0x11, 0));
    assert_eq!(fails(&mut d, &read10(5, 1), 2048), (3, 0x11, 0));
    ok(&mut d, MmcCommand::set_cd_speed(1_411).cdb(), 0);
    assert_eq!(ok(&mut d, &raw(5), S), bin[5 * S..6 * S]);
    assert_eq!(fails(&mut d, &raw(9), S), (3, 0x11, 0));
    let (c, data) = select(&mut d, 16);
    out_ok(&mut d, c.cdb(), &data);
    assert_eq!(ok(&mut d, &raw(9), S), bin[9 * S..10 * S]);
}
