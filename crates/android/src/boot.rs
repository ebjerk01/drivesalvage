// SPDX-License-Identifier: GPL-3.0-or-later
//! Android boot images: `boot` (header versions 0-4), `init_boot` (a v4
//! boot image with only a ramdisk), `vendor_boot` (v3, v4 with the vendor
//! ramdisk table and bootconfig), and the DTB/DTBO blobs they carry.
//!
//! Provenance: written from source.android.com "Boot image header" (the
//! header layouts of versions 0 to 4 and of vendor_boot v3/v4, the page
//! alignment of every section, the os_version / patch level packing),
//! "Vendor boot partitions" (the vendor ramdisk table, its entry layout
//! and ramdisk types, bootconfig) and "DTB/DTBO partitions" (the
//! dt_table_header and dt_table_entry layout), and from the Devicetree
//! Specification v0.4 (the flattened devicetree header and structure
//! block tokens). Verified against images made by `mkbootimg` and split by
//! `unpack_bootimg` (Debian/Ubuntu package mkbootimg) run as black boxes.
//! No mkbootimg or bootloader code was read.

use serde::Serialize;

use crate::bytes::{align_up, be32, cstr, le32, le64};
use crate::compress::format_of;

/// `boot` / `init_boot` magic.
pub const BOOT_MAGIC: &[u8; 8] = b"ANDROID!";
/// `vendor_boot` magic.
pub const VENDOR_MAGIC: &[u8; 8] = b"VNDRBOOT";

/// One section of a boot image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Section {
    /// `kernel`, `ramdisk`, `second`, `recovery_dtbo`, `dtb`, `signature`,
    /// `vendor_ramdisk`, `vendor_ramdisk_table`, `bootconfig`.
    pub name: &'static str,
    /// Byte offset in the image.
    pub offset: u64,
    /// Bytes.
    pub size: u64,
    /// Recognised content (gzip, lz4-legacy, cpio, dtb, arm64-image, ...).
    pub format: String,
    /// Runs past the end of the image (truncated).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// One entry of a vendor_boot v4 ramdisk table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VendorRamdisk {
    /// Name.
    pub name: String,
    /// `none`, `platform`, `recovery`, `dlkm` or the number.
    pub ramdisk_type: String,
    /// Offset inside the vendor ramdisk section.
    pub offset: u64,
    /// Bytes.
    pub size: u64,
}

/// A parsed boot image header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BootImage {
    /// `boot`, `init_boot` or `vendor_boot`.
    pub kind: &'static str,
    /// Header version.
    pub header_version: u32,
    /// Page size (alignment of the sections).
    pub page_size: u32,
    /// OS version `a.b.c`, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    /// Security patch level `YYYY-MM`, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_patch_level: Option<String>,
    /// Product name field (v0-v2, vendor_boot).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Kernel command line.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cmdline: String,
    /// Load addresses (v0-v2, vendor_boot), name -> address.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<(String, String)>,
    /// Sections, in image order.
    pub sections: Vec<Section>,
    /// vendor_boot v4 ramdisk table.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub vendor_ramdisks: Vec<VendorRamdisk>,
    /// Bytes the sections need (the image may be padded beyond).
    pub used_bytes: u64,
    /// Problems.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<String>,
}

/// Whether `head` starts a boot, init_boot or vendor_boot image.
pub fn is_boot(head: &[u8]) -> bool {
    head.starts_with(BOOT_MAGIC) || head.starts_with(VENDOR_MAGIC)
}

fn os_version(v: u32) -> (Option<String>, Option<String>) {
    if v == 0 {
        return (None, None);
    }
    let ver = v >> 11;
    let lvl = v & 0x7FF;
    let a = (ver >> 14) & 0x7F;
    let b = (ver >> 7) & 0x7F;
    let c = ver & 0x7F;
    let version = (ver != 0).then(|| format!("{a}.{b}.{c}"));
    let level = (lvl != 0).then(|| format!("{:04}-{:02}", 2000 + (lvl >> 4), lvl & 0xF));
    (version, level)
}

