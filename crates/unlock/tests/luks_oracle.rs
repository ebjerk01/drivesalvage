// SPDX-License-Identifier: GPL-3.0-or-later
//! LUKS volumes made by cryptsetup (a black box; tests/luks-oracle-fixture.sh)
//! must decrypt to exactly what the kernel's dm-crypt gave, open with the
//! secondary header when the primary is unreadable, refuse a wrong key after
//! one try per slot, and, with sectors of the encrypted image unreadable, give
//! an ext4 volume whose intact files are byte-identical to the originals.
//!
//!   crates/unlock/tests/luks-oracle-fixture.sh /tmp/fx
//!   DS_LUKS_FIXTURE=/tmp/fx cargo test -p drivesalvage-unlock --test luks_oracle

use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use drivesalvage_discfs::{read_entry_data, BadRanges, ByteRange, DiscImage, EntryKind, Status};
use drivesalvage_diskfs::{analyze_volume, FsOptions};
use drivesalvage_unlock::{info, open, Error, Key, Options, Scheme, Source, View};

fn fixture() -> Option<PathBuf> {
    match std::env::var_os("DS_LUKS_FIXTURE") {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            println!("skipped: DS_LUKS_FIXTURE not set (see tests/luks-oracle-fixture.sh)");
            None
        }
    }
}

fn volumes(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let n = e.unwrap().file_name().into_string().unwrap();
            n.strip_suffix(".img").map(str::to_string)
        })
        .collect();
    v.sort();
    assert!(!v.is_empty(), "no volumes in {}", dir.display());
    v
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

#[test]
fn cryptsetup_volumes_decrypt_like_dm_crypt() {
    let Some(dir) = fixture() else { return };
    for name in volumes(&dir) {
        let img = fs::read(dir.join(format!("{name}.img"))).unwrap();
        let plain = fs::read(dir.join(format!("{name}.plain"))).unwrap();
        let pw = fs::read(dir.join(format!("{name}.key"))).unwrap();
        let mut s = source(&img, &[]);
        let i = info(&mut s).unwrap();
        assert!(i.headers.iter().all(|h| h.ok()), "{name}: {:?}", i.headers);
        let mut v = open(s, &Key::password(pw.clone()), &Options::default())
            .map_err(|(e, _)| e)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(v.size(), plain.len() as u64, "{name}");
        assert!(
            all(&mut v) == plain,
            "{name}: plaintext differs from dm-crypt's"
        );
        println!("{name}: {} ok ({} bytes)", v.info().cipher, plain.len());

        // A wrong key: one try per slot, a clear error.
        let e = open(
            source(&img, &[]),
            &Key::password(b"wrong".to_vec()),
            &Options::default(),
        )
        .map(|_| ())
        .unwrap_err()
        .0;
        assert!(matches!(e, Error::WrongKey(_)), "{name}: {e:?}");

        // LUKS2: the primary header unreadable, the secondary opens.
        if i.scheme == Scheme::Luks2 {
            let mut s = source(&img, &[(0, 4096)]);
            let i2 = info(&mut s).unwrap();
            assert_eq!(i2.headers[0].state, "unreadable", "{name}");
            let mut v = open(s, &Key::password(pw.clone()), &Options::default())
                .map_err(|(e, _)| e)
                .unwrap();
            assert_eq!(v.info().header, "secondary", "{name}");
            assert!(all(&mut v) == plain, "{name}: via the secondary header");
        }
        // The second key slot (a key file).
        let k2 = dir.join(format!("{name}.key2"));
        if k2.exists() {
            let v = open(
                source(&img, &[]),
                &Key::key_file(fs::read(k2).unwrap()),
                &Options::default(),
            )
            .map_err(|(e, _)| e)
            .unwrap();
            assert_eq!(v.info().keyslot.as_deref(), Some("1"), "{name}");
        }
    }
}

#[test]
fn damaged_encrypted_ext4_gives_back_its_intact_files() {
    let Some(dir) = fixture() else { return };
    for name in ["l1-aes-xts", "l2-argon2id", "l2-twofish-xts-4k"] {
        let img = fs::read(dir.join(format!("{name}.img"))).unwrap();
        let pw = fs::read(dir.join(format!("{name}.key"))).unwrap();
        let mut s = source(&img, &[]);
        let off = info(&mut s).unwrap().data_offset.unwrap();
        // Damage: 24 holes of 4 KiB (one 512-byte sector each third time)
        // spread over the data area.
        let span = img.len() as u64 - off;
        let bad: Vec<(u64, u64)> = (1..=24u64)
            .map(|i| {
                let at = off + span * i / 25;
                (at, at + if i % 3 == 0 { 512 } else { 4096 })
            })
            .collect();
        let v = open(source(&img, &bad), &Key::password(pw), &Options::default())
            .map_err(|(e, _)| e)
            .unwrap();
        let plain_bad = v.bad().clone();
        assert!(!plain_bad.ranges().is_empty());
        let mut di = DiscImage::new(v, 0, plain_bad).unwrap();
        let r = analyze_volume(&mut di, FsOptions::default()).expect("ext4 found");
        let (mut intact, mut damaged) = (0, 0);
        for e in r.entries.iter().filter(|e| e.kind == EntryKind::File) {
            let orig = fs::read(dir.join("src").join(e.path.trim_start_matches('/')));
            let Ok(orig) = orig else {
                // A file found without its directory (a damaged directory
                // block): listed under a made-up name, never as intact.
                assert!(!matches!(e.status, Status::Intact), "{name}: {}", e.path);
                println!("{name}: {} (no original name)", e.path);
                continue;
            };
            match e.status {
                Status::Intact => {
                    intact += 1;
                    let got = read_entry_data(&mut di, e, u64::MAX).unwrap();
                    assert!(got == orig, "{name}: {} differs", e.path);
                }
                _ => damaged += 1,
            }
        }
        println!("{name}: {intact} intact, {damaged} damaged files");
        assert!(
            intact >= 20 && damaged >= 1,
            "{name}: {intact} intact, {damaged} damaged"
        );
    }
}
