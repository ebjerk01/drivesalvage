// SPDX-License-Identifier: GPL-3.0-or-later
//! Android backup files (`adb backup`, `.ab`): the text header, the zlib
//! stream, and the tar archive inside. Encrypted backups are recognised
//! and refused: drivesalvage never tries passwords or keys.
//!
//! Provenance: written from public descriptions of the `.ab` format (the
//! four header lines `ANDROID BACKUP`, the version, the compression flag
//! and the encryption name `none` / `AES-256` followed, for encrypted
//! backups, by salts, a round count, an IV and a key blob as hex lines;
//! after the header a zlib stream (RFC 1950) of a tar archive), as
//! documented in Android developer write-ups of `adb backup`, and the tar
//! format (see [`crate::tar`]). Checked on generated backups only.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::tar::{self, TarEntry};

/// The header of an `.ab` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AbHeader {
    /// Backup format version.
    pub version: u32,
    /// The tar stream is zlib-compressed.
    pub compressed: bool,
    /// `none`, or the encryption named (e.g. `AES-256`).
    pub encryption: String,
    /// PBKDF2 rounds recorded for an encrypted backup (reported only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pbkdf2_rounds: Option<u32>,
    /// Bytes of the header.
    pub header_bytes: u64,
}

/// Whether `head` starts an Android backup.
pub fn is_backup(head: &[u8]) -> bool {
    head.starts_with(b"ANDROID BACKUP\n")
}

/// Read the header lines from `r`, leaving it positioned at the payload.
pub fn header<R: BufRead>(r: &mut R) -> Result<AbHeader, String> {
    let mut used = 0u64;
    let mut line = |r: &mut R| -> Result<String, String> {
        let mut s = Vec::new();
        r.by_ref()
            .take(256)
            .read_until(b'\n', &mut s)
            .map_err(|e| e.to_string())?;
        used += s.len() as u64;
        if s.last() != Some(&b'\n') {
            return Err("the backup header ends early".into());
        }
        s.pop();
        Ok(String::from_utf8_lossy(&s).into_owned())
    };
    if line(r)? != "ANDROID BACKUP" {
        return Err("not an Android backup (no ANDROID BACKUP header)".into());
    }
    let version = line(r)?
        .trim()
        .parse::<u32>()
        .map_err(|_| "the backup version line is not a number".to_string())?;
    let compressed = match line(r)?.trim() {
        "0" => false,
        "1" => true,
        x => return Err(format!("unknown compression flag '{x}'")),
    };
    let encryption = line(r)?.trim().to_string();
    let mut pbkdf2_rounds = None;
    if encryption != "none" {
        // user salt, checksum salt, rounds, IV, key blob: read past them so
        // the header size is right, keep only the round count.
        let _ = line(r)?;
        let _ = line(r)?;
        pbkdf2_rounds = line(r)?.trim().parse().ok();
    }
    Ok(AbHeader {
        version,
        compressed,
        encryption,
        pbkdf2_rounds,
        header_bytes: used,
    })
}

/// What a backup holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Listing {
    /// Members, in archive order.
    pub entries: Vec<TarEntry>,
    /// Apps (package names under `apps/`), with their member count and bytes.
    pub apps: Vec<(String, u64, u64)>,
    /// Members under `shared/` (shared storage) and their bytes.
    pub shared: (u64, u64),
    /// Where reading stopped early, and why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn payload<'a, R: BufRead + 'a>(r: R, h: &AbHeader) -> Result<Box<dyn Read + 'a>, String> {
    if h.encryption != "none" {
        return Err(format!(
            "the backup is encrypted ({}); drivesalvage does not decrypt backups or try passwords",
            h.encryption
        ));
    }
    Ok(if h.compressed {
        Box::new(flate2::bufread::ZlibDecoder::new(r))
    } else {
        Box::new(r)
    })
}