fn hexaddr(v: u64) -> String {
    format!("0x{v:08x}")
}

/// Parse the header in `h` (the first page or more of the image; 4096
/// bytes suffice for every version) of an image of `len` bytes, and lay out
/// its sections. `peek(offset, n)` returns up to `n` bytes of the image at
/// `offset`, for recognising section contents.
pub fn parse(
    h: &[u8],
    len: u64,
    peek: &mut dyn FnMut(u64, usize) -> Vec<u8>,
) -> Result<BootImage, String> {
    let mut img = if h.starts_with(BOOT_MAGIC) {
        parse_boot(h)?
    } else if h.starts_with(VENDOR_MAGIC) {
        parse_vendor(h)?
    } else {
        return Err("not an Android boot image (no ANDROID! or VNDRBOOT magic)".into());
    };
    let mut end = 0u64;
    for s in &mut img.sections {
        end = end.max(s.offset.saturating_add(s.size));
        if s.offset.saturating_add(s.size) > len {
            s.truncated = true;
            img.issues.push(format!(
                "{} ({} bytes at {}) runs past the end of the {len}-byte image",
                s.name, s.size, s.offset
            ));
        }
        if s.size > 0 && s.offset < len {
            let head = peek(s.offset, 4096);
            s.format = format_of(&head).to_string();
        }
    }
    img.used_bytes = end;
    Ok(img)
}

fn section(name: &'static str, offset: u64, size: u64) -> Section {
    Section {
        name,
        offset,
        size,
        format: String::new(),
        truncated: false,
    }
}

fn parse_boot(h: &[u8]) -> Result<BootImage, String> {
    let ver = le32(h, 40);
    let mut img = BootImage {
        kind: "boot",
        header_version: ver,
        page_size: 0,
        os_version: None,
        os_patch_level: None,
        name: String::new(),
        cmdline: String::new(),
        addresses: Vec::new(),
        sections: Vec::new(),
        vendor_ramdisks: Vec::new(),
        used_bytes: 0,
        issues: Vec::new(),
    };
    if ver >= 3 {
        if ver > 4 {
            img.issues.push(format!(
                "header version {ver} is newer than 4; read as version 4"
            ));
        }
        let page = 4096u64;
        img.page_size = 4096;
        let kernel = le32(h, 8) as u64;
        let ramdisk = le32(h, 12) as u64;
        (img.os_version, img.os_patch_level) = os_version(le32(h, 16));
        img.cmdline = cstr(h, 44, 1536);
        let k_off = page;
        let r_off = k_off + align_up(kernel, page);
        img.sections.push(section("kernel", k_off, kernel));
        img.sections.push(section("ramdisk", r_off, ramdisk));
        if ver >= 4 {
            let sig = le32(h, 1580) as u64;
            let s_off = r_off + align_up(ramdisk, page);
            img.sections.push(section("signature", s_off, sig));
        }
        if kernel == 0 && ramdisk > 0 {
            img.kind = "init_boot";
        }
    } else {
        let page = le32(h, 36) as u64;
        if !(2048..=65536).contains(&page) || !page.is_power_of_two() {
            return Err(format!("implausible page size {page}"));
        }
        img.page_size = page as u32;
        let kernel = le32(h, 8) as u64;
        let ramdisk = le32(h, 16) as u64;
        let second = le32(h, 24) as u64;
        (img.os_version, img.os_patch_level) = os_version(le32(h, 44));
        img.name = cstr(h, 48, 16);
        let mut cmd = cstr(h, 64, 512);
        cmd.push_str(&cstr(h, 608, 1024));
        img.cmdline = cmd;
        img.addresses = vec![
            ("kernel".into(), hexaddr(le32(h, 12) as u64)),
            ("ramdisk".into(), hexaddr(le32(h, 20) as u64)),
            ("second".into(), hexaddr(le32(h, 28) as u64)),
            ("tags".into(), hexaddr(le32(h, 32) as u64)),
        ];
        let mut off = page;
        for (name, size) in [("kernel", kernel), ("ramdisk", ramdisk), ("second", second)] {
            img.sections.push(section(name, off, size));
            off += align_up(size, page);
        }
        if ver >= 1 {
            let size = le32(h, 1632) as u64;
            let at = le64(h, 1636);
            if size > 0 {
                if at != 0 && at != off {
                    img.issues.push(format!(
                        "recovery_dtbo offset {at} differs from its place in the layout ({off})"
                    ));
                }
                img.sections.push(section("recovery_dtbo", off, size));
            }
            off += align_up(size, page);
        }
        if ver >= 2 {
            let size = le32(h, 1648) as u64;
            img.addresses.push(("dtb".into(), hexaddr(le64(h, 1652))));
            img.sections.push(section("dtb", off, size));
        }
    }
    img.sections.retain(|s| s.size > 0);
    Ok(img)
}

