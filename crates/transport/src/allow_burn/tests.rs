// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests of the burn allow-list: every write is refused under every policy
//! but `WriteMedium`, before any I/O; fields and parameter lists are checked.
//!
//! Provenance: our own tests against the MMC-3/MMC-6 rules the allow-list
//! cites.

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::mmc::PageControl;
use crate::mock::{MmcDevice, MmcReply, MockTransport};
use crate::Transport;

const ALL_POLICIES_BUT_BURN: [Policy; 3] = [
    Policy::ReadOnly,
    Policy::ReadOnlyWithDriveState,
    Policy::WriteDevice,
];

/// CDBs and data received.
type Log = Rc<RefCell<Vec<(Vec<u8>, Vec<u8>)>>>;

/// A recorder that accepts every write and serves a 56-byte page 05h.
#[derive(Default, Clone)]
struct Rec {
    got: Log,
    page: Rc<RefCell<Vec<u8>>>,
    mask_all: bool,
}

impl Rec {
    fn new() -> Rec {
        let mut p = vec![0u8; 56];
        p[0] = 0x85;
        p[1] = 0x36;
        p[2] = 0x01; // TAO
        p[3] = 0x04;
        p[4] = 0x08;
        p[5] = 7; // link size
        p[7] = 0x00;
        p[14] = 0;
        p[15] = 150;
        p[52] = 0xab; // vendor
        Rec {
            got: Default::default(),
            page: Rc::new(RefCell::new(p)),
            mask_all: true,
        }
    }
}

impl MmcDevice for Rec {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        match cdb[0] {
            0x5a if cdb[2] & 0x3f == 5 => {
                let mut page = self.page.borrow().clone();
                if cdb[2] >> 6 == 1 {
                    for (i, b) in page.iter_mut().enumerate().skip(2) {
                        *b = if self.mask_all || i != 5 { 0xff } else { 0 };
                    }
                }
                let mut d = vec![0u8; 8];
                d.extend_from_slice(&page);
                let n = (d.len() - 2) as u16;
                d[0..2].copy_from_slice(&n.to_be_bytes());
                let k = d.len().min(buf.len());
                buf[..k].copy_from_slice(&d[..k]);
                MmcReply::Good { transferred: k }
            }
            0x5c => {
                let n = buf.len().min(12);
                buf[..n].fill(1);
                MmcReply::Good { transferred: n }
            }
            _ => MmcReply::Good { transferred: 0 },
        }
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        self.got.borrow_mut().push((cdb.to_vec(), data.to_vec()));
        if cdb[0] == 0x55 {
            *self.page.borrow_mut() = data[8..].to_vec();
        }
        MmcReply::Good { transferred: 0 }
    }
}

fn cue_data() -> Vec<u8> {
    vec![
        0x41, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x00, // lead-in, data
        0x41, 0x01, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, // track 1 pregap
        0x41, 0x01, 0x01, 0x10, 0x00, 0x00, 0x02, 0x00, // track 1 index 1
        0x41, 0xaa, 0x01, 0x01, 0x00, 0x00, 0x30, 0x00, // lead-out at 00:48:00? 30h=48 s
    ]
}

/// Every listed write with valid fields and data.
fn writes() -> Vec<(MmcCommand, Vec<u8>)> {
    let cue = cue_data();
    vec![
        (write10(0, 16), vec![0u8; 16 * 2048]),
        (write10(-150, 1), vec![0u8; 2352]),
        (write10(-11634, 4), vec![0u8; 4 * 96]),
        (write12(32, 2, true), vec![0u8; 2 * 2048]),
        (send_cue_sheet(cue.len() as u32), cue),
        (send_opc(), vec![]),
        (reserve_track(1000), vec![]),
        (close_track_session(true, CLOSE_TRACK, 1), vec![]),
        (close_track_session(false, CLOSE_SESSION, 0), vec![]),
        (close_track_session(true, FINALIZE_DVD_PLUS_R, 0), vec![]),
        (close_track_session(true, FINALIZE_BD_R, 0), vec![]),
        (blank(true, BLANK_MINIMAL, 0), vec![]),
        (blank(false, BLANK_FULL, 0), vec![]),
        (
            format_unit(),
            format_list(true, 2_295_104, 0x26, 0).to_vec(),
        ),
        (
            format_unit(),
            format_list(true, 12_219_392, 0x30, 0).to_vec(),
        ),
        (synchronize_cache(true), vec![]),
        (set_write_speed(0xffff, 1765), vec![]),
        (
            set_write_streaming(),
            write_streaming_descriptor(0, 2_295_103, 11_080).to_vec(),
        ),
    ]
}

