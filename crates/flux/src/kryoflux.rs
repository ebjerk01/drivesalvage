// SPDX-License-Identifier: GPL-3.0-or-later
//! KryoFlux stream files (`trackCC.H.raw`, one file per track).
//!
//! A stream is a sequence of blocks named by their first byte: Flux1
//! (0x0E-0xFF, the value itself), Flux2 (0x00-0x07 and one byte), Flux3
//! (0x0C and two bytes, big-endian), Ovl16 (0x0B: add 0x10000 to the next
//! flux), Nop1/2/3 (0x08-0x0A) and OOB blocks (0x0D, type, 16-bit
//! little-endian size, payload). OOB types: 1 StreamInfo, 2 Index (stream
//! position of the next flux after the index, sample counter, index
//! counter), 3 StreamEnd (position, result code), 4 KFInfo (ASCII
//! `name=value` pairs, including `sck` and `ick`), 0x0D end of file. Stream
//! positions count the bytes of the non-OOB blocks. Flux values are sample
//! clock ticks (default sck = 24027428.57 Hz); index counters are index
//! clock ticks (default ick = 3003428.57 Hz).
//!
//! Provenance: "KryoFlux Stream File Documentation" rev. 1.1 (Jean
//! Louis-Guerin, 2013). Original code.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::error::bad;
use crate::track::{FluxTrack, RawTrack, TrackSource, MAX_FLUX_PER_TRACK};
use crate::Error;

pub const DEFAULT_SCK: f64 = 18_432_000.0 * 73.0 / 14.0 / 2.0 / 2.0;
pub const DEFAULT_ICK: f64 = 18_432_000.0 * 73.0 / 14.0 / 2.0 / 16.0;
/// Largest stream file read.
pub const MAX_FILE: u64 = 256 << 20;

/// What a stream file says besides its flux.
#[derive(Debug, Clone, Default)]
pub struct StreamMeta {
    pub sck: f64,
    pub ick: f64,
    pub info: Vec<String>,
    /// StreamEnd result code (0 = ok).
    pub result: Option<u32>,
    pub warnings: Vec<String>,
}

struct Idx {
    stream_pos: u32,
    index_counter: u32,
}

fn u32le(d: &[u8], at: usize) -> u32 {
    d.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .unwrap_or(0)
}

