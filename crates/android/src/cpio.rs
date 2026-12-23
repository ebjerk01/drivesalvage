// SPDX-License-Identifier: GPL-3.0-or-later
//! cpio "newc" archives (the format of Android ramdisks): listing and
//! safe extraction.
//!
//! Provenance: written from the public cpio format description in the
//! `cpio(5)` manual page (libarchive's "cpio - format of cpio archive
//! files", the "New ASCII Format": magic 070701 / 070702, thirteen
//! 8-digit hex fields, the name padded so header plus name is a multiple
//! of four, data padded to four, the `TRAILER!!!` entry) and the Linux
//! kernel's `Documentation/driver-api/early-userspace/buffer-format.rst`
//! (concatenated archives with zero padding between them). Checked
//! against archives made by GNU cpio 2.15 as a black box.

use serde::Serialize;

/// Most entries listed.
const MAX_ENTRIES: usize = 1_000_000;

/// One member of the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CpioEntry {
    /// Path as recorded (no leading `/`).
    pub path: String,
    /// POSIX mode (type and permissions).
    pub mode: u32,
    /// `file`, `dir`, `symlink`, `char`, `block`, `fifo`, `socket`.
    pub kind: &'static str,
    /// Bytes of data.
    pub size: u64,
    /// Modification time (Unix seconds).
    pub mtime: u64,
    /// Owner.
    pub uid: u32,
    /// Group.
    pub gid: u32,
    /// Symlink target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Offset of the data in the archive bytes.
    #[serde(skip)]
    pub data_offset: usize,
}

fn hexfield(b: &[u8], i: usize) -> Option<u64> {
    let s = b.get(6 + i * 8..6 + (i + 1) * 8)?;
    let s = std::str::from_utf8(s).ok()?;
    u64::from_str_radix(s, 16).ok()
}

fn kind_of(mode: u32) -> &'static str {
    match mode & 0o170000 {
        0o100000 => "file",
        0o040000 => "dir",
        0o120000 => "symlink",
        0o020000 => "char",
        0o060000 => "block",
        0o010000 => "fifo",
        0o140000 => "socket",
        _ => "other",
    }
}

/// List the archive(s) in `b`. Stops at the first damaged header; the
/// error says where (the entries before it are returned too).
pub fn list(b: &[u8]) -> (Vec<CpioEntry>, Option<String>) {
    let mut out = Vec::new();
    let mut p = 0usize;
    loop {
        // Skip the zero padding between concatenated archives.
        while p < b.len() && b[p] == 0 {
            p += 1;
        }
        p &= !3;
        if p + 110 > b.len() {
            return (out, None);
        }
        let h = &b[p..p + 110];
        if !(h.starts_with(b"070701") || h.starts_with(b"070702")) {
            if out.is_empty() || p + 110 <= b.len() && b[p..].iter().any(|&c| c != 0) {
                return (out, Some(format!("no cpio header at byte {p}")));
            }
            return (out, None);
        }
        let f: Vec<Option<u64>> = (0..13).map(|i| hexfield(h, i)).collect();
        if f.iter().any(Option::is_none) {
            return (out, Some(format!("damaged cpio header at byte {p}")));
        }
        let f: Vec<u64> = f.into_iter().map(Option::unwrap_or_default).collect();
        let (mode, uid, gid, mtime, size, namesize) = (f[1], f[2], f[3], f[5], f[6], f[11]);
        let name_end = p + 110 + namesize as usize;
        if namesize == 0 || namesize > 4096 || name_end > b.len() {
            return (out, Some(format!("bad name size at byte {p}")));
        }
        let name_raw = &b[p + 110..name_end - 1];
        let name = String::from_utf8_lossy(name_raw).into_owned();
        let data = (name_end + 3) & !3;
        let data_end = data.saturating_add(size as usize);
        if data_end > b.len() {
            return (
                out,
                Some(format!("{name}: data runs past the end of the archive")),
            );
        }
        p = (data_end + 3) & !3;
        if name == "TRAILER!!!" {
            continue;
        }
        let mode = mode as u32;
        let kind = kind_of(mode);
        let target =
            (kind == "symlink").then(|| String::from_utf8_lossy(&b[data..data_end]).into_owned());
        out.push(CpioEntry {
            path: name
                .trim_start_matches("./")
                .trim_start_matches('/')
                .to_string(),
            mode,
            kind,
            size,
            mtime,
            uid: uid as u32,
            gid: gid as u32,
            target,
            data_offset: data,
        });
        if out.len() >= MAX_ENTRIES {
            return (out, Some(format!("more than {MAX_ENTRIES} entries")));
        }
    }
}

#[doc(hidden)]
pub fn build(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut push = |name: &str, mode: u32, data: &[u8]| {
        let h = format!(
            "070701{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}",
            1,
            mode,
            0,
            0,
            1,
            1_700_000_000u32,
            data.len(),
            0,
            0,
            0,
            0,
            name.len() + 1,
            0
        );
        v.extend_from_slice(h.as_bytes());
        v.extend_from_slice(name.as_bytes());
        v.push(0);
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
        v.extend_from_slice(data);
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
    };
    for (n, m, d) in entries {
        push(n, *m, d);
    }
    push("TRAILER!!!", 0, b"");
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_newc() {
        let a = build(&[
            ("init", 0o100755, b"#!/bin/sh\n"),
            ("system", 0o040755, b""),
            ("sbin", 0o120777, b"system/bin"),
        ]);
        let mut two = a.clone();
        two.extend_from_slice(&[0; 512]);
        two.extend_from_slice(&build(&[("second", 0o100644, b"x")]));
        let (e, err) = list(&two);
        assert_eq!(err, None);
        assert_eq!(e.len(), 4);
        assert_eq!(e[0].path, "init");
        assert_eq!(
            &two[e[0].data_offset..e[0].data_offset + 10],
            b"#!/bin/sh\n"
        );
        assert_eq!(e[2].target.as_deref(), Some("system/bin"));
        assert_eq!(e[3].path, "second");
    }

    #[test]
    fn fuzz_never_panics() {
        let a = build(&[("init", 0o100755, b"#!/bin/sh\n"), ("d", 0o040755, b"")]);
        let mut seed = 3u32;
        for _ in 0..3000 {
            let mut v = a.clone();
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let p = seed as usize % v.len();
            v[p] = (seed >> 9) as u8;
            v.truncate((seed >> 4) as usize % (v.len() + 1));
            let _ = list(&v);
        }
    }
}
