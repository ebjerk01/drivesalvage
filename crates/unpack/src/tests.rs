//! Tests: archives built here, damaged on purpose, read back.

use std::collections::BTreeMap;
use std::path::Path;

use drivesalvage_discfs::{BadRanges, ByteRange};

use crate::extract::{ExtractOptions, Extractor};
use crate::input::{Gap, Input};
use crate::*;

// ---- builders ------------------------------------------------------------------

fn octal(v: u64, w: usize) -> Vec<u8> {
    let s = format!("{v:0width$o}", width = w - 1);
    let mut b = s.into_bytes();
    b.push(0);
    b
}

/// A ustar header (GNU magic when `gnu`).
fn tar_header(name: &str, ty: u8, size: u64, link: &str, gnu: bool) -> Vec<u8> {
    let mut h = vec![0u8; 512];
    let nb = name.as_bytes();
    h[..nb.len().min(100)].copy_from_slice(&nb[..nb.len().min(100)]);
    h[100..108].copy_from_slice(&octal(0o644, 8));
    h[108..116].copy_from_slice(&octal(1000, 8));
    h[116..124].copy_from_slice(&octal(1000, 8));
    h[124..136].copy_from_slice(&octal(size, 12));
    h[136..148].copy_from_slice(&octal(1_700_000_000, 12));
    h[156] = ty;
    let lb = link.as_bytes();
    h[157..157 + lb.len()].copy_from_slice(lb);
    if gnu {
        h[257..265].copy_from_slice(b"ustar  \0");
    } else {
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
    }
    h[265..269].copy_from_slice(b"user");
    h[297..302].copy_from_slice(b"group");
    for b in &mut h[148..156] {
        *b = b' ';
    }
    let sum: u64 = h.iter().map(|&b| b as u64).sum();
    h[148..155].copy_from_slice(&octal(sum, 7));
    h[155] = b' ';
    h
}

fn pad512(v: &mut Vec<u8>) {
    while !v.len().is_multiple_of(512) {
        v.push(0);
    }
}

