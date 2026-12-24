// SPDX-License-Identifier: GPL-3.0-or-later
//! Archives with generated inputs: a tar with a hole (ddrescue mapfile),
//! NTBackup `.bkf` files (a small Microsoft Tape Format writer after the
//! MTF 1.00a specification, the way the unpack crate's tests write them),
//! an encrypted set, a backup that spans two files, extraction of chosen
//! members, refusals, and hostile inputs.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use super::*;

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-appcore-arch-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// Deterministic bytes, never zero.
fn data(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8 | 1
        })
        .collect()
}

// ---- tar ------------------------------------------------------------------

fn tar_header(name: &str, size: usize, dir: bool) -> Vec<u8> {
    let mut h = vec![0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    let oct = |h: &mut [u8], at: usize, len: usize, v: u64| {
        let s = format!("{v:0w$o}\0", w = len - 1);
        h[at..at + len].copy_from_slice(s.as_bytes());
    };
    oct(&mut h, 100, 8, if dir { 0o755 } else { 0o644 });
    oct(&mut h, 108, 8, 1000);
    oct(&mut h, 116, 8, 1000);
    oct(&mut h, 124, 12, size as u64);
    oct(&mut h, 136, 12, 1_600_000_000);
    h[156] = if dir { b'5' } else { b'0' };
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    let s = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(s.as_bytes());
    h
}

/// docs/ (dir), docs/a.txt 3000 B, docs/b.bin 9000 B, c.txt 700 B; and
/// where b.bin's data starts.
fn tar() -> (Vec<u8>, BTreeMap<String, Vec<u8>>, usize) {
    let mut v = Vec::new();
    let mut files = BTreeMap::new();
    let mut b_at = 0;
    v.extend(tar_header("docs/", 0, true));
    for (name, n, seed) in [
        ("docs/a.txt", 3000, 1),
        ("docs/b.bin", 9000, 2),
        ("c.txt", 700, 3),
    ] {
        let d = data(seed, n);
        v.extend(tar_header(name, n, false));
        if name == "docs/b.bin" {
            b_at = v.len();
        }
        v.extend_from_slice(&d);
        v.resize(v.len().div_ceil(512) * 512, 0);
        files.insert(name.to_owned(), d);
    }
    v.extend(vec![0u8; 1024]);
    (v, files, b_at)
}

fn mapfile(size: usize, bad: (usize, usize)) -> String {
    format!(
        "# Mapfile. Created by a test\n0x00000000     +\n0x{:08X}  0x{:08X}  +\n0x{:08X}  0x{:08X}  -\n0x{:08X}  0x{:08X}  +\n",
        0,
        bad.0,
        bad.0,
        bad.1 - bad.0,
        bad.1,
        size - bad.1
    )
}

fn member<'a>(o: &'a Opened, path: &str) -> &'a Member {
    o.report
        .members
        .iter()
        .find(|m| m.path == path)
        .unwrap_or_else(|| panic!("no {path} in {:#?}", o.report.members))
}

fn no_cancel() -> bool {
    false
}

