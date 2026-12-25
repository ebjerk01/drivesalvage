// SPDX-License-Identifier: GPL-3.0-or-later
//! BitLocker volumes made by Windows (cryptsetup's public test images, used
//! as black-box test data; tests/bitlk-oracle-fixture.sh fetches them) must
//! decrypt to exactly the bytes whose SHA-256 images.conf records (the same
//! hash cryptsetup's dm-crypt activation gives, checked by the fixture's
//! --check), with the password, the recovery password and the .BEK startup
//! key; refuse a wrong key after one try per protector; open with the first
//! metadata copy unreadable; and keep unreadable sectors of the encrypted
//! image unreadable (and everything else exact).
//!
//!   crates/unlock/tests/bitlk-oracle-fixture.sh /tmp/fx
//!   DS_BITLK_FIXTURE=/tmp/fx/bitlk-images cargo test -p drivesalvage-unlock --test bitlk_oracle

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use drivesalvage_discfs::{BadRanges, ByteRange};
use drivesalvage_unlock::{info, open, Error, Key, Options, Source, View};
use sha2::{Digest, Sha256};

fn fixture() -> Option<PathBuf> {
    match std::env::var_os("DS_BITLK_FIXTURE") {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            println!("skipped: DS_BITLK_FIXTURE not set (see tests/bitlk-oracle-fixture.sh)");
            None
        }
    }
}

/// images.conf: section name -> key -> value.
fn conf(dir: &Path) -> Vec<(String, HashMap<String, String>)> {
    let text = fs::read_to_string(dir.join("images.conf")).unwrap();
    let mut out: Vec<(String, HashMap<String, String>)> = Vec::new();
    for l in text.lines() {
        let l = l.trim();
        if let Some(n) = l.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push((n.to_string(), HashMap::new()));
        } else if let (Some((k, v)), Some(last)) = (l.split_once('='), out.last_mut()) {
            last.1.insert(k.to_string(), v.to_string());
        }
    }
    out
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

fn hex(b: &[u8]) -> String {
    b.iter().map(|c| format!("{c:02x}")).collect()
}

fn try_open(img: &[u8], bad: &[(u64, u64)], key: Key) -> Result<View<Cursor<Vec<u8>>>, Error> {
    open(source(img, bad), &key, &Options::default()).map_err(|(e, _)| e)
}

/// The .BEK file for a startup key protector listed by `info`.
fn bek_for(dir: &Path, img: &[u8]) -> Option<Vec<u8>> {
    let i = info(&mut source(img, &[])).unwrap();
    i.keyslots
        .iter()
        .filter(|s| s.kind.starts_with("startup key"))
        .find_map(|s| fs::read(dir.join(format!("{}.BEK", s.id.to_uppercase()))).ok())
}

#[test]
fn windows_volumes_decrypt_to_the_recorded_bytes() {
    let Some(dir) = fixture() else { return };
    let mut checked = 0;
    for (name, c) in conf(&dir) {
        let path = dir.join(format!("{name}.img"));
        let Ok(img) = fs::read(&path) else { continue };
        let want = c.get("SHA256SUM").cloned().unwrap_or_default();
        let mut keys: Vec<(&str, Key)> = Vec::new();
        for k in ["RP", "RP2"] {
            if let Some(rp) = c.get(k).filter(|v| !v.is_empty()) {
                keys.push((k, Key::password(rp.clone().into_bytes())));
            }
        }
        if let Some(pw) = c.get("PW").filter(|v| !v.is_empty()) {
            keys.push(("PW", Key::password(pw.clone().into_bytes())));
        }
        if let Some(b) = bek_for(&dir, &img) {
            keys.push(("BEK", Key::key_file(b)));
        }
        if keys.is_empty() {
            // Clear key only: any key input opens it.
            keys.push(("clear", Key::password(b"-".to_vec())));
        }
        for (what, key) in keys {
            let mut v = try_open(&img, &[], key).unwrap_or_else(|e| panic!("{name} {what}: {e}"));
            let got = all(&mut v);
            if want.is_empty() {
                // No recorded hash (a volume whose conversion was not
                // finished): it opens, and says so.
                println!("{name} {what}: opened, notes {:?}", v.info().notes);
            } else {
                assert_eq!(hex(&Sha256::digest(&got)), want, "{name} {what}");
                checked += 1;
            }
            println!(
                "{name} {what}: {} {} via {:?}",
                v.info().cipher,
                v.info().key_bits,
                v.info().keyslot
            );
        }
        let e = try_open(&img, &[], Key::password(b"wrong password".to_vec()));
        let suspended = info(&mut source(&img, &[]))
            .unwrap()
            .notes
            .iter()
            .any(|n| n.contains("suspended"));
        if c.get("PW").is_some_and(|p| !p.is_empty()) && !suspended {
            assert!(matches!(e, Err(Error::WrongKey(_))), "{name}");
        }
    }
    assert!(checked >= 20, "only {checked} volume/key pairs checked");
}