fn ramdisk_type(t: u32) -> String {
    match t {
        0 => "none".into(),
        1 => "platform".into(),
        2 => "recovery".into(),
        3 => "dlkm".into(),
        n => n.to_string(),
    }
}

fn parse_vendor(h: &[u8]) -> Result<BootImage, String> {
    let ver = le32(h, 8);
    let page = le32(h, 12) as u64;
    if !(2048..=65536).contains(&page) || !page.is_power_of_two() {
        return Err(format!("implausible page size {page}"));
    }
    let mut img = BootImage {
        kind: "vendor_boot",
        header_version: ver,
        page_size: page as u32,
        os_version: None,
        os_patch_level: None,
        name: cstr(h, 2080, 16),
        cmdline: cstr(h, 28, 2048),
        addresses: vec![
            ("kernel".into(), hexaddr(le32(h, 16) as u64)),
            ("ramdisk".into(), hexaddr(le32(h, 20) as u64)),
            ("tags".into(), hexaddr(le32(h, 2076) as u64)),
            ("dtb".into(), hexaddr(le64(h, 2104))),
        ],
        sections: Vec::new(),
        vendor_ramdisks: Vec::new(),
        used_bytes: 0,
        issues: Vec::new(),
    };
    if !(3..=4).contains(&ver) {
        img.issues.push(format!(
            "vendor_boot header version {ver} (3 and 4 are known); read as version 4"
        ));
    }
    let hsize = le32(h, 2096) as u64;
    let ramdisk = le32(h, 24) as u64;
    let dtb = le32(h, 2100) as u64;
    let mut off = align_up(hsize.max(1), page);
    img.sections.push(section("vendor_ramdisk", off, ramdisk));
    let r_off = off;
    off += align_up(ramdisk, page);
    img.sections.push(section("dtb", off, dtb));
    off += align_up(dtb, page);
    if ver >= 4 {
        let table = le32(h, 2112) as u64;
        let n = le32(h, 2116) as u64;
        let esize = le32(h, 2120) as u64;
        let bootconfig = le32(h, 2124) as u64;
        img.sections
            .push(section("vendor_ramdisk_table", off, table));
        let t_off = off;
        off += align_up(table, page);
        img.sections.push(section("bootconfig", off, bootconfig));
        // The table entries are read by the caller (they need the bytes):
        // record where they are through a placeholder list.
        if n > 0 && esize >= 108 && n <= 1024 && n * esize <= table {
            img.vendor_ramdisks = (0..n)
                .map(|i| VendorRamdisk {
                    name: String::new(),
                    ramdisk_type: String::new(),
                    offset: t_off + i * esize,
                    size: 0,
                })
                .collect();
        } else if n > 0 {
            img.issues.push(format!(
                "vendor ramdisk table of {n} entries of {esize} bytes does not fit {table} bytes"
            ));
        }
        let _ = r_off;
    }
    img.sections.retain(|s| s.size > 0);
    Ok(img)
}