#[test]
fn a_tar_with_a_hole_lists_damage_and_extracts_what_was_chosen() {
    let d = tmp("tar");
    let (v, files, b_at) = tar();
    let img = d.join("backup.tar");
    fs::write(&img, &v).unwrap();
    // 1 KiB of b.bin's data was not rescued.
    let hole = (b_at + 2048, b_at + 3072);
    fs::write(d.join("backup.tar.map"), mapfile(v.len(), hole)).unwrap();
    assert_eq!(what(&img), What::File);
    assert_eq!(find_map(&img), Some(d.join("backup.tar.map")));
    let o = open(&Source::new(&img), &no_cancel, &mut |_| {}).unwrap();
    assert_eq!(
        o.map,
        Some(d.join("backup.tar.map")),
        "the mapfile next to it is used"
    );
    assert!(o.report.format.starts_with("tar"), "{}", o.report.format);
    let b = member(&o, "docs/b.bin");
    assert_eq!(b.status, Status::Damaged);
    assert_eq!(b.damaged, vec![Range::new(2048, 3072)]);
    assert_eq!(member(&o, "docs/a.txt").status, Status::Intact);
    let i = o
        .report
        .members
        .iter()
        .position(|m| m.path == "docs/b.bin")
        .unwrap();
    let detail = o.member_detail(i).unwrap();
    assert!(detail.contains("bytes 2048 to 3071"), "{detail}");
    assert!(detail.contains("zeros"), "{detail}");
    let props = o.props();
    assert!(
        props
            .iter()
            .any(|(k, v)| k == "Members" && v.contains("1 damaged")),
        "{props:?}"
    );
    assert!(!o.continues());
    assert!(o.sets().is_empty());

    // The docs folder only, intact files only.
    let out = d.join("out");
    let req = ExtractRequest {
        source: o.source.clone(),
        map: o.map.clone(),
        out: out.clone(),
        paths: vec!["docs".into()],
        include_damaged: false,
    };
    assert!(req.argv().iter().any(|a| a == "--path"));
    let stop = AtomicBool::new(false);
    let mut steps = Vec::new();
    let x = extract(&req, &stop, &mut |u| {
        if let Update::Step(s) = u {
            steps.push(s)
        }
    })
    .unwrap();
    assert_eq!(steps, ["Extract files"]);
    assert_eq!(
        fs::read(out.join("docs/a.txt")).unwrap(),
        files["docs/a.txt"]
    );
    assert!(!out.join("docs/b.bin").exists(), "damaged only on request");
    assert!(!out.join("c.txt").exists(), "not chosen");
    assert!(x.verdict().starts_with("1 file written"), "{}", x.verdict());
    assert!(x.details().contains("docs/b.bin"), "{}", x.details());

    // The folder is not empty now: refused, nothing replaced.
    let again = extract(&req, &stop, &mut |_| {});
    assert!(again.unwrap_err().contains("not empty"));

    // Damaged too, two chosen members; the hole is zeros with a sidecar.
    let out2 = d.join("out2");
    let req2 = ExtractRequest {
        out: out2.clone(),
        paths: vec!["docs/b.bin".into(), "c.txt".into()],
        include_damaged: true,
        ..req.clone()
    };
    let x = extract(&req2, &stop, &mut |_| {}).unwrap();
    assert_eq!(x.damaged(), 1);
    let got = fs::read(out2.join("docs/b.bin")).unwrap();
    let mut want = files["docs/b.bin"].clone();
    want[2048..3072].fill(0);
    assert_eq!(got, want);
    assert!(out2.join("docs/b.bin.damage.json").is_file());
    assert_eq!(fs::read(out2.join("c.txt")).unwrap(), files["c.txt"]);
    assert!(!out2.join("docs/a.txt").exists());

    // An output inside a tape read folder input is refused.
    let inside = ExtractRequest {
        source: Source::new(&d),
        out: d.join("new"),
        ..req.clone()
    };
    assert!(inside.blocker().unwrap().contains("inside"));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn the_job_is_logged_and_stops_when_asked() {
    let d = tmp("stop");
    let (v, _, _) = tar();
    let img = d.join("x.tar");
    fs::write(&img, &v).unwrap();
    let req = ExtractRequest {
        source: Source::new(&img),
        map: None,
        out: d.join("out"),
        paths: Vec::new(),
        include_damaged: false,
    };
    let stop = AtomicBool::new(true);
    let r = extract(&req, &stop, &mut |_| {});
    assert!(r.unwrap_err().starts_with("Cancelled"));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn folders_that_are_not_archives_are_explained() {
    let d = tmp("what");
    assert_eq!(what(&d.join("none")), What::Missing);
    assert_eq!(what(&d), What::Folder);
    assert!(open(&Source::new(&d), &no_cancel, &mut |_| {})
        .unwrap_err()
        .contains("not a tape read"));
    fs::write(d.join("x.BKF"), b"nothing").unwrap();
    assert_eq!(what(&d.join("x.BKF")), What::Bkf);
    fs::write(d.join("text.txt"), b"just some text, not an archive").unwrap();
    assert!(open(&Source::new(d.join("text.txt")), &no_cancel, &mut |_| {}).is_err());
    let _ = fs::remove_dir_all(&d);
}

// ---- a small MTF writer (MTF 1.00a: 5.1 header, 6.1 streams) --------------

const FLB: usize = 512;

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}
fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect()
}
fn checksum(b: &[u8]) -> u16 {
    b.chunks(2)
        .fold(0u16, |x, c| x ^ (u16::from(c[0]) | (u16::from(c[1]) << 8)))
}
fn reseal(b: &mut [u8]) {
    let c = checksum(&b[..50]);
    put16(b, 50, c);
}
fn date(y: u64, mo: u64, d: u64, h: u64, mi: u64, s: u64) -> [u8; 5] {
    let v = (y << 26) | (mo << 22) | (d << 17) | (h << 12) | (mi << 6) | s;
    let b = v.to_be_bytes();
    [b[3], b[4], b[5], b[6], b[7]]
}