/// Entry for the tar builder.
enum T<'a> {
    File(&'a str, Vec<u8>),
    Dir(&'a str),
    Sym(&'a str, &'a str),
    Hard(&'a str, &'a str),
    Char(&'a str),
    LongFile(String, Vec<u8>),
    Pax(&'a str, Vec<(&'a str, String)>, Vec<u8>),
}

fn tar(entries: &[T<'_>]) -> Vec<u8> {
    let mut v = Vec::new();
    for e in entries {
        match e {
            T::File(n, d) => {
                v.extend(tar_header(n, b'0', d.len() as u64, "", false));
                v.extend_from_slice(d);
                pad512(&mut v);
            }
            T::Dir(n) => v.extend(tar_header(n, b'5', 0, "", false)),
            T::Sym(n, t) => v.extend(tar_header(n, b'2', 0, t, false)),
            T::Hard(n, t) => v.extend(tar_header(n, b'1', 0, t, false)),
            T::Char(n) => v.extend(tar_header(n, b'3', 0, "", false)),
            T::LongFile(n, d) => {
                let mut name = n.as_bytes().to_vec();
                name.push(0);
                v.extend(tar_header(
                    "././@LongLink",
                    b'L',
                    name.len() as u64,
                    "",
                    true,
                ));
                v.extend_from_slice(&name);
                pad512(&mut v);
                v.extend(tar_header(&n[..90], b'0', d.len() as u64, "", true));
                v.extend_from_slice(d);
                pad512(&mut v);
            }
            T::Pax(n, recs, d) => {
                let mut body = Vec::new();
                for (k, val) in recs {
                    let rest = format!(" {k}={val}\n");
                    let mut len = rest.len() + 1;
                    while format!("{len}").len() + rest.len() != len {
                        len += 1;
                    }
                    body.extend(format!("{len}{rest}").into_bytes());
                }
                v.extend(tar_header(
                    "PaxHeaders/x",
                    b'x',
                    body.len() as u64,
                    "",
                    false,
                ));
                v.extend_from_slice(&body);
                pad512(&mut v);
                v.extend(tar_header(n, b'0', d.len() as u64, "", false));
                v.extend_from_slice(d);
                pad512(&mut v);
            }
        }
    }
    v.extend(vec![0u8; 1024]);
    v
}

/// Deterministic pseudo-random bytes.
fn data(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Text-like bytes (compressible).
fn text(seed: u64, n: usize) -> Vec<u8> {
    let words = ["alpha ", "beta ", "gamma ", "delta\n", "tape ", "rescue "];
    let r = data(seed, n);
    let mut out = Vec::new();
    let mut i = 0;
    while out.len() < n {
        out.extend_from_slice(words[r[i % r.len()] as usize % words.len()].as_bytes());
        i += 1;
    }
    out.truncate(n);
    out
}

fn gzip_member(d: &[u8], name: Option<&str>) -> Vec<u8> {
    let mut v = vec![
        0x1f,
        0x8b,
        8,
        if name.is_some() { 8 } else { 0 },
        0,
        0,
        0,
        0,
        0,
        3,
    ];
    if let Some(n) = name {
        v.extend_from_slice(n.as_bytes());
        v.push(0);
    }
    v.extend(miniz_oxide::deflate::compress_to_vec(d, 6));
    v.extend(crc32fast::hash(d).to_le_bytes());
    v.extend((d.len() as u32).to_le_bytes());
    v
}

fn newc(entries: &[(&str, u32, &[u8], u64, u32)], crc: bool) -> Vec<u8> {
    let mut v = Vec::new();
    let mut all: Vec<(&str, u32, &[u8], u64, u32)> = entries.to_vec();
    all.push(("TRAILER!!!", 0, b"", 0, 1));
    for (name, mode, d, ino, nlink) in all {
        let sum: u32 = d.iter().map(|&b| b as u32).fold(0, u32::wrapping_add);
        let h = format!(
            "{}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
            if crc { "070702" } else { "070701" },
            ino,
            mode,
            0,
            0,
            nlink,
            1_700_000_000u32,
            d.len(),
            8,
            1,
            0,
            0,
            name.len() + 1,
            if crc { sum } else { 0 }
        );
        v.extend(h.into_bytes());
        v.extend_from_slice(name.as_bytes());
        v.push(0);
        while v.len() % 4 != 0 {
            v.push(0);
        }
        v.extend_from_slice(d);
        while v.len() % 4 != 0 {
            v.push(0);
        }
    }
    v
}

fn odc(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut all = entries.to_vec();
    all.push(("TRAILER!!!", 0, b""));
    for (i, (name, mode, d)) in all.into_iter().enumerate() {
        v.extend(
            format!(
                "070707{:06o}{:06o}{:06o}{:06o}{:06o}{:06o}{:06o}{:011o}{:06o}{:011o}",
                1,
                i + 1,
                mode,
                0,
                0,
                1,
                0,
                1_700_000_000u64,
                name.len() + 1,
                d.len()
            )
            .into_bytes(),
        );
        v.extend_from_slice(name.as_bytes());
        v.push(0);
        v.extend_from_slice(d);
    }
    v
}

fn bincpio(entries: &[(&str, u32, &[u8])], be: bool) -> Vec<u8> {
    let mut v = Vec::new();
    let mut all = entries.to_vec();
    all.push(("TRAILER!!!", 0, b""));
    let w = |v: &mut Vec<u8>, x: u16| {
        if be {
            v.extend(x.to_be_bytes())
        } else {
            v.extend(x.to_le_bytes())
        }
    };
    for (i, (name, mode, d)) in all.into_iter().enumerate() {
        let t: u32 = 1_700_000_000;
        for x in [
            0o070707u16,
            1,
            i as u16 + 1,
            mode as u16,
            0,
            0,
            1,
            0,
            (t >> 16) as u16,
            t as u16,
            name.len() as u16 + 1,
            (d.len() >> 16) as u16,
            d.len() as u16,
        ] {
            w(&mut v, x);
        }
        v.extend_from_slice(name.as_bytes());
        v.push(0);
        if v.len() % 2 != 0 {
            v.push(0);
        }
        v.extend_from_slice(d);
        if v.len() % 2 != 0 {
            v.push(0);
        }
    }
    v
}

struct Z<'a> {
    name: &'a str,
    data: Vec<u8>,
    deflate: bool,
    descriptor: bool,
    flags: u16,
    method: Option<u16>,
}

fn z(name: &str, data: Vec<u8>, deflate: bool) -> Z<'_> {
    Z {
        name,
        data,
        deflate,
        descriptor: false,
        flags: 0,
        method: None,
    }
}

fn zip(entries: &[Z<'_>]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut cd = Vec::new();
    for e in entries {
        let comp = if e.deflate {
            miniz_oxide::deflate::compress_to_vec(&e.data, 6)
        } else {
            e.data.clone()
        };
        let method = e.method.unwrap_or(if e.deflate { 8 } else { 0 });
        let crc = crc32fast::hash(&e.data);
        let flags = e.flags | if e.descriptor { 8 } else { 0 };
        let off = v.len() as u32;
        let (lc, lcs, lus) = if e.descriptor {
            (0, 0, 0)
        } else {
            (crc, comp.len() as u32, e.data.len() as u32)
        };
        v.extend(b"PK\x03\x04");
        v.extend(20u16.to_le_bytes());
        v.extend(flags.to_le_bytes());
        v.extend(method.to_le_bytes());
        v.extend(0u16.to_le_bytes());
        v.extend(0x5b97u16.to_le_bytes());
        v.extend(lc.to_le_bytes());
        v.extend(lcs.to_le_bytes());
        v.extend(lus.to_le_bytes());
        v.extend((e.name.len() as u16).to_le_bytes());
        v.extend(0u16.to_le_bytes());
        v.extend(e.name.as_bytes());
        v.extend(&comp);
        if e.descriptor {
            v.extend(b"PK\x07\x08");
            v.extend(crc.to_le_bytes());
            v.extend((comp.len() as u32).to_le_bytes());
            v.extend((e.data.len() as u32).to_le_bytes());
        }
        cd.extend(b"PK\x01\x02");
        cd.extend(0x031eu16.to_le_bytes());
        cd.extend(20u16.to_le_bytes());
        cd.extend(flags.to_le_bytes());
        cd.extend(method.to_le_bytes());
        cd.extend(0u16.to_le_bytes());
        cd.extend(0x5b97u16.to_le_bytes());
        cd.extend(crc.to_le_bytes());
        cd.extend((comp.len() as u32).to_le_bytes());
        cd.extend((e.data.len() as u32).to_le_bytes());
        cd.extend((e.name.len() as u16).to_le_bytes());
        cd.extend([0u8; 8]);
        let mode: u32 = if e.name.ends_with('/') {
            0o040755
        } else {
            0o100644
        };
        cd.extend((mode << 16).to_le_bytes());
        cd.extend(off.to_le_bytes());
        cd.extend(e.name.as_bytes());
    }
    let cd_off = v.len() as u32;
    let n = entries.len() as u16;
    v.extend(&cd);
    v.extend(b"PK\x05\x06");
    v.extend([0u8; 4]);
    v.extend(n.to_le_bytes());
    v.extend(n.to_le_bytes());
    v.extend((cd.len() as u32).to_le_bytes());
    v.extend(cd_off.to_le_bytes());
    v.extend(0u16.to_le_bytes());
    v
}

// ---- helpers -------------------------------------------------------------------

fn bad(ranges: &[(u64, u64)]) -> BadRanges {
    BadRanges::from_ranges(ranges.iter().map(|&(s, e)| ByteRange::new(s, e)))
}

fn list(name: &str, v: Vec<u8>, holes: &[(u64, u64)]) -> Report {
    let input = Input::from_bytes(name, v, &bad(holes));
    read(&input, &Options::default(), &mut NullSink).expect("read")
}

fn member<'a>(r: &'a Report, path: &str) -> &'a Member {
    r.members
        .iter()
        .find(|m| m.path == path)
        .unwrap_or_else(|| panic!("no member {path} in {:#?}", r.members))
}

/// Collects member data in memory.
#[derive(Default)]
struct Mem {
    files: BTreeMap<String, Vec<u8>>,
    cur: Option<String>,
}

impl Sink for Mem {
    fn begin(&mut self, m: &Member) -> bool {
        self.cur = Some(m.path.clone());
        self.files.insert(m.path.clone(), Vec::new());
        true
    }
    fn data(&mut self, off: u64, b: &[u8]) -> Result<(), String> {
        let f = self.files.get_mut(self.cur.as_ref().unwrap()).unwrap();
        let end = off as usize + b.len();
        if f.len() < end {
            f.resize(end, 0);
        }
        f[off as usize..end].copy_from_slice(b);
        Ok(())
    }
    fn end(&mut self, m: &Member) {
        if let Some(f) = self.files.get_mut(&m.path) {
            f.resize(m.size as usize, 0);
        }
    }
}