/// Fill the vendor ramdisk table entries (placeholders from [`parse`]
/// record each entry's byte offset) from the image.
pub fn read_vendor_table(img: &mut BootImage, peek: &mut dyn FnMut(u64, usize) -> Vec<u8>) {
    for r in &mut img.vendor_ramdisks {
        let e = peek(r.offset, 108);
        if e.len() < 108 {
            r.name = "<unreadable>".into();
            continue;
        }
        r.size = le32(&e, 0) as u64;
        r.offset = le32(&e, 4) as u64;
        r.ramdisk_type = ramdisk_type(le32(&e, 8));
        r.name = cstr(&e, 12, 32);
    }
}

/// One flattened devicetree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dtb {
    /// Offset in the blob.
    pub offset: u64,
    /// Bytes (`totalsize`).
    pub size: u64,
    /// Root `model` property.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Root `compatible` strings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub compatible: Vec<String>,
    /// DTBO table: entry id / rev.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

fn fdt_root(b: &[u8]) -> (Option<String>, Vec<String>) {
    let s_off = be32(b, 8) as usize;
    let str_off = be32(b, 12) as usize;
    let s_size = be32(b, 36) as usize;
    let end = s_off.saturating_add(s_size).min(b.len());
    let mut p = s_off;
    let mut depth = 0i32;
    let mut model = None;
    let mut compat = Vec::new();
    let mut steps = 0;
    while p + 4 <= end && steps < 100_000 {
        steps += 1;
        let tok = be32(b, p);
        p += 4;
        match tok {
            1 => {
                let n = b[p..end].iter().position(|&c| c == 0).unwrap_or(end - p);
                p = (p + n + 1 + 3) & !3;
                depth += 1;
            }
            2 => {
                depth -= 1;
                if depth <= 0 {
                    break;
                }
            }
            3 => {
                let len = be32(b, p) as usize;
                let nameoff = be32(b, p + 4) as usize;
                let v0 = p + 8;
                let v1 = v0.saturating_add(len);
                if v1 > end {
                    break;
                }
                if depth == 1 {
                    let name = cstr(b, str_off.saturating_add(nameoff), 64);
                    let val = &b[v0..v1];
                    if name == "model" {
                        model = Some(cstr(val, 0, val.len()));
                    } else if name == "compatible" {
                        compat = val
                            .split(|&c| c == 0)
                            .filter(|s| !s.is_empty())
                            .map(|s| String::from_utf8_lossy(s).into_owned())
                            .collect();
                    }
                }
                p = (v1 + 3) & !3;
            }
            4 => {}
            _ => break,
        }
    }
    (model, compat)
}

/// List the devicetrees in a DTB section (one or more concatenated FDTs)
/// or a DTBO partition (a dt_table).
pub fn list_dtbs(b: &[u8]) -> Vec<Dtb> {
    let mut out = Vec::new();
    if be32(b, 0) == 0xD7B7_AB1E {
        let n = be32(b, 16) as usize;
        let esize = be32(b, 12) as usize;
        let first = be32(b, 20) as usize;
        for i in 0..n.min(4096) {
            let e = first.saturating_add(i.saturating_mul(esize));
            if esize < 16 || e + 16 > b.len() {
                break;
            }
            let size = be32(b, e) as usize;
            let off = be32(b, e + 4) as usize;
            let (model, compatible) = b
                .get(off..off.saturating_add(size))
                .filter(|d| be32(d, 0) == 0xD00D_FEED)
                .map(fdt_root)
                .unwrap_or_default();
            out.push(Dtb {
                offset: off as u64,
                size: size as u64,
                model,
                compatible,
                id: Some(format!(
                    "id 0x{:x} rev 0x{:x}",
                    be32(b, e + 8),
                    be32(b, e + 12)
                )),
            });
        }
        return out;
    }
    let mut p = 0usize;
    while p + 40 <= b.len() && out.len() < 4096 {
        if be32(b, p) != 0xD00D_FEED {
            break;
        }
        let size = be32(b, p + 4) as usize;
        if size < 40 {
            break;
        }
        let blob = &b[p..(p + size).min(b.len())];
        let (model, compatible) = fdt_root(blob);
        out.push(Dtb {
            offset: p as u64,
            size: size as u64,
            model,
            compatible,
            id: None,
        });
        p += size;
        while p < b.len() && b[p] == 0 && be32(b, p) != 0xD00D_FEED {
            p += 1;
        }
    }
    out
}

