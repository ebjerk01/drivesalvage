// SPDX-License-Identifier: GPL-3.0-or-later
//! Carving tests over generated containers: hand-built ZIP (stored, deflate,
//! ZIP64 extra), CAB (stored, MSZIP), gzip, a PE with an overlay, archives
//! embedded in blobs, and a deterministic fuzz loop over all of them.
//!
//! Provenance: our own tests; containers are built in code from the public
//! format specifications the carver cites.

use super::*;
use miniz_oxide::deflate::compress_to_vec;

/// Deterministic pseudo-random bytes (xorshift).
pub(crate) fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut s = seed | 1;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 24) as u8
        })
        .collect()
}

/// A firmware-like image: a header, code-like noise and FF padding.
pub(crate) fn fake_fw(seed: u64, n: usize) -> Vec<u8> {
    let mut v = b"DSTESTFW".to_vec();
    v.extend(noise(seed, n / 2));
    v.resize(n, 0xff);
    v
}

pub(crate) fn zip(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, data, deflate) in files {
        let off = out.len() as u32;
        let (method, body) = if *deflate {
            (8u16, compress_to_vec(data, 6))
        } else {
            (0u16, data.to_vec())
        };
        let crc = crc32(data);
        let mut h = Vec::new();
        h.extend(0x0403_4b50u32.to_le_bytes());
        h.extend(20u16.to_le_bytes());
        h.extend(0u16.to_le_bytes());
        h.extend(method.to_le_bytes());
        h.extend([0u8; 4]);
        h.extend(crc.to_le_bytes());
        h.extend((body.len() as u32).to_le_bytes());
        h.extend((data.len() as u32).to_le_bytes());
        h.extend((name.len() as u16).to_le_bytes());
        h.extend(0u16.to_le_bytes());
        h.extend(name.as_bytes());
        out.extend(&h);
        out.extend(&body);
        cd.extend(0x0201_4b50u32.to_le_bytes());
        cd.extend(20u16.to_le_bytes());
        cd.extend(20u16.to_le_bytes());
        cd.extend(0u16.to_le_bytes());
        cd.extend(method.to_le_bytes());
        cd.extend([0u8; 4]);
        cd.extend(crc.to_le_bytes());
        cd.extend((body.len() as u32).to_le_bytes());
        cd.extend((data.len() as u32).to_le_bytes());
        cd.extend((name.len() as u16).to_le_bytes());
        cd.extend([0u8; 12]);
        cd.extend(off.to_le_bytes());
        cd.extend(name.as_bytes());
    }
    let cd_off = out.len() as u32;
    out.extend(&cd);
    out.extend(b"PK\x05\x06");
    out.extend([0u8; 4]);
    out.extend((files.len() as u16).to_le_bytes());
    out.extend((files.len() as u16).to_le_bytes());
    out.extend((cd.len() as u32).to_le_bytes());
    out.extend(cd_off.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

/// A single-folder cabinet; `mszip` compresses each 32 KiB block independently.
pub(crate) fn cab(files: &[(&str, &[u8])], mszip: bool) -> Vec<u8> {
    let mut folder = Vec::new();
    let mut entries = Vec::new();
    for (name, data) in files {
        entries.push((name.to_string(), data.len() as u32, folder.len() as u32));
        folder.extend_from_slice(data);
    }
    let mut blocks = Vec::new();
    for chunk in folder.chunks(32768) {
        let body = if mszip {
            let mut b = b"CK".to_vec();
            b.extend(compress_to_vec(chunk, 6));
            b
        } else {
            chunk.to_vec()
        };
        blocks.push((body, chunk.len()));
    }
    let header_len = 36 + 8;
    let files_len: usize = entries.iter().map(|e| 16 + e.0.len() + 1).sum();
    let data_off = header_len + files_len;
    let total = data_off + blocks.iter().map(|b| 8 + b.0.len()).sum::<usize>();
    let mut out = Vec::new();
    out.extend(b"MSCF");
    out.extend(0u32.to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend((header_len as u32).to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend([3u8, 1]);
    out.extend(1u16.to_le_bytes());
    out.extend((entries.len() as u16).to_le_bytes());
    out.extend([0u8; 6]);
    out.extend((data_off as u32).to_le_bytes());
    out.extend((blocks.len() as u16).to_le_bytes());
    out.extend(u16::from(mszip).to_le_bytes());
    for (name, size, off) in &entries {
        out.extend(size.to_le_bytes());
        out.extend(off.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend([0u8; 6]);
        out.extend(name.as_bytes());
        out.push(0);
    }
    for (body, un) in &blocks {
        out.extend(0u32.to_le_bytes());
        out.extend((body.len() as u16).to_le_bytes());
        out.extend((*un as u16).to_le_bytes());
        out.extend(body);
    }
    assert_eq!(out.len(), total);
    out
}

pub(crate) fn gzip(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0x08, 0, 0, 0, 0, 0, 3];
    out.extend(name.as_bytes());
    out.push(0);
    out.extend(compress_to_vec(data, 6));
    out.extend(crc32(data).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

/// A minimal PE32 with one section of `code` and `overlay` appended.
pub(crate) fn pe(code: &[u8], overlay: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; 0x200];
    d[0..2].copy_from_slice(b"MZ");
    d[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    d[0x80..0x84].copy_from_slice(b"PE\0\0");
    let coff = 0x84;
    d[coff..coff + 2].copy_from_slice(&0x14cu16.to_le_bytes());
    d[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes());
    let opt_size = 96 + 16 * 8;
    d[coff + 16..coff + 18].copy_from_slice(&(opt_size as u16).to_le_bytes());
    let opt = coff + 20;
    d[opt..opt + 2].copy_from_slice(&0x10bu16.to_le_bytes());
    d[opt + 92..opt + 96].copy_from_slice(&16u32.to_le_bytes());
    let sec = opt + opt_size;
    d[sec..sec + 5].copy_from_slice(b".text");
    d[sec + 16..sec + 20].copy_from_slice(&(code.len() as u32).to_le_bytes());
    d[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes());
    d.extend(code);
    d.extend(overlay);
    d
}

fn run(name: &str, data: &[u8]) -> Report {
    carve(name, data, Options::default(), &mut |_| {}, &|| false)
}

fn find<'a>(r: &'a Report, suffix: &str) -> &'a Node {
    r.nodes
        .iter()
        .find(|n| n.path.ends_with(suffix))
        .unwrap_or_else(|| {
            panic!(
                "no node ending in {suffix}: {:#?}",
                r.nodes.iter().map(|n| &n.path).collect::<Vec<_>>()
            )
        })
}

#[test]
fn crc32_vector() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
}

#[test]
fn zip_members_hashed() {
    let a = fake_fw(1, 65536);
    let b = fake_fw(2, 20000);
    let z = zip(&[
        ("fw/a.bin", &a, true),
        ("readme.txt", b"hello world\n", false),
        ("b.dat", &b, false),
    ]);
    let r = run("pkg.zip", &z);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    let na = find(&r, "!fw/a.bin");
    assert_eq!(na.sha256, sha256_hex(&a));
    assert!(na.candidate);
    assert!(na.reasons.iter().any(|x| x.contains("power of two")));
    assert!(!find(&r, "!readme.txt").candidate);
    assert_eq!(find(&r, "!b.dat").sha256, sha256_hex(&b));
    assert_eq!(r.candidates().count(), 2);
    assert_eq!(r.sha256, sha256_hex(&z));
}

#[test]
fn cab_stored_and_mszip() {
    // Larger than one 32 KiB block, with repeated content so MSZIP
    // back-references stay within each block.
    let a = fake_fw(3, 100_000);
    let b = fake_fw(4, 8192);
    for mszip in [false, true] {
        let c = cab(&[("FW\\A.BIN", &a), ("B.ROM", &b)], mszip);
        let r = run("update.cab", &c);
        assert!(r.warnings.is_empty(), "{mszip}: {:?}", r.warnings);
        assert_eq!(find(&r, "!FW/A.BIN").sha256, sha256_hex(&a));
        assert_eq!(find(&r, "!B.ROM").sha256, sha256_hex(&b));
    }
}

#[test]
fn gzip_member() {
    let a = fake_fw(5, 16384);
    let r = run("fw.bin.gz", &gzip("fw.bin", &a));
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(find(&r, "!fw.bin").sha256, sha256_hex(&a));
}

#[test]
fn pe_overlay_holding_a_zip_and_a_raw_overlay() {
    let a = fake_fw(6, 32768);
    let z = zip(&[("a.bin", &a, true)]);
    let exe = pe(&noise(9, 1024), &z);
    let r = run("flasher.exe", &exe);
    assert_eq!(r.nodes[0].kind, Kind::Pe);
    assert!(!r.nodes[0].candidate);
    assert_eq!(find(&r, "!a.bin").sha256, sha256_hex(&a));
    // A raw overlay is a candidate itself.
    let exe = pe(&noise(9, 1024), &a);
    let r = run("flasher.exe", &exe);
    let ov = find(&r, "!overlay@0x600");
    assert_eq!(ov.kind, Kind::Overlay);
    assert!(ov.candidate);
    assert_eq!(ov.sha256, sha256_hex(&a));
}

#[test]
fn archives_embedded_in_a_blob() {
    let a = fake_fw(7, 8192);
    let b = fake_fw(8, 8192);
    let mut blob = noise(10, 5000);
    blob.extend(cab(&[("x.bin", &a)], true));
    blob.extend(noise(11, 3000));
    blob.extend(zip(&[("y.bin", &b, true)]));
    let r = run("blob.bin", &blob);
    assert_eq!(find(&r, "!x.bin").sha256, sha256_hex(&a));
    assert_eq!(find(&r, "!y.bin").sha256, sha256_hex(&b));
}

#[test]
fn nesting_depth_and_limits() {
    let a = fake_fw(12, 8192);
    let mut inner = zip(&[("deep.bin", &a, false)]);
    for i in 0..6 {
        inner = zip(&[(&format!("level{i}.zip"), &inner, false)]);
    }
    let r = run("nested.zip", &inner);
    assert!(
        r.warnings.iter().any(|w| w.contains("nested deeper")),
        "{:?}",
        r.warnings
    );
    assert!(!r.nodes.iter().any(|n| n.path.ends_with("deep.bin")));

    let opts = Options {
        max_member: 1000,
        ..Options::default()
    };
    let r = carve(
        "p.zip",
        &zip(&[("a.bin", &a, true)]),
        opts,
        &mut |_| {},
        &|| false,
    );
    assert!(
        r.warnings.iter().any(|w| w.contains("limit")),
        "{:?}",
        r.warnings
    );

    // A deflate bomb is cut at the declared size and the member limit.
    let zeros = vec![0u8; 4 << 20];
    let mut z = zip(&[("bomb.bin", &zeros, true)]);
    // Lie about the size in the central directory (offset of the usize field).
    let cd = z.len() - 22 - (46 + 8);
    z[cd + 24..cd + 28].copy_from_slice(&100u32.to_le_bytes());
    let r = run("bomb.zip", &z);
    assert!(
        r.warnings.iter().any(|w| w.contains("damaged")),
        "{:?}",
        r.warnings
    );
}

#[test]
fn stop_flag_stops() {
    let a = fake_fw(13, 8192);
    let z = zip(&[("a.bin", &a, false), ("b.bin", &a, false)]);
    let calls = std::cell::Cell::new(0);
    let r = carve("p.zip", &z, Options::default(), &mut |_| {}, &|| {
        calls.set(calls.get() + 1);
        calls.get() > 1
    });
    assert!(r.stopped);
    assert_eq!(r.nodes.len(), 1);
}

#[test]
fn sevenz_member() {
    let dir = std::env::temp_dir().join(format!("ds-diag-7z-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let a = fake_fw(14, 40000);
    std::fs::write(dir.join("src/fw.bin"), &a).unwrap();
    let out = dir.join("p.7z");
    sevenz_rust2::compress_to_path(dir.join("src"), &out).unwrap();
    let data = std::fs::read(&out).unwrap();
    let r = run("p.7z", &data);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(find(&r, "!fw.bin").sha256, sha256_hex(&a));
    // Embedded in a blob.
    let mut blob = noise(15, 777);
    blob.extend(&data);
    let r = run("blob", &blob);
    assert_eq!(find(&r, "!fw.bin").sha256, sha256_hex(&a));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hostile_inputs_do_not_panic() {
    let a = fake_fw(16, 9000);
    let mut samples = vec![
        zip(&[("a.bin", &a, true), ("b", b"xx", false)]),
        cab(&[("a.bin", &a)], true),
        cab(&[("a.bin", &a)], false),
        gzip("a", &a),
        pe(&a[..1000], &zip(&[("a.bin", &a, true)])),
    ];
    let mut s7 = b"7z\xbc\xaf\x27\x1c\x00\x04".to_vec();
    s7.extend(noise(17, 200));
    samples.push(s7);
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let small = Options {
        max_total: 8 << 20,
        max_member: 4 << 20,
        ..Options::default()
    };
    for base in &samples {
        for i in 0..300 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let mut b = base.clone();
            let n = (seed as usize) % b.len();
            match i % 3 {
                0 => b.truncate(n),
                1 => b[n] ^= 1 << ((seed >> 32) % 8),
                _ => {
                    // Overwrite a 4-byte field with a hostile value.
                    let v = [0xffu8, 0xff, 0xff, 0x7f];
                    for (k, x) in v.iter().enumerate() {
                        if let Some(c) = b.get_mut(n + k) {
                            *c = *x;
                        }
                    }
                }
            }
            let _ = carve("f", &b, small, &mut |_| {}, &|| false);
        }
    }
    for d in [
        &b""[..],
        b"MZ",
        b"PK\x05\x06",
        b"MSCF\0\0\0\0",
        b"\x1f\x8b\x08",
    ] {
        let _ = run("tiny", d);
    }
}