#[test]
fn every_entry_cites_mmc_and_is_a_query_or_a_medium_write() {
    assert_eq!(BURN_ALLOW_LIST.len(), 16);
    for e in BURN_ALLOW_LIST {
        assert!(e.source.starts_with("MMC-"), "{}: {}", e.name, e.source);
        let Matcher::Burn { shape, .. } = e.matcher else {
            panic!("{}", e.name)
        };
        match e.effect {
            Effect::Read => assert!(shape.is_query(), "{}", e.name),
            Effect::WriteMedium => assert!(!shape.is_query(), "{}", e.name),
            other => panic!("{}: {other:?}", e.name),
        }
    }
}

#[test]
fn writes_are_refused_before_io_under_every_other_policy() {
    for p in ALL_POLICIES_BUT_BURN {
        let rec = Rec::new();
        let got = rec.got.clone();
        let mut t = MockTransport::new().with_mmc(rec);
        for (c, d) in writes() {
            match t.mmc_write(p, &c, &d) {
                Err(TransportError::Refused { refused, .. }) => {
                    assert_eq!(refused.effect, Effect::WriteMedium, "{c:?}");
                    assert_eq!(refused.policy, p);
                }
                other => panic!("{p:?} {c:?}: {other:?}"),
            }
        }
        match t.mmc_set_write_parameters(p, &WriteParams::default()) {
            Err(TransportError::Refused { refused, .. }) => {
                assert_eq!(refused.command, "MODE SELECT (10) page 05h");
            }
            other => panic!("{p:?}: {other:?}"),
        }
        // Not even the MODE SENSE for the reference page was sent.
        assert_eq!(t.io_count(), 0, "{p:?}");
        assert!(got.borrow().is_empty());
    }
}

#[test]
fn writes_pass_under_write_medium() {
    let rec = Rec::new();
    let got = rec.got.clone();
    let mut t = MockTransport::new().with_mmc(rec);
    let n = writes().len();
    for (c, d) in writes() {
        t.mmc_write(Policy::WriteMedium, &c, &d)
            .unwrap_or_else(|e| panic!("{c:?}: {e}"));
    }
    assert_eq!(got.borrow().len(), n);
    assert_eq!(t.sent()[0], "WRITE (10)");
}

#[test]
fn the_read_path_and_the_drive_state_path_never_reach_write_entries() {
    let mut t = MockTransport::new().with_mmc(Rec::new());
    for (c, d) in writes() {
        let mut buf = d.clone();
        assert!(t.mmc_in(&c, &mut buf).is_err(), "{c:?}");
        // (A write-rate descriptor with equal read and write rates is also a
        // valid read-speed request, which the drive-state path may send.)
        if c.opcode() != OP_SET_STREAMING {
            assert!(
                t.mmc_drive_state(Policy::ReadOnlyWithDriveState, &c, &d)
                    .is_err(),
                "{c:?}"
            );
        }
        // The burn policy does not open the drive-state path either.
        assert!(
            t.mmc_drive_state(Policy::WriteMedium, &c, &d).is_err(),
            "{c:?}"
        );
    }
    assert_eq!(t.io_count(), 0);
}

#[test]
fn queries_run_under_the_default_policy_and_writes_are_not_queries() {
    let mut t = MockTransport::new().with_mmc(Rec::new());
    let mut b = [0u8; 12];
    t.mmc_burn_query(&read_buffer_capacity(), &mut b).unwrap();
    assert_eq!(b[0], 1);
    let mut f = vec![0u8; 252];
    t.mmc_burn_query(&read_format_capacities(252), &mut f)
        .unwrap();
    let mut s = vec![0u8; 8 + 16 * 4];
    t.mmc_burn_query(&get_write_speeds(4), &mut s).unwrap();
    let mut m = vec![0u8; 64];
    t.mmc_burn_query(&mode_sense_write_params(PageControl::Current, 64), &mut m)
        .unwrap();
    for (c, d) in writes() {
        let mut buf = d;
        assert!(t.mmc_burn_query(&c, &mut buf).is_err(), "{c:?}");
    }
    assert_eq!(t.io_count(), 4);
}

fn with(c: MmcCommand, i: usize, v: u8) -> MmcCommand {
    let mut b = c.cdb().to_vec();
    b[i] = v;
    MmcCommand::from_cdb(&b).unwrap()
}