fn summarize(l: &mut Listing) {
    let mut apps: std::collections::BTreeMap<String, (u64, u64)> = Default::default();
    for e in &l.entries {
        let mut parts = e.path.split('/');
        match (parts.next(), parts.next()) {
            (Some("apps"), Some(pkg)) if !pkg.is_empty() && pkg != "." && pkg != ".." => {
                let a = apps.entry(pkg.to_string()).or_default();
                a.0 += 1;
                a.1 += e.size;
            }
            (Some("shared"), _) => {
                l.shared.0 += 1;
                l.shared.1 += e.size;
            }
            _ => {}
        }
    }
    l.apps = apps.into_iter().map(|(k, (n, b))| (k, n, b)).collect();
}

/// List a backup.
pub fn list<R: Read>(r: R) -> Result<(AbHeader, Listing), String> {
    let mut br = BufReader::new(r);
    let h = header(&mut br)?;
    let mut p = payload(br, &h)?;
    let mut l = Listing::default();
    let (_, err) = tar::walk(&mut p, &mut |e, _| {
        l.entries.push(e.clone());
        if l.entries.len() > 2_000_000 {
            return Err("more than 2,000,000 members".into());
        }
        Ok(())
    });
    l.error = err.map(|e| format!("the archive stream is damaged or cut short: {e}"));
    summarize(&mut l);
    Ok((h, l))
}

/// The outcome of [`extract`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Extracted {
    /// Files written.
    pub files: u64,
    /// Directories made.
    pub directories: u64,
    /// Bytes written.
    pub bytes: u64,
    /// Members not written, and why (links, devices, existing files).
    pub skipped: Vec<(String, String)>,
    /// Where reading stopped early, and why (the last file may be short).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Stopped by the caller.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

/// The path under `out` for an archive path, or `None` when it has no
/// usable component. `..`, roots and empty components are dropped.
pub fn safe_join(out: &Path, path: &str) -> Option<PathBuf> {
    let mut p = out.to_path_buf();
    let mut any = false;
    for c in Path::new(path).components() {
        if let Component::Normal(s) = c {
            let s = s.to_string_lossy();
            p.push(drivesalvage_discfs::extract::sanitize(&s));
            any = true;
        }
    }
    any.then_some(p)
}

