// SPDX-License-Identifier: GPL-3.0-or-later
// Tests of the partition table reader and the lost partition search.

use std::io::{Cursor, Read, Seek, SeekFrom};

use drivesalvage_discfs::{BadRanges, ByteRange, DiscImage};

use super::*;
use crate::fat::testimg::{noise, FatImage};

const BASIC: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
const LINUX: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

fn guid_bytes(s: &str) -> [u8; 16] {
    let h: String = s.chars().filter(|c| *c != '-').collect();
    let raw: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&[raw[3], raw[2], raw[1], raw[0]]);
    b[4..6].copy_from_slice(&[raw[5], raw[4]]);
    b[6..8].copy_from_slice(&[raw[7], raw[6]]);
    b[8..].copy_from_slice(&raw[8..]);
    b
}

fn open(data: Vec<u8>) -> DiscImage<Cursor<Vec<u8>>> {
    DiscImage::new(Cursor::new(data), 0, BadRanges::new()).unwrap()
}

fn fat_volume(kind: FsKind, sectors: u64, seed: u64) -> Vec<u8> {
    let mut f = FatImage::new(kind, sectors, 1);
    let r = f.root();
    f.file(r, "hello.txt", &noise(seed, 3000));
    f.finish()
}

fn mbr_entry(s: &mut [u8], i: usize, status: u8, t: u8, lba: u32, n: u32) {
    let e = 446 + 16 * i;
    s[e] = status;
    s[e + 4] = t;
    s[e + 8..e + 12].copy_from_slice(&lba.to_le_bytes());
    s[e + 12..e + 16].copy_from_slice(&n.to_le_bytes());
    s[510] = 0x55;
    s[511] = 0xAA;
}

/// A disk with two primary partitions and an extended one holding two
/// logical partitions: FAT16 at 2048, FAT12 at 63+16065 (old cylinder
/// alignment), logical FAT32 and FAT16 (MiB-aligned).
const EXT: u64 = 30_720;
const EBR2: u64 = 174_080;

fn mbr_disk() -> (Vec<u8>, Vec<(u64, u64)>) {
    let total = 2048 + 300_000;
    let mut d = vec![0u8; total as usize * 512];
    let v1 = fat_volume(FsKind::Fat16, 12_000, 1);
    let v2 = fat_volume(FsKind::Fat12, 4000, 2);
    let v5 = fat_volume(FsKind::Fat32, 140_000, 3);
    let v6 = fat_volume(FsKind::Fat16, 12_000, 4);
    let p1 = 2048u64;
    let p2 = 16065 + 63;
    let ext = EXT;
    let p5 = ext + 2048;
    let ebr2 = EBR2;
    let p6 = ebr2 + 2048;
    let put = |d: &mut Vec<u8>, lba: u64, v: &[u8]| {
        let o = (lba * 512) as usize;
        d[o..o + v.len()].copy_from_slice(v);
    };
    put(&mut d, p1, &v1);
    put(&mut d, p2, &v2);
    put(&mut d, p5, &v5);
    put(&mut d, p6, &v6);
    let mut s0 = [0u8; 512];
    mbr_entry(&mut s0, 0, 0x80, 0x06, p1 as u32, 12_000);
    mbr_entry(&mut s0, 1, 0, 0x01, p2 as u32, 4000);
    mbr_entry(&mut s0, 2, 0, 0x0F, ext as u32, (total - ext) as u32);
    s0[440..444].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    d[..512].copy_from_slice(&s0);
    let mut e1 = [0u8; 512];
    mbr_entry(&mut e1, 0, 0, 0x0C, 2048, 140_000);
    mbr_entry(&mut e1, 1, 0, 0x05, (ebr2 - ext) as u32, 14_048);
    put(&mut d, ext, &e1);
    let mut e2 = [0u8; 512];
    mbr_entry(&mut e2, 0, 0, 0x06, 2048, 12_000);
    put(&mut d, ebr2, &e2);
    (
        d,
        vec![(p1, 12_000), (p2, 4000), (p5, 140_000), (p6, 12_000)],
    )
}

