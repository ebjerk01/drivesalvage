// SPDX-License-Identifier: GPL-3.0-or-later
//! CHD, MDS/MDF and NRG images as virtual drive media: the same TOC and the
//! same READ CD data as the CUE/BIN they were converted from.
//!
//! Provenance: our own tests; generated images only.

mod common;

use common::*;
use drivesalvage_formats::{convert, ConvertOptions};
use drivesalvage_vdrive::MediaKind;

#[test]
fn container_images_read_like_their_source() {
    let tmp = Tmp::new("formats-a");
    let (cue, _, _, _) = mixed(&tmp);
    let src = drivesalvage_formats::open(&cue).unwrap();
    let mut reference = drive(open(&cue, None));
    let toc = ok(&mut reference, &read_toc(0, false, 0, 804), 804);
    // The whole disc, main channel only (sync, header, data, EDC/ECC).
    let read_all = |d: &mut drivesalvage_vdrive::VirtualDrive| {
        let mut v = ok(d, &read_cd(0, 300, 2, 0xF8, 0), 300 * S);
        v.extend(ok(d, &read_cd(300, 525, 1, 0xF8, 0), 525 * S));
        v
    };
    let all = read_all(&mut reference);
    for name in ["m.chd", "m.mds", "m.nrg"] {
        let out = tmp.p(name);
        convert(&src, &out, &ConvertOptions::default()).unwrap();
        let m = open(&out, None);
        assert_eq!(m.kind(), MediaKind::CdRom, "{name}");
        assert_eq!(m.capacity(), 825, "{name}");
        let mut d = drive(m);
        let mut got_toc = ok(&mut d, &read_toc(0, false, 0, 804), 804);
        let mut want = toc.clone();
        if name == "m.chd" {
            // A CHD drops track flags (DCP of track 2): compare without ADR/CTL.
            for t in [&mut got_toc, &mut want] {
                for i in (5..t.len()).step_by(8) {
                    t[i] = 0;
                }
            }
        }
        assert_eq!(got_toc, want, "{name}");
        let got = read_all(&mut d);
        for lba in 0..825 {
            assert!(
                got[lba * S..(lba + 1) * S] == all[lba * S..(lba + 1) * S],
                "{name}: LBA {lba}"
            );
        }
    }
}
