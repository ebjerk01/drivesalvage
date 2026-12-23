// SPDX-License-Identifier: GPL-3.0-or-later
//! A streaming tar reader (ustar, GNU long names, pax path/size records),
//! for Android backups.
//!
//! Provenance: written from the POSIX.1-2008 `pax` specification
//! ("ustar Interchange Format" and "pax Interchange Format": the 512-byte
//! header fields, octal numbers, the checksum, type flags, pax extended
//! header records) and the GNU tar manual's "Basic Tar Format" appendix
//! (the GNU `L` / `K` long name and link entries, base-256 sizes). Checked
//! against archives made by GNU tar 1.35 as a black box.

use std::io::{self, Read};

use serde::Serialize;

/// One member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TarEntry {
    /// Path as recorded.
    pub path: String,
    /// `file`, `dir`, `symlink`, `hardlink`, `char`, `block`, `fifo`, `other`.
    pub kind: &'static str,
    /// Bytes of data.
    pub size: u64,
    /// Mode bits.
    pub mode: u32,
    /// Modification time (Unix seconds).
    pub mtime: u64,
    /// Link target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

fn octal(f: &[u8]) -> Option<u64> {
    if f.first().is_some_and(|&b| b & 0x80 != 0) {
        // GNU base-256: big-endian with the top bit of the first byte set.
        let mut v: u64 = (f[0] & 0x7F) as u64;
        for &b in &f[1..] {
            v = v.checked_mul(256)?.checked_add(b as u64)?;
        }
        return Some(v);
    }
    let s: String = f
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as char)
        .collect();
    let s = s.trim();
    if s.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(s, 8).ok()
}

fn text(f: &[u8]) -> String {
    let end = f.iter().position(|&c| c == 0).unwrap_or(f.len());
    String::from_utf8_lossy(&f[..end]).into_owned()
}

fn read_block<R: Read>(r: &mut R, b: &mut [u8; 512]) -> io::Result<bool> {
    let mut n = 0;
    while n < 512 {
        match r.read(&mut b[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    if n == 0 {
        return Ok(false);
    }
    if n < 512 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated tar header",
        ));
    }
    Ok(true)
}

fn skip<R: Read>(r: &mut R, n: u64) -> io::Result<()> {
    let got = io::copy(&mut r.take(n), &mut io::sink())?;
    if got < n {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated tar data",
        ));
    }
    Ok(())
}

fn read_small<R: Read>(r: &mut R, n: u64) -> io::Result<Vec<u8>> {
    if n > 1 << 20 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized extended header",
        ));
    }
    let mut v = vec![0u8; n as usize];
    r.read_exact(&mut v)?;
    skip(r, (512 - n % 512) % 512)?;
    Ok(v)
}