#[test]
fn mbr_with_logical_partitions() {
    let (d, want) = mbr_disk();
    let mut img = open(d);
    let t = read(&mut img);
    assert_eq!(t.scheme, "mbr");
    assert_eq!(t.disk_id.as_deref(), Some("DEADBEEF"));
    let got: Vec<(u32, u64, u64)> = t
        .partitions
        .iter()
        .map(|p| (p.number, p.offset / 512, p.length / 512))
        .collect();
    assert_eq!(
        got,
        vec![
            (1, want[0].0, want[0].1),
            (2, want[1].0, want[1].1),
            (5, want[2].0, want[2].1),
            (6, want[3].0, want[3].1)
        ]
    );
    let fs: Vec<Option<FsKind>> = t.partitions.iter().map(|p| p.fs).collect();
    assert_eq!(
        fs,
        vec![
            Some(FsKind::Fat16),
            Some(FsKind::Fat12),
            Some(FsKind::Fat32),
            Some(FsKind::Fat16)
        ]
    );
    assert!(t.partitions[0].bootable);
    assert!(t.partitions[2].logical);
    assert_eq!(t.partitions[2].type_name.as_deref(), Some("FAT32 (LBA)"));
    // Each volume reads in place.
    let p = t.partitions[2].clone();
    let mut v = volume(&mut img, p.offset, p.length).unwrap();
    let r = crate::analyze_volume(&mut v, crate::FsOptions::default()).unwrap();
    assert_eq!(r.summary.intact_files, 1);
    assert!(t.issues.is_empty(), "{:?}", t.issues);
}

#[test]
fn extended_chain_loops_terminate() {
    let (mut d, _) = mbr_disk();
    // The second EBR points to itself.
    let e = EBR2 as usize * 512 + 446 + 16;
    d[e + 4] = 0x05;
    d[e + 8..e + 12].copy_from_slice(&((EBR2 - EXT) as u32).to_le_bytes());
    let mut img = open(d);
    let t = read(&mut img);
    assert_eq!(t.partitions.len(), 4);
    assert!(
        t.issues.iter().any(|i| i.message.contains("loops")),
        "{:?}",
        t.issues
    );
}

fn gpt_disk(total: u64, parts: &[(u64, u64, &str, &str)]) -> Vec<u8> {
    let mut d = vec![0u8; total as usize * 512];
    let mut s0 = [0u8; 512];
    mbr_entry(
        &mut s0,
        0,
        0,
        0xEE,
        1,
        (total - 1).min(u64::from(u32::MAX)) as u32,
    );
    d[..512].copy_from_slice(&s0);
    let mut arr = vec![0u8; 128 * 128];
    for (i, (first, last, t, name)) in parts.iter().enumerate() {
        let e = &mut arr[i * 128..(i + 1) * 128];
        e[0..16].copy_from_slice(&guid_bytes(t));
        e[16..32].copy_from_slice(&guid_bytes("11111111-2222-3333-4444-555555555555"));
        e[32..40].copy_from_slice(&first.to_le_bytes());
        e[40..48].copy_from_slice(&last.to_le_bytes());
        for (k, u) in name.encode_utf16().enumerate() {
            e[56 + 2 * k..58 + 2 * k].copy_from_slice(&u.to_le_bytes());
        }
    }
    let acrc = crc32(&arr);
    let header = |my: u64, alt: u64, entries: u64| {
        let mut h = vec![0u8; 512];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my.to_le_bytes());
        h[32..40].copy_from_slice(&alt.to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes());
        h[48..56].copy_from_slice(&(total - 34).to_le_bytes());
        h[56..72].copy_from_slice(&guid_bytes("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"));
        h[72..80].copy_from_slice(&entries.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&acrc.to_le_bytes());
        let c = crc32(&h[..92]);
        h[16..20].copy_from_slice(&c.to_le_bytes());
        h
    };
    let last = total - 1;
    d[512..1024].copy_from_slice(&header(1, last, 2));
    d[1024..1024 + arr.len()].copy_from_slice(&arr);
    let bk = ((last - 32) * 512) as usize;
    d[bk..bk + arr.len()].copy_from_slice(&arr);
    d[(last * 512) as usize..].copy_from_slice(&header(last, 1, last - 32));
    d
}

