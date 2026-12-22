// SPDX-License-Identifier: GPL-3.0-or-later
//! Verifies a finished rip against its JSON report: recomputes the CRC-32 and
//! the AccurateRip v1/v2 checksums of every track file (WAV or FLAC) and of the
//! single-file image, and optionally compares them with the AccurateRip
//! database. Reads only files; never touches a drive.
//!
//! Provenance: our own report format ([`crate::session::RipResult`]); checksum
//! definitions in [`crate::accuraterip`]. Original code.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use drivesalvage_merge::crc32::Crc32;

use crate::accuraterip::{self, ArCrc, DiscId, TrackMatch};
use crate::flac::Decoder;
use crate::rip::SPS;
use crate::session::Fetch;
use crate::wav;

/// One checked file or track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Checked {
    /// Track number (0: hidden track one audio); `None` for the whole image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track: Option<u8>,
    pub file: String,
    pub expected_crc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_crc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuraterip_v1: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuraterip_v2: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuraterip: Option<TrackMatch>,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The outcome of a verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verified {
    pub report: String,
    pub checked: Vec<Checked>,
    pub looked_up: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lookup_error: Option<String>,
    /// Every file matches the CRCs of the report.
    pub ok: bool,
}

fn hex(v: u32) -> String {
    format!("{v:08X}")
}

/// Streams the PCM of a WAV or FLAC file to `sink`.
pub fn stream_audio(path: &Path, sink: &mut dyn FnMut(&[u8])) -> Result<u64, String> {
    let e = |x: String| format!("{}: {x}", path.display());
    let f = File::open(path).map_err(|x| e(x.to_string()))?;
    let mut r = BufReader::new(f);
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).map_err(|x| e(x.to_string()))?;
    r.seek(SeekFrom::Start(0)).map_err(|x| e(x.to_string()))?;
    let mut total = 0u64;
    if &magic == b"fLaC" {
        let mut d = Decoder::new(r).map_err(|x| e(x.0))?;
        let i = d.info();
        if i.sample_rate != 44_100 || i.channels != 2 || i.bits != 16 {
            return Err(e("not CD audio (44.1 kHz, 2 channels, 16 bits)".into()));
        }
        while let Some(pcm) = d.next_frame().map_err(|x| e(x.0))? {
            total += pcm.len() as u64;
            sink(&pcm);
        }
    } else {
        let (off, len) = wav::locate(&mut r).map_err(e)?;
        r.seek(SeekFrom::Start(off)).map_err(|x| e(x.to_string()))?;
        let mut left = len;
        let mut buf = vec![0u8; 1 << 16];
        while left > 0 {
            let n = left.min(buf.len() as u64) as usize;
            r.read_exact(&mut buf[..n])
                .map_err(|x| e(format!("truncated data: {x}")))?;
            sink(&buf[..n]);
            left -= n as u64;
            total += n as u64;
        }
    }
    Ok(total)
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn i(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(Value::as_i64)
}

