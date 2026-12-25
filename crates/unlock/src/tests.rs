// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests over test volumes written here from the format specifications (the
//! same documents the readers were written from), plus damage, wrong keys
//! and hostile inputs. Volumes made by the real tools are checked by the
//! oracle tests (tests/*_oracle.rs, scripts/unlock-oracle.sh).

use std::io::Cursor;

use drivesalvage_discfs::ByteRange;

use crate::hash::HashAlg;
use crate::luks::MAGIC;
use crate::testkit::*;
use crate::*;

fn open_ok(img: &[u8], pw: &[u8]) -> View<Cursor<Vec<u8>>> {
    open(
        src(img, &[]),
        &Key::password(pw.to_vec()),
        &Options::default(),
    )
    .map_err(|(e, _)| e)
    .unwrap()
}

#[test]
fn luks1_ciphers_round_trip() {
    let data = payload(64 << 10);
    for (cipher, mode, hash, kb) in [
        ("aes", "xts-plain64", "sha256", 64),
        ("aes", "xts-plain64", "sha1", 32),
        ("aes", "cbc-essiv:sha256", "sha1", 32),
        ("aes", "cbc-plain", "sha512", 16),
        ("serpent", "xts-plain64", "sha256", 64),
        ("twofish", "cbc-essiv:sha256", "ripemd160", 32),
        ("camellia", "xts-plain64", "whirlpool", 64),
        ("aes", "ecb", "sha256", 32),
    ] {
        let img = luks1(&Luks1Spec {
            cipher,
            mode,
            hash,
            key_bytes: kb,
            stripes: 50,
            passwords: &[b"one", b"two"],
            data: &data,
        });
        let mut v = open_ok(&img, b"two");
        assert_eq!(v.info().keyslot.as_deref(), Some("1"), "{cipher}-{mode}");
        assert_eq!(v.info().cipher, format!("{cipher}-{mode}"));
        assert_eq!(read_all(&mut v), data, "{cipher}-{mode} {hash}");
        assert!(v.bad().ranges().is_empty());
    }
}

#[test]
fn luks1_real_stripes_and_info() {
    let data = payload(8192);
    let img = luks1(&Luks1Spec {
        cipher: "aes",
        mode: "xts-plain64",
        hash: "sha256",
        key_bytes: 64,
        stripes: 4000,
        passwords: &[b"pw"],
        data: &data,
    });
    let mut s = src(&img, &[]);
    let i = info(&mut s).unwrap();
    assert_eq!(i.scheme, Scheme::Luks1);
    assert_eq!(i.cipher.as_deref(), Some("aes-xts-plain64"));
    assert_eq!(i.key_bits, Some(512));
    assert_eq!(i.keyslots.len(), 8);
    assert_eq!(i.keyslots[0].state, "active");
    assert_eq!(i.keyslots[1].state, "inactive");
    let json = serde_json::to_string(&i).unwrap();
    assert!(!json.contains("pw\""));
    let mut v = open_ok(&img, b"pw");
    assert_eq!(read_all(&mut v), data);
}

#[test]
fn wrong_key_is_one_attempt_per_slot() {
    let data = payload(4096);
    let img = luks1(&Luks1Spec {
        cipher: "aes",
        mode: "xts-plain64",
        hash: "sha256",
        key_bytes: 64,
        stripes: 10,
        passwords: &[b"a", b"b", b"c"],
        data: &data,
    });
    let e = open(
        src(&img, &[]),
        &Key::password(b"nope".to_vec()),
        &Options::default(),
    )
    .map(|_| ())
    .unwrap_err()
    .0;
    match &e {
        Error::WrongKey(s) => assert!(s.contains("0, 1, 2 once each"), "{s}"),
        e => panic!("{e:?}"),
    }
    assert!(!e.to_string().contains("nope"));
}