fn contents(name: &str, v: Vec<u8>, holes: &[(u64, u64)]) -> (Report, BTreeMap<String, Vec<u8>>) {
    let input = Input::from_bytes(name, v, &bad(holes));
    let mut s = Mem::default();
    let r = read(&input, &Options::default(), &mut s).expect("read");
    (r, s.files)
}

// ---- input ---------------------------------------------------------------------

#[test]
fn input_holes_and_gaps() {
    let v: Vec<u8> = (0..100u8).collect();
    let i = Input::from_bytes_with_gaps(
        "x",
        v,
        &bad(&[(10, 20)]),
        &[Gap {
            at: 50,
            len: 5,
            exact: false,
        }],
    );
    assert_eq!(i.len(), 105);
    assert_eq!(i.hole_bytes(), 15);
    assert_eq!(i.holes(), vec![(10, 20, true), (50, 55, false)]);
    let mut b = [0u8; 8];
    assert_eq!(i.read_at(55, &mut b).unwrap(), 8);
    assert_eq!(b[0], 50);
    assert_eq!(i.read_at(12, &mut b).unwrap(), 0);
    assert_eq!(i.read_prefix(5, 100).unwrap().len(), 5);
}

// ---- tar -----------------------------------------------------------------------

fn sample_tar() -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let long = format!("{}/file.bin", "d".repeat(120));
    let files = vec![
        ("a.txt".to_string(), text(1, 3000)),
        ("dir/b.bin".to_string(), data(2, 20000)),
        (long.clone(), data(3, 700)),
        ("pax/élève.txt".to_string(), text(4, 1500)),
        ("c.bin".to_string(), data(5, 5000)),
    ];
    let v = tar(&[
        T::File("a.txt", files[0].1.clone()),
        T::Dir("dir/"),
        T::File("dir/b.bin", files[1].1.clone()),
        T::LongFile(long, files[2].1.clone()),
        T::Pax(
            "pax/short",
            vec![
                ("path", "pax/élève.txt".to_string()),
                ("mtime", "1700000001.5".to_string()),
                ("SCHILY.xattr.user.test", "hello".to_string()),
            ],
            files[3].1.clone(),
        ),
        T::Sym("link", "a.txt"),
        T::Hard("hard", "a.txt"),
        T::Char("dev/null"),
        T::File("c.bin", files[4].1.clone()),
    ]);
    (v, files)
}

#[test]
fn tar_intact() {
    let (v, files) = sample_tar();
    let (r, got) = contents("t.tar", v, &[]);
    assert_eq!(r.format, "tar");
    assert!(r.complete, "{:?}", r.notes);
    assert_eq!(r.summary.damaged + r.summary.lost, 0, "{r:#?}");
    for (p, d) in &files {
        assert_eq!(member(&r, p).status, Status::Intact);
        assert_eq!(&got[p], d, "{p}");
    }
    let p = member(&r, "pax/élève.txt");
    assert_eq!(p.mtime, Some(1_700_000_001));
    assert!(p.notes.iter().any(|n| n.contains("user.test")));
    assert_eq!(member(&r, "link").link.as_deref(), Some("a.txt"));
    assert_eq!(member(&r, "hard").kind, Kind::Hardlink);
    assert_eq!(member(&r, "dev/null").kind, Kind::CharDevice);
    assert_eq!(r.variant.as_deref(), Some("pax"));
}

#[test]
fn tar_hole_in_data_damages_only_that_file() {
    let (v, files) = sample_tar();
    // b.bin's data starts after a.txt (512 + 3072) + dir (512) + its header.
    let b_data = 512 + 3072 + 512 + 512;
    let (r, got) = contents("t.tar", v, &[(b_data + 1000, b_data + 3000)]);
    let b = member(&r, "dir/b.bin");
    assert_eq!(b.status, Status::Damaged);
    assert_eq!(b.damaged, vec![Range::new(1000, 3000)]);
    assert_eq!(&got["dir/b.bin"][..1000], &files[1].1[..1000]);
    assert_eq!(&got["dir/b.bin"][3000..], &files[1].1[3000..]);
    for (p, d) in &files {
        if p != "dir/b.bin" {
            assert_eq!(member(&r, p).status, Status::Intact, "{p}");
            assert_eq!(&got[p], d);
        }
    }
    assert!(r.lost_regions.is_empty());
}

#[test]
fn tar_header_in_hole_resyncs() {
    let (v, files) = sample_tar();
    let b_hdr = 512 + 3072 + 512;
    let r = list("t.tar", v, &[(b_hdr, b_hdr + 512)]);
    assert!(!r.members.iter().any(|m| m.path == "dir/b.bin"));
    assert!(!r.lost_regions.is_empty());
    for (p, _) in files.iter().filter(|(p, _)| p != "dir/b.bin") {
        assert_eq!(member(&r, p).status, Status::Intact, "{p}");
    }
    assert!(r.members.iter().any(|m| m.resynced));
}

#[test]
fn tar_corrupt_header_resyncs() {
    let (mut v, files) = sample_tar();
    // Flip bytes in a.txt's header (no mapfile: only the checksum tells).
    v[10] ^= 0x55;
    v[20] ^= 0x13;
    let (r, got) = contents("t.tar", v, &[]);
    assert!(!r.members.iter().any(|m| m.path == "a.txt"));
    assert_eq!(got["dir/b.bin"], files[1].1);
    assert_eq!(r.lost_regions.len(), 1);
    assert_eq!(r.lost_regions[0].start, 0);
}

#[test]
fn tar_truncated() {
    let (v, _) = sample_tar();
    let cut = 512 + 3072 + 512 + 512 + 5000;
    let r = list("t.tar", v[..cut].to_vec(), &[]);
    let b = member(&r, "dir/b.bin");
    assert_eq!(b.status, Status::Damaged);
    assert_eq!(b.damaged, vec![Range::new(5000, 20000)]);
    assert!(r.notes.iter().any(|n| n.contains("ends inside")));
}