/// Verifies the rip described by the JSON report at `report`.
pub fn verify(report: &Path, fetch: Option<Fetch<'_>>) -> Result<Verified, String> {
    let text = std::fs::read_to_string(report)
        .map_err(|e| format!("cannot read {}: {e}", report.display()))?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{}: not a rip report: {e}", report.display()))?;
    if s(&v, "tool") != Some("drivesalvage") || v.get("tracks").is_none() {
        return Err(format!(
            "{}: not a drivesalvage audio rip report",
            report.display()
        ));
    }
    let dir = report.parent().unwrap_or(Path::new("."));
    let toc: Vec<i64> = v
        .pointer("/disc/tracks")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|t| i(t, "number")).collect())
        .unwrap_or_default();
    let pos = |n: i64| toc.iter().position(|&x| x == n);
    let empty = Vec::new();
    let tracks = v.get("tracks").and_then(Value::as_array).unwrap_or(&empty);
    let mut checked = Vec::new();
    let mut ar_crcs: Vec<Option<(u32, u32)>> = vec![None; toc.len()];
    let mut file_track = |t: &Value, number: u8| -> Option<Checked> {
        let file = s(t, "file")?;
        let expected = s(t, "copy_crc").unwrap_or("").to_string();
        let (start, end) = (i(t, "start").unwrap_or(0), i(t, "end").unwrap_or(0));
        let samples = ((end - start).max(0) * SPS) as u32;
        let p = pos(i64::from(number));
        let mut ar = (number > 0)
            .then(|| ArCrc::new(samples, p == Some(0), p.is_some_and(|p| p + 1 == toc.len())));
        let mut crc = Crc32::new();
        let res = stream_audio(&dir.join(file), &mut |b| {
            crc.update(b);
            if let Some(a) = &mut ar {
                a.update(b);
            }
        });
        let mut c = Checked {
            track: Some(number),
            file: file.into(),
            expected_crc: expected.clone(),
            actual_crc: None,
            accuraterip_v1: None,
            accuraterip_v2: None,
            accuraterip: None,
            ok: false,
            error: None,
        };
        match res {
            Ok(len) if len != u64::from(samples) * 4 => {
                c.error = Some(format!(
                    "length {} samples, the report says {samples}",
                    len / 4
                ))
            }
            Ok(_) => {
                let got = hex(crc.finish());
                c.ok = got.eq_ignore_ascii_case(&expected);
                c.actual_crc = Some(got);
                if let Some(a) = ar {
                    let (v1, v2) = a.finish();
                    c.accuraterip_v1 = Some(hex(v1));
                    c.accuraterip_v2 = Some(hex(v2));
                    if let Some(p) = p {
                        ar_crcs[p] = Some((v1, v2));
                    }
                }
            }
            Err(e) => c.error = Some(e),
        }
        Some(c)
    };
    if let Some(h) = v.get("htoa") {
        if let Some(c) = file_track(h, 0) {
            checked.push(c);
        }
    }
    for t in tracks {
        let n = i(t, "number").unwrap_or(0).clamp(0, 99) as u8;
        if let Some(c) = file_track(t, n) {
            checked.push(c);
        }
    }
    // The image, and per track from it when there are no track files.
    if let (Some(img), Some(exp)) = (s(&v, "image"), s(&v, "image_copy_crc")) {
        let base = i(&v, "image_start").unwrap_or(0);
        let spans: Vec<(u8, i64, i64, Option<usize>)> = tracks
            .iter()
            .map(|t| {
                let n = i(t, "number").unwrap_or(0).clamp(0, 99);
                (
                    n as u8,
                    (i(t, "start").unwrap_or(0) - base) * SPS * 4,
                    (i(t, "end").unwrap_or(0) - base) * SPS * 4,
                    pos(n),
                )
            })
            .collect();
        let need_tracks = ar_crcs.iter().all(Option::is_none);
        let mut ars: Vec<Option<ArCrc>> = spans
            .iter()
            .map(|&(_, a, b, p)| {
                Some(ArCrc::new(
                    ((b - a) / 4) as u32,
                    p == Some(0),
                    p.is_some_and(|p| p + 1 == toc.len()),
                ))
            })
            .collect();
        let mut crc = Crc32::new();
        let mut at = 0i64;
        let res = stream_audio(&dir.join(img), &mut |b| {
            crc.update(b);
            if need_tracks {
                for (k, &(_, a, e, _)) in spans.iter().enumerate() {
                    let lo = a.max(at);
                    let hi = e.min(at + b.len() as i64);
                    if lo < hi {
                        if let Some(x) = &mut ars[k] {
                            x.update(&b[(lo - at) as usize..(hi - at) as usize]);
                        }
                    }
                }
            }
            at += b.len() as i64;
        });
        let mut c = Checked {
            track: None,
            file: img.into(),
            expected_crc: exp.into(),
            actual_crc: None,
            accuraterip_v1: None,
            accuraterip_v2: None,
            accuraterip: None,
            ok: false,
            error: None,
        };
        match res {
            Ok(_) => {
                let got = hex(crc.finish());
                c.ok = got.eq_ignore_ascii_case(exp);
                c.actual_crc = Some(got);
                if need_tracks {
                    for (k, &(_, _, _, p)) in spans.iter().enumerate() {
                        if let (Some(p), Some(x)) = (p, ars[k].take()) {
                            ar_crcs[p] = Some(x.finish());
                        }
                    }
                }
            }
            Err(e) => c.error = Some(e),
        }
        checked.push(c);
    }
    if checked.is_empty() {
        return Err("the report names no audio files".into());
    }
    let mut out = Verified {
        report: report.display().to_string(),
        ok: checked.iter().all(|c| c.ok),
        checked,
        looked_up: false,
        lookup_error: None,
    };
    if let Some(f) = fetch {
        out.looked_up = true;
        let id = v.pointer("/disc/accuraterip");
        let g = |k: &str| id.and_then(|x| x.get(k)).and_then(Value::as_u64);
        let id = DiscId {
            tracks: g("tracks").unwrap_or(0) as u8,
            id1: g("id1").unwrap_or(0) as u32,
            id2: g("id2").unwrap_or(0) as u32,
            cddb: g("cddb").unwrap_or(0) as u32,
        };
        match f(&id.url()) {
            Ok(Some(body)) => match accuraterip::parse_response(&body) {
                Ok(blocks) => {
                    let m = accuraterip::compare(&id, &blocks, &ar_crcs);
                    for c in &mut out.checked {
                        let p = c.track.and_then(|n| pos(i64::from(n)));
                        if let Some(p) = p {
                            c.accuraterip =
                                m.iter().find(|x| usize::from(x.track) == p + 1).cloned();
                        }
                    }
                    if out.checked.iter().all(|c| c.track.is_none()) {
                        // Image only: report the matches per track.
                        for x in m {
                            out.checked.push(Checked {
                                track: toc
                                    .get(usize::from(x.track).wrapping_sub(1))
                                    .map(|&n| n as u8),
                                file: String::new(),
                                expected_crc: String::new(),
                                actual_crc: None,
                                accuraterip_v1: None,
                                accuraterip_v2: None,
                                accuraterip: Some(x),
                                ok: true,
                                error: None,
                            });
                        }
                    }
                }
                Err(e) => out.lookup_error = Some(format!("unreadable AccurateRip response: {e}")),
            },
            Ok(None) => {
                out.lookup_error = Some("the disc is not in the AccurateRip database".into())
            }
            Err(e) => out.lookup_error = Some(e),
        }
    }
    Ok(out)
}
