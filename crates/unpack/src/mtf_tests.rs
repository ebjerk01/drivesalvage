// SPDX-License-Identifier: GPL-3.0-or-later
//! MTF tests. The writer here follows the Microsoft Tape Format 1.00a
//! specification as read for the reader, so it shares that reading; the
//! spec-stated constants (block IDs, the date example of Figure 16, frame
//! header IDs) and the checksums are checked independently of it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use drivesalvage_discfs::{BadRanges, ByteRange};

use crate::extract::{ExtractOptions, Extractor};
use crate::input::Input;
use crate::mtf::{self, Part};
use crate::{read, read_path, Kind, Member, NullSink, Options, Report, Sink, Status};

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

/// An MTF_DATE_TIME (4.3).
fn date(y: u64, mo: u64, d: u64, h: u64, mi: u64, s: u64) -> [u8; 5] {
    let v = (y << 26) | (mo << 22) | (d << 17) | (h << 12) | (mi << 6) | s;
    let b = v.to_be_bytes();
    [b[3], b[4], b[5], b[6], b[7]]
}

/// Header checksum written the way 5.1 says: XOR of the 16-bit words
/// before it (computed here word by word, not with the reader's helper).
fn checksum(b: &[u8]) -> u16 {
    let mut x = 0u16;
    let mut i = 0;
    while i < b.len() {
        x ^= u16::from(b[i]) | (u16::from(b[i + 1]) << 8);
        i += 2;
    }
    x
}

fn reseal(b: &mut [u8]) {
    let c = checksum(&b[..50]);
    put16(b, 50, c);
}

/// A DBLK: header, the fixed part after it, strings (field offset, bytes),
/// optional OS data.
#[allow(clippy::too_many_arguments)]
fn dblk(
    ty: &[u8; 4],
    attrs: u32,
    disp: u64,
    fla: u64,
    os: (u8, u8),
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
    b[10] = os.0;
    b[11] = os.1;
    put64(&mut b, 12, disp);
    put64(&mut b, 20, fla);
    b[48] = 2;
    reseal(&mut b);
    b
}

fn stream_hdr(id: &[u8; 4], fsa: u16, mfa: u16, len: u64, alg: (u16, u16)) -> Vec<u8> {
    let mut h = vec![0u8; 22];
    h[..4].copy_from_slice(id);
    put16(&mut h, 4, fsa);
    put16(&mut h, 6, mfa);
    put64(&mut h, 8, len);
    put16(&mut h, 16, alg.0);
    put16(&mut h, 18, alg.1);
    let c = checksum(&h[..20]);
    put16(&mut h, 20, c);
    h
}

fn stream(id: &[u8; 4], fsa: u16, mfa: u16, data: &[u8]) -> Vec<u8> {
    let mut v = stream_hdr(id, fsa, mfa, data.len() as u64, (0, 0));
    v.extend_from_slice(data);
    v.resize(v.len().div_ceil(4) * 4, 0);
    v
}

/// The XOR-32 of 6.2.1.4, as 32-bit little-endian words.
fn xor32(d: &[u8]) -> u32 {
    d.chunks(4).fold(0u32, |a, c| {
        let mut w = [0u8; 4];
        w[..c.len()].copy_from_slice(c);
        a ^ u32::from_le_bytes(w)
    })
}

/// A medium being written: finished tape files and the current one.
struct W {
    files: Vec<Vec<u8>>,
    cur: Vec<u8>,
    /// Offsets of interest: name -> (tape file, offset in it).
    at: BTreeMap<String, (usize, usize)>,
}

impl W {
    fn new() -> W {
        W {
            files: Vec::new(),
            cur: Vec::new(),
            at: BTreeMap::new(),
        }
    }

    fn mark(&mut self, k: &str) {
        self.at
            .insert(k.to_string(), (self.files.len(), self.cur.len()));
    }

    /// A DBLK with its streams and the closing SPAD to the next FLB.
    fn block(&mut self, d: Vec<u8>, streams: &[Vec<u8>]) {
        self.cur.extend(d);
        for s in streams {
            self.cur.extend_from_slice(s);
        }
        self.spad();
    }

    fn spad(&mut self) {
        assert_eq!(self.cur.len() % 4, 0);
        let n = (FLB - (self.cur.len() + 22) % FLB) % FLB;
        let h = stream_hdr(b"SPAD", 0, 0, n as u64, (0, 0));
        self.cur.extend(h);
        self.cur.extend(vec![0u8; n]);
        assert_eq!(self.cur.len() % FLB, 0);
    }

    fn filemark(&mut self) {
        let f = std::mem::take(&mut self.cur);
        self.files.push(f);
    }

    /// The tape files as one `.bkf`, with soft filemarks (SFMB) between;
    /// also where each tape file starts.
    fn bkf(&self) -> (Vec<u8>, Vec<usize>) {
        let mut v = Vec::new();
        let mut starts = Vec::new();
        for f in &self.files {
            starts.push(v.len());
            v.extend_from_slice(f);
            let mut s = dblk(
                b"SFMB",
                0,
                0,
                (v.len() / FLB) as u64,
                (14, 1),
                &[0; 8],
                &[],
                None,
            );
            put32(&mut s, 52, ((1024 - 60) / 4) as u32);
            s.resize(1024, 0);
            v.extend(s);
        }
        (v, starts)
    }
}

fn tape_blk(seq: u16, cont: bool, soft: bool) -> Vec<u8> {
    let mut f = vec![0u8; 94 - 52];
    put32(&mut f, 0, 0x1234_5678); // Media Family ID
    put32(&mut f, 4, u32::from(soft)); // TAPE_SOFT_FILEMARK
    put16(&mut f, 8, seq);
    put16(&mut f, 12, if soft { 2 } else { 0 }); // SFMB size, 512-byte units
    put16(&mut f, 84 - 52, FLB as u16);
    put16(&mut f, 86 - 52, 0x1200);
    f[88 - 52..93 - 52].copy_from_slice(&date(2003, 5, 17, 9, 30, 0));
    f[93 - 52] = 1;
    dblk(
        b"TAPE",
        u32::from(cont),
        0,
        0,
        (14, 1),
        &f,
        &[
            (68, utf16("Media created 5/17/2003 at 9:30 AM")),
            (
                80,
                utf16("Microsoft Windows NT Backup (NTBACKUP.EXE) Version 1.0 Rev. 3.41"),
            ),
        ],
        None,
    )
}