#[test]
fn tar_gnu_sparse_old_and_multivolume() {
    // An 'S' header: realsize 10000, chunks (0,512) and (8192,1024).
    let mut h = tar_header("sparse", b'S', 1536, "", true);
    let put = |h: &mut Vec<u8>, at: usize, v: u64| h[at..at + 12].copy_from_slice(&octal(v, 12));
    put(&mut h, 386, 0);
    put(&mut h, 398, 512);
    put(&mut h, 410, 8192);
    put(&mut h, 422, 1024);
    put(&mut h, 483, 10000);
    for b in &mut h[148..156] {
        *b = b' ';
    }
    let sum: u64 = h.iter().map(|&b| b as u64).sum();
    h[148..155].copy_from_slice(&octal(sum, 7));
    let mut v = h;
    v.extend(data(9, 1536));
    // An 'M' continuation: offset 4096, 100 bytes here.
    let mut m = tar_header("cont", b'M', 100, "", true);
    m[369..381].copy_from_slice(&octal(4096, 12));
    for b in &mut m[148..156] {
        *b = b' ';
    }
    let sum: u64 = m.iter().map(|&b| b as u64).sum();
    m[148..155].copy_from_slice(&octal(sum, 7));
    v.extend(m);
    v.extend(data(10, 100));
    pad512(&mut v);
    v.extend(vec![0u8; 1024]);
    let (r, got) = contents("s.tar", v, &[]);
    let s = member(&r, "sparse");
    assert_eq!(s.size, 10000);
    assert_eq!(s.status, Status::Intact);
    let d = data(9, 1536);
    assert_eq!(&got["sparse"][..512], &d[..512]);
    assert_eq!(&got["sparse"][8192..9216], &d[512..]);
    assert!(got["sparse"][512..8192].iter().all(|&b| b == 0));
    let c = member(&r, "cont");
    assert_eq!(c.size, 4196);
    assert_eq!(c.status, Status::Damaged);
    assert_eq!(c.damaged, vec![Range::new(0, 4096)]);
    assert!(c.notes.iter().any(|n| n.contains("multi-volume")));
}

#[test]
fn tar_pax_sparse_1_0() {
    let real = 20000u64;
    let map = b"2\n0\n100\n10000\n200\n";
    let mut body = map.to_vec();
    pad512(&mut body);
    let d = data(11, 300);
    body.extend(&d);
    let v = tar(&[T::Pax(
        "GNUSparseFile.0/sp",
        vec![
            ("GNU.sparse.major", "1".into()),
            ("GNU.sparse.minor", "0".into()),
            ("GNU.sparse.name", "sp".into()),
            ("GNU.sparse.realsize", real.to_string()),
        ],
        body,
    )]);
    let (r, got) = contents("s.tar", v, &[]);
    let m = member(&r, "sp");
    assert_eq!(m.size, real);
    assert_eq!(m.status, Status::Intact, "{m:?}");
    assert_eq!(&got["sp"][..100], &d[..100]);
    assert_eq!(&got["sp"][10000..10200], &d[100..]);
}

// ---- gzip ----------------------------------------------------------------------

#[test]
fn tar_gz_intact_and_single_file_gz() {
    let (v, files) = sample_tar();
    let gz = gzip_member(&v, None);
    let (r, got) = contents("t.tar.gz", gz, &[]);
    assert_eq!(r.format, "tar.gz");
    assert_eq!(r.summary.intact, r.summary.members, "{r:#?}");
    for (p, d) in &files {
        assert_eq!(&got[p], d);
    }
    let t = text(7, 50000);
    let (r, got) = contents("notes.txt.gz", gzip_member(&t, Some("notes.txt")), &[]);
    assert_eq!(r.format, "gzip");
    assert_eq!(got["notes.txt"], t);
    assert_eq!(member(&r, "notes.txt").checksum_ok, Some(true));
}

#[test]
fn tar_gz_multi_member_resync_keeps_alignment() {
    // Three members: the tar split at 512-byte boundaries.
    let (v, files) = sample_tar();
    let cut1 = 512 + 3072 + 512; // after a.txt and dir/
    let cut2 = cut1 + 512 + 20480; // after dir/b.bin
    let m1 = gzip_member(&v[..cut1], None);
    let m2 = gzip_member(&v[cut1..cut2], None);
    let m3 = gzip_member(&v[cut2..], None);
    let mut gz = m1.clone();
    gz.extend(&m2);
    gz.extend(&m3);
    let s2 = m1.len() as u64;
    // A hole in the middle of member 2.
    let hole = (s2 + 200, s2 + 400);
    let (r, got) = contents("t.tar.gz", gz, &[hole]);
    let l = r.layer.as_ref().unwrap();
    assert_eq!(l.members, 3);
    assert_eq!(l.damaged_members, 1);
    assert_eq!(got["a.txt"], files[0].1);
    assert_eq!(member(&r, "a.txt").status, Status::Intact);
    // b.bin is damaged from some point to its end; the rest is intact.
    let b = member(&r, "dir/b.bin");
    assert_eq!(b.status, Status::Damaged, "{b:?}");
    assert_eq!(b.damaged.last().unwrap().end, 20000);
    for (p, d) in files.iter().skip(2) {
        assert_eq!(member(&r, p).status, Status::Intact, "{p}: {r:#?}");
        assert_eq!(&got[p], d);
    }
    assert!(
        l.notes.iter().any(|n| n.contains("trailer gives its size")),
        "{l:?}"
    );
}

#[test]
fn tar_gz_member_header_in_hole_is_not_taken_as_exact() {
    // Four members, one file each. The hole takes the end of member 1 and
    // the header of member 2, so the trailer before member 3 is member 2's:
    // the length lost is unknown and the tar must resync, not misalign.
    let names = ["x1.bin", "x2.bin", "x3.bin", "x4.bin"];
    let bodies: Vec<Vec<u8>> = (0..4).map(|i| data(10 + i, 30000)).collect();
    let v = tar(&[
        T::File(names[0], bodies[0].clone()),
        T::File(names[1], bodies[1].clone()),
        T::File(names[2], bodies[2].clone()),
        T::File(names[3], bodies[3].clone()),
    ]);
    let per = 512 + 30208;
    let mut gz = Vec::new();
    let mut starts = Vec::new();
    for i in 0..4 {
        starts.push(gz.len() as u64);
        let end = if i == 3 { v.len() } else { (i + 1) * per };
        gz.extend(gzip_member(&v[i * per..end], None));
    }
    let s2 = starts[1];
    let (r, got) = contents("t.tar.gz", gz, &[(s2 - 40, s2 + 30)]);
    let l = r.layer.as_ref().unwrap();
    assert!(
        !l.notes.iter().any(|n| n.contains("trailer gives its size")),
        "{l:?}"
    );
    assert_eq!(member(&r, "x1.bin").status, Status::Damaged);
    assert!(r
        .members
        .iter()
        .all(|m| m.path != "x2.bin" || m.status != Status::Intact));
    for (n, b) in names.iter().zip(&bodies).skip(2) {
        assert_eq!(member(&r, n).status, Status::Intact, "{r:#?}");
        assert_eq!(&got[*n], b);
    }
}

