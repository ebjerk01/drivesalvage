// SPDX-License-Identifier: GPL-3.0-or-later
//! NTFS reader on small volumes built here, field by field, from the public
//! format documentation (so these tests run everywhere, without ntfs-3g):
//! listing, extraction, a compressed unit, deleted files rated against
//! $Bitmap, files named from an index when their record is unrescued,
//! orphans, the backup boot sector, and a mutation fuzz of the whole volume.

use std::io::Cursor;

use drivesalvage_discfs::{
    read_entry_data, BadRanges, ByteRange, DiscImage, Entry, EntryKind, Recovery, Status,
};
use drivesalvage_diskfs::{analyze_volume, ntfs, FsOptions, FsReport};

const CL: usize = 4096;
const RS: usize = 1024;
const CLUSTERS: usize = 4096; // 16 MiB
const MFT_LCN: usize = 4;
const MFT_RECORDS: usize = 64;
const MFT2_LCN: usize = 700;
const MIRR_LCN: usize = 2;
const BITMAP_LCN: usize = 20;
const TIME: u64 = 133_500_000_000_000_000; // 2024-01-17T21:20:00Z

fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn pad8(v: &mut Vec<u8>) {
    while !v.len().is_multiple_of(8) {
        v.push(0);
    }
}

fn mref(num: u64, seq: u16) -> u64 {
    num | (u64::from(seq) << 48)
}

/// A $FILE_NAME value.
fn file_name(parent: u64, name: &str, size: u64, dir: bool, ns: u8) -> Vec<u8> {
    let mut v = vec![0u8; 0x42];
    v[0..8].copy_from_slice(&parent.to_le_bytes());
    for t in 0..4 {
        v[8 + 8 * t..16 + 8 * t].copy_from_slice(&TIME.to_le_bytes());
    }
    v[0x28..0x30].copy_from_slice(&size.to_le_bytes());
    v[0x30..0x38].copy_from_slice(&size.to_le_bytes());
    let flags: u32 = if dir { 0x1000_0000 } else { 0x20 };
    v[0x38..0x3C].copy_from_slice(&flags.to_le_bytes());
    v[0x40] = name.encode_utf16().count() as u8;
    v[0x41] = ns;
    v.extend(utf16(name));
    v
}

fn std_info(flags: u32) -> Vec<u8> {
    let mut v = vec![0u8; 72];
    for t in 0..4 {
        v[8 * t..8 * t + 8].copy_from_slice(&TIME.to_le_bytes());
    }
    v[0x20..0x24].copy_from_slice(&flags.to_le_bytes());
    v
}

fn resident(ty: u32, name: &str, value: &[u8], id: u16) -> Vec<u8> {
    let n = utf16(name);
    let voff = (0x18 + n.len()).next_multiple_of(8);
    let mut a = vec![0u8; voff];
    a[0..4].copy_from_slice(&ty.to_le_bytes());
    a[9] = (n.len() / 2) as u8;
    a[0x0A..0x0C].copy_from_slice(&0x18u16.to_le_bytes());
    a[0x0E..0x10].copy_from_slice(&id.to_le_bytes());
    a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
    a[0x14..0x16].copy_from_slice(&(voff as u16).to_le_bytes());
    a[0x18..0x18 + n.len()].copy_from_slice(&n);
    a.extend_from_slice(value);
    pad8(&mut a);
    let len = a.len() as u32;
    a[4..8].copy_from_slice(&len.to_le_bytes());
    a
}