#[test]
fn first_metadata_copy_unreadable() {
    let Some(dir) = fixture() else { return };
    for name in ["bitlk-aes-xts-128", "bitlk-togo-aes-cbc-128"] {
        let img = fs::read(dir.join(format!("{name}.img"))).unwrap();
        let rp = conf(&dir).into_iter().find(|(n, _)| n == name).unwrap().1["RP"].clone();
        let i = info(&mut source(&img, &[])).unwrap();
        let m1 = i.headers[0].offset;
        let bad = [(m1, m1 + 4096)];
        let i2 = info(&mut source(&img, &bad)).unwrap();
        assert!(!i2.headers[0].ok() && i2.headers[1].ok(), "{name}");
        let mut a = try_open(&img, &[], Key::password(rp.clone().into_bytes())).unwrap();
        let mut b = try_open(&img, &bad, Key::password(rp.into_bytes())).unwrap();
        assert!(all(&mut a) == all(&mut b), "{name}");
    }
}

#[test]
fn unreadable_sectors_of_windows_volumes_stay_unreadable() {
    // The test images' file systems were scrubbed to make the archive small
    // (they do not mount), so this checks the bytes; the file-level check is
    // the CLI's BitLocker test over a FAT volume.
    let Some(dir) = fixture() else { return };
    for name in [
        "bitlk-aes-xts-128",
        "bitlk-aes-cbc-elephant-128",
        "bitlk-togo-aes-xts-128",
    ] {
        let img = fs::read(dir.join(format!("{name}.img"))).unwrap();
        let c = conf(&dir).into_iter().find(|(n, _)| n == name).unwrap().1;
        let key = || Key::password(c["RP"].clone().into_bytes());
        let mut v = try_open(&img, &[], key()).unwrap();
        let want = all(&mut v);
        // 24 holes of 4 KiB (512 bytes each third time) spread over the image.
        let n = img.len() as u64;
        let bad: Vec<(u64, u64)> = (1..=24u64)
            .map(|i| {
                let at = n * i / 25 / 512 * 512;
                (at, at + if i % 3 == 0 { 512 } else { 4096 })
            })
            .collect();
        let mut v = try_open(&img, &bad, key()).unwrap();
        let got = all(&mut v);
        let plain_bad = v.bad().clone();
        assert!(!plain_bad.ranges().is_empty(), "{name}");
        let mut at = 0u64;
        for r in plain_bad.ranges() {
            assert!(got[r.start as usize..r.end as usize]
                .iter()
                .all(|&b| b == 0));
            assert!(
                got[at as usize..r.start as usize] == want[at as usize..r.start as usize],
                "{name}"
            );
            at = r.end;
        }
        assert!(got[at as usize..] == want[at as usize..], "{name}");
        // Each hole of ciphertext is one or more whole sectors of plaintext.
        let total: u64 = plain_bad.ranges().iter().map(|r| r.len()).sum();
        println!("{name}: {} unreadable bytes after decryption", total);
    }
}