#[test]
fn tar_gz_single_member_damaged_midway() {
    let (v, files) = sample_tar();
    let gz = gzip_member(&v, None);
    let n = gz.len() as u64;
    let (r, got) = contents("t.tar.gz", gz, &[(n / 2, n / 2 + 100)]);
    assert_eq!(got["a.txt"], files[0].1);
    assert_eq!(member(&r, "a.txt").status, Status::Intact);
    assert!(r.summary.damaged + r.summary.lost >= 1, "{r:#?}");
    assert!(!r.layer.as_ref().unwrap().skipped.is_empty(), "{r:#?}");
}

#[test]
fn gzip_crc_mismatch_marks_members() {
    let (v, _) = sample_tar();
    let mut gz = gzip_member(&v, None);
    let n = gz.len();
    gz[n - 8] ^= 0xff; // the CRC
    let r = list("t.tar.gz", gz, &[]);
    assert!(r.members.iter().any(|m| m.checksum_ok == Some(false)));
    assert!(r.summary.damaged > 0);
}

#[test]
fn gzip_bomb_stops_at_limit() {
    let zeros = vec![0u8; 64 << 20];
    let gz = gzip_member(&zeros, Some("zeros"));
    assert!(gz.len() < 1 << 20);
    let input = Input::from_bytes("z.gz", gz, &BadRanges::new());
    let mut o = Options::default();
    o.limits.max_decoded = 8 << 20;
    let r = read(&input, &o, &mut NullSink).unwrap();
    assert!(!r.complete);
    assert!(r.layer.as_ref().unwrap().limited);
    assert!(r.members[0].size <= (8 << 20) + (1 << 17));
    // And by ratio.
    let mut o = Options::default();
    o.limits.ratio_floor = 1 << 20;
    o.limits.max_ratio = 100;
    let r = read(&input, &o, &mut NullSink).unwrap();
    assert!(!r.complete);
}

#[test]
fn codecs_bzip2_xz_zstd() {
    use std::io::Write;
    let (v, files) = sample_tar();
    let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
    e.write_all(&v).unwrap();
    let bz = e.finish().unwrap();
    let mut xz = Vec::new();
    lzma_rs::xz_compress(&mut &v[..], &mut xz).unwrap();
    let zst =
        ruzstd::encoding::compress_to_vec(&v[..], ruzstd::encoding::CompressionLevel::Fastest);
    for (name, c, fmt) in [
        ("t.tar.bz2", bz, "tar.bz2"),
        ("t.tar.xz", xz, "tar.xz"),
        ("t.tar.zst", zst, "tar.zst"),
    ] {
        let (r, got) = contents(name, c.clone(), &[]);
        assert_eq!(r.format, fmt);
        assert_eq!(r.summary.intact, r.summary.members, "{name}: {r:#?}");
        for (p, d) in &files {
            assert_eq!(&got[p], d, "{name} {p}");
        }
        // Two streams, the first damaged: the second is found again.
        let mut two = c.clone();
        two.extend(&c);
        let n = c.len() as u64;
        let r = list(name, two, &[(n / 2, n / 2 + 64)]);
        assert_eq!(
            r.layer.as_ref().unwrap().damaged_members,
            1,
            "{name}: {r:#?}"
        );
        assert!(
            r.members
                .iter()
                .filter(|m| m.path == "c.bin" && m.status == Status::Intact)
                .count()
                >= 1,
            "{name}: {r:#?}"
        );
    }
}

// ---- cpio ----------------------------------------------------------------------

#[test]
fn cpio_all_variants() {
    let a = text(20, 1000);
    let b = data(21, 3001);
    let mk: Vec<(&str, Vec<u8>)> = vec![
        (
            "newc",
            newc(
                &[
                    ("a", 0o100644, &a, 1, 1),
                    ("d", 0o040755, b"", 2, 2),
                    ("d/b", 0o100600, &b, 3, 1),
                    ("l", 0o120777, b"a", 4, 1),
                ],
                false,
            ),
        ),
        (
            "crc",
            newc(
                &[
                    ("a", 0o100644, &a, 1, 1),
                    ("d", 0o040755, b"", 2, 2),
                    ("d/b", 0o100600, &b, 3, 1),
                    ("l", 0o120777, b"a", 4, 1),
                ],
                true,
            ),
        ),
        (
            "odc",
            odc(&[
                ("a", 0o100644, &a),
                ("d", 0o040755, b""),
                ("d/b", 0o100600, &b),
                ("l", 0o120777, b"a"),
            ]),
        ),
        (
            "binle",
            bincpio(
                &[
                    ("a", 0o100644, &a),
                    ("d", 0o040755, b""),
                    ("d/b", 0o100600, &b),
                    ("l", 0o120777, b"a"),
                ],
                false,
            ),
        ),
        (
            "binbe",
            bincpio(
                &[
                    ("a", 0o100644, &a),
                    ("d", 0o040755, b""),
                    ("d/b", 0o100600, &b),
                    ("l", 0o120777, b"a"),
                ],
                true,
            ),
        ),
    ];
    for (n, v) in mk {
        let (r, got) = contents(&format!("x.{n}.cpio"), v, &[]);
        assert_eq!(r.format, "cpio", "{n}");
        assert!(r.complete && r.notes.is_empty(), "{n}: {:?}", r.notes);
        assert_eq!(got["a"], a, "{n}");
        assert_eq!(got["d/b"], b, "{n}");
        assert_eq!(member(&r, "l").link.as_deref(), Some("a"));
        assert_eq!(member(&r, "d").kind, Kind::Dir);
        if n == "crc" {
            assert_eq!(member(&r, "d/b").checksum_ok, Some(true));
        }
    }
}

#[test]
fn cpio_crc_mismatch_hardlinks_and_resync() {
    let a = text(22, 1000);
    let b = data(23, 2000);
    let c = data(24, 500);
    let mut v = newc(
        &[
            ("a", 0o100644, &a, 1, 1),
            ("h1", 0o100644, b"", 7, 2),
            ("h2", 0o100644, &c, 7, 2),
            ("b", 0o100644, &b, 2, 1),
        ],
        true,
    );
    let r = list("x.cpio", v.clone(), &[]);
    assert_eq!(member(&r, "h1").kind, Kind::Hardlink);
    assert_eq!(member(&r, "h1").link.as_deref(), Some("h2"));
    // Corrupt one data byte of a: crc mismatch.
    v[120] ^= 1;
    let r = list("x.cpio", v.clone(), &[]);
    assert_eq!(member(&r, "a").checksum_ok, Some(false));
    assert_eq!(member(&r, "a").status, Status::Damaged);
    // A hole over a's header: resync finds the rest.
    let r = list("x.cpio", v, &[(0, 50)]);
    assert!(!r.members.iter().any(|m| m.path == "a"));
    assert_eq!(member(&r, "b").status, Status::Intact);
    assert!(!r.lost_regions.is_empty());
}