/// Mapping pairs for runs `(lcn or None for sparse, clusters)`.
fn runlist(runs: &[(Option<u64>, u64)]) -> Vec<u8> {
    fn bytes_u(v: u64) -> Vec<u8> {
        let mut b = v.to_le_bytes().to_vec();
        while b.len() > 1 && b[b.len() - 1] == 0 {
            b.pop();
        }
        b
    }
    fn bytes_i(v: i64) -> Vec<u8> {
        let mut b = v.to_le_bytes().to_vec();
        while b.len() > 1 {
            let last = b[b.len() - 1];
            let prev = b[b.len() - 2];
            if (last == 0 && prev & 0x80 == 0) || (last == 0xFF && prev & 0x80 != 0) {
                b.pop();
            } else {
                break;
            }
        }
        b
    }
    let mut out = Vec::new();
    let mut prev = 0i64;
    for &(lcn, len) in runs {
        let l = bytes_u(len);
        let o = match lcn {
            Some(c) => {
                let d = bytes_i(c as i64 - prev);
                prev = c as i64;
                d
            }
            None => Vec::new(),
        };
        out.push((o.len() as u8) << 4 | l.len() as u8);
        out.extend(l);
        out.extend(o);
    }
    out.push(0);
    out
}

fn nonresident(
    ty: u32,
    name: &str,
    runs: &[(Option<u64>, u64)],
    size: u64,
    flags: u16,
    comp: u8,
    id: u16,
) -> Vec<u8> {
    let n = utf16(name);
    let hdr = if comp != 0 { 0x48 } else { 0x40 };
    let mp = (hdr + n.len()).next_multiple_of(8);
    let clusters: u64 = runs.iter().map(|r| r.1).sum();
    let mut a = vec![0u8; mp];
    a[0..4].copy_from_slice(&ty.to_le_bytes());
    a[8] = 1;
    a[9] = (n.len() / 2) as u8;
    a[0x0A..0x0C].copy_from_slice(&(hdr as u16).to_le_bytes());
    a[0x0C..0x0E].copy_from_slice(&flags.to_le_bytes());
    a[0x0E..0x10].copy_from_slice(&id.to_le_bytes());
    a[0x18..0x20].copy_from_slice(&clusters.saturating_sub(1).to_le_bytes());
    a[0x20..0x22].copy_from_slice(&(mp as u16).to_le_bytes());
    a[0x22] = comp;
    a[0x28..0x30].copy_from_slice(&(clusters * CL as u64).to_le_bytes());
    a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
    a[0x38..0x40].copy_from_slice(&size.to_le_bytes());
    a[hdr..hdr + n.len()].copy_from_slice(&n);
    a.extend(runlist(runs));
    pad8(&mut a);
    let len = a.len() as u32;
    a[4..8].copy_from_slice(&len.to_le_bytes());
    a
}

/// A $INDEX_ROOT value listing `entries` (reference, $FILE_NAME value).
fn index_root(entries: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let mut es = Vec::new();
    for (r, key) in entries {
        let len = (0x10 + key.len()).next_multiple_of(8);
        let mut e = vec![0u8; 0x10];
        e[0..8].copy_from_slice(&r.to_le_bytes());
        e[8..10].copy_from_slice(&(len as u16).to_le_bytes());
        e[10..12].copy_from_slice(&(key.len() as u16).to_le_bytes());
        e.extend_from_slice(key);
        e.resize(len, 0);
        es.extend(e);
    }
    let mut last = vec![0u8; 0x10];
    last[8] = 0x10;
    last[12] = 2;
    es.extend(last);
    let mut v = vec![0u8; 0x20];
    v[0..4].copy_from_slice(&0x30u32.to_le_bytes());
    v[4..8].copy_from_slice(&1u32.to_le_bytes());
    v[8..12].copy_from_slice(&(CL as u32).to_le_bytes());
    v[12] = 1;
    v[0x10..0x14].copy_from_slice(&0x10u32.to_le_bytes());
    let total = (0x10 + es.len()) as u32;
    v[0x14..0x18].copy_from_slice(&total.to_le_bytes());
    v[0x18..0x1C].copy_from_slice(&total.to_le_bytes());
    v.extend(es);
    v
}