/// Parse one stream file.
pub fn parse_stream(d: &[u8], cyl: u8, head: u8) -> Result<(FluxTrack, StreamMeta), Error> {
    let mut meta = StreamMeta {
        sck: DEFAULT_SCK,
        ick: DEFAULT_ICK,
        ..Default::default()
    };
    let mut ticks: Vec<u64> = Vec::new();
    let mut spos: Vec<u32> = Vec::new();
    let mut idx: Vec<Idx> = Vec::new();
    let mut ovl = 0u64;
    let mut sp = 0u32;
    let mut p = 0usize;
    let trunc = || bad("KryoFlux stream: truncated block");
    while p < d.len() {
        if ticks.len() >= MAX_FLUX_PER_TRACK {
            return Err(bad("KryoFlux stream: too many flux transitions"));
        }
        let h = d[p];
        let (len, flux) = match h {
            0x00..=0x07 => {
                let b = *d.get(p + 1).ok_or_else(trunc)?;
                (2, Some((u64::from(h) << 8) | u64::from(b)))
            }
            0x08 => (1, None),
            0x09 => (2, None),
            0x0A => (3, None),
            0x0B => {
                ovl += 0x10000;
                (1, None)
            }
            0x0C => {
                let b = d.get(p + 1..p + 3).ok_or_else(trunc)?;
                (3, Some((u64::from(b[0]) << 8) | u64::from(b[1])))
            }
            0x0D => {
                let hd = d.get(p + 1..p + 4).ok_or_else(trunc)?;
                let (typ, size) = (hd[0], usize::from(u16::from_le_bytes([hd[1], hd[2]])));
                if typ == 0x0D {
                    break;
                }
                let body = d.get(p + 4..p + 4 + size).ok_or_else(trunc)?;
                match typ {
                    0x02 if size >= 12 => idx.push(Idx {
                        stream_pos: u32le(body, 0),
                        index_counter: u32le(body, 8),
                    }),
                    0x03 if size >= 8 => meta.result = Some(u32le(body, 4)),
                    0x01 if size >= 4 => {
                        let pos = u32le(body, 0);
                        if pos != sp {
                            meta.warnings.push(format!(
                                "stream position check: {pos} reported, {sp} read (bytes lost in transfer)"
                            ));
                        }
                    }
                    0x04 => {
                        let s = String::from_utf8_lossy(body);
                        for part in s.split([',', '\0']) {
                            let part = part.trim();
                            if let Some(v) = part.strip_prefix("sck=") {
                                if let Ok(x) = v.trim().parse::<f64>() {
                                    if x.is_finite() && x > 1e6 && x < 1e9 {
                                        meta.sck = x;
                                    }
                                }
                            } else if let Some(v) = part.strip_prefix("ick=") {
                                if let Ok(x) = v.trim().parse::<f64>() {
                                    if x.is_finite() && x > 1e5 && x < 1e9 {
                                        meta.ick = x;
                                    }
                                }
                            }
                            if !part.is_empty() && meta.info.len() < 64 {
                                meta.info.push(part.chars().take(200).collect());
                            }
                        }
                    }
                    _ => {}
                }
                p += 4 + size;
                continue;
            }
            _ => (1, Some(u64::from(h))),
        };
        if p + len > d.len() {
            return Err(trunc());
        }
        if let Some(v) = flux {
            ticks.push(ovl + v);
            spos.push(sp);
            ovl = 0;
        }
        p += len;
        sp = sp.wrapping_add(len as u32);
    }
    let ns_per_tick = 1e9 / meta.sck;
    let mut t = FluxTrack {
        cyl,
        head,
        flux_ns: ticks
            .iter()
            .map(|&v| (v as f64 * ns_per_tick).round().min(f64::from(u32::MAX)) as u32)
            .collect(),
        ..Default::default()
    };
    for (k, ix) in idx.iter().enumerate() {
        let at = spos.partition_point(|&s| s < ix.stream_pos);
        t.index.push(at);
        if k > 0 {
            let dt = ix.index_counter.wrapping_sub(idx[k - 1].index_counter);
            t.rev_ns.push(f64::from(dt) * 1e9 / meta.ick);
        }
    }
    if let Some(r) = meta.result.filter(|&r| r != 0) {
        meta.warnings.push(match r {
            1 => "stream end: buffering problem (the host could not keep up)".to_string(),
            2 => "stream end: no index signal".to_string(),
            n => format!("stream end: hardware status {n}"),
        });
    }
    Ok((t, meta))
}

/// A folder of KryoFlux stream files.
#[derive(Debug, Clone)]
pub struct KryoFlux {
    pub dir: PathBuf,
    pub prefix: String,
    files: BTreeMap<(u8, u8), PathBuf>,
    first_meta: Option<(f64, f64, Vec<String>)>,
}

/// `(prefix, cylinder, head)` of a `prefixCC.H.raw` name.
pub fn parse_name(name: &str) -> Option<(String, u8, u8)> {
    let stem = name.strip_suffix(".raw")?;
    let (rest, head) = stem.rsplit_once('.')?;
    let head: u8 = head.parse().ok().filter(|&h| h <= 1)?;
    let digits = rest.len() - rest.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 || digits > 3 {
        return None;
    }
    let (prefix, cyl) = rest.split_at(rest.len() - digits);
    Some((prefix.to_string(), cyl.parse().ok()?, head))
}