// ---- zip -----------------------------------------------------------------------

fn sample_zip() -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let files = vec![
        ("stored.bin".to_string(), data(30, 5000)),
        ("deflated.txt".to_string(), text(31, 40000)),
        ("sub/descr.txt".to_string(), text(32, 9000)),
        ("sub/stored-descr.bin".to_string(), data(33, 3000)),
    ];
    let mut d = z("sub/descr.txt", files[2].1.clone(), true);
    d.descriptor = true;
    let mut sd = z("sub/stored-descr.bin", files[3].1.clone(), false);
    sd.descriptor = true;
    let mut enc = z("secret.txt", text(34, 100), false);
    enc.flags = 1;
    let mut bz = z("other.bz2m", text(35, 100), false);
    bz.method = Some(12);
    let v = zip(&[
        z("stored.bin", files[0].1.clone(), false),
        z("deflated.txt", files[1].1.clone(), true),
        z("sub/", Vec::new(), false),
        d,
        sd,
        enc,
        bz,
    ]);
    (v, files)
}

#[test]
fn zip_central_directory() {
    let (v, files) = sample_zip();
    let (r, got) = contents("x.zip", v, &[]);
    assert_eq!(r.format, "zip");
    for (p, d) in &files {
        assert_eq!(member(&r, p).status, Status::Intact, "{p}");
        assert_eq!(member(&r, p).checksum_ok, Some(true), "{p}");
        assert_eq!(&got[p], d);
    }
    assert_eq!(member(&r, "secret.txt").status, Status::Encrypted);
    assert!(member(&r, "secret.txt").encrypted);
    assert_eq!(member(&r, "other.bz2m").status, Status::Unsupported);
    assert_eq!(member(&r, "sub").kind, Kind::Dir);
}

#[test]
fn zip_without_central_directory() {
    let (v, files) = sample_zip();
    let cd = v.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    let (r, got) = contents("x.zip", v[..cd].to_vec(), &[]);
    assert!(
        r.notes.iter().any(|n| n.contains("scanning")),
        "{:?}",
        r.notes
    );
    for (p, d) in &files {
        let m = member(&r, p);
        assert_eq!(m.status, Status::Intact, "{p}: {m:?}");
        assert_eq!(&got[p], d);
    }
    assert_eq!(member(&r, "secret.txt").status, Status::Encrypted);
}

#[test]
fn zip_holes() {
    let (v, files) = sample_zip();
    // A hole in stored.bin's data (header 30 + name 10 bytes).
    let s = 40 + 1000;
    let r = list("x.zip", v.clone(), &[(s, s + 500)]);
    let m = member(&r, "stored.bin");
    assert_eq!(m.status, Status::Damaged);
    assert_eq!(m.damaged, vec![Range::new(1000, 1500)]);
    // A hole in deflated.txt's data: damaged from some point on.
    let d0 = 40 + 5000 + 30 + 12;
    let r = list("x.zip", v.clone(), &[(d0 + 100, d0 + 200)]);
    let m = member(&r, "deflated.txt");
    assert_eq!(m.status, Status::Damaged);
    assert_eq!(m.damaged.last().unwrap().end, files[1].1.len() as u64);
    assert_eq!(member(&r, "stored.bin").status, Status::Intact);
    // A flipped byte in stored data: CRC mismatch.
    let mut w = v;
    w[s as usize] ^= 1;
    let r = list("x.zip", w, &[]);
    assert_eq!(member(&r, "stored.bin").checksum_ok, Some(false));
    assert_eq!(member(&r, "stored.bin").status, Status::Damaged);
}

// ---- extraction ----------------------------------------------------------------

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ds-unpack-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn extract_to(
    v: Vec<u8>,
    name: &str,
    holes: &[(u64, u64)],
    out: &Path,
    o: ExtractOptions,
) -> (Report, crate::extract::ExtractReport) {
    let input = Input::from_bytes(name, v, &bad(holes));
    let mut x = Extractor::new(out, o).unwrap();
    let r = read(&input, &Options::default(), &mut x).unwrap();
    (r, x.finish())
}

#[test]
fn extract_writes_intact_and_damaged_with_sidecar() {
    let (v, files) = sample_tar();
    let b_data = 512 + 3072 + 512 + 512;
    let out = tmpdir("x1");
    let (_, x) = extract_to(
        v.clone(),
        "t.tar",
        &[(b_data + 1000, b_data + 3000)],
        &out,
        ExtractOptions::default(),
    );
    assert_eq!(std::fs::read(out.join("a.txt")).unwrap(), files[0].1);
    assert!(!out.join("dir/b.bin").exists());
    assert!(x
        .skipped
        .iter()
        .any(|s| s.path == "dir/b.bin" && s.reason.contains("--include-damaged")));
    assert!(std::fs::symlink_metadata(out.join("link"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read(out.join("hard")).unwrap(), files[0].1);
    assert!(!out.join("dev/null").exists());
    // Again: everything exists now.
    let (_, x2) = extract_to(v.clone(), "t.tar", &[], &out, ExtractOptions::default());
    assert!(x2.skipped.iter().any(|s| s.reason.contains("--force")));
    // With damaged files.
    let out2 = tmpdir("x2");
    let o = ExtractOptions {
        include_damaged: true,
        ..ExtractOptions::default()
    };
    let (_, _) = extract_to(v, "t.tar", &[(b_data + 1000, b_data + 3000)], &out2, o);
    let b = std::fs::read(out2.join("dir/b.bin")).unwrap();
    assert_eq!(b.len(), 20000);
    assert!(b[1000..3000].iter().all(|&x| x == 0));
    assert_eq!(&b[3000..], &files[1].1[3000..]);
    let sc = std::fs::read_to_string(out2.join("dir/b.bin.damage.json")).unwrap();
    assert!(sc.contains("\"start\": 1000"));
    // No temporary files left.
    for d in [&out, &out2] {
        assert!(std::fs::read_dir(d).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".dsunpack")));
    }
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&out2);
}