fn sset_blk(num: u16, attrs: u32, sattr: u32, name: &str, alg: u16) -> Vec<u8> {
    let mut f = vec![0u8; 98 - 52];
    put32(&mut f, 0, sattr);
    put16(&mut f, 58 - 52, alg);
    put16(&mut f, 62 - 52, num);
    f[88 - 52..93 - 52].copy_from_slice(&date(2003, 5, 17, 9, 31, 12));
    f[93 - 52] = 5;
    f[94 - 52] = 1;
    f[95 - 52] = 8; // UTC+2
    dblk(
        b"SSET",
        attrs,
        0,
        0,
        (14, 0),
        &f,
        &[
            (64, utf16(name)),
            (68, utf16("Set created 5/17/2003")),
            (76, utf16("SERVER\\Administrator")),
        ],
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
        (14, 1),
        &f,
        &[
            (56, utf16(dev)),
            (60, utf16("System")),
            (64, utf16("SERVER")),
        ],
        Some(&[0u8; 8]),
    )
}

/// A DIRB; `name` with `\0` separators and the trailing one (5.2.4).
fn dirb_blk(name: &str, id: u32, attrs: u32) -> Vec<u8> {
    let mut f = vec![0u8; 84 - 52];
    f[56 - 52..61 - 52].copy_from_slice(&date(2002, 1, 2, 3, 4, 5));
    put32(&mut f, 76 - 52, id);
    dblk(
        b"DIRB",
        attrs,
        0,
        2,
        (14, 1),
        &f,
        &[(80, utf16(name))],
        Some(&[0x10, 0, 0, 0, 0, 0, 0, 0]),
    )
}

fn file_blk(name: &str, size: u64, dir: u32, id: u32, fattr: u32, attrs: u32) -> Vec<u8> {
    let mut f = vec![0u8; 88 - 52];
    put32(&mut f, 0, fattr);
    f[56 - 52..61 - 52].copy_from_slice(&date(2003, 4, 1, 12, 0, 0));
    put32(&mut f, 76 - 52, dir);
    put32(&mut f, 80 - 52, id);
    let s = if name.is_empty() {
        vec![]
    } else {
        vec![(84, utf16(name))]
    };
    dblk(
        b"FILE",
        attrs,
        size,
        3,
        (14, 1),
        &f,
        &s,
        Some(&[0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
    )
}

fn eset_blk(num: u16) -> Vec<u8> {
    let mut f = vec![0u8; 85 - 52];
    put32(&mut f, 0, 1 << 2);
    put16(&mut f, 78 - 52, num);
    dblk(b"ESET", 0, 0, 0, (14, 1), &f, &[], None)
}

/// Deterministic bytes (never zero).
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

fn ads_stream(name: &str, d: &[u8]) -> Vec<u8> {
    let n = utf16(name);
    let mut v = (n.len() as u32).to_le_bytes().to_vec();
    v.extend(n);
    v.extend_from_slice(d);
    let mut s = stream(b"ADAT", 0, 1 << 5, &v);
    s.extend(stream(b"CSUM", 0, 0, &xor32(&v).to_le_bytes()));
    s
}

struct Sample {
    w: W,
    files: BTreeMap<String, Vec<u8>>,
}

fn long_name() -> String {
    "long name ".repeat(19) + ".txt"
}

/// Two data sets: set 1 (C:) with a root file, a folder with a file that
/// has security data, an alternate data stream and a checksum, a sub folder
/// with an empty file, a long name in FNAM and a variable-length stream;
/// set 2 (D:) with one file.
fn sample(soft: bool) -> Sample {
    let mut w = W::new();
    let mut files = BTreeMap::new();
    w.block(tape_blk(1, false, soft), &[]);
    w.filemark();
    w.block(sset_blk(1, 0, 1 << 2, "Daily backup", 0), &[]);
    w.block(volb_blk("C:", 0), &[]);
    w.block(dirb_blk("\0", 1, 0), &[]);
    let a = data(1, 3000);
    w.mark("a.txt");
    w.block(
        file_blk("a.txt", a.len() as u64, 1, 1, 1 << 11, 0),
        &[
            stream(b"STAN", 0, 1 << 5, &a),
            stream(b"CSUM", 0, 0, &xor32(&a).to_le_bytes()),
        ],
    );
    files.insert("set-1/C/a.txt".to_string(), a);
    w.mark("dirb Docs");
    w.block(dirb_blk("Docs\0", 2, 0), &[]);
    let b = data(2, 70001);
    let zone = b"[ZoneTransfer]\r\nZoneId=3\r\n".to_vec();
    let fb = file_blk("b.bin", b.len() as u64, 2, 2, 1 | (1 << 8), 0);
    let nacl = stream(b"NACL", 2, 0, &[1u8; 120]);
    w.mark("b.bin");
    let (fi, off) = w.at["b.bin"];
    w.at.insert("b.bin data".into(), (fi, off + fb.len() + nacl.len()));
    let st = vec![
        nacl,
        stream(b"STAN", 0, 1 << 5, &b),
        stream(b"CSUM", 0, 0, &xor32(&b).to_le_bytes()),
        ads_stream(":Zone.Identifier:$DATA", &zone),
    ];
    w.block(fb, &st);
    files.insert("set-1/C/Docs/b.bin".to_string(), b);
    files.insert("set-1/C/Docs/b.bin:Zone.Identifier".to_string(), zone);
    w.block(dirb_blk("Docs\0Sub\0", 3, 0), &[]);
    w.block(file_blk("empty.txt", 0, 3, 3, 0, 0), &[]);
    files.insert("set-1/C/Docs/Sub/empty.txt".to_string(), vec![]);
    let long = long_name();
    let l = data(3, 600);
    w.block(
        file_blk("", l.len() as u64, 3, 4, 1 << 17, 0),
        &[
            stream(b"FNAM", 0, 0, &utf16(&long)),
            stream(b"STAN", 0, 0, &l),
        ],
    );
    files.insert(format!("set-1/C/Docs/Sub/{long}"), l);
    let v = data(4, 5000);
    w.block(
        file_blk("v.dat", v.len() as u64, 3, 5, 0, 0),
        &[
            stream(b"STAN", 0, 1 << 1, &v[..1234]),
            stream(b"STAN", 0, 1 << 1, &v[1234..4000]),
            stream(b"STAN", 0, (1 << 1) | (1 << 2), &v[4000..]),
        ],
    );
    files.insert("set-1/C/Docs/Sub/v.dat".to_string(), v);
    w.filemark();
    w.block(eset_blk(1), &[]);
    w.filemark();
    w.block(sset_blk(2, 0, 1 << 4, "Incremental", 0), &[]);
    w.block(volb_blk("D:", 0), &[]);
    w.block(dirb_blk("\0", 1, 0), &[]);
    let d = data(5, 2048);
    w.block(
        file_blk("d.bin", d.len() as u64, 1, 1, 0, 0),
        &[stream(b"STAN", 0, 0, &d)],
    );
    files.insert("set-2/D/d.bin".to_string(), d);
    w.filemark();
    w.block(eset_blk(2), &[]);
    w.filemark();
    Sample { w, files }
}

/// Collects member data in memory (up to 16 MiB a file).
#[derive(Default)]
struct Mem {
    files: BTreeMap<String, Vec<u8>>,
    cur: Option<String>,
}

const CAP: usize = 16 << 20;

impl Sink for Mem {
    fn begin(&mut self, m: &Member) -> bool {
        if m.kind != Kind::File {
            return false;
        }
        self.cur = Some(m.path.clone());
        self.files.insert(m.path.clone(), Vec::new());
        true
    }
    fn data(&mut self, off: u64, b: &[u8]) -> Result<(), String> {
        let f = self.files.get_mut(self.cur.as_ref().unwrap()).unwrap();
        let end = off as usize + b.len();
        if end > CAP {
            return Ok(());
        }
        if f.len() < end {
            f.resize(end, 0);
        }
        f[off as usize..end].copy_from_slice(b);
        Ok(())
    }
    fn end(&mut self, m: &Member) {
        if let Some(f) = self.files.get_mut(&m.path) {
            if m.size as usize <= CAP {
                f.resize(m.size as usize, 0);
            }
        }
    }
}

fn bad(r: &[(u64, u64)]) -> BadRanges {
    BadRanges::from_ranges(r.iter().map(|&(s, e)| ByteRange::new(s, e)))
}

fn read_bytes(v: Vec<u8>, holes: &[(u64, u64)]) -> (Report, Mem) {
    let input = Input::from_bytes("backup.bkf", v, &bad(holes));
    let mut s = Mem::default();
    let r = read(&input, &Options::default(), &mut s).expect("read");
    (r, s)
}

fn member<'a>(r: &'a Report, path: &str) -> &'a Member {
    r.members
        .iter()
        .find(|m| m.path == path)
        .unwrap_or_else(|| panic!("no member {path} in {:#?}", r.members))
}

