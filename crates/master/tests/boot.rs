// SPDX-License-Identifier: GPL-3.0-or-later
//! El Torito catalogs, the boot information table and hybrid MBR/GPT images,
//! checked byte by byte against the specifications, plus a full read-back.
//!
//! Provenance: our own tests from the El Torito 1.0 and UEFI 2.10
//! specifications (see `src/boot.rs`).

mod common;

use common::*;
use drivesalvage_master::{
    plan, BootEntry, BootImage, Hybrid, MasterError, Options, PartitionScheme, Plan, Platform,
    Source, Tree, UdfRevision,
};

const BIOS_LEN: usize = 4096;
const EFI_LEN: usize = 5000 + 2048 * 300;

fn tree() -> Tree {
    let mut tr = sample_tree();
    tr.add_file(
        "boot/bios.img",
        Source::bytes(noise(1, BIOS_LEN)),
        file_meta(T0, 0o644),
    )
    .unwrap();
    tr.add_file(
        "boot/efi.img",
        Source::bytes(noise(2, EFI_LEN)),
        file_meta(T0, 0o644),
    )
    .unwrap();
    tr
}

fn opts(f: impl FnOnce(&mut Options)) -> Options {
    let mut o = Options::new(t(T0));
    o.rock_ridge = true;
    o.joliet = true;
    let mut b = BootEntry::bios("boot/bios.img");
    b.boot_info_table = true;
    o.boot = vec![b, BootEntry::efi("boot/efi.img")];
    f(&mut o);
    o
}