/// Extract a backup's regular files and directories into `out` (created).
/// Existing files are kept unless `force`. `progress(member, bytes)`
/// returning false stops.
pub fn extract<R: Read>(
    r: R,
    out: &Path,
    force: bool,
    progress: &mut dyn FnMut(&str, u64) -> bool,
) -> Result<(AbHeader, Extracted), String> {
    let mut br = BufReader::new(r);
    let h = header(&mut br)?;
    let mut p = payload(br, &h)?;
    fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    let mut x = Extracted::default();
    let (_, err) = tar::walk(&mut p, &mut |e, data| {
        if !progress(&e.path, e.size) {
            x.cancelled = true;
            return Err("cancelled".into());
        }
        let Some(dest) = safe_join(out, &e.path) else {
            x.skipped.push((e.path.clone(), "no usable path".into()));
            return Ok(());
        };
        match e.kind {
            "dir" => {
                fs::create_dir_all(&dest).map_err(|err| format!("{}: {err}", dest.display()))?;
                x.directories += 1;
            }
            "file" => {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("{}: {err}", parent.display()))?;
                }
                if fs::symlink_metadata(&dest).is_ok_and(|m| !m.is_file()) {
                    x.skipped
                        .push((e.path.clone(), "a non-file is in the way".into()));
                    return Ok(());
                }
                let f = if force {
                    OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&dest)
                } else {
                    OpenOptions::new().write(true).create_new(true).open(&dest)
                };
                let mut f = match f {
                    Ok(f) => f,
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        x.skipped
                            .push((e.path.clone(), "exists (use --force)".into()));
                        return Ok(());
                    }
                    Err(err) => return Err(format!("{}: {err}", dest.display())),
                };
                let n = io::copy(data, &mut f)
                    .map_err(|err| format!("{}: {err} (written partly)", e.path))?;
                f.flush().map_err(|err| err.to_string())?;
                x.files += 1;
                x.bytes += n;
                if n < e.size {
                    return Err(format!("{}: only {n} of {} bytes", e.path, e.size));
                }
            }
            k => x
                .skipped
                .push((e.path.clone(), format!("{k} (not extracted)"))),
        }
        Ok(())
    });
    if !x.cancelled {
        x.error = err;
    }
    Ok((h, x))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn build_ab(tar: &[u8], compressed: bool) -> Vec<u8> {
        let mut v = format!("ANDROID BACKUP\n5\n{}\nnone\n", u8::from(compressed)).into_bytes();
        if compressed {
            let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(tar).unwrap();
            v.extend(e.finish().unwrap());
        } else {
            v.extend_from_slice(tar);
        }
        v
    }

    #[test]
    fn lists_and_extracts() {
        let t = tar::build(&[
            ("apps/com.example/_manifest", b'0', b"manifest"),
            ("apps/com.example/f/notes.txt", b'0', b"hello world"),
            ("shared/0/DCIM/a.jpg", b'0', b"\xff\xd8jpeg"),
            ("apps/../../escape", b'0', b"nope"),
        ]);
        let ab = build_ab(&t, true);
        let (h, l) = list(&ab[..]).unwrap();
        assert_eq!(h.version, 5);
        assert!(h.compressed);
        assert_eq!(l.entries.len(), 4);
        assert_eq!(l.apps[0].0, "com.example");
        assert_eq!(l.shared, (1, 6));
        let dir = std::env::temp_dir().join(format!("ds-ab-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (_, x) = extract(&ab[..], &dir, false, &mut |_, _| true).unwrap();
        assert_eq!(x.files, 4);
        assert_eq!(
            fs::read(dir.join("apps/com.example/f/notes.txt")).unwrap(),
            b"hello world"
        );
        assert!(dir.join("apps/escape").exists(), "`..` is dropped");
        let (_, x) = extract(&ab[..], &dir, false, &mut |_, _| true).unwrap();
        assert_eq!(x.files, 0);
        assert_eq!(x.skipped.len(), 4);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn encrypted_is_refused() {
        let v = b"ANDROID BACKUP\n5\n1\nAES-256\nAA\nBB\n10000\nCC\nDD\n\x00\x01".to_vec();
        let e = list(&v[..]).unwrap_err();
        assert!(e.contains("encrypted"), "{e}");
        let mut br = BufReader::new(&v[..]);
        assert_eq!(header(&mut br).unwrap().pbkdf2_rounds, Some(10000));
    }

    #[test]
    fn truncated_stream_lists_what_came_before() {
        let big: Vec<u8> = (0..200_000u32).map(|i| (i * 31 % 253) as u8).collect();
        let t = tar::build(&[("apps/a/f/one", b'0', b"1"), ("apps/a/f/big", b'0', &big)]);
        let ab = build_ab(&t, true);
        let cut = &ab[..ab.len() * 2 / 3];
        let (_, l) = list(cut).unwrap();
        assert_eq!(l.entries.len(), 2);
        assert!(l.error.is_some());
    }

    #[test]
    fn fuzz_never_panics() {
        let t = tar::build(&[
            ("apps/a/_manifest", b'0', b"m"),
            ("apps/a/f/x", b'0', &[7u8; 3000]),
        ]);
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for compressed in [false, true] {
            let ab = build_ab(&t, compressed);
            for cut in (0..ab.len()).step_by(7) {
                let _ = list(&ab[..cut]);
            }
            for _ in 0..1500 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let mut v = ab.clone();
                let p = (seed >> 16) as usize % v.len();
                v[p] ^= 1 << (seed % 8);
                let _ = list(&v[..]);
            }
        }
    }
}