/// A whole record with fixups applied.
fn record(num: u32, seq: u16, flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
    let mut r = vec![0u8; RS];
    r[0..4].copy_from_slice(b"FILE");
    r[4..6].copy_from_slice(&0x30u16.to_le_bytes());
    r[6..8].copy_from_slice(&3u16.to_le_bytes());
    r[0x10..0x12].copy_from_slice(&seq.to_le_bytes());
    r[0x12..0x14].copy_from_slice(&1u16.to_le_bytes());
    r[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
    r[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
    r[0x1C..0x20].copy_from_slice(&(RS as u32).to_le_bytes());
    r[0x20..0x28].copy_from_slice(&base.to_le_bytes());
    r[0x2C..0x30].copy_from_slice(&num.to_le_bytes());
    let mut p = 0x38;
    for a in attrs {
        r[p..p + a.len()].copy_from_slice(a);
        p += a.len();
    }
    r[p..p + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    let used = (p + 8) as u32;
    r[0x18..0x1C].copy_from_slice(&used.to_le_bytes());
    // Fixups: USN 1; the real stride ends go into the array.
    r[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
    for i in 0..2 {
        let e = (i + 1) * 512 - 2;
        let (a, b) = (r[e], r[e + 1]);
        r[0x32 + 2 * i] = a;
        r[0x33 + 2 * i] = b;
        r[e..e + 2].copy_from_slice(&1u16.to_le_bytes());
    }
    r
}

/// A compression unit's worth of LZNT1: 16 chunks, each "ABC" plus a copy
/// token repeating it to 4096 bytes ([MS-XCA] 2.5 token layout).
fn lznt1_unit() -> (Vec<u8>, Vec<u8>) {
    let tok: u16 = (2 << 12) | (4093 - 3);
    let mut c = Vec::new();
    let mut plain = Vec::new();
    for _ in 0..16 {
        c.extend([0x05, 0xB0, 0x08, b'A', b'B', b'C']);
        c.extend(tok.to_le_bytes());
        plain.extend(b"ABC".iter().cycle().take(4096));
    }
    (c, plain)
}

struct Synth {
    img: Vec<u8>,
    /// Path -> content of every live file.
    files: Vec<(&'static str, Vec<u8>)>,
}

fn put(img: &mut [u8], lcn: usize, data: &[u8]) {
    img[lcn * CL..lcn * CL + data.len()].copy_from_slice(data);
}

fn build() -> Synth {
    let mut img = vec![0u8; CLUSTERS * CL];
    let mut used = vec![false; CLUSTERS];
    fn alloc(used: &mut [bool], a: usize, n: usize) {
        used[a..a + n].iter_mut().for_each(|u| *u = true);
    }
    // Boot sector and its backup in the last sector.
    let mut b = vec![0u8; 512];
    b[3..11].copy_from_slice(b"NTFS    ");
    b[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
    b[0x0D] = 8;
    let total = (CLUSTERS * CL / 512 - 1) as u64;
    b[0x28..0x30].copy_from_slice(&total.to_le_bytes());
    b[0x30..0x38].copy_from_slice(&(MFT_LCN as u64).to_le_bytes());
    b[0x38..0x40].copy_from_slice(&(MIRR_LCN as u64).to_le_bytes());
    b[0x40] = 0xF6;
    b[0x44] = 1;
    b[0x48..0x50].copy_from_slice(&0xABCD_1234_5678_9ABCu64.to_le_bytes());
    b[0x1FE] = 0x55;
    b[0x1FF] = 0xAA;
    img[..512].copy_from_slice(&b);
    let last = img.len() - 512;
    img[last..].copy_from_slice(&b);
    alloc(&mut used, 0, 1);
    alloc(&mut used, CLUSTERS - 1, 1);

    let root = mref(5, 5);
    let photos = mref(16, 1);
    let mut recs: Vec<(usize, Vec<u8>)> = Vec::new();
    let si = |f: u32| resident(0x10, "", &std_info(f), 0);
    let fname = |p: u64, n: &str, s: u64, d: bool| resident(0x30, "", &file_name(p, n, s, d, 3), 1);
    let mut files: Vec<(&'static str, Vec<u8>)> = Vec::new();
    // Metafiles. The MFT is in two fragments: records 0-63 at MFT_LCN, 64-127
    // at MFT2_LCN; the second fragment's run is in extension record 15,
    // which $MFT's attribute list names.
    let mft_size = (2 * MFT_RECORDS * RS) as u64;
    let set64 =
        |a: &mut Vec<u8>, off: usize, v: u64| a[off..off + 8].copy_from_slice(&v.to_le_bytes());
    let mut frag0 = nonresident(0x80, "", &[(Some(MFT_LCN as u64), 16)], mft_size, 0, 0, 2);
    set64(&mut frag0, 0x28, 32 * CL as u64);
    let mut frag1 = nonresident(0x80, "", &[(Some(MFT2_LCN as u64), 16)], mft_size, 0, 0, 0);
    set64(&mut frag1, 0x10, 16);
    set64(&mut frag1, 0x18, 31);
    let mut al = Vec::new();
    for (t, vcn, rec) in [
        (0x10u32, 0u64, 0u64),
        (0x30, 0, 0),
        (0x80, 0, 0),
        (0x80, 16, 15),
    ] {
        let mut e = vec![0u8; 0x20];
        e[0..4].copy_from_slice(&t.to_le_bytes());
        e[4..6].copy_from_slice(&0x20u16.to_le_bytes());
        e[7] = 0x1A;
        e[8..16].copy_from_slice(&vcn.to_le_bytes());
        e[16..24].copy_from_slice(&mref(rec, 1).to_le_bytes());
        al.extend(e);
    }
    recs.push((
        0,
        record(
            0,
            1,
            1,
            0,
            &[
                si(6),
                resident(0x20, "", &al, 5),
                fname(root, "$MFT", mft_size, false),
                frag0,
            ],
        ),
    ));
    recs.push((15, record(15, 1, 1, mref(0, 1), &[frag1])));
    alloc(&mut used, MFT_LCN, 16);
    alloc(&mut used, MFT2_LCN, 16);
    // 64, in the second fragment.
    recs.push((
        64,
        record(
            64,
            1,
            1,
            0,
            &[
                si(0x20),
                fname(root, "second-fragment.txt", 7, false),
                resident(0x80, "", b"second\n", 2),
            ],
        ),
    ));
    files.push(("/second-fragment.txt", b"second\n".to_vec()));
    recs.push((
        1,
        record(
            1,
            1,
            1,
            0,
            &[
                si(6),
                fname(root, "$MFTMirr", 4096, false),
                nonresident(0x80, "", &[(Some(MIRR_LCN as u64), 1)], 4096, 0, 0, 2),
            ],
        ),
    ));
    alloc(&mut used, MIRR_LCN, 1);
    let mut volinfo = vec![0u8; 12];
    volinfo[8] = 3;
    volinfo[9] = 1;
    recs.push((
        3,
        record(
            3,
            3,
            1,
            0,
            &[
                si(6),
                fname(root, "$Volume", 0, false),
                resident(0x60, "", &utf16("Synth"), 2),
                resident(0x70, "", &volinfo, 3),
            ],
        ),
    ));
    recs.push((
        5,
        record(
            5,
            5,
            3,
            0,
            &[
                si(6),
                fname(root, ".", 0, true),
                resident(0x90, "$I30", &index_root(&[]), 2),
            ],
        ),
    ));
    let bitmap_bytes = (CLUSTERS / 8) as u64;
    recs.push((
        6,
        record(
            6,
            6,
            1,
            0,
            &[
                si(6),
                fname(root, "$Bitmap", bitmap_bytes, false),
                nonresident(
                    0x80,
                    "",
                    &[(Some(BITMAP_LCN as u64), 1)],
                    bitmap_bytes,
                    0,
                    0,
                    2,
                ),
            ],
        ),
    ));
    alloc(&mut used, BITMAP_LCN, 1);

    // 17: a fragmented file in /Photos (two runs, the second backwards).
    let a = noise(1, 3 * CL + 777);
    put(&mut img, 100, &a[..2 * CL]);
    put(&mut img, 50, &a[2 * CL..]);
    alloc(&mut used, 100, 2);
    alloc(&mut used, 50, 2);
    let a_rec = record(
        17,
        1,
        1,
        0,
        &[
            si(0x20),
            fname(photos, "a.jpg", a.len() as u64, false),
            nonresident(
                0x80,
                "",
                &[(Some(100), 2), (Some(50), 2)],
                a.len() as u64,
                0,
                0,
                2,
            ),
        ],
    );
    recs.push((17, a_rec));
    files.push(("/Photos/a.jpg", a.clone()));
    // 16: /Photos, whose index names a.jpg (used when record 17 is lost).
    let idx = index_root(&[(
        mref(17, 1),
        file_name(photos, "a.jpg", a.len() as u64, false, 3),
    )]);
    recs.push((
        16,
        record(
            16,
            1,
            3,
            0,
            &[
                si(0x10),
                fname(root, "Photos", 0, true),
                resident(0x90, "$I30", &idx, 2),
            ],
        ),
    ));
    // 18: a resident file with a DOS name too, and an alternate data stream.
    let small = b"hello from a resident file\n".to_vec();
    recs.push((
        18,
        record(
            18,
            1,
            1,
            0,
            &[
                si(0x20),
                resident(
                    0x30,
                    "",
                    &file_name(root, "Small text file.txt", 0, false, 1),
                    1,
                ),
                resident(0x30, "", &file_name(root, "SMALLT~1.TXT", 0, false, 2), 2),
                resident(0x80, "", &small, 3),
                resident(0x80, "Zone.Identifier", b"[ZoneTransfer]", 4),
            ],
        ),
    ));
    files.push(("/Small text file.txt", small));
    files.push((
        "/Small text file.txt:Zone.Identifier",
        b"[ZoneTransfer]".to_vec(),
    ));
    // 19: a compressed file: unit 0 compressed into one cluster, unit 1
    // stored whole, unit 2 sparse (zeros), a short tail.
    let (c, plain) = lznt1_unit();
    put(&mut img, 200, &c);
    let raw = noise(9, 16 * CL);
    put(&mut img, 300, &raw);
    alloc(&mut used, 200, 1);
    alloc(&mut used, 300, 16);
    let size = (3 * 16 * CL + 1000) as u64;
    let mut cdata = plain.clone();
    cdata.extend(&raw);
    cdata.resize(size as usize, 0);
    recs.push((
        19,
        record(
            19,
            1,
            1,
            0,
            &[
                si(0x820),
                fname(root, "packed.txt", size, false),
                nonresident(
                    0x80,
                    "",
                    &[(Some(200), 1), (None, 15), (Some(300), 16), (None, 32)],
                    size,
                    1,
                    4,
                    2,
                ),
            ],
        ),
    ));
    files.push(("/packed.txt", cdata));
    // 20: a symbolic link.
    let mut rp = vec![0u8; 8];
    rp[0..4].copy_from_slice(&0xA000_000Cu32.to_le_bytes());
    let target = utf16("C:\\Users\\x");
    let mut body = vec![0u8; 12];
    body[2..4].copy_from_slice(&(target.len() as u16).to_le_bytes());
    body[6..8].copy_from_slice(&(target.len() as u16).to_le_bytes());
    body.extend(&target);
    body.extend(&target);
    body[4..6].copy_from_slice(&(target.len() as u16).to_le_bytes());
    rp[4..6].copy_from_slice(&(body.len() as u16).to_le_bytes());
    rp.extend(body);
    recs.push((
        20,
        record(
            20,
            1,
            1,
            0,
            &[
                si(0x420),
                fname(root, "link", 0, false),
                resident(0xC0, "", &rp, 2),
            ],
        ),
    ));
    // 21: an orphan (its parent, record 40, was never written).
    recs.push((
        21,
        record(
            21,
            1,
            1,
            0,
            &[
                si(0x20),
                fname(mref(40, 1), "lost.txt", 3, false),
                resident(0x80, "", b"abc", 2),
            ],
        ),
    ));
    files.push(("/$Orphans/lost.txt", b"abc".to_vec()));
    // Deleted: 22 with free clusters (Good), 23 whose clusters were reused
    // (Poor), 24 half reused (Partial), 25 resident (Good).
    let d = noise(22, 2 * CL);
    put(&mut img, 400, &d);
    recs.push((
        22,
        record(
            22,
            2,
            0,
            0,
            &[
                si(0x20),
                fname(photos, "old.jpg", d.len() as u64, false),
                nonresident(0x80, "", &[(Some(400), 2)], d.len() as u64, 0, 0, 2),
            ],
        ),
    ));
    recs.push((
        23,
        record(
            23,
            2,
            0,
            0,
            &[
                si(0x20),
                fname(photos, "gone.jpg", 8192, false),
                nonresident(0x80, "", &[(Some(500), 2)], 8192, 0, 0, 2),
            ],
        ),
    ));
    alloc(&mut used, 500, 2);
    recs.push((
        24,
        record(
            24,
            2,
            0,
            0,
            &[
                si(0x20),
                fname(root, "half.jpg", 8192, false),
                nonresident(0x80, "", &[(Some(600), 2)], 8192, 0, 0, 2),
            ],
        ),
    ));
    alloc(&mut used, 601, 1);
    recs.push((
        25,
        record(
            25,
            2,
            0,
            0,
            &[
                si(0x20),
                fname(root, "note.txt", 4, false),
                resident(0x80, "", b"note", 2),
            ],
        ),
    ));

    // 26: an EFS-encrypted file (listed, not decrypted).
    put(&mut img, 800, &noise(26, 5000));
    alloc(&mut used, 800, 2);
    recs.push((
        26,
        record(
            26,
            1,
            1,
            0,
            &[
                si(0x4020),
                fname(root, "secret.docx", 5000, false),
                nonresident(0x80, "", &[(Some(800), 2)], 5000, 0, 0, 2),
            ],
        ),
    ));
    for (n, r) in &recs {
        let off = if *n < MFT_RECORDS {
            MFT_LCN * CL + n * RS
        } else {
            MFT2_LCN * CL + (n - MFT_RECORDS) * RS
        };
        img[off..off + RS].copy_from_slice(r);
        if *n < 4 {
            let off = MIRR_LCN * CL + n * RS;
            img[off..off + RS].copy_from_slice(r);
        }
    }
    alloc(&mut used, 0, 32);
    let mut bm = vec![0u8; CLUSTERS / 8];
    for (c, u) in used.iter().enumerate() {
        if *u {
            bm[c / 8] |= 1 << (c % 8);
        }
    }
    put(&mut img, BITMAP_LCN, &bm);
    files.sort();
    Synth { img, files }
}

fn analyze(img: &[u8], bad: BadRanges) -> FsReport {
    let mut d = DiscImage::new(Cursor::new(img.to_vec()), 0, bad).unwrap();
    analyze_volume(&mut d, FsOptions { deleted: true }).unwrap()
}

fn data(img: &[u8], e: &Entry) -> Vec<u8> {
    let mut d = DiscImage::new(Cursor::new(img.to_vec()), 0, BadRanges::new()).unwrap();
    read_entry_data(&mut d, e, 1 << 30).unwrap()
}

fn find<'a>(v: &'a [Entry], p: &str) -> &'a Entry {
    v.iter().find(|e| e.path == p).unwrap_or_else(|| {
        panic!(
            "{p} missing from {:?}",
            v.iter().map(|e| &e.path).collect::<Vec<_>>()
        )
    })
}

#[test]
fn lists_and_reads_everything() {
    let s = build();
    let r = analyze(&s.img, BadRanges::new());
    assert_eq!(r.label.as_deref(), Some("Synth"));
    assert_eq!(r.id.as_deref(), Some("5678-9ABC"));
    assert_eq!(r.cluster_bytes, 4096);
    let files: Vec<&Entry> = r
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .collect();
    assert_eq!(files.len(), s.files.len() + 1, "{:#?}", r.entries);
    for (p, want) in &s.files {
        let e = find(&r.entries, p);
        assert_eq!(e.status, Status::Intact, "{p}");
        assert_eq!(e.size, Some(want.len() as u64), "{p}");
        assert!(data(&s.img, e) == *want, "{p} content");
        assert_eq!(e.mtime.as_deref(), Some("2024-01-17T21:20:00Z"), "{p}");
    }
    assert_eq!(find(&r.entries, "/Photos").kind, EntryKind::Directory);
    let l = find(&r.entries, "/link");
    assert_eq!(l.kind, EntryKind::Symlink);
    assert!(l.notes.iter().any(|n| n.contains("C:\\Users\\x")));
    assert!(find(&r.entries, "/$Orphans/lost.txt").reconstructed);
    assert!(find(&r.entries, "/packed.txt")
        .notes
        .iter()
        .any(|n| n.contains("LZNT1")));
    // The DOS name is not listed separately.
    assert!(!r.entries.iter().any(|e| e.path.contains("SMALLT~1")));
    // Deleted files and their ratings.
    let rate = |p: &str| find(&r.deleted, p).recovery;
    assert_eq!(rate("/Photos/old.jpg"), Some(Recovery::Good));
    assert_eq!(rate("/Photos/gone.jpg"), Some(Recovery::Poor));
    assert_eq!(rate("/half.jpg"), Some(Recovery::Partial));
    assert_eq!(rate("/note.txt"), Some(Recovery::Good));
    assert!(data(&s.img, find(&r.deleted, "/Photos/old.jpg")) == noise(22, 2 * CL));
    assert!(data(&s.img, find(&r.deleted, "/note.txt")) == b"note");
    assert!(r.deleted.iter().all(|e| e.deleted));
    let efs = find(&r.entries, "/secret.docx");
    assert!(efs.is_unknown() && efs.notes.iter().any(|n| n.contains("EFS")));
}

#[test]
fn lost_record_is_named_from_the_index() {
    let s = build();
    let pos = (MFT_LCN * CL + 17 * RS) as u64;
    let r = analyze(
        &s.img,
        BadRanges::from_ranges([ByteRange::new(pos, pos + 512)]),
    );
    let e = find(&r.entries, "/Photos/a.jpg");
    assert!(e.is_unknown() && e.reconstructed);
    assert_eq!(e.size, Some((3 * CL + 777) as u64));
    assert!(r.details["unreadable_mft_records"] == "1");
    assert_eq!(find(&r.entries, "/packed.txt").status, Status::Intact);
}

#[test]
fn damaged_compression_unit_and_data() {
    let s = build();
    // The compressed cluster of unit 0, and one sector of the stored unit 1.
    let bad = BadRanges::from_ranges([
        ByteRange::new(200 * CL as u64, 200 * CL as u64 + 10),
        ByteRange::new(300 * CL as u64 + 1024, 300 * CL as u64 + 1536),
    ]);
    let r = analyze(&s.img, bad);
    let e = find(&r.entries, "/packed.txt");
    let unit = (16 * CL) as u64;
    match &e.status {
        Status::Damaged {
            bad_byte_ranges, ..
        } => assert_eq!(
            bad_byte_ranges,
            &vec![
                ByteRange::new(0, unit),
                ByteRange::new(unit + 1024, unit + 1536)
            ]
        ),
        s => panic!("{s:?}"),
    }
}

#[test]
fn backup_boot_sector_and_mirror() {
    let s = build();
    let mut img = s.img.clone();
    img[..512].fill(0);
    let mft = (MFT_LCN * CL) as u64;
    let bad = BadRanges::from_ranges([ByteRange::new(0, 512), ByteRange::new(mft, mft + 1024)]);
    let mut d = DiscImage::new(Cursor::new(img.clone()), 0, bad.clone()).unwrap();
    assert!(ntfs::probe(&mut d));
    let r = analyze(&img, bad);
    assert!(r.details["boot_sector"].starts_with("backup"));
    assert!(r.issues.iter().any(|i| i.message.contains("$MFTMirr")));
    assert_eq!(find(&r.entries, "/Photos/a.jpg").status, Status::Intact);
    // The backup is also found when the image runs past the volume.
    let mut longer = img.clone();
    longer.extend(vec![0u8; 3 << 20]);
    let bad = BadRanges::from_ranges([ByteRange::new(0, 512)]);
    let r = analyze(&longer, bad);
    assert!(r.details["boot_sector"].starts_with("backup"));
    // Readable but not NTFS: no.
    let mut d = DiscImage::new(Cursor::new(vec![0u8; 1 << 20]), 0, BadRanges::new()).unwrap();
    assert!(!ntfs::probe(&mut d));
}

#[test]
fn mft_rebuilt_by_scanning() {
    let s = build();
    let mft = (MFT_LCN * CL) as u64;
    let mirr = (MIRR_LCN * CL) as u64;
    let bad = BadRanges::from_ranges([
        ByteRange::new(mft, mft + 1024),
        ByteRange::new(mirr, mirr + 4096),
    ]);
    let r = analyze(&s.img, bad);
    for (p, want) in &s.files {
        let e = find(&r.entries, p);
        assert!(e.reconstructed, "{p}");
        assert!(data(&s.img, e) == *want, "{p}");
    }
}

#[test]
fn mutated_volumes_never_panic() {
    let s = build();
    let t = std::time::Instant::now();
    let mut analyzed = 0;
    for i in 0..1500u64 {
        let mut img = s.img.clone();
        let n = noise(i, 96);
        // Corrupt the boot sector, the MFT and the bitmap.
        for k in 0..24 {
            let r =
                u64::from(n[k * 4]) | u64::from(n[k * 4 + 1]) << 8 | u64::from(n[k * 4 + 2]) << 16;
            let off = match k % 4 {
                0 if i % 4 == 0 => (r % 512) as usize,
                3 => BITMAP_LCN * CL + (r % 512) as usize,
                _ => MFT_LCN * CL + (r % (MFT_RECORDS * RS) as u64) as usize,
            };
            img[off] ^= n[k * 4 + 3] | 1;
        }
        if i % 2 == 1 {
            // Smash size and count fields: large values at aligned offsets
            // of the records (attribute lengths, run lists, sizes).
            let big = noise(i + 5000, 64);
            for k in 0..6 {
                let r = usize::from(big[k * 8]) | usize::from(big[k * 8 + 1]) << 8;
                let off = MFT_LCN * CL + (r * 8) % (MFT_RECORDS * RS);
                let v: u64 = if k % 2 == 0 {
                    u64::MAX >> (big[k * 8 + 2] % 40)
                } else {
                    u64::from(big[k * 8 + 3]) << 32
                };
                img[off..off + 8].copy_from_slice(&v.to_le_bytes());
            }
            // And now and then the boot sector's sizes.
            if i % 10 == 1 {
                img[0x28..0x30].copy_from_slice(&(u64::MAX >> (i % 30)).to_le_bytes());
            }
        }
        let mut d = DiscImage::new(Cursor::new(img), 0, BadRanges::new()).unwrap();
        if ntfs::probe(&mut d) {
            analyzed += 1;
            if std::env::var_os("DS_FUZZ_TRACE").is_some() {
                eprintln!("iteration {i}");
            }
            let r = ntfs::analyze(&mut d, FsOptions { deleted: true });
            for e in r
                .entries
                .iter()
                .chain(&r.deleted)
                .filter(|e| e.kind == EntryKind::File)
                .take(5)
            {
                if e.size.unwrap_or(0) < (64 << 20) {
                    let _ = read_entry_data(&mut d, e, 64 << 20);
                }
            }
        }
    }
    assert!(analyzed > 1000, "{analyzed}");
    assert!(t.elapsed().as_secs() < 240, "too slow: {:?}", t.elapsed());
}

#[test]
fn mft_extension_record_lost() {
    let s = build();
    let r = analyze(&s.img, BadRanges::new());
    assert_eq!(r.details["mft_records"], "128");
    // Without extension record 15 the MFT's second fragment is unknown; its
    // records are found by scanning.
    let pos = (MFT_LCN * CL + 15 * RS) as u64;
    let r = analyze(
        &s.img,
        BadRanges::from_ranges([ByteRange::new(pos, pos + 512)]),
    );
    assert!(
        r.issues
            .iter()
            .any(|i| i.message.contains("extension record 15")),
        "{:#?}",
        r.issues
    );
    let e = find(&r.entries, "/second-fragment.txt");
    assert!(e.reconstructed);
    assert!(data(&s.img, e) == b"second\n");
    assert_eq!(find(&r.entries, "/Photos/a.jpg").status, Status::Intact);
}