fn bytes(p: &Plan) -> Vec<u8> {
    let mut v = Vec::new();
    p.write_to(&mut v, &mut |_| {}).unwrap();
    assert_eq!(v.len() as u64, p.size_bytes());
    v
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// CRC-32 (IEEE 802.3, reflected), as GPT uses.
fn crc32(d: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in d {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// (platform, bootable, load sectors, image sector) of each catalog entry.
fn catalog(img: &[u8]) -> Vec<(u8, bool, u16, u32)> {
    let brvd = &img[17 * 2048..18 * 2048];
    assert_eq!(&brvd[..7], b"\0CD001\x01");
    assert!(brvd[7..39].starts_with(b"EL TORITO SPECIFICATION"));
    let cat = le32(brvd, 0x47) as usize * 2048;
    let c = &img[cat..cat + 2048];
    // Validation entry: header 01h, key 55h AAh, words sum to zero.
    assert_eq!(c[0], 1);
    assert_eq!(&c[30..32], &[0x55, 0xAA]);
    let sum = (0..16).fold(0u16, |s, i| s.wrapping_add(le16(c, i * 2)));
    assert_eq!(sum, 0, "validation entry checksum");
    let mut out = vec![(c[1], c[32] == 0x88, le16(c, 38), le32(c, 40))];
    assert_eq!(c[33], 0, "no emulation");
    let mut o = 64;
    loop {
        let h = &c[o..o + 32];
        if h[0] != 0x90 && h[0] != 0x91 {
            break;
        }
        let n = le16(h, 2) as usize;
        for k in 0..n {
            let e = &c[o + 32 * (k + 1)..o + 32 * (k + 2)];
            assert_eq!(e[1], 0, "no emulation");
            out.push((h[1], e[0] == 0x88, le16(e, 6), le32(e, 8)));
        }
        o += 32 * (n + 1);
        if h[0] == 0x91 {
            break;
        }
    }
    out
}

#[test]
fn el_torito_bios_and_uefi_with_boot_info_table() {
    let tree = tree();
    for udf in [None, Some(UdfRevision::V250)] {
        let o = opts(|o| o.udf = udf);
        let p = plan(&tree, &o).unwrap();
        let v = check_all(&p, &tree, &o, &["/boot/bios.img"]);
        assert!(v.iso.as_ref().unwrap().info.el_torito);
        let img = bytes(&p);
        let cat = catalog(&img);
        let info = &p.summary().boot;
        assert_eq!(info.len(), 2);
        assert_eq!(cat.len(), 2);
        assert_eq!(cat[0], (0x00, true, 4, info[0].sector as u32));
        assert_eq!(
            cat[1],
            (
                0xEF,
                true,
                EFI_LEN.div_ceil(512) as u16,
                info[1].sector as u32
            )
        );
        assert_eq!(info[0].platform, Platform::Bios);
        // The images are where the catalog says; the EFI image unchanged.
        let efi = info[1].sector as usize * 2048;
        assert!(img[efi..efi + EFI_LEN] == noise(2, EFI_LEN)[..]);
        // Boot information table (mkisofs(8) -boot-info-table): PVD sector,
        // file sector, length, checksum of the 32-bit words from byte 64.
        let b = info[0].sector as usize * 2048;
        let f = &img[b..b + BIOS_LEN];
        let orig = noise(1, BIOS_LEN);
        assert_eq!(&f[..8], &orig[..8]);
        assert_eq!(&f[64..], &orig[64..]);
        assert_eq!(le32(f, 8), 16);
        assert_eq!(le32(f, 12), info[0].sector as u32);
        assert_eq!(le32(f, 16), BIOS_LEN as u32);
        let sum = (64..BIOS_LEN)
            .step_by(4)
            .fold(0u32, |s, i| s.wrapping_add(le32(&orig, i)));
        assert_eq!(le32(f, 20), sum);
        assert!(f[24..64].iter().all(|&x| x == 0));
        // No hybrid: the system area is zero.
        assert!(img[..16 * 2048].iter().all(|&x| x == 0));
    }
}

#[test]
fn boot_image_from_outside_the_tree_is_hidden() {
    let tree = sample_tree();
    let o = opts(|o| {
        o.boot = vec![BootEntry {
            platform: Platform::Efi,
            image: BootImage::External {
                name: "efiboot.img".into(),
                source: Source::bytes(noise(3, 2880 * 512)),
            },
            load_size: None,
            boot_info_table: false,
        }];
        o.udf = Some(UdfRevision::V102);
    });
    let p = plan(&tree, &o).unwrap();
    // Only the tree is listed: the image and the catalog are hidden.
    check_all(&p, &tree, &o, &[]);
    let img = bytes(&p);
    let cat = catalog(&img);
    assert_eq!(cat.len(), 1);
    assert_eq!(cat[0].0, 0xEF);
    assert_eq!(cat[0].2, 2880);
    let s = cat[0].3 as usize * 2048;
    assert!(img[s..s + 2880 * 512] == noise(3, 2880 * 512)[..]);
}

#[test]
fn hybrid_mbr() {
    let tree = tree();
    let code: Vec<u8> = (0..440u32).map(|i| i as u8).collect();
    let o = opts(|o| {
        o.udf = Some(UdfRevision::V102);
        o.hybrid = Some(Hybrid {
            scheme: PartitionScheme::Mbr,
            mbr_code: Some(code.clone()),
        });
    });
    let p = plan(&tree, &o).unwrap();
    check_all(&p, &tree, &o, &["/boot/bios.img"]);
    let img = bytes(&p);
    assert_eq!(img.len() % (1 << 20), 0, "padded to a MiB");
    assert_eq!(&img[..440], &code[..]);
    assert_eq!(&img[510..512], &[0x55, 0xAA]);
    assert_ne!(le32(&img, 440), 0, "disk signature");
    let part = |i: usize| &img[446 + 16 * i..446 + 16 * (i + 1)];
    // Partition 1: the whole image, active (BIOS entry present).
    assert_eq!(part(0)[0], 0x80);
    assert_eq!(part(0)[4], 0x17);
    assert_eq!(le32(part(0), 8), 0);
    assert_eq!(le32(part(0), 12) as usize, img.len() / 512);
    // Partition 2: the EFI image as an EFI system partition.
    let efi = &p.summary().boot[1];
    assert_eq!(part(1)[0], 0);
    assert_eq!(part(1)[4], 0xEF);
    assert_eq!(le32(part(1), 8) as u64, efi.sector * 4);
    assert_eq!(le32(part(1), 12) as usize, EFI_LEN.div_ceil(512));
    assert!(part(2).iter().chain(part(3)).all(|&x| x == 0));
    // The UDF anchors at 256, N-256 and N.
    let n = img.len() / 2048 - 1;
    for s in [256, n - 256, n] {
        assert_eq!(le16(&img, s * 2048), 2, "AVDP tag at {s}");
    }
}

#[test]
fn hybrid_gpt() {
    let tree = tree();
    let o = opts(|o| {
        o.udf = Some(UdfRevision::V260);
        o.hybrid = Some(Hybrid {
            scheme: PartitionScheme::Gpt,
            mbr_code: None,
        });
    });
    let p = plan(&tree, &o).unwrap();
    check_all(&p, &tree, &o, &["/boot/bios.img"]);
    let img = bytes(&p);
    assert_eq!(img.len() % (1 << 20), 0);
    let lbas = (img.len() / 512) as u64;
    // Protective MBR (UEFI 2.10 5.2.3).
    assert_eq!(&img[510..512], &[0x55, 0xAA]);
    assert_eq!(img[446 + 4], 0xEE);
    assert_eq!(le32(&img, 446 + 8), 1);
    assert_eq!(le32(&img, 446 + 12) as u64, lbas - 1);
    let check = |hdr_lba: u64, other: u64| -> u64 {
        let h = &img[hdr_lba as usize * 512..hdr_lba as usize * 512 + 512];
        assert_eq!(&h[..8], b"EFI PART");
        assert_eq!(le32(h, 8), 0x0001_0000);
        let size = le32(h, 12) as usize;
        assert_eq!(size, 92);
        let mut hh = h[..size].to_vec();
        hh[16..20].fill(0);
        assert_eq!(le32(h, 16), crc32(&hh), "header CRC");
        assert_eq!(le64(h, 24), hdr_lba);
        assert_eq!(le64(h, 32), other);
        let (first, last) = (le64(h, 40), le64(h, 48));
        let arr = le64(h, 72);
        let (n, esz) = (le32(h, 80) as usize, le32(h, 84) as usize);
        let a = &img[arr as usize * 512..arr as usize * 512 + n * esz];
        assert_eq!(le32(h, 88), crc32(a), "array CRC");
        // One entry, the EFI system partition.
        assert_eq!(
            &a[..16],
            &[
                0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
                0xC9, 0x3B
            ]
        );
        assert!(a[esz..].iter().all(|&x| x == 0));
        let (s, e) = (le64(a, 32), le64(a, 40));
        assert!(first <= s && e <= last && s <= e);
        s
    };
    let s = check(1, lbas - 1);
    assert_eq!(check(lbas - 1, 1), s);
    let efi = &p.summary().boot[1];
    assert_eq!(s, efi.sector * 4);
    // UDF anchors at 256 and N-256 (N itself holds the GPT backup).
    let n = img.len() / 2048 - 1;
    for x in [256, n - 256] {
        assert_eq!(le16(&img, x * 2048), 2, "AVDP tag at {x}");
    }
}

#[test]
fn boot_option_errors() {
    let tree = tree();
    let cases: Vec<Options> = vec![
        opts(|o| o.boot = vec![BootEntry::bios("boot/missing.img")]),
        opts(|o| {
            o.boot = vec![];
            o.hybrid = Some(Hybrid {
                scheme: PartitionScheme::Mbr,
                mbr_code: None,
            });
        }),
        opts(|o| {
            o.boot = vec![BootEntry::bios("boot/bios.img")];
            o.hybrid = Some(Hybrid {
                scheme: PartitionScheme::Gpt,
                mbr_code: None,
            });
        }),
        opts(|o| {
            o.hybrid = Some(Hybrid {
                scheme: PartitionScheme::Mbr,
                mbr_code: Some(vec![0; 441]),
            });
        }),
        opts(|o| o.boot = vec![BootEntry::bios("Docs")]),
        opts(|o| {
            o.iso9660 = false;
            o.joliet = false;
            o.rock_ridge = false;
            o.udf = Some(UdfRevision::V250);
        }),
    ];
    for (i, o) in cases.iter().enumerate() {
        match plan(&tree, o) {
            Err(MasterError::Invalid(_)) => {}
            other => panic!("case {i}: {:?}", other.map(|p| p.summary().clone())),
        }
    }
}