#[test]
fn extract_refuses_escapes() {
    let base = tmpdir("esc");
    let out = base.join("out");
    let v = tar(&[
        T::File("../evil", b"x".to_vec()),
        T::File("/abs/evil", b"x".to_vec()),
        T::File("ok/../../evil2", b"x".to_vec()),
        T::Sym("up", "../.."),
        T::Sym("abs", "/etc"),
        T::Sym("inside", "ok/x"),
        T::Dir("real/"),
        T::Sym("esc", "real/../.."),
        T::File("up/evil3", b"x".to_vec()),
        T::File("inside/evil4", b"x".to_vec()),
        T::Char("dev"),
        T::File("fine", b"ok".to_vec()),
    ]);
    let (_, x) = extract_to(v, "e.tar", &[], &out, ExtractOptions::default());
    assert!(!base.join("evil").exists());
    assert!(!base.join("evil2").exists());
    assert!(
        !out.join("up").exists()
            || !std::fs::symlink_metadata(out.join("up"))
                .unwrap()
                .file_type()
                .is_symlink()
    );
    assert!(std::fs::symlink_metadata(out.join("abs")).is_err());
    assert!(std::fs::symlink_metadata(out.join("esc")).is_err());
    assert!(std::fs::symlink_metadata(out.join("inside"))
        .unwrap()
        .file_type()
        .is_symlink());
    // Writing through the in-folder symlink as a parent is refused too.
    assert!(!out.join("ok/x/evil4").exists());
    assert!(!out.join("dev").exists());
    assert_eq!(std::fs::read(out.join("fine")).unwrap(), b"ok");
    let reasons: Vec<&str> = x
        .skipped
        .iter()
        .chain(&x.errors)
        .map(|s| s.reason.as_str())
        .collect();
    assert!(reasons.iter().any(|r| r.contains("..")), "{reasons:?}");
    assert!(
        reasons.iter().any(|r| r.contains("absolute")),
        "{reasons:?}"
    );
    assert!(reasons.iter().any(|r| r.contains("outside")), "{reasons:?}");
    assert!(reasons.iter().any(|r| r.contains("device")), "{reasons:?}");
    assert!(reasons.iter().any(|r| r.contains("symlink")), "{reasons:?}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn extract_output_limit() {
    let v = tar(&[
        T::File("big", data(40, 300_000)),
        T::File("big2", data(41, 300_000)),
    ]);
    let out = tmpdir("lim");
    let o = ExtractOptions {
        max_output: 400_000,
        ..ExtractOptions::default()
    };
    let (r, x) = extract_to(v, "b.tar", &[], &out, o);
    assert!(x.limited);
    assert!(!r.complete);
    assert!(x.bytes_written <= 400_000);
    let _ = std::fs::remove_dir_all(&out);
}

// ---- tape and LTFS -------------------------------------------------------------

#[test]
fn tape_gap_keeps_tar_alignment() {
    let (v, files) = sample_tar();
    // A 10240-byte record lost from the image (tape bad block 1).
    let mut img = v[..10240].to_vec();
    img.extend(&v[20480..]);
    let tf = tape::TapeFile {
        index: 0,
        image: "file-0000.bin".into(),
        first_position: Some(0),
        blocks: v.len().div_ceil(10240) as u64,
        bytes: img.len() as u64,
        block_sizes: [("10240".to_string(), 3u64)].into_iter().collect(),
        bad_blocks: vec![tape::BadBlock { block_in_file: 1 }],
        block_runs: vec![],
    };
    let gaps = tape::gaps(&tf);
    assert_eq!(
        gaps,
        vec![Gap {
            at: 10240,
            len: 10240,
            exact: true
        }]
    );
    let input = Input::from_bytes_with_gaps("file-0000.bin", img, &BadRanges::new(), &gaps);
    let mut s = Mem::default();
    let r = read(&input, &Options::default(), &mut s).unwrap();
    let b = member(&r, "dir/b.bin");
    assert_eq!(b.status, Status::Damaged);
    assert_eq!(s.files["a.txt"], files[0].1);
    assert_eq!(member(&r, "c.bin").status, Status::Intact, "{r:#?}");
}

fn ltfs_index(gen: u64, part: &str, blk: u64, files: &[(&str, u64, u64, u64)]) -> String {
    let mut s = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ltfsindex version=\"2.4.0\">\
         <creator>test</creator><volumeuuid>x</volumeuuid>\
         <generationnumber>{gen}</generationnumber><updatetime>2026-12-23T10:00:00.000000000Z</updatetime>\
         <location><partition>{part}</partition><startblock>{blk}</startblock></location>\
         <directory><name>Vol</name><contents><directory><name>docs</name><contents>"
    );
    for (name, len, start, off) in files {
        s.push_str(&format!(
            "<file><name percentencoded=\"true\">{name}</name><length>{len}</length>\
             <modifytime>2026-12-23T10:00:00Z</modifytime><readonly>false</readonly>\
             <extendedattributes><xattr><key>k</key><value>v</value></xattr></extendedattributes>\
             <extentinfo><extent><fileoffset>0</fileoffset><partition>b</partition>\
             <startblock>{start}</startblock><byteoffset>{off}</byteoffset><bytecount>{len}</bytecount></extent></extentinfo></file>"
        ));
    }
    s.push_str("</contents></directory></contents></directory></ltfsindex>\n");
    s
}

