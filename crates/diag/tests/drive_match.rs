// SPDX-License-Identifier: GPL-3.0-or-later
//! Drive database matching: a drive by its own INQUIRY, by the USB ID of the
//! enclosure it is in, and by the enclosure's generic INQUIRY (a guess); the
//! USB bridge entries of `db/bridges.yaml`.
//!
//! Provenance: original code.

use drivesalvage_diag::db::Db;
use drivesalvage_diag::engine::{optical_drive, optical_drive_match, MatchBasis};
use drivesalvage_diag::facts::OpticalFacts;

#[test]
fn the_uj272_matches_by_inquiry_usb_id_and_enclosure_inquiry() {
    let db = Db::builtin();
    // Its own INQUIRY.
    let m = optical_drive_match("MATSHITA", "BD-MLT UJ272", None, db).unwrap();
    assert_eq!(m.drive.id, "panasonic-uj272");
    assert_eq!(m.basis, MatchBasis::Inquiry);
    assert_eq!(m.drive.read_offset, Some(103));
    assert!(m.drive.c2_unreliable);
    assert_eq!(m.drive.lead_out_overread, Some(false));
    assert!(!m.is_guess());
    // Behind the Buffalo enclosure, with its USB ID from sysfs (any case).
    let m = optical_drive_match("BUFFALO", "Optical Drive", Some("0411:028E"), db).unwrap();
    assert_eq!(m.drive.id, "panasonic-uj272");
    assert!(
        matches!(m.basis, MatchBasis::EnclosureUsb { ref usb_id, .. } if usb_id == "0411:028e")
    );
    assert!(!m.is_guess());
    assert!(m.describe().contains("USB 0411:028e"), "{}", m.describe());
    // The INQUIRY strings alone: a guess (AccurateRip lists another
    // "BUFFALO Optical Drive" at +6).
    let m = optical_drive_match("BUFFALO ", "Optical Drive   ", None, db).unwrap();
    assert!(m.is_guess());
    assert!(m.describe().contains("a guess"), "{}", m.describe());
    // Through the facts, as identify and diagnose use them.
    let f = OpticalFacts {
        vendor: "BUFFALO".into(),
        product: "Optical Drive".into(),
        usb_id: Some("0411:028e".into()),
        ..OpticalFacts::default()
    };
    assert_eq!(optical_drive(&f, db).unwrap().id, "panasonic-uj272");
    // Other drives are not affected; unknown ones match nothing.
    assert_eq!(
        optical_drive_match("ASUS", "BW-16D1HT", Some("0411:028e"), db)
            .unwrap()
            .drive
            .id,
        "asus-bw-16d1ht"
    );
    assert!(optical_drive_match("DSTEST", "VIRTUAL", Some("152d:2338"), db).is_none());
}

#[test]
fn bridges_are_found_by_usb_id() {
    let db = Db::builtin();
    let j = db.usb_bridge("152d:2338").expect("JM20337");
    assert_eq!(j.id, "jmicron-jm20337");
    assert_eq!(j.sat, Some(true));
    assert_eq!(j.error_hang_seconds, Some(30));
    assert!(j.resets_on_timeout);
    let b = db.usb_bridge("0411:028E").expect("Buffalo");
    assert!(b.c2_single_sector_short && b.short_transfer_on_error);
    assert!(db.usb_bridge("dead:beef").is_none());
    // No serial numbers in the bridge facts.
    for e in &db.usb_bridges {
        let text = format!("{e:?}").to_ascii_lowercase();
        assert!(!text.contains("serial"), "{}", e.id);
    }
}

#[test]
fn bad_usb_ids_and_enclosures_are_refused() {
    let yaml = r#"
schema: 1
usb_bridges:
  - id: bad-bridge
    name: Bad
    usb_ids: ["152D:2338", "12345:1", "éééé:abcd"]
    seed: true
    confidence: low
    sources: [{url: "https://example.org", title: t, kind: readme, accessed: 2026-12-23}]
  - id: dup-bridge
    name: Dup
    usb_ids: ["0411:028e", "0411:028e"]
    seed: true
    confidence: low
    sources: [{url: "docs/HWTEST.md", title: t, kind: readme, accessed: 2026-12-23}]
optical_drives:
  - id: drive-x
    name: X
    vendor: ["VENDOR"]
    product: ["PRODUCT"]
    enclosures:
      - name: Box
    seed: true
    confidence: low
    sources: [{url: "docs/HWTEST.md", title: t, kind: observation, accessed: 2026-12-23}]
"#;
    let (db, errors) = Db::from_sources([("t.yaml", yaml)]);
    assert!(errors.is_empty(), "{errors:?}");
    let v: Vec<String> = db.validate().iter().map(|e| e.to_string()).collect();
    let has = |s: &str| v.iter().any(|e| e.contains(s));
    assert!(has("\"152D:2338\" is not vvvv:pppp"), "{v:#?}");
    assert!(has("\"12345:1\" is not vvvv:pppp"), "{v:#?}");
    assert!(
        has("usb id 0411:028e is also in entry dup-bridge"),
        "{v:#?}"
    );
    // docs/ URLs are for observations only.
    assert!(has("\"docs/HWTEST.md\" is not an http(s) URL"), "{v:#?}");
    assert!(has("an enclosure needs usb_ids"), "{v:#?}");
    assert_eq!(
        v.iter()
            .filter(|e| e.contains("drive-x") && e.contains("http"))
            .count(),
        0
    );
}