#[test]
fn luks1_unreadable_key_material_skips_the_slot() {
    let data = payload(4096);
    let img = luks1(&Luks1Spec {
        cipher: "aes",
        mode: "xts-plain64",
        hash: "sha256",
        key_bytes: 32,
        stripes: 100,
        passwords: &[b"x", b"x"],
        data: &data,
    });
    // Slot 0's material starts at sector 8.
    let mut s = src(&img, &[(8 * 512, 9 * 512)]);
    let i = info(&mut s).unwrap();
    assert_eq!(i.keyslots[0].state, "active, key material unreadable");
    let mut v = open(s, &Key::password(b"x".to_vec()), &Options::default())
        .map_err(|(e, _)| e)
        .unwrap();
    assert_eq!(v.info().keyslot.as_deref(), Some("1"));
    assert!(v.info().notes[0].contains("slot 0"));
    assert_eq!(read_all(&mut v), data);
    // Both unreadable: a clear damage error, not "wrong key".
    let s = src(&img, &[(8 * 512, 9 * 512), (16 * 512, 17 * 512)]);
    let e = open(s, &Key::password(b"x".to_vec()), &Options::default())
        .map(|_| ())
        .unwrap_err()
        .0;
    assert!(matches!(e, Error::Damaged(_)), "{e:?}");
}

fn argon() -> serde_json::Value {
    serde_json::json!({"type": "argon2id", "time": 1, "memory": 64, "cpus": 1})
}

#[test]
fn luks2_kdfs_and_sector_sizes() {
    let data = payload(64 << 10);
    for (enc, kb, kdf, ss) in [
        ("aes-xts-plain64", 64, argon(), 512),
        (
            "aes-xts-plain64",
            64,
            serde_json::json!({"type": "argon2i", "time": 2, "memory": 32, "cpus": 2}),
            4096,
        ),
        (
            "serpent-xts-plain64",
            32,
            serde_json::json!({"type": "pbkdf2", "hash": "sha512", "iterations": 5}),
            512,
        ),
        ("aes-cbc-essiv:sha256", 32, argon(), 4096),
    ] {
        let img = luks2(&Luks2Spec {
            encryption: enc,
            key_bytes: kb,
            kdf,
            passwords: &[b"secret"],
            sector_size: ss,
            data: &data,
        });
        let mut s = src(&img, &[]);
        let i = info(&mut s).unwrap();
        assert_eq!(i.scheme, Scheme::Luks2);
        assert!(i.headers.iter().all(HeaderCopy::ok), "{:?}", i.headers);
        assert_eq!(i.sector_size, Some(ss as u32));
        let mut v = open_ok(&img, b"secret");
        assert_eq!(v.info().header, "primary");
        assert_eq!(read_all(&mut v), data, "{enc} {ss}");
    }
}

fn small_luks2(data: &[u8]) -> Vec<u8> {
    luks2(&Luks2Spec {
        encryption: "aes-xts-plain64",
        key_bytes: 64,
        kdf: argon(),
        passwords: &[b"pw", b"other"],
        sector_size: 4096,
        data,
    })
}

#[test]
fn luks2_damaged_primary_uses_secondary() {
    let data = payload(32 << 10);
    let img = small_luks2(&data);
    // Unreadable primary.
    let mut s = src(&img, &[(0, 4096)]);
    let i = info(&mut s).unwrap();
    assert_eq!(i.headers[0].state, "unreadable");
    assert!(i.headers[1].ok());
    let mut v = open(s, &Key::password(b"pw".to_vec()), &Options::default())
        .map_err(|(e, _)| e)
        .unwrap();
    assert_eq!(v.info().header, "secondary");
    assert_eq!(read_all(&mut v), data);
    // Overwritten primary (wiped magic and JSON): still found.
    let mut img2 = img.clone();
    img2[..L2_HDR].fill(0);
    let mut v = open_ok(&img2, b"other");
    assert_eq!(v.info().header, "secondary");
    assert_eq!(v.info().keyslot.as_deref(), Some("1"));
    assert_eq!(read_all(&mut v), data);
    // Corrupted JSON in the primary: checksum mismatch, secondary used.
    let mut img3 = img.clone();
    img3[4100] ^= 1;
    let mut s = src(&img3, &[]);
    assert_eq!(info(&mut s).unwrap().headers[0].state, "checksum mismatch");
    assert_eq!(open_ok(&img3, b"pw").info().header, "secondary");
    // Both gone: damage error.
    let mut img4 = img.clone();
    img4[..2 * L2_HDR].fill(0);
    let mut s = src(&img4, &[]);
    assert!(info(&mut s).is_none());
}