#[test]
fn ltfs_volume_with_bad_block() {
    let dir = tmpdir("ltfs");
    let bs = 4096u64;
    // Data partition b: VOL1 (block 0), fm (1), label (2), fm (3),
    // data blocks 4..=7 (fm 8), index at block 9 (fm 10).
    let f1 = data(50, 10000); // blocks 4,5,6 (6 is short: 1808 bytes)
    let f2 = data(51, 3000); // block 7 (short)
    let mut vol1 = b"VOL1".to_vec();
    vol1.extend(b"ABC123");
    vol1.resize(24, b' ');
    vol1.extend(b"LTFS");
    vol1.resize(80, b' ');
    let label = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ltfslabel version=\"2.4.0\"><creator>t</creator>\
         <formattime>2026-12-23T10:00:00Z</formattime><volumeuuid>x</volumeuuid>\
         <location><partition>b</partition></location>\
         <partitions><index>a</index><data>b</data></partitions><blocksize>{bs}</blocksize>\
         <compression>false</compression></ltfslabel>\n"
    );
    let index = ltfs_index(
        1,
        "b",
        9,
        &[("one%2Fbin", 10000, 4, 0), ("two.bin", 3000, 7, 0)],
    );
    // Block 5 is unreadable: absent from the image.
    let mut data_img = f1[..4096].to_vec();
    data_img.extend(&f1[8192..]);
    data_img.extend(&f2);
    let files = [
        (vol1.clone(), 1u64, vec![(80u64, 1u64)], vec![]),
        (
            label.clone().into_bytes(),
            1,
            vec![(label.len() as u64, 1)],
            vec![],
        ),
        (
            data_img,
            4,
            vec![(4096, 1), (0, 1), (1808, 1), (3000, 1)],
            vec![1u64],
        ),
        (
            index.clone().into_bytes(),
            1,
            vec![(index.len() as u64, 1)],
            vec![],
        ),
    ];
    let mut rep = String::from("{\"start_position\": 0, \"files\": [");
    let mut pos = 0u64;
    for (i, (img, blocks, runs, badb)) in files.iter().enumerate() {
        std::fs::write(dir.join(format!("file-{i:04}.bin")), img).unwrap();
        let runs: Vec<String> = runs.iter().map(|(s, n)| format!("[{s},{n}]")).collect();
        let badb: Vec<String> = badb
            .iter()
            .map(|b| format!("{{\"block_in_file\": {b}}}"))
            .collect();
        rep.push_str(&format!(
            "{}{{\"index\": {i}, \"image\": \"file-{i:04}.bin\", \"first_position\": {pos}, \"blocks\": {blocks}, \"bytes\": {}, \"block_sizes\": {{}}, \"bad_blocks\": [{}], \"block_runs\": [{}]}}",
            if i > 0 { "," } else { "" },
            img.len(),
            badb.join(","),
            runs.join(",")
        ));
        pos += blocks + 1;
    }
    rep.push_str("]}");
    std::fs::write(dir.join("report.json"), rep).unwrap();
    assert!(ltfs::is_ltfs_dir(&dir));
    let mut s = Mem::default();
    let r = read_path(&dir, None, &Options::default(), &mut s).unwrap();
    assert_eq!(r.format, "ltfs");
    let one = member(&r, "docs/one_bin");
    assert_eq!(one.status, Status::Damaged, "{r:#?}");
    assert_eq!(one.damaged, vec![Range::new(4096, 8192)]);
    assert_eq!(&s.files["docs/one_bin"][..4096], &f1[..4096]);
    assert_eq!(&s.files["docs/one_bin"][8192..], &f1[8192..]);
    assert_eq!(member(&r, "docs/two.bin").status, Status::Intact);
    assert_eq!(s.files["docs/two.bin"], f2);
    assert_eq!(member(&r, "docs").kind, Kind::Dir);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- hostile input -------------------------------------------------------------

fn mutate(v: &[u8], seed: u64) -> Vec<u8> {
    let r = data(seed, 64);
    let mut w = v.to_vec();
    match seed % 4 {
        0 => w.truncate((r[0] as usize * 256 + r[1] as usize) % (v.len() + 1)),
        1 => {
            for i in 0..8 {
                if !w.is_empty() {
                    let at =
                        (u32::from_le_bytes([r[i * 4], r[i * 4 + 1], r[i * 4 + 2], r[i * 4 + 3]])
                            as usize)
                            % w.len();
                    w[at] ^= r[40 + i] | 1;
                }
            }
        }
        2 => {
            if w.len() > 16 {
                let at = (r[0] as usize * 977) % (w.len() - 8);
                let n = (r[1] as usize * 31).min(w.len() - at);
                for b in &mut w[at..at + n] {
                    *b = r[2];
                }
            }
        }
        _ => {
            let n = (r[3] as usize * 64) % (w.len() + 1);
            w = data(seed + 1000, n);
            w.extend(&v[..v.len().min(600)]);
        }
    }
    w
}

#[test]
fn fuzz_no_panics_bounded() {
    let (t, _) = sample_tar();
    let (zp, _) = sample_zip();
    let gz = gzip_member(&t, None);
    let cp = newc(
        &[
            ("a", 0o100644, &text(60, 900), 1, 1),
            ("b", 0o100644, &data(61, 2000), 2, 1),
        ],
        true,
    );
    let mut xz = Vec::new();
    lzma_rs::xz_compress(&mut &t[..], &mut xz).unwrap();
    let zst =
        ruzstd::encoding::compress_to_vec(&t[..], ruzstd::encoding::CompressionLevel::Fastest);
    let bases: Vec<(&str, Vec<u8>)> = vec![
        ("f.tar", t),
        ("f.zip", zp),
        ("f.tar.gz", gz),
        ("f.cpio", cp),
        ("f.tar.xz", xz),
        ("f.tar.zst", zst),
    ];
    let mut o = Options::default();
    o.limits.max_decoded = 16 << 20;
    for (name, base) in &bases {
        for seed in 0..120u64 {
            let v = mutate(base, seed * 7 + name.len() as u64);
            let holes: Vec<(u64, u64)> = if seed % 3 == 0 && v.len() > 100 {
                vec![(
                    (seed * 37) % (v.len() as u64 - 50),
                    (seed * 37) % (v.len() as u64 - 50) + 40,
                )]
            } else {
                vec![]
            };
            let input = Input::from_bytes(name, v, &bad(&holes));
            let mut s = Mem::default();
            if let Ok(r) = read(&input, &o, &mut s) {
                for m in &r.members {
                    assert!(m.damaged.iter().all(|x| x.end <= m.size.max(x.end)));
                }
            }
            // Forced formats on garbage too.
            for f in [Format::Tar, Format::Cpio, Format::Zip] {
                let mut fo = o.clone();
                fo.format = Some(f);
                fo.container = Some(Container::None);
                let _ = read(&input, &fo, &mut NullSink);
            }
        }
    }
    // Pure garbage and empty input.
    for n in [0usize, 1, 10, 511, 512, 4096, 70000] {
        let input = Input::from_bytes("g", data(n as u64, n), &BadRanges::new());
        let _ = read(&input, &o, &mut NullSink);
        let input = Input::from_bytes("g.tar.gz", data(n as u64, n), &BadRanges::new());
        let _ = read(&input, &o, &mut NullSink);
    }
    // LTFS index parser on garbage.
    for seed in 0..50 {
        let x = ltfs_index(1, "b", 9, &[("a", 10, 4, 0)]);
        let m = mutate(x.as_bytes(), seed);
        let _ = ltfs::parse_index(&String::from_utf8_lossy(&m));
    }
}