fn parts(files: &[Vec<u8>], medium: usize) -> Vec<Part> {
    files
        .iter()
        .enumerate()
        .map(|(i, f)| Part {
            input: Input::from_bytes(&format!("file-{i:04}.bin"), f.clone(), &BadRanges::new()),
            label: format!("medium {}, file {i}", medium + 1),
            medium,
        })
        .collect()
}

fn read_parts(p: &[Part]) -> (Report, Mem) {
    let mut r = Report {
        complete: true,
        ..Report::default()
    };
    let mut s = Mem::default();
    mtf::read(p, &Options::default(), &mut s, &mut r);
    r.summary = crate::Summary::of(&r.members);
    (r, s)
}

// ---- spec constants --------------------------------------------------------

#[test]
fn spec_constants() {
    // 5.1 Table 2: the block IDs as 32-bit values.
    for (id, v) in [
        (b"TAPE", 0x4550_4154u32),
        (b"SSET", 0x5445_5353),
        (b"VOLB", 0x424C_4F56),
        (b"DIRB", 0x4252_4944),
        (b"FILE", 0x454C_4946),
        (b"CFIL", 0x4C49_4643),
        (b"ESPB", 0x4250_5345),
        (b"ESET", 0x5445_5345),
        (b"EOTM", 0x4D54_4F45),
        (b"SFMB", 0x424D_4653),
    ] {
        assert_eq!(u32::from_le_bytes(*id), v);
        assert!(mtf::KNOWN_DBLKS.contains(&id));
    }
    // 6.4.1 / 6.5.1: frame header IDs.
    assert_eq!(u16::from_le_bytes(*b"FH"), 0x4846);
    assert_eq!(u16::from_le_bytes(*b"EH"), 0x4845);
    assert_eq!((mtf::DB_HDR, mtf::STREAM_HDR, mtf::FRAME_HDR), (52, 22, 24));
    // 4.3 Figure 16: 12/31/1996 20:07:30.
    let fig16 = [
        0b0001_1111,
        0b0011_0011,
        0b0011_1111,
        0b0100_0001,
        0b1101_1110,
    ];
    assert_eq!(mtf::date_time(&fig16), Some((1996, 12, 31, 20, 7, 30)));
    assert_eq!(date(1996, 12, 31, 20, 7, 30), fig16);
    assert_eq!(mtf::date_time(&[0; 5]), None);
    // 5.2.2: EST is -20 quarter hours; 1996-12-31 20:07:30 is 852062850.
    let t = mtf::unix_time(&fig16, Some(-20)).unwrap();
    assert_eq!(t, 852_062_850 + 5 * 3600);
    // The checksums agree with an independent word-wise XOR.
    let h = tape_blk(1, false, false);
    assert!(mtf::header_ok(&h));
    assert_eq!(mtf::xor16(&h[..50]), checksum(&h[..50]));
    let mut bad = h.clone();
    bad[60] ^= 1;
    assert!(
        mtf::header_ok(&bad),
        "the fixed part is not in the checksum"
    );
    bad[30] ^= 1;
    assert!(!mtf::header_ok(&bad));
    let s = stream_hdr(b"STAN", 0, 0, 1234, (0, 0));
    assert!(mtf::stream_ok(&s));
    assert_eq!(
        xor32(&[1, 2, 3, 4, 5]),
        u32::from_le_bytes([1 ^ 5, 2, 3, 4])
    );
}