#[doc(hidden)]
pub mod testimg {
    //! Generated boot images (v0, v2, v4) and FDTs.

    /// A minimal FDT with root `model` and `compatible`.
    pub fn fdt(model: &str, compat: &[&str]) -> Vec<u8> {
        let mut strings = Vec::new();
        strings.extend_from_slice(b"model\0compatible\0");
        let mut st = Vec::new();
        let push32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_be_bytes());
        push32(&mut st, 1);
        st.extend_from_slice(&[0, 0, 0, 0]);
        let prop = |st: &mut Vec<u8>, nameoff: u32, val: &[u8]| {
            push32(st, 3);
            push32(st, val.len() as u32);
            push32(st, nameoff);
            st.extend_from_slice(val);
            while !st.len().is_multiple_of(4) {
                st.push(0);
            }
        };
        let mut m = model.as_bytes().to_vec();
        m.push(0);
        prop(&mut st, 0, &m);
        let mut c = Vec::new();
        for s in compat {
            c.extend_from_slice(s.as_bytes());
            c.push(0);
        }
        prop(&mut st, 6, &c);
        push32(&mut st, 2);
        push32(&mut st, 9);
        let s_off = 40u32;
        let str_off = s_off + st.len() as u32;
        let total = str_off + strings.len() as u32;
        let mut v = Vec::new();
        for x in [
            0xD00D_FEEDu32,
            total,
            s_off,
            str_off,
            40,
            17,
            16,
            0,
            strings.len() as u32,
            st.len() as u32,
        ] {
            push32(&mut v, x);
        }
        v.extend_from_slice(&st);
        v.extend_from_slice(&strings);
        v
    }

    fn put32(v: &mut [u8], at: usize, x: u32) {
        v[at..at + 4].copy_from_slice(&x.to_le_bytes());
    }

    fn pad(v: &mut Vec<u8>, page: usize) {
        while !v.len().is_multiple_of(page) {
            v.push(0);
        }
    }

    /// A boot image of header version `ver` (0, 1, 2, 3 or 4).
    pub fn boot(ver: u32, kernel: &[u8], ramdisk: &[u8], dtb: &[u8]) -> Vec<u8> {
        let page = if ver >= 3 { 4096 } else { 2048 };
        let mut h = vec![0u8; page];
        h[..8].copy_from_slice(super::BOOT_MAGIC);
        put32(&mut h, 40, ver);
        if ver >= 3 {
            put32(&mut h, 8, kernel.len() as u32);
            put32(&mut h, 12, ramdisk.len() as u32);
            put32(&mut h, 16, (14 << 25) | (2024 - 2000) << 4 | 5);
            put32(&mut h, 20, if ver == 4 { 1584 } else { 1580 });
            h[44..44 + 13].copy_from_slice(b"console=ttyS0");
        } else {
            put32(&mut h, 8, kernel.len() as u32);
            put32(&mut h, 12, 0x1000_8000);
            put32(&mut h, 16, ramdisk.len() as u32);
            put32(&mut h, 20, 0x1100_0000);
            put32(&mut h, 36, page as u32);
            put32(&mut h, 44, (11 << 25) | (2021 - 2000) << 4 | 3);
            h[48..52].copy_from_slice(b"test");
            h[64..77].copy_from_slice(b"console=ttyS0");
            if ver >= 1 {
                put32(&mut h, 1644, if ver == 2 { 1660 } else { 1648 });
            }
            if ver >= 2 {
                put32(&mut h, 1648, dtb.len() as u32);
            }
        }
        let mut v = h;
        v.extend_from_slice(kernel);
        pad(&mut v, page);
        v.extend_from_slice(ramdisk);
        pad(&mut v, page);
        if ver == 2 {
            v.extend_from_slice(dtb);
            pad(&mut v, page);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(v: &[u8]) -> BootImage {
        let mut peek = |o: u64, n: usize| {
            let o = o as usize;
            v[o.min(v.len())..(o + n).min(v.len())].to_vec()
        };
        parse(&v[..v.len().min(4096)], v.len() as u64, &mut peek).unwrap()
    }

    #[test]
    fn v0_v2_v4_layouts() {
        let k = {
            let mut k = vec![0u8; 3000];
            k[56..60].copy_from_slice(b"ARM\x64");
            k
        };
        let r = crate::cpio::build(&[("init", 0o100755, b"x")]);
        let d = testimg::fdt("Test Board", &["vendor,board", "vendor,soc"]);
        let v2 = testimg::boot(2, &k, &r, &d);
        let b = parse_all(&v2);
        assert_eq!(b.kind, "boot");
        assert_eq!(b.page_size, 2048);
        assert_eq!(b.os_version.as_deref(), Some("11.0.0"));
        assert_eq!(b.os_patch_level.as_deref(), Some("2021-03"));
        let names: Vec<_> = b
            .sections
            .iter()
            .map(|s| (s.name, s.offset, s.format.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("kernel", 2048, "arm64-image"),
                ("ramdisk", 2048 + 4096, "cpio"),
                ("dtb", 2048 + 4096 + 2048, "dtb")
            ]
        );
        let dt = &v2[b.sections[2].offset as usize..];
        let l = list_dtbs(dt);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].model.as_deref(), Some("Test Board"));
        assert_eq!(l[0].compatible, vec!["vendor,board", "vendor,soc"]);
        let v4 = testimg::boot(4, &[], &r, &[]);
        let b = parse_all(&v4);
        assert_eq!(b.kind, "init_boot");
        assert_eq!(b.sections[0].name, "ramdisk");
        assert_eq!(b.sections[0].offset, 4096);
        assert_eq!(b.os_patch_level.as_deref(), Some("2024-05"));
        let v0 = testimg::boot(0, &k, &r, &[]);
        assert_eq!(parse_all(&v0).cmdline, "console=ttyS0");
    }

    #[test]
    fn truncated_sections_flagged() {
        let v = testimg::boot(2, &vec![1u8; 9000], b"ramdisk!", b"");
        let cut = &v[..5000];
        let b = parse_all(cut);
        assert!(b.sections[0].truncated);
        assert!(!b.issues.is_empty());
    }

    #[test]
    fn fuzz_never_panics() {
        let k = vec![7u8; 3000];
        let d = testimg::fdt("M", &["c"]);
        let base = testimg::boot(2, &k, b"rd", &d);
        let mut seed = 11u32;
        for _ in 0..3000 {
            let mut v = base.clone();
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let p = seed as usize % 1700;
            v[p] = (seed >> 7) as u8;
            let mut peek = |o: u64, n: usize| {
                let o = (o as usize).min(v.len());
                v[o..(o + n).min(v.len())].to_vec()
            };
            let h = v[..4096].to_vec();
            let _ = parse(&h, v.len() as u64, &mut peek);
            let dp = seed as usize % d.len();
            let mut dd = d.clone();
            dd[dp] ^= 0x55;
            let _ = list_dtbs(&dd);
        }
    }
}
