// SPDX-License-Identifier: GPL-3.0-or-later
//! VeraCrypt and TrueCrypt over test volumes written by
//! [`crate::testkit::vera`] (small PIMs); volumes made by VeraCrypt itself
//! are checked by tests/vera_oracle.rs.

use std::io::Cursor;

use crate::testkit::*;
use crate::vera::Prf;
use crate::*;

fn spec<'a>(data: &'a [u8]) -> VeraSpec<'a> {
    VeraSpec {
        password: b"correct horse",
        prf: Prf::Sha256,
        pim: 1,
        truecrypt: false,
        combo: "AES",
        data,
        hidden: None,
    }
}

fn opts(prf: Prf, pim: u32) -> Options {
    Options {
        pim: Some(pim),
        prf: Some(prf),
        ..Options::default()
    }
}

fn try_open(
    img: &[u8],
    bad: &[(u64, u64)],
    pw: &[u8],
    o: &Options,
) -> Result<View<Cursor<Vec<u8>>>, Error> {
    open(src(img, bad), &Key::password(pw.to_vec()), o).map_err(|(e, _)| e)
}

#[test]
fn veracrypt_ciphers_and_prfs_round_trip() {
    let data = payload(64 << 10);
    for (combo, prf) in [
        ("AES", Prf::Sha256),
        ("Serpent", Prf::Blake2s),
        ("Twofish-Serpent", Prf::Sha512),
        ("Kuznyechik-Serpent-Camellia", Prf::Sha256),
    ] {
        let mut s = spec(&data);
        s.combo = combo;
        s.prf = prf;
        let img = vera(&s);
        let mut v = try_open(&img, &[], b"correct horse", &opts(prf, 1)).unwrap();
        assert!(read_all(&mut v) == data, "{combo}");
        assert_eq!(v.info().scheme, Scheme::VeraCrypt);
        assert_eq!(v.info().header, "standard");
        assert_eq!(v.info().cipher, format!("{combo} (XTS)"));
        assert_eq!(v.info().data_offset, 131072);
    }
    // Without --prf: every PRF is tried once (here SHA-256 matches).
    let img = vera(&spec(&data));
    let o = Options {
        pim: Some(1),
        ..Options::default()
    };
    let v = try_open(&img, &[], b"correct horse", &o).unwrap();
    assert_eq!(v.info().kdf.as_deref(), Some("HMAC-SHA-256"));
}

#[test]
fn truecrypt_mode() {
    let data = payload(32 << 10);
    let mut s = spec(&data);
    s.truecrypt = true;
    s.pim = 0;
    s.prf = Prf::Sha512;
    s.combo = "Serpent-AES";
    let img = vera(&s);
    let o = Options {
        truecrypt: true,
        ..Options::default()
    };
    let mut v = try_open(&img, &[], b"correct horse", &o).unwrap();
    assert_eq!(v.info().scheme, Scheme::TrueCrypt);
    assert!(read_all(&mut v) == data);
    // Not a VeraCrypt volume: a clear error pointing at --truecrypt.
    let e = try_open(&img, &[], b"correct horse", &opts(Prf::Sha512, 1)).unwrap_err();
    assert!(e.to_string().contains("--truecrypt"), "{e}");
    // TrueCrypt has no PIM.
    let o = Options {
        truecrypt: true,
        pim: Some(5),
        ..Options::default()
    };
    assert!(matches!(
        try_open(&img, &[], b"correct horse", &o),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn hidden_volume_and_backup_headers() {
    let outer = payload(128 << 10);
    let inner: Vec<u8> = payload(32 << 10).iter().map(|b| b ^ 0x5a).collect();
    let mut s = spec(&outer);
    s.hidden = Some((b"hidden pw", &inner));
    let img = vera(&s);
    let o = opts(Prf::Sha256, 1);
    let mut v = try_open(&img, &[], b"hidden pw", &o).unwrap();
    assert_eq!(v.info().header, "hidden");
    assert!(read_all(&mut v) == inner);
    let v = try_open(&img, &[], b"correct horse", &o).unwrap();
    assert!(v.info().notes.iter().any(|n| n.contains("hidden volume")));
    // Both main headers unreadable: the backups open.
    let bad = [(0, 512), (65536, 65536 + 512)];
    let mut v = try_open(&img, &bad, b"hidden pw", &o).unwrap();
    assert_eq!(v.info().header, "hidden backup");
    assert!(read_all(&mut v) == inner);
    let v = try_open(&img, &bad, b"correct horse", &o).unwrap();
    assert_eq!(v.info().header, "backup");
}

#[test]
fn wrong_password_keyfiles_and_pim() {
    let data = payload(16 << 10);
    let img = vera(&spec(&data));
    let e = try_open(&img, &[], b"wrong", &opts(Prf::Sha256, 1)).unwrap_err();
    let t = e.to_string();
    assert!(matches!(e, Error::WrongKey(_)), "{t}");
    assert!(t.contains("once"), "{t}");
    assert!(!t.contains("wrong"), "{t}");
    // The right password with the wrong PIM does not open either.
    assert!(matches!(
        try_open(&img, &[], b"correct horse", &opts(Prf::Sha256, 2)),
        Err(Error::WrongKey(_))
    ));
    let e = open(
        src(&img, &[]),
        &Key::key_file(b"correct horse".to_vec()),
        &opts(Prf::Sha256, 1),
    )
    .map(|_| ())
    .unwrap_err()
    .0;
    assert!(matches!(e, Error::Unsupported(_)), "{e}");
}

#[test]
fn unreadable_sectors_stay_unreadable() {
    let data = payload(64 << 10);
    let img = vera(&spec(&data));
    let at = 131072 + 10 * 512;
    let bad = [(at + 100, at + 200)];
    let mut v = try_open(&img, &bad, b"correct horse", &opts(Prf::Sha256, 1)).unwrap();
    let r: Vec<(u64, u64)> = v.bad().ranges().iter().map(|r| (r.start, r.end)).collect();
    assert_eq!(r, vec![(10 * 512, 11 * 512)]);
    let got = read_all(&mut v);
    assert!(got[10 * 512..11 * 512].iter().all(|&b| b == 0));
    assert!(got[..10 * 512] == data[..10 * 512]);
    assert!(got[11 * 512..] == data[11 * 512..]);
}

#[test]
fn hostile_headers_do_not_panic() {
    let data = payload(8 << 10);
    let img = vera(&spec(&data));
    let o = opts(Prf::Sha256, 1);
    let mut x = 0x9e37_79b9u32;
    for round in 0..12 {
        let mut m = img.clone();
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        m[(x as usize) % 512] ^= 1 << (x % 8);
        if round == 11 {
            m.truncate(200_000);
        }
        let _ = try_open(&m, &[], b"correct horse", &o);
    }
    // Too small to be a volume.
    assert!(matches!(
        try_open(&img[..4096], &[], b"correct horse", &o),
        Err(Error::Damaged(_))
    ));
}
