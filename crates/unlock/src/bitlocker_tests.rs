// SPDX-License-Identifier: GPL-3.0-or-later
//! BitLocker over test volumes written by [`crate::testkit::bitlocker`];
//! volumes made by Windows are checked by tests/bitlk_oracle.rs.

use std::io::Cursor;

use crate::testkit::*;
use crate::*;

const RP: &str = "352517-084139-264407-061710-480458-366311-128876-018216";

fn spec() -> BdeSpec<'static> {
    BdeSpec {
        method: 0x8004,
        bps: 512,
        size: 1 << 20,
        togo: false,
        password: Some("hunter2 £"),
        recovery: Some(RP),
        startup: None,
        clear: false,
        data: None,
    }
}

fn open_with(img: &[u8], bad: &[(u64, u64)], key: Key) -> Result<View<Cursor<Vec<u8>>>, Error> {
    open(src(img, bad), &key, &Options::default()).map_err(|(e, _)| e)
}

#[test]
fn recovery_password_checks() {
    assert!(bitlocker::recovery_key(RP.as_bytes()).unwrap().is_some());
    let no_dash: String = RP.chars().filter(|c| *c != '-').collect();
    assert!(bitlocker::recovery_key(no_dash.as_bytes())
        .unwrap()
        .is_some());
    assert!(bitlocker::recovery_key(b"password").unwrap().is_none());
    let typo = RP.replace("352517", "352518");
    let e = bitlocker::recovery_key(typo.as_bytes()).unwrap_err();
    assert!(e.contains("group 1"), "{e}");
    assert!(!e.contains("352518"));
}

#[test]
fn every_method_round_trips_with_each_protector() {
    for (method, bps, togo) in [
        (0x8000, 512, false),
        (0x8001, 512, false),
        (0x8002, 4096, false),
        (0x8003, 512, true),
        (0x8004, 4096, false),
        (0x8005, 512, true),
    ] {
        let mut s = spec();
        s.method = method;
        s.bps = bps;
        s.togo = togo;
        s.startup = Some([0x77; 16]);
        let b = bitlocker(&s);
        let mut src0 = src(&b.img, &[]);
        assert_eq!(detect(&mut src0), Some(Scheme::BitLocker));
        let i = info(&mut src0).unwrap();
        assert_eq!(i.headers.iter().filter(|h| h.ok()).count(), 4, "{i:?}");
        assert_eq!(i.keyslots.len(), 3);
        assert_eq!(i.sector_size, Some(bps));
        for key in [
            Key::password(RP.as_bytes().to_vec()),
            Key::password("hunter2 £".as_bytes().to_vec()),
            Key::key_file(b.bek.clone().unwrap()),
            Key::key_file(format!("Recovery key:\r\n\r\n{RP}\r\n").into_bytes()),
        ] {
            let mut v = open_with(&b.img, &[], key).unwrap();
            assert_eq!(v.size(), b.plain.len() as u64);
            assert!(read_all(&mut v) == b.plain, "method {method:x} bps {bps}");
        }
    }
}

#[test]
fn utf16_recovery_key_file() {
    let b = bitlocker(&spec());
    let text = format!("\u{feff}BitLocker Drive Encryption recovery key\r\n{RP}\r\n");
    let f: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut v = open_with(&b.img, &[], Key::key_file(f)).unwrap();
    assert!(read_all(&mut v) == b.plain);
    assert!(v
        .info()
        .keyslot
        .as_deref()
        .unwrap()
        .starts_with("recovery password"));
}

#[test]
fn wrong_keys_are_refused_after_one_attempt() {
    let b = bitlocker(&spec());
    let e = open_with(&b.img, &[], Key::password(b"wrong".to_vec())).unwrap_err();
    let t = e.to_string();
    assert!(matches!(e, Error::WrongKey(_)), "{t}");
    assert!(t.contains("once"), "{t}");
    assert!(!t.contains("wrong"));
    // A valid-looking recovery password that is not this volume's.
    let other = "000000-000011-000022-000033-000044-000055-000066-000077";
    assert!(matches!(
        open_with(&b.img, &[], Key::password(other.into())),
        Err(Error::WrongKey(_))
    ));
    // A startup key for a volume without a startup key protector.
    let mut s = spec();
    s.startup = Some([1; 16]);
    let bek = bitlocker(&s).bek.unwrap();
    let e = open_with(&b.img, &[], Key::key_file(bek)).unwrap_err();
    assert!(e.to_string().contains("no startup key"), "{e}");
    let e = open_with(&b.img, &[], Key::key_file(b"not a key".to_vec())).unwrap_err();
    assert!(e.to_string().contains("neither"), "{e}");
}