// ---- intact ------------------------------------------------------------------

#[test]
fn bkf_intact() {
    let s = sample(true);
    let (v, _) = s.w.bkf();
    let (r, m) = read_bytes(v, &[]);
    assert_eq!(r.format, "mtf");
    assert!(r.complete);
    assert!(r.lost_regions.is_empty(), "{:#?}", r.lost_regions);
    for (p, d) in &s.files {
        let mem = member(&r, p);
        assert_eq!(mem.status, Status::Intact, "{p}: {mem:#?}");
        assert_eq!(mem.size, d.len() as u64, "{p}");
        assert_eq!(&m.files[p], d, "{p}");
    }
    assert_eq!(member(&r, "set-1/C/a.txt").checksum_ok, Some(true));
    assert_eq!(member(&r, "set-1/C/Docs/b.bin").checksum_ok, Some(true));
    assert_eq!(
        member(&r, "set-1/C/Docs/b.bin:Zone.Identifier").checksum_ok,
        Some(true)
    );
    let b = member(&r, "set-1/C/Docs/b.bin");
    assert!(
        b.notes.iter().any(|n| n.contains("security descriptor")),
        "{b:#?}"
    );
    assert!(b.notes.iter().any(|n| n.contains("read-only")));
    // 2003-04-01 12:00:00 at UTC+2.
    assert_eq!(
        member(&r, "set-1/C/a.txt").mtime,
        Some(crate::time::days_from_civil(2003, 4, 1) * 86400 + 10 * 3600)
    );
    for d in ["set-1/C", "set-1/C/Docs", "set-1/C/Docs/Sub", "set-2/D"] {
        assert_eq!(member(&r, d).kind, Kind::Dir);
    }
    let info = r.mtf.as_ref().unwrap();
    assert_eq!(info.media.len(), 1);
    assert!(info.media[0].soft_filemarks);
    assert_eq!(info.sets.len(), 2);
    let s1 = &info.sets[0];
    assert_eq!(s1.name.as_deref(), Some("Daily backup"));
    assert_eq!(s1.user.as_deref(), Some("SERVER\\Administrator"));
    assert_eq!(s1.backup_type.as_deref(), Some("normal"));
    assert_eq!(s1.software_version, "5.1");
    assert_eq!(s1.time_zone, Some(8));
    assert!(s1.ended && !s1.encrypted && !s1.compressed);
    assert_eq!(s1.volumes[0].device.as_deref(), Some("C:"));
    assert_eq!(s1.files, 5);
    assert_eq!(info.sets[1].backup_type.as_deref(), Some("incremental"));
    assert!(r.variant.as_deref().unwrap().contains("NTBACKUP"));
    assert!(r.detail.contains("2 backup sets"), "{}", r.detail);
    assert_eq!(r.summary.damaged + r.summary.lost, 0);
}

#[test]
fn detected_by_signature_and_name() {
    let s = sample(true);
    let (v, _) = s.w.bkf();
    let input = Input::from_bytes("x.dat", v.clone(), &BadRanges::new());
    let f = crate::detect::detect(&input, &Options::default());
    assert_eq!(f.format, Some(crate::Format::Mtf));
    // The start lost: the name says .bkf.
    let (r, _) = read_bytes(v, &[(0, 4096)]);
    assert_eq!(r.format, "mtf");
    assert_eq!(member(&r, "set-2/D/d.bin").status, Status::Intact);
    assert!(!r.lost_regions.is_empty());
    assert_eq!(crate::Format::parse("bkf"), Some(crate::Format::Mtf));
}

#[test]
fn tape_files_as_parts() {
    let s = sample(false);
    let (r, m) = read_parts(&parts(&s.w.files, 0));
    assert!(r.lost_regions.is_empty(), "{:#?}", r.lost_regions);
    for (p, d) in &s.files {
        assert_eq!(member(&r, p).status, Status::Intact, "{p}");
        assert_eq!(&m.files[p], d);
    }
    assert!(!r.mtf.as_ref().unwrap().media[0].soft_filemarks);
}

// ---- damage ------------------------------------------------------------------

#[test]
fn hole_in_data_damages_that_file_only() {
    let s = sample(true);
    let (v, starts) = s.w.bkf();
    let (fi, off) = s.w.at["b.bin data"];
    // b.bin's STAN header is at `off`; its data starts 22 bytes later.
    let data0 = (starts[fi] + off + 22) as u64;
    let (r, m) = read_bytes(v, &[(data0 + 1000, data0 + 5000)]);
    let b = member(&r, "set-1/C/Docs/b.bin");
    assert_eq!(b.status, Status::Damaged);
    assert_eq!(b.damaged, vec![crate::Range::new(1000, 5000)]);
    assert_eq!(b.checksum_ok, None);
    let want = &s.files["set-1/C/Docs/b.bin"];
    assert_eq!(&m.files["set-1/C/Docs/b.bin"][..1000], &want[..1000]);
    assert_eq!(&m.files["set-1/C/Docs/b.bin"][5000..], &want[5000..]);
    for p in [
        "set-1/C/a.txt",
        "set-1/C/Docs/b.bin:Zone.Identifier",
        "set-2/D/d.bin",
    ] {
        assert_eq!(member(&r, p).status, Status::Intact, "{p}");
    }
    assert!(r.lost_regions.is_empty());
}