#[allow(clippy::too_many_arguments)]
fn dblk(
    ty: &[u8; 4],
    attrs: u32,
    disp: u64,
    fla: u64,
    fixed: &[u8],
    strings: &[(usize, Vec<u8>)],
    os_data: Option<&[u8]>,
) -> Vec<u8> {
    let mut b = vec![0u8; 52];
    b.extend_from_slice(fixed);
    for (at, s) in strings {
        let off = b.len();
        b.extend_from_slice(s);
        put16(&mut b, *at, s.len() as u16);
        put16(&mut b, *at + 2, off as u16);
    }
    if let Some(o) = os_data {
        let off = b.len();
        b.extend_from_slice(o);
        put16(&mut b, 44, o.len() as u16);
        put16(&mut b, 46, off as u16);
    }
    let fe = b.len().div_ceil(4) * 4;
    b.resize(fe, 0);
    b[..4].copy_from_slice(ty);
    put32(&mut b, 4, attrs);
    put16(&mut b, 8, fe as u16);
    b[10] = 14;
    b[11] = 1;
    put64(&mut b, 12, disp);
    put64(&mut b, 20, fla);
    b[48] = 2;
    reseal(&mut b);
    b
}

fn stream_hdr(id: &[u8; 4], mfa: u16, len: u64) -> Vec<u8> {
    let mut h = vec![0u8; 22];
    h[..4].copy_from_slice(id);
    put16(&mut h, 6, mfa);
    put64(&mut h, 8, len);
    let c = checksum(&h[..20]);
    put16(&mut h, 20, c);
    h
}

fn stream(id: &[u8; 4], mfa: u16, data: &[u8]) -> Vec<u8> {
    let mut v = stream_hdr(id, mfa, data.len() as u64);
    v.extend_from_slice(data);
    v.resize(v.len().div_ceil(4) * 4, 0);
    v
}

/// A medium being written: finished tape files and the current one.
struct W {
    files: Vec<Vec<u8>>,
    cur: Vec<u8>,
}

impl W {
    fn new() -> W {
        W {
            files: Vec::new(),
            cur: Vec::new(),
        }
    }
    fn block(&mut self, d: Vec<u8>, streams: &[Vec<u8>]) {
        self.cur.extend(d);
        for s in streams {
            self.cur.extend_from_slice(s);
        }
        self.spad();
    }
    fn spad(&mut self) {
        let n = (FLB - (self.cur.len() + 22) % FLB) % FLB;
        self.cur.extend(stream_hdr(b"SPAD", 0, n as u64));
        self.cur.extend(vec![0u8; n]);
    }
    fn filemark(&mut self) {
        let f = std::mem::take(&mut self.cur);
        self.files.push(f);
    }
    /// The tape files as one `.bkf` with soft filemarks between.
    fn bkf(&self) -> Vec<u8> {
        let mut v = Vec::new();
        for f in &self.files {
            v.extend_from_slice(f);
            let mut s = dblk(b"SFMB", 0, 0, (v.len() / FLB) as u64, &[0; 8], &[], None);
            put32(&mut s, 52, ((1024 - 60) / 4) as u32);
            s.resize(1024, 0);
            v.extend(s);
        }
        v
    }
}