#[test]
fn suspended_protection_opens_with_the_clear_key() {
    let mut s = spec();
    s.password = None;
    s.clear = true;
    let b = bitlocker(&s);
    let i = info(&mut src(&b.img, &[])).unwrap();
    assert!(i.notes.iter().any(|n| n.contains("suspended")));
    let mut v = open_with(&b.img, &[], Key::password(b"anything".to_vec())).unwrap();
    assert!(read_all(&mut v) == b.plain);
    assert!(v
        .info()
        .keyslot
        .as_deref()
        .unwrap()
        .starts_with("clear key"));
}

#[test]
fn damaged_metadata_copies_fall_back() {
    let b = bitlocker(&spec());
    let [m1, m2, _] = b.meta;
    // First copy unreadable: the second one opens.
    let bad = [(m1, m1 + 4096)];
    let i = info(&mut src(&b.img, &bad)).unwrap();
    assert!(!i.headers[0].ok() && i.headers[1].ok());
    let mut v = open_with(&b.img, &bad, Key::password(RP.into())).unwrap();
    assert!(v.info().notes.iter().any(|n| n.contains("metadata 1")));
    let got = read_all(&mut v);
    // The unreadable source bytes are inside a metadata area: reading as
    // zeros anyway, so the whole volume is intact.
    assert!(got == b.plain);
    // A corrupted (not unreadable) entry in the first copy: its CCM tag
    // fails, the second copy's protector is tried.
    let mut img = b.img.clone();
    let at = m1 as usize + 64 + 48 + 200;
    img[at] ^= 0x40;
    let mut v = open_with(&img, &[], Key::password(RP.into())).unwrap();
    assert!(read_all(&mut v) == b.plain);
    // All copies gone.
    let bad = [(m1, m1 + 512), (m2, m2 + 512), (b.meta[2], b.meta[2] + 512)];
    let e = open_with(&b.img, &bad, Key::password(RP.into())).unwrap_err();
    assert!(matches!(e, Error::Damaged(_)), "{e}");
}

#[test]
fn unreadable_sectors_stay_unreadable() {
    let b = bitlocker(&spec());
    let q = b.meta[0];
    // One stored sector of data, and the stored copy of the volume header.
    let bad = [(200 * 512, 201 * 512), (q + 65536, q + 65536 + 512)];
    let mut v = open_with(&b.img, &bad, Key::password(RP.into())).unwrap();
    let r: Vec<(u64, u64)> = v.bad().ranges().iter().map(|r| (r.start, r.end)).collect();
    assert_eq!(r, vec![(0, 512), (200 * 512, 201 * 512)]);
    let got = read_all(&mut v);
    assert!(got[..512].iter().all(|&c| c == 0));
    assert!(got[512..200 * 512] == b.plain[512..200 * 512]);
    assert!(got[200 * 512..201 * 512].iter().all(|&c| c == 0));
}

#[test]
fn elephant_round_trip() {
    let k = cipher::Blk::new(cipher::Algo::Aes, &[7u8; 16]).unwrap();
    for n in [512usize, 4096] {
        let orig = rand_bytes(n as u64, n);
        let mut d = orig.clone();
        bitlocker::elephant_encrypt(&k, 4096, &mut d);
        assert!(d != orig);
        bitlocker::elephant_decrypt(&k, 4096, &mut d);
        assert!(d == orig);
    }
}

#[test]
fn hostile_metadata_does_not_panic() {
    // A startup key protector only: no key stretching per round.
    let mut s = spec();
    s.password = None;
    s.recovery = None;
    s.startup = Some([3; 16]);
    let b = bitlocker(&s);
    let bek = b.bek.clone().unwrap();
    let m1 = b.meta[0] as usize;
    let mut x = 0x1234_5678u32;
    for round in 0..300 {
        let mut img = b.img.clone();
        for _ in 0..1 + round % 8 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let at = if round % 3 == 0 {
                (x as usize) % 512
            } else {
                m1 + (x as usize) % 1200
            };
            img[at] ^= 1 << (x % 8);
        }
        if round % 50 == 0 {
            img.truncate(m1 + (x as usize) % 2000);
        }
        let mut s0 = src(&img, &[]);
        let _ = info(&mut s0);
        let _ = open_with(&img, &[], Key::key_file(bek.clone()));
    }
}

#[test]
fn info_and_errors_carry_no_secrets() {
    let b = bitlocker(&spec());
    let i = info(&mut src(&b.img, &[])).unwrap();
    let j = serde_json::to_string(&i).unwrap();
    assert!(j.contains("recovery password") && j.contains("\"password\""));
    assert!(!j.contains("hunter2") && !j.contains("352517"));
    let v = open_with(&b.img, &[], Key::password("hunter2 £".into())).unwrap();
    let d = format!("{:?} {}", v, serde_json::to_string(v.info()).unwrap());
    assert!(!d.contains("hunter2"));
}