#[test]
fn bad_fields_are_rejected_before_io() {
    let mut t = MockTransport::new().with_mmc(Rec::new());
    let p = Policy::WriteMedium;
    let mut bad_cue = cue_data();
    bad_cue[31] = 75; // frame 75
    let mut no_leadout = cue_data();
    no_leadout[25] = 0x02;
    let mut backwards = cue_data();
    backwards[22] = 0x40;
    let mut bad_format = format_list(true, 100, 0x26, 0);
    bad_format[8] = 0x24 << 2; // MRW: not listed
    let mut bad_header = format_list(true, 100, 0x26, 0);
    bad_header[1] = 0x10; // DCRT
    let cases: Vec<(MmcCommand, Vec<u8>)> = vec![
        (with(write10(0, 1), 1, 0x08), vec![0u8; 2048]), // FUA
        (with(write10(0, 1), 9, 0x04), vec![0u8; 2048]), // control
        (write10(0, 2), vec![0u8; 2048]),                // 1024-byte blocks
        (write10(0, 1), vec![0u8; 2000]),                // unlisted size
        (write10(0, 0), vec![]),
        (write12(0, 1, false), vec![0u8; 512]),
        (with(write12(0, 1, false), 10, 0x40), vec![0u8; 2048]),
        (send_cue_sheet(32), bad_cue),
        (send_cue_sheet(32), no_leadout),
        (send_cue_sheet(32), backwards),
        (send_cue_sheet(40), cue_data()), // size mismatch
        (send_cue_sheet(16), vec![0u8; 16]),
        (with(send_opc(), 1, 0), vec![]),
        (send_opc(), vec![0u8; 8]),
        (reserve_track(0), vec![]),
        (close_track_session(false, 0, 0), vec![]),
        (close_track_session(false, 4, 0), vec![]),
        (close_track_session(false, 7, 0), vec![]),
        (with(close_track_session(false, 1, 1), 1, 0x02), vec![]),
        (blank(false, 7, 0), vec![]),
        (with(blank(false, 0, 0), 1, 0x80), vec![]),
        (format_unit(), bad_format.to_vec()),
        (format_unit(), bad_header.to_vec()),
        (format_unit(), vec![0u8; 8]),
        (
            with(format_unit(), 1, 0x17),
            format_list(false, 1, 0, 0).to_vec(),
        ),
        (with(synchronize_cache(false), 1, 0x04), vec![]),
        (with(synchronize_cache(false), 2, 1), vec![]),
        (with(set_write_speed(1, 2), 1, 0x02), vec![]),
        (set_write_speed(1, 2), vec![0u8; 4]),
        (set_write_streaming(), vec![0u8; 27]),
        (set_write_streaming(), {
            let mut d = write_streaming_descriptor(0, 10, 100);
            d[0] = 0x08; // WRC
            d.to_vec()
        }),
        (set_write_streaming(), {
            let mut d = write_streaming_descriptor(0, 10, 100);
            d[20..28].fill(0);
            d.to_vec()
        }),
    ];
    for (c, d) in cases {
        let r = t.mmc_write(p, &c, &d);
        assert!(
            matches!(r, Err(TransportError::BadRequest(_))),
            "{c:?} {}: {r:?}",
            d.len()
        );
    }
    // MODE SELECT through the generic write path: always refused.
    let r = t.mmc_write(
        p,
        &MmcCommand::from_cdb(&[0x55, 0x10, 0, 0, 0, 0, 0, 0, 64, 0]).unwrap(),
        &[0u8; 64],
    );
    assert!(matches!(r, Err(TransportError::BadRequest(_))), "{r:?}");
    // Unlisted writes: refused as unknown even under the burn policy.
    for c in [
        [0x2e, 0, 0, 0, 0, 0, 0, 0, 1, 0],    // WRITE AND VERIFY
        [0x3b, 0, 0, 0, 0, 0, 0, 0, 0, 0],    // WRITE BUFFER
        [0x58, 0, 0, 0, 0, 0, 0, 0, 0, 0],    // REPAIR TRACK
        [0x1b, 0, 0, 0, 0x02, 0, 0, 0, 0, 0], // not a 10-byte opcode anyway
    ] {
        let r = t.mmc_write(p, &MmcCommand::from_cdb(&c).unwrap(), &[]);
        assert!(
            matches!(&r, Err(TransportError::Refused { refused, .. }) if refused.effect == Effect::Unknown),
            "{c:02x?}: {r:?}"
        );
    }
    assert_eq!(t.io_count(), 0);
}