/// Walk the archive in `r`, calling `visit` with each member and a reader
/// of exactly its data (which `visit` may leave unread). Returns the
/// members walked; an error ends the walk (the error text says why) after
/// the members before it were visited.
pub fn walk<R: Read>(
    r: &mut R,
    visit: &mut dyn FnMut(&TarEntry, &mut dyn Read) -> Result<(), String>,
) -> (u64, Option<String>) {
    let mut count = 0u64;
    let mut long_name: Option<String> = None;
    let mut long_link: Option<String> = None;
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut zeros = 0;
    let mut b = [0u8; 512];
    loop {
        match read_block(r, &mut b) {
            Ok(true) => {}
            Ok(false) => return (count, None),
            Err(e) => return (count, Some(e.to_string())),
        }
        if b.iter().all(|&c| c == 0) {
            zeros += 1;
            if zeros == 2 {
                return (count, None);
            }
            continue;
        }
        zeros = 0;
        let want = octal(&b[148..156]);
        let sum: u64 = b
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    c as u64
                }
            })
            .sum();
        if want != Some(sum) {
            return (
                count,
                Some(format!("tar header {} has a bad checksum", count + 1)),
            );
        }
        let Some(mut size) = octal(&b[124..136]) else {
            return (count, Some("bad size field".into()));
        };
        let flag = b[156];
        match flag {
            b'L' | b'K' => {
                let v = match read_small(r, size) {
                    Ok(v) => v,
                    Err(e) => return (count, Some(e.to_string())),
                };
                let t = text(&v);
                if flag == b'L' {
                    long_name = Some(t);
                } else {
                    long_link = Some(t);
                }
                continue;
            }
            b'x' | b'g' => {
                let v = match read_small(r, size) {
                    Ok(v) => v,
                    Err(e) => return (count, Some(e.to_string())),
                };
                if flag == b'x' {
                    for rec in String::from_utf8_lossy(&v).split('\n') {
                        if let Some((_, kv)) = rec.split_once(' ') {
                            if let Some(p) = kv.strip_prefix("path=") {
                                pax_path = Some(p.to_string());
                            } else if let Some(s) = kv.strip_prefix("size=") {
                                pax_size = s.parse().ok();
                            }
                        }
                    }
                }
                continue;
            }
            _ => {}
        }
        if let Some(s) = pax_size.take() {
            size = s;
        }
        let ustar = &b[257..262] == b"ustar";
        let mut path = text(&b[0..100]);
        if ustar && b[345] != 0 {
            path = format!("{}/{}", text(&b[345..500]), path);
        }
        if let Some(p) = pax_path.take().or(long_name.take()) {
            path = p;
        }
        let kind = match flag {
            b'0' | 0 | b'7' => "file",
            b'1' => "hardlink",
            b'2' => "symlink",
            b'3' => "char",
            b'4' => "block",
            b'5' => "dir",
            b'6' => "fifo",
            _ => "other",
        };
        let kind = if kind == "file" && path.ends_with('/') {
            "dir"
        } else {
            kind
        };
        let link = matches!(flag, b'1' | b'2')
            .then(|| long_link.take().unwrap_or_else(|| text(&b[157..257])));
        let e = TarEntry {
            path,
            kind,
            size: if matches!(kind, "file" | "other") {
                size
            } else {
                0
            },
            mode: octal(&b[100..108]).unwrap_or(0) as u32,
            mtime: octal(&b[136..148]).unwrap_or(0),
            link,
        };
        let data = if matches!(kind, "file" | "other") {
            size
        } else {
            0
        };
        let mut lim = (&mut *r).take(data);
        let res = visit(&e, &mut lim);
        count += 1;
        let left = lim.limit();
        if let Err(err) = res {
            return (count, Some(err));
        }
        if let Err(err) = skip(r, left + (512 - data % 512) % 512) {
            return (count, Some(format!("{}: {err}", e.path)));
        }
    }
}

#[doc(hidden)]
pub fn build(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
    let mut v = Vec::new();
    for (name, flag, data) in entries {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000644");
        h[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
        h[136..147].copy_from_slice(b"14000000000");
        h[156] = *flag;
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].fill(b' ');
        let s: u32 = h.iter().map(|&c| c as u32).sum();
        h[148..155].copy_from_slice(format!("{s:06o}\0").as_bytes());
        v.extend_from_slice(&h);
        v.extend_from_slice(data);
        while !v.len().is_multiple_of(512) {
            v.push(0);
        }
    }
    v.extend_from_slice(&[0u8; 1024]);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_and_reads_data() {
        let long = "apps/com.example/f/".to_string() + &"x".repeat(150);
        let mut a = build(&[("././@LongLink", b'L', long.as_bytes())]);
        a.truncate(a.len() - 1024);
        a.extend(build(&[("short", b'0', b"hello"), ("apps/", b'5', b"")]));
        let mut seen = Vec::new();
        let (n, err) = walk(&mut &a[..], &mut |e, r| {
            let mut d = Vec::new();
            r.read_to_end(&mut d).map_err(|e| e.to_string())?;
            seen.push((e.path.clone(), e.kind, d));
            Ok(())
        });
        assert_eq!(err, None);
        assert_eq!(n, 2);
        assert_eq!(seen[0].0, long);
        assert_eq!(seen[0].2, b"hello");
        assert_eq!(seen[1].1, "dir");
    }

    #[test]
    fn fuzz_never_panics() {
        let a = build(&[("a", b'0', b"hello"), ("b", b'2', b"")]);
        let mut seed = 77u32;
        for _ in 0..3000 {
            let mut v = a.clone();
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let p = seed as usize % v.len();
            v[p] = (seed >> 3) as u8;
            v.truncate((seed >> 5) as usize % (v.len() + 1));
            let _ = walk(&mut &v[..], &mut |_, r| {
                let _ = io::copy(r, &mut io::sink());
                Ok(())
            });
        }
    }
}