fn tape_blk(seq: u16, cont: bool) -> Vec<u8> {
    let mut f = vec![0u8; 94 - 52];
    put32(&mut f, 0, 0x1234_5678);
    put32(&mut f, 4, 1); // soft filemarks
    put16(&mut f, 8, seq);
    put16(&mut f, 12, 2);
    put16(&mut f, 84 - 52, FLB as u16);
    put16(&mut f, 86 - 52, 0x1200);
    f[88 - 52..93 - 52].copy_from_slice(&date(2003, 5, 17, 9, 30, 0));
    f[93 - 52] = 1;
    dblk(
        b"TAPE",
        u32::from(cont),
        0,
        0,
        &f,
        &[
            (68, utf16("Media created 5/17/2003 at 9:30 AM")),
            (80, utf16("Microsoft Windows NT Backup (NTBACKUP.EXE)")),
        ],
        None,
    )
}

fn sset_blk(num: u16, attrs: u32, name: &str) -> Vec<u8> {
    let mut f = vec![0u8; 98 - 52];
    put32(&mut f, 0, 1 << 2);
    put16(&mut f, 62 - 52, num);
    f[88 - 52..93 - 52].copy_from_slice(&date(2003, 5, 17, 9, 31, 12));
    f[93 - 52] = 5;
    f[94 - 52] = 1;
    dblk(
        b"SSET",
        attrs,
        0,
        0,
        &f,
        &[(64, utf16(name)), (76, utf16("SERVER\\Administrator"))],
        None,
    )
}

fn volb_blk(dev: &str, attrs: u32) -> Vec<u8> {
    let mut f = vec![0u8; 73 - 52];
    put32(&mut f, 0, 1 << 2);
    dblk(
        b"VOLB",
        attrs,
        0,
        1,
        &f,
        &[
            (56, utf16(dev)),
            (60, utf16("System")),
            (64, utf16("SERVER")),
        ],
        Some(&[0u8; 8]),
    )
}

fn dirb_blk(name: &str, id: u32, attrs: u32) -> Vec<u8> {
    let mut f = vec![0u8; 84 - 52];
    f[56 - 52..61 - 52].copy_from_slice(&date(2002, 1, 2, 3, 4, 5));
    put32(&mut f, 76 - 52, id);
    dblk(
        b"DIRB",
        attrs,
        0,
        2,
        &f,
        &[(80, utf16(name))],
        Some(&[0x10, 0, 0, 0, 0, 0, 0, 0]),
    )
}