#[test]
fn write_parameters_change_only_the_write_fields() {
    let rec = Rec::new();
    let got = rec.got.clone();
    let mut t = MockTransport::new().with_mmc(rec);
    let params = WriteParams {
        write_type: 2,
        test_write: true,
        multi_session: 3,
        track_mode: 0,
        data_block_type: 0,
        mcn: Some(*b"0123456789012"),
        ..WriteParams::default()
    };
    let (before, sent) = t
        .mmc_set_write_parameters(Policy::WriteMedium, &params)
        .unwrap();
    assert_eq!(before[2], 0x01);
    assert_eq!(sent[0], 0x05, "PS cleared");
    assert_eq!(sent[1], 0x36, "page length kept");
    assert_eq!(sent[2], 0x40 | 0x10 | 0x02);
    assert_eq!(sent[3], 0xc0);
    assert_eq!(sent[4], 0);
    assert_eq!(sent[5], 7, "link size kept");
    assert_eq!(sent[16], 0x80);
    assert_eq!(&sent[17..30], b"0123456789012");
    assert_eq!(sent[52], 0xab, "vendor bytes kept");
    assert_eq!(
        t.sent(),
        [
            "MODE SENSE (10) page 05h",
            "MODE SENSE (10) page 05h",
            "MODE SELECT (10) page 05h"
        ]
    );
    let (cdb, data) = got.borrow()[0].clone();
    assert_eq!(cdb[..9], [0x55, 0x10, 0, 0, 0, 0, 0, 0, 64]);
    assert_eq!(data[..8], [0; 8]);
}

#[test]
fn write_parameters_reference_refuses_other_changes() {
    let mut t = MockTransport::new().with_mmc(Rec::new());
    let r = WriteParamsReference::read(&mut t).unwrap();
    let (c, d) = r.mode_select(&WriteParams::default());
    assert!(check_write_cmd(Policy::WriteMedium, &c, &d, Some(&r)).is_ok());
    let bad = |fix: fn(&mut Vec<u8>)| {
        let mut dd = d.clone();
        fix(&mut dd);
        check_write_cmd(Policy::WriteMedium, &c, &dd, Some(&r))
    };
    for (what, fix) in [
        (
            "link size",
            (|d: &mut Vec<u8>| d[8 + 5] = 16) as fn(&mut Vec<u8>),
        ),
        ("app code", |d| d[8 + 7] = 1),
        ("vendor", |d| d[8 + 53] = 1),
        ("page code", |d| d[8] = 0x01),
        ("PS", |d| d[8] = 0x85),
        ("page length", |d| d[9] = 0x32),
        ("header", |d| d[3] = 1),
    ] {
        assert!(
            matches!(bad(fix), Err(TransportError::BadRequest(_))),
            "{what}"
        );
    }
    // Not changeable on this drive: refused before the MODE SELECT.
    let mut fixed = Rec::new();
    fixed.mask_all = false;
    let mut t = MockTransport::new().with_mmc(fixed);
    let r = WriteParamsReference::read(&mut t).unwrap();
    let (c, mut d) = r.mode_select(&WriteParams::default());
    d[8 + 5] = 3;
    assert!(check_write_cmd(Policy::WriteMedium, &c, &d, Some(&r)).is_err());
}

/// Deterministic fuzz: arbitrary CDBs and data never panic the checks and
/// never reach the device under a read-only policy.
#[test]
fn hostile_cdbs_never_panic() {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let ops = [
        0x2a, 0xaa, 0x5d, 0x54, 0x53, 0x5b, 0xa1, 0x04, 0x35, 0x55, 0xbb, 0xb6, 0x5c, 0x23, 0xac,
        0x5a,
    ];
    let mut t = MockTransport::new().with_mmc(Rec::new());
    for i in 0..20_000 {
        let op = ops[i % ops.len()];
        let len = match op {
            0x04 => 6,
            0xaa | 0xa1 | 0xbb | 0xb6 | 0xac => 12,
            _ => 10,
        };
        let mut c = vec![0u8; len];
        for b in c.iter_mut().skip(1) {
            *b = if next() % 3 == 0 { next() as u8 } else { 0 };
        }
        c[0] = op;
        let dl = (next() % 64) as usize * if next() % 2 == 0 { 8 } else { 1 };
        let d: Vec<u8> = (0..dl).map(|_| next() as u8).collect();
        let cmd = MmcCommand::from_cdb(&c).unwrap();
        let _ = check_write_cmd(Policy::WriteMedium, &cmd, &d, None);
        let _ = check_cue_sheet(&d);
        let _ = t.mmc_write(Policy::ReadOnly, &cmd, &d);
    }
    assert_eq!(t.io_count(), 0);
}