#[test]
fn gpt_primary_and_backup() {
    let total = 100_000;
    let mut d = gpt_disk(
        total,
        &[
            (2048, 2048 + 39_999, BASIC, "Photos"),
            (50_000, 59_999, LINUX, ""),
        ],
    );
    let v = fat_volume(FsKind::Fat16, 40_000, 9);
    d[2048 * 512..2048 * 512 + v.len()].copy_from_slice(&v);
    let mut img = open(d.clone());
    let t = read(&mut img);
    assert_eq!(t.scheme, "gpt");
    assert_eq!(
        t.disk_id.as_deref(),
        Some("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE")
    );
    assert_eq!(t.partitions.len(), 2);
    let p = &t.partitions[0];
    assert_eq!(
        (p.number, p.offset, p.length),
        (1, 2048 * 512, 40_000 * 512)
    );
    assert_eq!(p.name.as_deref(), Some("Photos"));
    assert_eq!(p.type_name.as_deref(), Some("Microsoft basic data"));
    assert_eq!(p.fs, Some(FsKind::Fat16));
    assert_eq!(
        t.partitions[1].type_name.as_deref(),
        Some("Linux filesystem")
    );
    assert!(t.issues.is_empty(), "{:?}", t.issues);
    // Primary header damaged: the backup is used.
    d[512 + 100] ^= 1; // inside the reserved area: CRC mismatch
    d[512 + 20] ^= 1;
    let mut img = open(d.clone());
    let t = read(&mut img);
    assert_eq!(t.scheme, "gpt");
    assert_eq!(t.partitions.len(), 2);
    assert!(
        t.issues.iter().any(|i| i.message.contains("backup GPT")),
        "{:?}",
        t.issues
    );
    // Primary header unrescued and the protective MBR lost too.
    d[..512].fill(0);
    let mut img = DiscImage::new(
        Cursor::new(d),
        0,
        BadRanges::from_ranges([ByteRange::new(512, 1024)]),
    )
    .unwrap();
    let t = read(&mut img);
    assert_eq!(t.scheme, "gpt");
    assert_eq!(t.partitions[0].fs, Some(FsKind::Fat16));
}

#[test]
fn whole_disk_volume() {
    let v = fat_volume(FsKind::Fat32, 140_000, 5);
    let mut img = open(v);
    let t = read(&mut img);
    assert_eq!(t.scheme, "none");
    assert_eq!(t.partitions.len(), 1);
    assert_eq!(t.partitions[0].fs, Some(FsKind::Fat32));
    assert_eq!(t.partitions[0].length, 140_000 * 512);
}

#[test]
fn search_finds_volumes_of_a_wiped_table() {
    let (mut d, want) = mbr_disk();
    // Wipe the MBR and the EBRs.
    d[..512].fill(0);
    d[EXT as usize * 512..(EXT as usize + 1) * 512].fill(0);
    // And the FAT32 volume's boot sector: its backup must find it.
    let p5 = want[2].0 as usize * 512;
    d[p5..p5 + 512].fill(0);
    let mut img = open(d);
    let t = read(&mut img);
    assert_eq!(t.scheme, "unknown");
    assert!(t.partitions.is_empty());
    let mut calls = 0;
    let t = read_with(&mut img, true, &mut |_, _| {
        calls += 1;
        true
    });
    assert!(calls > 1);
    let got: Vec<(u64, Option<FsKind>, bool)> = t
        .partitions
        .iter()
        .map(|p| (p.offset / 512, p.fs, p.found_by_search))
        .collect();
    assert_eq!(
        got,
        vec![
            (want[0].0, Some(FsKind::Fat16), true),
            (want[1].0, Some(FsKind::Fat12), true),
            (want[2].0, Some(FsKind::Fat32), true),
            (want[3].0, Some(FsKind::Fat16), true),
        ]
    );
    assert!(t.partitions[2]
        .notes
        .iter()
        .any(|n| n.contains("backup boot sector")));
    assert_eq!(t.partitions[2].length, want[2].1 * 512);
    // Cancelling stops early.
    let t = read_with(&mut img, true, &mut |_, _| false);
    assert!(t.partitions.is_empty());
}

#[test]
fn window_reads_and_seeks() {
    let data: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
    let mut w = Window::new(Cursor::new(data), 1000, 100).unwrap();
    assert_eq!(w.seek(SeekFrom::End(0)).unwrap(), 100);
    w.seek(SeekFrom::Start(98)).unwrap();
    let mut b = [0u8; 10];
    assert_eq!(w.read(&mut b).unwrap(), 2);
    assert_eq!(b[..2], [(1098 % 256) as u8, (1099 % 256) as u8]);
    assert_eq!(w.read(&mut b).unwrap(), 0);
    let w = Window::new(Cursor::new(vec![0u8; 10]), 5, 100).unwrap();
    assert_eq!(w.len, 5);
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
}

#[test]
fn garbage_tables_do_not_panic() {
    let (base, _) = mbr_disk();
    let gbase = gpt_disk(20_000, &[(2048, 9999, BASIC, "x")]);
    let mut s = 0x0123_4567_89AB_CDEFu64;
    let mut rnd = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    for round in 0..200 {
        let mut d = if round % 2 == 0 {
            base[..(1 << 20)].to_vec()
        } else {
            gbase.clone()
        };
        for _ in 0..1 + rnd() % 40 {
            let pos = rnd() as usize % (34 * 512);
            d[pos] = rnd() as u8;
        }
        let mut img = open(d);
        let t = read_with(&mut img, round % 10 == 0, &mut |_, _| true);
        assert!(t.partitions.len() <= 4096);
    }
}