fn file_blk(name: &str, size: u64, dir: u32, id: u32, attrs: u32) -> Vec<u8> {
    let mut f = vec![0u8; 88 - 52];
    f[56 - 52..61 - 52].copy_from_slice(&date(2003, 4, 1, 12, 0, 0));
    put32(&mut f, 76 - 52, dir);
    put32(&mut f, 80 - 52, id);
    dblk(
        b"FILE",
        attrs,
        size,
        3,
        &f,
        &[(84, utf16(name))],
        Some(&[0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
    )
}

fn eset_blk(num: u16) -> Vec<u8> {
    let mut f = vec![0u8; 85 - 52];
    put32(&mut f, 0, 1 << 2);
    put16(&mut f, 78 - 52, num);
    dblk(b"ESET", 0, 0, 0, &f, &[], None)
}

/// Set 1 (C:) with two files, set 2 (D:) encrypted (block attribute
/// SSET_MTF_ENCRYPTION, stream attribute STREAM_ENCRYPTED).
fn ntbackup() -> (Vec<u8>, BTreeMap<String, Vec<u8>>) {
    let mut w = W::new();
    let mut files = BTreeMap::new();
    w.block(tape_blk(1, false), &[]);
    w.filemark();
    w.block(sset_blk(1, 0, "Daily backup"), &[]);
    w.block(volb_blk("C:", 0), &[]);
    w.block(dirb_blk("Docs\0", 1, 0), &[]);
    for (i, (name, n)) in [("a.txt", 3000usize), ("b.bin", 70_001)]
        .into_iter()
        .enumerate()
    {
        let d = data(i as u64 + 1, n);
        w.block(
            file_blk(name, n as u64, 1, i as u32 + 1, 0),
            &[stream(b"STAN", 0, &d)],
        );
        files.insert(format!("set-1/C/Docs/{name}"), d);
    }
    w.filemark();
    w.block(eset_blk(1), &[]);
    w.filemark();
    w.block(sset_blk(2, 1 << 17, "Secret"), &[]);
    w.block(volb_blk("D:", 0), &[]);
    w.block(dirb_blk("\0", 1, 0), &[]);
    w.block(
        file_blk("s.doc", 500, 1, 1, 0),
        &[stream(b"STAN", 1 << 3, &data(9, 500))],
    );
    w.filemark();
    w.block(eset_blk(2), &[]);
    w.filemark();
    (w.bkf(), files)
}

#[test]
fn an_ntbackup_file_lists_its_sets_and_never_decrypts() {
    let d = tmp("bkf");
    let (v, files) = ntbackup();
    let bkf = d.join("Backup.bkf");
    fs::write(&bkf, &v).unwrap();
    assert_eq!(what(&bkf), What::Bkf);
    let o = open(&Source::new(&bkf), &no_cancel, &mut |_| {}).unwrap();
    assert_eq!(o.report.format, "mtf");
    let sets = o.sets();
    assert_eq!(sets.len(), 2, "{sets:?}");
    assert!(sets[0].0.contains("Daily backup"), "{sets:?}");
    assert!(sets[0].2.badge().is_none(), "{sets:?}");
    assert!(sets[1].2.encrypted);
    assert_eq!(sets[1].2.badge().unwrap().0, "ENCRYPTED");
    let s = member(&o, "set-2/D/s.doc");
    assert_eq!(s.status, Status::Encrypted);
    let i = o
        .report
        .members
        .iter()
        .position(|m| m.path == "set-2/D/s.doc")
        .unwrap();
    assert!(o.member_detail(i).unwrap().contains("never decrypts"));
    assert_eq!(member(&o, "set-1/C/Docs/b.bin").status, Status::Intact);
    // Everything: the encrypted file is not written.
    let out = d.join("out");
    let x = extract(
        &ExtractRequest {
            source: o.source.clone(),
            map: None,
            out: out.clone(),
            paths: Vec::new(),
            include_damaged: true,
        },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    for (p, want) in &files {
        assert_eq!(&fs::read(out.join(p)).unwrap(), want, "{p}");
    }
    assert!(!out.join("set-2/D/s.doc").exists());
    assert!(x
        .report
        .skipped
        .iter()
        .any(|s| s.reason.contains("encrypted")));
    let _ = fs::remove_dir_all(&d);
}

/// big.bin cut at the end of medium 1 (EOTM), continued on medium 2.
fn spanning(big: &[u8]) -> (Vec<u8>, Vec<u8>, usize) {
    let mut w = W::new();
    w.block(tape_blk(1, false), &[]);
    w.filemark();
    w.block(sset_blk(1, 0, "Spanning"), &[]);
    w.block(volb_blk("C:", 0), &[]);
    w.block(dirb_blk("big\0", 1, 0), &[]);
    w.cur.extend(file_blk("big.bin", big.len() as u64, 1, 1, 0));
    w.cur.extend(stream_hdr(b"STAN", 0, big.len() as u64));
    let n1 = (FLB - w.cur.len() % FLB) + 20 * FLB;
    w.cur.extend_from_slice(&big[..n1]);
    w.filemark();
    w.block(dblk(b"EOTM", 1 << 16, 0, 0, &[0u8; 8], &[], None), &[]);
    w.filemark();
    let mut w2 = W::new();
    w2.block(tape_blk(2, true), &[]);
    w2.filemark();
    w2.block(sset_blk(1, 1, "Spanning"), &[]);
    w2.block(volb_blk("C:", 1), &[]);
    w2.block(dirb_blk("big\0", 1, 1), &[]);
    let mut f = file_blk("big.bin", big.len() as u64, 1, 1, 1);
    put16(&mut f, 8, (FLB - 22) as u16);
    reseal(&mut f);
    f.resize(FLB - 22, 0);
    w2.cur.extend(f);
    w2.cur
        .extend(stream_hdr(b"STAN", 1, (big.len() - n1) as u64));
    w2.cur.extend_from_slice(&big[n1..]);
    w2.cur.resize(w2.cur.len().div_ceil(4) * 4, 0);
    w2.spad();
    w2.filemark();
    w2.block(eset_blk(1), &[]);
    w2.filemark();
    (w.bkf(), w2.bkf(), n1)
}

#[test]
fn a_backup_that_spans_two_files_joins_with_the_next_one() {
    let d = tmp("span");
    let big = data(9, 40_000);
    let (m1, m2, n1) = spanning(&big);
    let (p1, p2) = (d.join("part1.bkf"), d.join("part2.bkf"));
    fs::write(&p1, m1).unwrap();
    fs::write(&p2, m2).unwrap();
    // The first file alone: the backup continues elsewhere.
    let o = open(&Source::new(&p1), &no_cancel, &mut |_| {}).unwrap();
    assert!(o.continues(), "{:#?}", o.report.mtf);
    let b = member(&o, "set-1/C/big/big.bin");
    assert_eq!(b.status, Status::Damaged);
    assert_eq!(b.damaged, vec![Range::new(n1 as u64, 40_000)]);
    // With the next file ("Add next tape/file…"): one intact member.
    let mut src = o.source.clone();
    src.next.push(p2.clone());
    let o = open(&src, &no_cancel, &mut |_| {}).unwrap();
    assert!(!o.continues(), "{:#?}", o.report.mtf);
    assert_eq!(member(&o, "set-1/C/big/big.bin").status, Status::Intact);
    assert!(o.props().iter().any(|(k, _)| k == "Medium 2"));
    let out = d.join("out");
    let req = ExtractRequest {
        source: src,
        map: None,
        out: out.clone(),
        paths: vec!["set-1/C/big/big.bin".into()],
        include_damaged: false,
    };
    assert!(req.argv().windows(2).any(|w| w[0] == "--next"));
    extract(&req, &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert_eq!(fs::read(out.join("set-1/C/big/big.bin")).unwrap(), big);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn hostile_inputs_never_panic() {
    let d = tmp("fuzz");
    let (t, _, _) = tar();
    let (m, _) = ntbackup();
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for (k, base) in [t, m].into_iter().enumerate() {
        for round in 0..40 {
            let mut v = base.clone();
            match round % 3 {
                0 => v.truncate((next() as usize) % v.len()),
                1 => {
                    for _ in 0..16 {
                        let i = (next() as usize) % v.len();
                        v[i] ^= 1 << (next() % 8);
                    }
                }
                _ => {
                    let i = (next() as usize) % v.len();
                    let n = ((next() as usize) % 4096).min(v.len() - i);
                    v[i..i + n].fill(0xff);
                }
            }
            let p = d.join(format!(
                "f{k}-{round}.{}",
                if k == 0 { "tar" } else { "bkf" }
            ));
            fs::write(&p, &v).unwrap();
            if let Ok(o) = open(&Source::new(&p), &no_cancel, &mut |_| {}) {
                let _ = o.props();
                let _ = o.sets();
                let _ = o.notes();
                let _ = o.continues();
                for i in 0..o.report.members.len().min(50) {
                    let _ = o.member_detail(i);
                }
            }
        }
    }
    let _ = fs::remove_dir_all(&d);
}
