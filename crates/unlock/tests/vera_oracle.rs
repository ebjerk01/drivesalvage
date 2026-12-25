// SPDX-License-Identifier: GPL-3.0-or-later
//! VeraCrypt volumes made by the VeraCrypt console (a black box;
//! tests/vera-oracle-fixture.sh) must decrypt to exactly what VeraCrypt's own
//! mapping gives, for every PRF and cipher cascade, with a PIM, for an outer
//! and its hidden volume, and through the backup header when the main
//! header is unreadable.
//!
//!   crates/unlock/tests/vera-oracle-fixture.sh /tmp/vfx
//!   DS_VERA_FIXTURE=/tmp/vfx cargo test -p drivesalvage-unlock --test vera_oracle

use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::PathBuf;

use drivesalvage_discfs::{BadRanges, ByteRange};
use drivesalvage_unlock::vera::Prf;
use drivesalvage_unlock::{open, Error, Key, Options, Source, View};

fn fixture() -> Option<PathBuf> {
    match std::env::var_os("DS_VERA_FIXTURE") {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            println!("skipped: DS_VERA_FIXTURE not set (see tests/vera-oracle-fixture.sh)");
            None
        }
    }
}

fn source(img: &[u8], bad: &[(u64, u64)]) -> Source<Cursor<Vec<u8>>> {
    let bad = BadRanges::from_ranges(bad.iter().map(|&(a, b)| ByteRange::new(a, b)));
    Source::new(Cursor::new(img.to_vec()), 0, None, &bad).unwrap()
}

fn all<R: Read + Seek>(v: &mut View<R>) -> Vec<u8> {
    let mut out = Vec::new();
    v.seek(SeekFrom::Start(0)).unwrap();
    v.read_to_end(&mut out).unwrap();
    out
}

fn opts(dir: &std::path::Path, name: &str) -> Options {
    let pim: u32 = fs::read_to_string(dir.join(format!("{name}.pim")))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    Options {
        pim: Some(pim),
        ..Options::default()
    }
}

#[test]
fn veracrypt_volumes_decrypt_like_veracrypt() {
    let Some(dir) = fixture() else { return };
    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| {
            let n = e.unwrap().file_name().into_string().unwrap();
            n.strip_suffix(".plain").map(str::to_string)
        })
        .collect();
    names.sort();
    assert!(names.len() >= 10, "{names:?}");
    for name in names {
        let img = fs::read(dir.join(format!("{name}.hc"))).unwrap();
        let plain = fs::read(dir.join(format!("{name}.plain"))).unwrap();
        let pw = fs::read(dir.join(format!("{name}.key"))).unwrap();
        let o = opts(&dir, &name);
        let t = std::time::Instant::now();
        let mut v = open(source(&img, &[]), &Key::password(pw.clone()), &o)
            .map_err(|(e, _)| e)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let got = all(&mut v);
        assert_eq!(got.len(), plain.len(), "{name}");
        assert!(got == plain, "{name}: plaintext differs from VeraCrypt's");
        println!(
            "{name}: {} {} header {} ok in {:.1?}",
            v.info().cipher,
            v.info().kdf.as_deref().unwrap_or(""),
            v.info().header,
            t.elapsed()
        );
        if name == "vc-hidden" {
            assert_eq!(v.info().header, "hidden");
        }
        // The main header unreadable: the backup header at the end opens.
        if name != "vc-hidden" && !name.contains("argon2") {
            let mut o2 = o.clone();
            o2.prf = v.info().kdf.as_deref().and_then(|k| {
                [
                    Prf::Sha512,
                    Prf::Sha256,
                    Prf::Blake2s,
                    Prf::Whirlpool,
                    Prf::Streebog,
                ]
                .into_iter()
                .find(|p| p.name() == k)
            });
            let mut v2 = open(source(&img, &[(0, 512)]), &Key::password(pw.clone()), &o2)
                .map_err(|(e, _)| e)
                .unwrap_or_else(|e| panic!("{name} via backup: {e}"));
            assert_eq!(v2.info().header, "backup", "{name}");
            assert!(all(&mut v2) == plain, "{name}: via the backup header");
        }
    }
}

#[test]
fn wrong_password_is_tried_once_and_refused() {
    let Some(dir) = fixture() else { return };
    let img = fs::read(dir.join("vc-aes-sha512.hc")).unwrap();
    let o = Options {
        prf: Some(Prf::Sha512),
        ..Options::default()
    };
    let e = open(source(&img, &[]), &Key::password(b"not it".to_vec()), &o)
        .map(|_| ())
        .unwrap_err()
        .0;
    match e {
        Error::WrongKey(s) => assert!(s.contains("tried once"), "{s}"),
        e => panic!("{e:?}"),
    }
}