#[test]
fn checksum_mismatch_is_reported() {
    let s = sample(true);
    let (mut v, starts) = s.w.bkf();
    let (fi, off) = s.w.at["b.bin data"];
    v[starts[fi] + off + 22 + 300] ^= 0x40;
    let (r, _) = read_bytes(v, &[]);
    let b = member(&r, "set-1/C/Docs/b.bin");
    assert_eq!(b.checksum_ok, Some(false));
    assert_eq!(b.status, Status::Damaged);
}

#[test]
fn bad_header_resyncs_at_next_block() {
    let s = sample(true);
    let (mut v, starts) = s.w.bkf();
    let (fi, off) = s.w.at["a.txt"];
    v[starts[fi] + off + 30] ^= 0x01;
    let (r, m) = read_bytes(v, &[]);
    assert!(r.members.iter().all(|m| m.path != "set-1/C/a.txt"));
    assert_eq!(r.lost_regions.len(), 1, "{:#?}", r.lost_regions);
    let docs = member(&r, "set-1/C/Docs");
    assert!(docs.resynced);
    assert_eq!(
        &m.files["set-1/C/Docs/b.bin"],
        &s.files["set-1/C/Docs/b.bin"]
    );
}

#[test]
fn lost_directory_block_keeps_files_apart() {
    let s = sample(true);
    let (v, starts) = s.w.bkf();
    let (fi, off) = s.w.at["dirb Docs"];
    let at = (starts[fi] + off) as u64;
    let (r, m) = read_bytes(v, &[(at, at + 512)]);
    assert!(r.members.iter().all(|m| m.path != "set-1/C/Docs"));
    let b = member(&r, "set-1/C/_lost-dir-2/b.bin");
    assert_eq!(b.status, Status::Intact);
    assert!(b.notes.iter().any(|n| n.contains("ID 2")));
    assert_eq!(
        m.files["set-1/C/_lost-dir-2/b.bin"],
        s.files["set-1/C/Docs/b.bin"]
    );
    // The next DIRB puts the others back in place.
    assert_eq!(member(&r, "set-1/C/Docs/Sub/v.dat").status, Status::Intact);
}

#[test]
fn truncated_bkf() {
    let s = sample(true);
    let (v, starts) = s.w.bkf();
    let (fi, off) = s.w.at["b.bin data"];
    let cut = starts[fi] + off + 22 + 10_000;
    let (r, _) = read_bytes(v[..cut].to_vec(), &[]);
    let b = member(&r, "set-1/C/Docs/b.bin");
    assert_eq!(b.status, Status::Damaged);
    assert_eq!(b.damaged, vec![crate::Range::new(10_000, 70001)]);
    assert!(
        r.notes.iter().any(|n| n.contains("no end-of-set")),
        "{:#?}",
        r.notes
    );
    assert!(!r.mtf.unwrap().sets[0].ended);
}