#[test]
fn unreadable_source_sectors_stay_unreadable() {
    let data = payload(64 << 10);
    let img = small_luks2(&data);
    let mut s = src(&img, &[]);
    let off = info(&mut s).unwrap().data_offset.unwrap();
    // One bad 512-byte sector inside the second 4096-byte encryption sector,
    // and a truncated tail.
    let bad_at = off + 4096 + 1024;
    let mut img_t = img.clone();
    img_t.truncate(img.len() - 1000);
    let s = src(&img_t, &[(bad_at, bad_at + 512)]);
    let mut v = open(s, &Key::password(b"pw".to_vec()), &Options::default())
        .map_err(|(e, _)| e)
        .unwrap();
    let bad = v.bad().ranges().to_vec();
    assert_eq!(bad[0], ByteRange::new(4096, 8192));
    let size = v.size();
    assert_eq!(size % 4096, 0);
    let got = read_all(&mut v);
    assert_eq!(got.len() as u64, size);
    assert!(got[4096..8192].iter().all(|&b| b == 0));
    assert_eq!(&got[..4096], &data[..4096]);
    assert_eq!(&got[8192..size as usize], &data[8192..size as usize]);
}

#[test]
fn hostile_headers_do_not_panic() {
    let data = payload(8192);
    let l1 = luks1(&Luks1Spec {
        cipher: "aes",
        mode: "xts-plain64",
        hash: "sha256",
        key_bytes: 32,
        stripes: 4,
        passwords: &[b"pw"],
        data: &data,
    });
    let l2 = small_luks2(&data);
    for base in [&l1, &l2] {
        for i in 0..400u64 {
            let mut img = base.clone();
            let r = rand_bytes(i + 100, 8);
            let pos = (u32::from_le_bytes([r[0], r[1], r[2], r[3]]) as usize) % 4700;
            img[pos] ^= 1 << (r[4] % 8);
            let mut s = src(&img, &[]);
            let _ = info(&mut s);
            let _ = detect(&mut s);
        }
        for cut in [0, 7, 100, 591, 600, 4095, 4096, 5000, 20000] {
            let mut s = src(&base[..cut.min(base.len())], &[]);
            let _ = info(&mut s);
            let _ = unlock(&mut s, &Key::password(b"pw".to_vec()), &Options::default());
        }
    }
    // Hostile LUKS2 JSON (valid checksum): huge numbers, wrong types.
    for bad_json in [
        r#"{"keyslots":{"0":{"type":"luks2","key_size":99999999,"af":{"type":"luks1","stripes":4000,"hash":"sha256"},"area":{"type":"raw","offset":"1","size":"1","encryption":"aes-xts-plain64","key_size":64},"kdf":{"type":"pbkdf2","hash":"sha256","iterations":1,"salt":"AAAA"}}},"segments":{"0":{"type":"crypt","offset":"18446744073709551615","size":"dynamic","encryption":"aes-xts-plain64","sector_size":512}},"digests":{}}"#,
        r#"{"keyslots":[],"segments":7,"digests":null}"#,
        r#"[1,2,3]"#,
        r#"{"segments":{"0":{"type":"crypt","offset":"4096","size":"12","encryption":"aes","sector_size":3}}}"#,
    ] {
        let mut h = vec![0u8; L2_HDR];
        h[..6].copy_from_slice(&MAGIC);
        h[6..8].copy_from_slice(&2u16.to_be_bytes());
        h[8..16].copy_from_slice(&(L2_HDR as u64).to_be_bytes());
        h[72..78].copy_from_slice(b"sha256");
        h[4096..4096 + bad_json.len()].copy_from_slice(bad_json.as_bytes());
        let cs = HashAlg::Sha256.digest(&h);
        h[448..480].copy_from_slice(&cs);
        h.resize(1 << 20, 0);
        let mut s = src(&h, &[]);
        let _ = info(&mut s);
        let e = unlock(&mut s, &Key::password(b"pw".to_vec()), &Options::default());
        assert!(e.is_err());
    }
}

#[test]
fn key_is_redacted_in_debug() {
    let k = Key::password(b"hunter2".to_vec());
    assert!(!format!("{k:?}").contains("hunter2"));
}