impl KryoFlux {
    /// Open a folder of stream files, or the folder of one stream file
    /// (then only files with its prefix).
    pub fn open(path: &Path) -> Result<KryoFlux, Error> {
        let (dir, want) = if path.is_dir() {
            (path.to_path_buf(), None)
        } else {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let (prefix, _, _) = parse_name(name).ok_or_else(|| {
                bad(format!(
                    "{}: not a KryoFlux stream file name (expected trackCC.H.raw)",
                    path.display()
                ))
            })?;
            let dir = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            (dir.to_path_buf(), Some(prefix))
        };
        let mut by_prefix: BTreeMap<String, BTreeMap<(u8, u8), PathBuf>> = BTreeMap::new();
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            let Some(name) = e.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if let Some((prefix, c, h)) = parse_name(&name) {
                if want.as_ref().is_none_or(|w| *w == prefix) && e.path().is_file() {
                    by_prefix
                        .entry(prefix)
                        .or_default()
                        .insert((c, h), e.path());
                }
            }
        }
        let (prefix, files) = by_prefix
            .into_iter()
            .max_by_key(|(_, f)| f.len())
            .ok_or_else(|| {
                bad(format!(
                    "{}: no KryoFlux stream files (trackCC.H.raw)",
                    dir.display()
                ))
            })?;
        let mut k = KryoFlux {
            dir,
            prefix,
            files,
            first_meta: None,
        };
        if let Some(p) = k.files.values().next() {
            if let Ok(d) = read_capped(p) {
                if let Ok((_, m)) = parse_stream(&d, 0, 0) {
                    k.first_meta = Some((m.sck, m.ick, m.info));
                }
            }
        }
        Ok(k)
    }
}

fn read_capped(p: &Path) -> Result<Vec<u8>, Error> {
    let len = std::fs::metadata(p)?.len();
    if len > MAX_FILE {
        return Err(bad(format!(
            "{}: {len} bytes is too large for a stream file",
            p.display()
        )));
    }
    Ok(std::fs::read(p)?)
}

impl TrackSource for KryoFlux {
    fn format_name(&self) -> &'static str {
        "KryoFlux stream files"
    }

    fn tracks(&self) -> Vec<(u8, u8)> {
        self.files.keys().copied().collect()
    }

    fn read_track(&self, cyl: u8, head: u8) -> Result<RawTrack, Error> {
        let p = self
            .files
            .get(&(cyl, head))
            .ok_or_else(|| bad(format!("track {cyl}.{head} has no stream file")))?;
        let d = read_capped(p)?;
        let (t, _) = parse_stream(&d, cyl, head)?;
        Ok(RawTrack::Flux(t))
    }

    fn details(&self) -> Vec<(String, String)> {
        let mut v = vec![
            ("folder".into(), self.dir.display().to_string()),
            ("files".into(), self.files.len().to_string()),
        ];
        if let Some((sck, ick, info)) = &self.first_meta {
            v.push(("sck_hz".into(), format!("{sck:.3}")));
            v.push(("ick_hz".into(), format!("{ick:.3}")));
            for kv in info
                .iter()
                .filter(|s| s.starts_with("name=") || s.starts_with("version="))
            {
                if let Some((k, val)) = kv.split_once('=') {
                    v.push((format!("kf_{k}"), val.to_string()));
                }
            }
        }
        v
    }

    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(parse_name("track00.0.raw"), Some(("track".into(), 0, 0)));
        assert_eq!(parse_name("track79.1.raw"), Some(("track".into(), 79, 1)));
        assert_eq!(parse_name("disk1_04.1.raw"), Some(("disk1_".into(), 4, 1)));
        assert_eq!(parse_name("track00.2.raw"), None);
        assert_eq!(parse_name("track.0.raw"), None);
        assert_eq!(parse_name("track00.0.scp"), None);
    }

    #[test]
    fn blocks() {
        // Flux1 0x20, Nop2, Flux2 0x0123, Ovl16 + Flux3 0x0800, index OOB
        // pointing at the 4th flux, Flux1 0xFF, EOF.
        let mut d = vec![0x20, 0x09, 0x00, 0x01, 0x23, 0x0B, 0x0C, 0x08, 0x00];
        let sp = d.len() as u32;
        d.extend_from_slice(&[0x0D, 0x02, 12, 0]);
        d.extend_from_slice(&sp.to_le_bytes());
        d.extend_from_slice(&[0; 8]);
        d.push(0xFF);
        d.extend_from_slice(&[0x0D, 0x0D, 0x0D, 0x0D]);
        let (t, m) = parse_stream(&d, 3, 1).unwrap();
        let ticks: Vec<u64> = t
            .flux_ns
            .iter()
            .map(|&n| (f64::from(n) * m.sck / 1e9).round() as u64)
            .collect();
        assert_eq!(ticks, vec![0x20, 0x123, 0x10800, 0xFF]);
        assert_eq!(t.index, vec![3]);
        assert!(parse_stream(&[0x0C, 1], 0, 0).is_err());
    }
}