#[test]
fn tape_read_folder_with_bad_block() {
    let s = sample(false);
    let dir = tmpdir("folder");
    // Tape files in 1024-byte blocks; block 3 of tape file 1 unreadable.
    let mut files_json = Vec::new();
    for (i, f) in s.w.files.iter().enumerate() {
        let blocks = f.len().div_ceil(1024);
        let mut img = f.clone();
        let mut badb = vec![];
        if i == 1 {
            img.drain(3 * 1024..4 * 1024);
            badb.push(serde_json::json!({"block_in_file": 3}));
        }
        let name = format!("file-{i:04}.bin");
        std::fs::write(dir.join(&name), &img).unwrap();
        files_json.push(serde_json::json!({
            "index": i, "image": name, "blocks": blocks, "bytes": img.len(),
            "block_sizes": {"1024": blocks - badb.len()}, "bad_blocks": badb,
        }));
    }
    std::fs::write(
        dir.join("report.json"),
        serde_json::json!({ "files": files_json }).to_string(),
    )
    .unwrap();
    assert!(mtf::is_mtf_dir(&dir));
    let r = read_path(&dir, None, &Options::default(), &mut NullSink).unwrap();
    assert_eq!(r.format, "mtf");
    let damaged: Vec<&Member> = r
        .members
        .iter()
        .filter(|m| m.status != Status::Intact)
        .collect();
    // Bytes 3072..4096 of tape file 1 are a.txt's data.
    let (_, a_at) = s.w.at["a.txt"];
    let a_data = (a_at + file_blk("a.txt", 3000, 1, 1, 1 << 11, 0).len() + 22) as u64;
    assert_eq!(damaged.len(), 1, "{damaged:#?}");
    assert_eq!(damaged[0].path, "set-1/C/a.txt");
    assert_eq!(
        damaged[0].damaged,
        vec![crate::Range::new(3072 - a_data, (4096 - a_data).min(3000))]
    );
    assert_eq!(member(&r, "set-2/D/d.bin").status, Status::Intact);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- spanning ----------------------------------------------------------------

fn spanning_media(big: &[u8]) -> (W, W, usize) {
    // Medium 1: the data of big.bin is cut at a logical block boundary,
    // then a filemark, an EOTM and a filemark (3.3.3, 8 case e).
    let mut w = W::new();
    w.block(tape_blk(1, false, false), &[]);
    w.filemark();
    w.block(sset_blk(1, 0, 1 << 2, "Spanning", 0), &[]);
    w.block(volb_blk("C:", 0), &[]);
    w.block(dirb_blk("big\0", 1, 0), &[]);
    w.cur
        .extend(file_blk("big.bin", big.len() as u64, 1, 1, 0, 0));
    w.cur
        .extend(stream_hdr(b"STAN", 0, 0, big.len() as u64, (0, 0)));
    let n1 = (FLB - w.cur.len() % FLB) + 20 * FLB;
    w.cur.extend_from_slice(&big[..n1]);
    w.filemark();
    w.block(
        dblk(b"EOTM", 1 << 16, 0, 0, (14, 1), &[0u8; 8], &[], None),
        &[],
    );
    w.filemark();
    // Medium 2: continuation blocks; the continued FILE's first event is a
    // stream header ending at the next logical block, where the rest of
    // the data starts; then one more file.
    let mut w2 = W::new();
    w2.block(tape_blk(2, true, false), &[]);
    w2.filemark();
    w2.block(sset_blk(1, 1, 1 << 2, "Spanning", 0), &[]);
    w2.block(volb_blk("C:", 1), &[]);
    w2.block(dirb_blk("big\0", 1, 1), &[]);
    let mut f = file_blk("big.bin", big.len() as u64, 1, 1, 0, 1);
    put16(&mut f, 8, (FLB - 22) as u16);
    reseal(&mut f);
    f.resize(FLB - 22, 0);
    w2.cur.extend(f);
    w2.cur
        .extend(stream_hdr(b"STAN", 0, 1, (big.len() - n1) as u64, (0, 0)));
    w2.cur.extend_from_slice(&big[n1..]);
    w2.cur.resize(w2.cur.len().div_ceil(4) * 4, 0);
    w2.spad();
    let small = data(10, 100);
    w2.block(
        file_blk("small", 100, 1, 2, 0, 0),
        &[stream(b"STAN", 0, 0, &small)],
    );
    w2.filemark();
    w2.block(eset_blk(1), &[]);
    w2.filemark();
    (w, w2, n1)
}

#[test]
fn spanning_two_media() {
    let big = data(9, 40_000);
    let small = data(10, 100);
    let (w, w2, n1) = spanning_media(&big);
    let mut p = parts(&w.files, 0);
    p.extend(parts(&w2.files, 1));
    let (r, m) = read_parts(&p);
    let b = member(&r, "set-1/C/big/big.bin");
    assert_eq!(b.status, Status::Intact, "{b:#?}\n{:#?}", r.notes);
    assert_eq!(m.files["set-1/C/big/big.bin"], big);
    assert_eq!(m.files["set-1/C/big/small"], small);
    assert_eq!(r.members.iter().filter(|m| m.kind == Kind::Dir).count(), 1);
    let info = r.mtf.as_ref().unwrap();
    assert_eq!(info.sets.len(), 1);
    assert!(info.sets[0].ended);
    assert!(info.media[0].continues && info.media[1].continuation);
    assert!(r.lost_regions.is_empty(), "{:#?}", r.lost_regions);

    // Only the first medium: the rest is missing.
    let (r, _) = read_parts(&parts(&w.files, 0));
    let b = member(&r, "set-1/C/big/big.bin");
    assert_eq!(b.status, Status::Damaged);
    assert_eq!(b.damaged, vec![crate::Range::new(n1 as u64, 40_000)]);
    assert!(
        r.notes.iter().any(|n| n.contains("--next")),
        "{:#?}",
        r.notes
    );

    // Only the second: the first part is missing.
    let (r, m) = read_parts(&parts(&w2.files, 1));
    let b = member(&r, "set-1/C/big/big.bin");
    assert_eq!(b.status, Status::Damaged, "{b:#?}");
    assert_eq!(b.damaged, vec![crate::Range::new(0, n1 as u64)]);
    assert_eq!(&m.files["set-1/C/big/big.bin"][n1..], &big[n1..]);
}

#[test]
fn spanning_media_by_path() {
    let big = data(9, 40_000);
    let (w, w2, _) = spanning_media(&big);
    let dir = tmpdir("span");
    let mut paths = Vec::new();
    for (k, m) in [&w, &w2].iter().enumerate() {
        let (v, _) = m.bkf();
        let p = dir.join(format!("medium{k}.bkf"));
        std::fs::write(&p, v).unwrap();
        paths.push(p);
    }
    let o = Options {
        mtf_next: vec![paths[1].clone()],
        ..Options::default()
    };
    let mut s = Mem::default();
    let r = read_path(&paths[0], None, &o, &mut s).unwrap();
    assert_eq!(member(&r, "set-1/C/big/big.bin").status, Status::Intact);
    assert_eq!(s.files["set-1/C/big/big.bin"], big);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- encryption, compression, sparse, corrupt objects ---------------------------

#[test]
fn encrypted_set_is_listed_not_decrypted() {
    let mut w = W::new();
    w.block(tape_blk(1, false, true), &[]);
    w.filemark();
    w.block(sset_blk(1, 1 << 17, 1 << 2, "Secret", 0), &[]);
    w.block(volb_blk("C:", 0), &[]);
    w.block(dirb_blk("\0", 1, 0), &[]);
    w.block(
        file_blk("s.doc", 500, 1, 1, 0, 0),
        &[stream(b"STAN", 0, 1 << 3, &data(1, 500))],
    );
    w.filemark();
    w.block(eset_blk(1), &[]);
    w.filemark();
    let (v, _) = w.bkf();
    let (r, m) = read_bytes(v.clone(), &[]);
    let s = member(&r, "set-1/C/s.doc");
    assert_eq!(s.status, Status::Encrypted);
    assert!(s.encrypted);
    assert!(m
        .files
        .get("set-1/C/s.doc")
        .is_none_or(|f| f.iter().all(|&b| b == 0)));
    assert!(r.mtf.as_ref().unwrap().sets[0].encrypted);
    assert!(r.notes.iter().any(|n| n.contains("never decrypted")));
    // Extraction skips it.
    let out = tmpdir("enc");
    let input = Input::from_bytes("e.bkf", v, &BadRanges::new());
    let mut x = Extractor::new(&out, ExtractOptions::default()).unwrap();
    read(&input, &Options::default(), &mut x).unwrap();
    let xr = x.finish();
    assert!(xr.written.is_empty());
    assert!(xr.skipped.iter().any(|s| s.reason.contains("encrypted")));
    let _ = std::fs::remove_dir_all(&out);
}

fn frame(stored: &[u8], usize_: u32, csize: u32, remaining: u64, seq: u8) -> Vec<u8> {
    let mut h = vec![0u8; 24];
    h[..2].copy_from_slice(b"FH");
    put64(&mut h, 4, remaining);
    put32(&mut h, 12, usize_);
    put32(&mut h, 16, csize);
    h[20] = seq;
    let c = checksum(&h[..22]);
    put16(&mut h, 22, c);
    h.extend_from_slice(stored);
    h
}

fn compressed_stan(body: &[u8]) -> Vec<u8> {
    let mut s = stream_hdr(b"STAN", 0, 1 << 4, body.len() as u64, (0, 0x0abe));
    s.extend(body);
    s.resize(s.len().div_ceil(4) * 4, 0);
    s
}

#[test]
fn compression_stored_frames_read_compressed_reported() {
    let d = data(7, 3000);
    let mut body = frame(&d[..2000], 2000, 2000, 3000, 1);
    body.extend(frame(&d[2000..], 1000, 1000, 1000, 2));
    let mut body2 = frame(&d[..2000], 2000, 2000, 3000, 1);
    body2.extend(frame(&[0x55; 300], 1000, 300, 1000, 2));
    let mut w = W::new();
    w.block(tape_blk(1, false, true), &[]);
    w.filemark();
    w.block(sset_blk(1, 1 << 2, 1 << 2, "Compressed", 0x0abe), &[]);
    w.block(volb_blk("C:", 1 << 2), &[]);
    w.block(dirb_blk("\0", 1, 1 << 2), &[]);
    w.block(
        file_blk("stored", 3000, 1, 1, 0, 1 << 2),
        &[compressed_stan(&body)],
    );
    w.block(
        file_blk("packed", 3000, 1, 2, 0, 1 << 2),
        &[compressed_stan(&body2)],
    );
    w.filemark();
    w.block(eset_blk(1), &[]);
    w.filemark();
    let (v, _) = w.bkf();
    let (r, m) = read_bytes(v, &[]);
    assert_eq!(member(&r, "set-1/C/stored").status, Status::Intact);
    assert_eq!(m.files["set-1/C/stored"], d);
    let p = member(&r, "set-1/C/packed");
    assert_eq!(p.status, Status::Unsupported);
    assert!(p.method.as_deref().unwrap().contains("LZS"));
    let set = &r.mtf.as_ref().unwrap().sets[0];
    assert!(set.compressed);
    assert_eq!(set.compression_algorithm, Some(0x0abe));
}

#[test]
fn sparse_and_corrupt_objects_and_unknown_blocks() {
    let mut w = W::new();
    w.block(tape_blk(1, false, true), &[]);
    w.filemark();
    w.block(sset_blk(1, 0, 1 << 2, "Misc", 0), &[]);
    w.block(volb_blk("C:", 0), &[]);
    w.block(dirb_blk("\0", 1, 0), &[]);
    // Sparse: 100 bytes at 0 and 50 at 100000.
    let a = data(1, 100);
    let b = data(2, 50);
    let mut f1 = 0u64.to_le_bytes().to_vec();
    f1.extend(&a);
    let mut f2 = 100_000u64.to_le_bytes().to_vec();
    f2.extend(&b);
    w.block(
        file_blk("sparse", 100_050, 1, 1, 0, 0),
        &[
            stream(b"STAN", 1 << 3, 0, &[]),
            stream(b"SPAR", 0, 0, &f1),
            stream(b"SPAR", 0, 0, &f2),
        ],
    );
    // A vendor block and a vendor stream.
    w.block(
        dblk(b"XVND", 0, 0, 9, (14, 1), &[0u8; 12], &[], None),
        &[stream(b"XDAT", 0, 0, &[7u8; 99])],
    );
    let c = data(3, 1000);
    w.block(
        file_blk("in-use", 1000, 1, 2, (1 << 16) | (1 << 18), 0),
        &[stream(b"STAN", 0, 0, &c), stream(b"QQQQ", 0, 0, &[1, 2, 3])],
    );
    let mut cf = vec![0u8; 74 - 52];
    put32(&mut cf, 0, 1 << 17);
    put64(&mut cf, 64 - 52, 600);
    put16(&mut cf, 72 - 52, 1);
    w.block(dblk(b"CFIL", 0, 0, 10, (14, 1), &cf, &[], None), &[]);
    w.filemark();
    w.block(eset_blk(1), &[]);
    w.filemark();
    let (v, _) = w.bkf();
    let (r, m) = read_bytes(v, &[]);
    let sp = member(&r, "set-1/C/sparse");
    assert_eq!(sp.status, Status::Intact, "{sp:#?}");
    assert_eq!(sp.size, 100_050);
    let got = &m.files["set-1/C/sparse"];
    assert_eq!(&got[..100], &a[..]);
    assert!(got[100..100_000].iter().all(|&x| x == 0));
    assert_eq!(&got[100_000..], &b[..]);
    let u = member(&r, "set-1/C/in-use");
    assert_eq!(u.status, Status::Damaged);
    assert_eq!(u.damaged, vec![crate::Range::new(600, 1000)]);
    assert!(u.notes.iter().any(|n| n.contains("bad sector")), "{u:#?}");
    assert!(u.notes.iter().any(|n| n.contains("in use")));
    assert!(u.notes.iter().any(|n| n.contains("QQQQ")));
    let info = r.mtf.as_ref().unwrap();
    assert_eq!(info.unknown_blocks, vec![("XVND".to_string(), 1)]);
    assert!(info.unknown_streams.iter().any(|(k, _)| k == "XDAT"));
    assert!(r.lost_regions.is_empty(), "{:#?}", r.lost_regions);
}

// ---- extraction ------------------------------------------------------------------

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-mtf-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn extract_bkf_file() {
    let s = sample(true);
    let (v, _) = s.w.bkf();
    let dir = tmpdir("extract");
    let bkf = dir.join("backup.bkf");
    std::fs::write(&bkf, &v).unwrap();
    let out = dir.join("out");
    let mut x = Extractor::new(&out, ExtractOptions::default()).unwrap();
    let r = read_path(&bkf, None, &Options::default(), &mut x).unwrap();
    let xr = x.finish();
    assert!(xr.errors.is_empty(), "{:#?}", xr.errors);
    for (p, d) in &s.files {
        let got = std::fs::read(out.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
        assert_eq!(&got, d, "{p}");
    }
    let meta = std::fs::metadata(out.join("set-1/C/a.txt")).unwrap();
    let mt = meta
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert_eq!(Some(mt), member(&r, "set-1/C/a.txt").mtime);
    // A second run does not replace anything.
    let mut x = Extractor::new(&out, ExtractOptions::default()).unwrap();
    read_path(&bkf, None, &Options::default(), &mut x).unwrap();
    let xr = x.finish();
    assert!(xr.written.is_empty());
    assert!(xr.skipped.iter().any(|s| s.reason.contains("exists")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hostile_names_stay_inside() {
    let mut w = W::new();
    w.block(tape_blk(1, false, true), &[]);
    w.filemark();
    w.block(sset_blk(1, 0, 1 << 2, "Evil", 0), &[]);
    w.block(volb_blk("..\\..\\x:", 0), &[]);
    w.block(dirb_blk("..\0..\0etc\0", 1, 0), &[]);
    w.block(
        file_blk("../passwd", 4, 1, 1, 0, 0),
        &[stream(b"STAN", 0, 0, b"root")],
    );
    w.filemark();
    let (v, _) = w.bkf();
    let (r, _) = read_bytes(v, &[]);
    for m in &r.members {
        assert!(
            crate::extract::safe_relative(&m.path).is_ok(),
            "{} is not safe",
            m.path
        );
    }
    assert_eq!(
        member(&r, "set-1/x/_/_/etc/.._passwd").status,
        Status::Intact
    );
}

// ---- hostile input -------------------------------------------------------------

fn mutate(v: &[u8], seed: u64) -> Vec<u8> {
    let r = data(seed, 64);
    let mut w = v.to_vec();
    match seed % 4 {
        0 => w.truncate((r[0] as usize * 256 + r[1] as usize) * 7 % (v.len() + 1)),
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
            w.extend(&v[..v.len().min(3000)]);
        }
    }
    w
}

/// Valid headers with hostile fields: huge stream lengths, offsets, names.
fn hostile() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (len, mfa) in [(u64::MAX, 0u16), (1 << 40, 1 << 4), (u64::MAX - 10, 1 << 1)] {
        let mut w = W::new();
        w.block(tape_blk(1, false, true), &[]);
        w.block(sset_blk(1, 0, 1 << 2, "H", 0), &[]);
        w.cur.extend(file_blk("x", u64::MAX, 1, 1, 0, 0));
        w.cur.extend(stream_hdr(b"STAN", 0, mfa, len, (0, 0)));
        w.cur.extend(vec![0x41u8; 3000]);
        w.cur.extend(stream_hdr(b"ADAT", 0, 0, len, (0, 0)));
        w.cur.extend(u32::MAX.to_le_bytes());
        w.cur.extend(stream_hdr(b"FNAM", 0, 0, len, (0, 0)));
        w.filemark();
        out.push(w.files.concat());
    }
    // A DBLK whose offsets point everywhere.
    let mut d = file_blk("y", 5, 1, 1, 0, 0);
    put16(&mut d, 8, 0xffff);
    put16(&mut d, 84, 0xffff);
    put16(&mut d, 86, 0xfff0);
    reseal(&mut d);
    out.push(d.repeat(40));
    out
}

#[test]
fn fuzz_no_panics_bounded() {
    let s = sample(true);
    let (bkf, _) = s.w.bkf();
    let tape = s.w.files.concat();
    let start = std::time::Instant::now();
    let mut o = Options::default();
    o.limits.max_members = 10_000;
    let mut fo = o.clone();
    fo.format = Some(crate::Format::Mtf);
    for (name, base) in [("f.bkf", &bkf), ("t.bin", &tape)] {
        for seed in 0..160u64 {
            let v = mutate(base, seed * 13 + name.len() as u64);
            let holes: Vec<(u64, u64)> = if seed % 3 == 0 && v.len() > 4000 {
                let a = (seed * 997) % (v.len() as u64 - 3000);
                vec![(a, a + 1 + seed % 2000)]
            } else {
                vec![]
            };
            let input = Input::from_bytes(name, v.clone(), &bad(&holes));
            let mut m = Mem::default();
            if let Ok(r) = read(&input, &fo, &mut m) {
                for mem in &r.members {
                    assert!(mem.damaged.iter().all(|x| x.end <= mem.size), "{mem:#?}");
                }
            }
            let _ = read(&input, &o, &mut NullSink);
            // As tape files, cut in three.
            let k = v.len() / 3;
            let p = parts(
                &[v[..k].to_vec(), v[k..2 * k].to_vec(), v[2 * k..].to_vec()],
                0,
            );
            let _ = read_parts(&p);
        }
    }
    for v in hostile() {
        let input = Input::from_bytes("h.bkf", v, &BadRanges::new());
        let r = read(&input, &fo, &mut Mem::default()).unwrap();
        assert!(r.members.len() < 100);
    }
    for n in [0usize, 1, 51, 52, 53, 511, 512, 4096, 70000] {
        let input = Input::from_bytes("g.bkf", data(n as u64, n), &BadRanges::new());
        let _ = read(&input, &o, &mut NullSink);
        let _ = read(&input, &fo, &mut NullSink);
    }
    assert!(
        start.elapsed().as_secs() < 120,
        "too slow: {:?}",
        start.elapsed()
    );
}

/// `DS_MTF_SAMPLE=DIR cargo test -p drivesalvage-unpack mtf_tests::write_samples`
/// writes the sample backups for trying the command line by hand.
#[test]
fn write_samples() {
    let Some(dir) = std::env::var_os("DS_MTF_SAMPLE") else {
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (v, _) = sample(true).w.bkf();
    std::fs::write(dir.join("sample.bkf"), v).unwrap();
    let big = data(9, 40_000);
    let (w, w2, _) = spanning_media(&big);
    std::fs::write(dir.join("span1.bkf"), w.bkf().0).unwrap();
    std::fs::write(dir.join("span2.bkf"), w2.bkf().0).unwrap();
}

#[test]
fn member_limit_stops() {
    let s = sample(true);
    let (v, _) = s.w.bkf();
    let input = Input::from_bytes("b.bkf", v, &BadRanges::new());
    let mut o = Options::default();
    o.limits.max_members = 3;
    let r = read(&input, &o, &mut NullSink).unwrap();
    assert_eq!(r.members.len(), 3);
    assert!(!r.complete);
}
