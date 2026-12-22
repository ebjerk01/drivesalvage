// SPDX-License-Identifier: GPL-3.0-or-later
//! Partial recovery of damaged files: how much of a photo, image or media file
//! with unrescued holes is still usable, a preview of what decodes, and a
//! shortened "partial" copy that ordinary programs can open.
//!
//! Given the bytes of one file (unrescued bytes set to zero) and the byte
//! ranges that were not rescued, [`analyze`] detects the format by its magic
//! number (the file name extension is only a hint), walks its structure and
//! decodes as far as the data allows:
//!
//! - JPEG ([`jpeg`]): marker walk, and for baseline / extended sequential
//!   Huffman files a full decode MCU by MCU, so the report says which MCU rows
//!   decode before the first damaged byte and, with restart markers, which
//!   decode again after it. Progressive files: the scans before the damage and
//!   a DC (1:8) preview.
//! - PNG ([`png`]): chunk walk with CRC check, IDAT inflated up to the first
//!   damaged byte, scanlines unfiltered.
//! - GIF ([`gif`]): block walk, frame count, the first frame LZW-decoded.
//! - MPEG audio ([`mpa`], MP1/MP2/MP3): frames intact before the damage.
//! - MPEG program streams ([`mpegps`], `.mpg`, `.vob`, `.dat`): packs intact
//!   before the damage.
//!
//! [`photorec`] runs the external PhotoRec carver over a whole image.
//!
//! # Provenance
//!
//! Written from public specifications only: ITU-T T.81 (JPEG; Annexes A, B, C,
//! F and G), JFIF 1.02, Adobe Technical Note 5116 (the APP14 colour transform
//! flag), the W3C PNG specification (second edition), CompuServe GIF89a,
//! ISO/IEC 11172-3 and 13818-3 (MPEG audio frame header) and ISO/IEC 11172-1
//! and 13818-1 (pack headers), as each module cites. No source code of any
//! decoder or carver (libjpeg, libpng, giflib, image-rs, PhotoRec, ...) was
//! read. PhotoRec is only run as an external program.
//!
//! # Safety
//!
//! Analysis works on a byte slice in memory and never panics on hostile input:
//! every read is bounds-checked, image dimensions are capped
//! ([`MAX_DIMENSION`], [`MAX_PIXELS`]), previews are box-downscaled while they
//! are decoded so their memory is bounded, and every loop advances. The fuzz
//! tests feed truncated, bit-flipped and random inputs to every parser.

pub mod canvas;
pub mod gif;
pub mod jpeg;
pub mod mpa;
pub mod mpegps;
pub mod photorec;
pub mod png;
pub mod testkit;

use serde::Serialize;

/// Largest width or height decoded.
pub const MAX_DIMENSION: u32 = 16384;
/// Most pixels decoded (larger images are only reported).
pub const MAX_PIXELS: u64 = 100_000_000;
/// Default longest side of a preview.
pub const PREVIEW_SIDE: u32 = 1024;

/// A half-open byte range `[start, end)` of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct Span {
    /// First byte.
    pub start: u64,
    /// One past the last byte.
    pub end: u64,
}

impl Span {
    /// A range; `end` is clamped to be at least `start`.
    pub fn new(start: u64, end: u64) -> Self {
        Span {
            start,
            end: end.max(start),
        }
    }
}

/// The unrescued ranges of a file, sorted, merged and clipped to its length.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Holes {
    v: Vec<(usize, usize)>,
}

impl Holes {
    /// From arbitrary ranges, clipped to `len` bytes.
    pub fn new(ranges: &[Span], len: usize) -> Self {
        let mut r: Vec<(usize, usize)> = ranges
            .iter()
            .map(|s| {
                (
                    usize::try_from(s.start).unwrap_or(usize::MAX).min(len),
                    usize::try_from(s.end).unwrap_or(usize::MAX).min(len),
                )
            })
            .filter(|(a, b)| a < b)
            .collect();
        r.sort_unstable();
        let mut v: Vec<(usize, usize)> = Vec::with_capacity(r.len());
        for (a, b) in r {
            match v.last_mut() {
                Some(l) if a <= l.1 => l.1 = l.1.max(b),
                _ => v.push((a, b)),
            }
        }
        Holes { v }
    }

    /// No holes.
    pub fn none() -> Self {
        Holes::default()
    }

    /// Whether there are no holes.
    pub fn is_empty(&self) -> bool {
        self.v.is_empty()
    }

    /// First unrescued byte.
    pub fn first(&self) -> Option<usize> {
        self.v.first().map(|r| r.0)
    }

    /// Total unrescued bytes.
    pub fn total(&self) -> u64 {
        self.v.iter().map(|r| (r.1 - r.0) as u64).sum()
    }

    /// Whether any byte of `[start, end)` is unrescued.
    pub fn overlaps(&self, start: usize, end: usize) -> bool {
        if start >= end {
            return false;
        }
        // First hole ending after `start`.
        let i = self.v.partition_point(|r| r.1 <= start);
        self.v.get(i).is_some_and(|r| r.0 < end)
    }

    /// `pos`, or the end of the hole containing it.
    pub fn skip(&self, pos: usize) -> usize {
        let i = self.v.partition_point(|r| r.1 <= pos);
        match self.v.get(i) {
            Some(r) if r.0 <= pos => r.1,
            _ => pos,
        }
    }

    /// First unrescued byte at or after `pos`.
    pub fn next_from(&self, pos: usize) -> Option<usize> {
        let i = self.v.partition_point(|r| r.1 <= pos);
        self.v.get(i).map(|r| r.0.max(pos))
    }

    /// The ranges.
    pub fn spans(&self) -> Vec<Span> {
        self.v
            .iter()
            .map(|r| Span::new(r.0 as u64, r.1 as u64))
            .collect()
    }
}

/// File format recognised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// JPEG (JFIF / Exif / plain T.81 interchange format).
    Jpeg,
    /// PNG.
    Png,
    /// GIF87a / GIF89a.
    Gif,
    /// MPEG-1/2/2.5 audio layer I, II or III.
    MpegAudio,
    /// MPEG-1 or MPEG-2 program stream (also Video CD and DVD video).
    MpegPs,
    /// Not recognised.
    Unknown,
}

impl Format {
    /// Human name.
    pub fn name(self) -> &'static str {
        match self {
            Format::Jpeg => "JPEG",
            Format::Png => "PNG",
            Format::Gif => "GIF",
            Format::MpegAudio => "MPEG audio",
            Format::MpegPs => "MPEG program stream",
            Format::Unknown => "unknown format",
        }
    }

    /// File name extension for the partial copy (without the dot).
    pub fn extension(self) -> Option<&'static str> {
        match self {
            Format::Jpeg => Some("jpg"),
            Format::Png => Some("png"),
            Format::Gif => Some("gif"),
            Format::MpegAudio => Some("mp3"),
            Format::MpegPs => Some("mpg"),
            Format::Unknown => None,
        }
    }
}

/// A run of units `[first, end)` (rows, frames, packs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct UnitRange {
    /// First unit.
    pub first: u64,
    /// One past the last unit.
    pub end: u64,
}

/// Ranges of `false` in a bitmap.
pub(crate) fn false_runs(ok: &[bool]) -> Vec<UnitRange> {
    let mut v = Vec::new();
    let mut i = 0;
    while i < ok.len() {
        if ok[i] {
            i += 1;
            continue;
        }
        let s = i;
        while i < ok.len() && !ok[i] {
            i += 1;
        }
        v.push(UnitRange {
            first: s as u64,
            end: i as u64,
        });
    }
    v
}

/// How much of a file is usable, in the format's natural unit.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Usable {
    /// `mcu_rows` (JPEG), `rows` (PNG, GIF), `scans` (progressive JPEG),
    /// `frames` (MPEG audio) or `packs` (MPEG program stream).
    pub unit: &'static str,
    /// Units in the whole file (for audio and program streams partly
    /// estimated where a hole hides them).
    pub total: u64,
    /// Units complete before the first damaged byte (or the first decode error).
    pub before_damage: u64,
    /// Units decoded in all, including those after a resynchronisation.
    pub decoded: u64,
    /// Units not decoded.
    pub lost: Vec<UnitRange>,
    /// `decoded / total` in percent.
    pub percent: f64,
}

impl Usable {
    pub(crate) fn new(unit: &'static str, total: u64, before: u64, ok: &[bool]) -> Self {
        let decoded = ok.iter().filter(|b| **b).count() as u64;
        Usable {
            unit,
            total,
            before_damage: before,
            decoded,
            lost: false_runs(ok),
            percent: percent(decoded, total),
        }
    }

    pub(crate) fn simple(unit: &'static str, total: u64, before: u64) -> Self {
        Usable {
            unit,
            total,
            before_damage: before,
            decoded: before,
            lost: if before < total {
                vec![UnitRange {
                    first: before,
                    end: total,
                }]
            } else {
                Vec::new()
            },
            percent: percent(before, total),
        }
    }
}

pub(crate) fn percent(a: u64, b: u64) -> f64 {
    if b == 0 {
        0.0
    } else {
        (a as f64 * 1000.0 / b as f64).round() / 10.0
    }
}

/// What the partial copy holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PartialInfo {
    /// Bytes in the partial copy.
    pub bytes: u64,
    /// How it was made.
    pub method: String,
}

/// Format-specific findings.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Details {
    /// JPEG.
    Jpeg(jpeg::JpegInfo),
    /// PNG.
    Png(png::PngInfo),
    /// GIF.
    Gif(gif::GifInfo),
    /// MPEG audio.
    MpegAudio(mpa::MpaInfo),
    /// MPEG program stream.
    MpegPs(mpegps::PsInfo),
    /// Nothing format-specific.
    None,
}

/// The analysis of one file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Analysis {
    /// Format found.
    pub format: Format,
    /// Whether the format came from the magic number (`magic`) or only from
    /// the extension (`extension`; the start of the file is damaged).
    pub detected_by: &'static str,
    /// File size.
    pub size: u64,
    /// Unrescued bytes.
    pub damaged_bytes: u64,
    /// First unrescued byte.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_damaged_offset: Option<u64>,
    /// Image width, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Image height, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// How much is usable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usable: Option<Usable>,
    /// Playable seconds before the damage (audio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds_before_damage: Option<f64>,
    /// One line for humans.
    pub summary: String,
    /// What the partial copy holds (when one was made).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<PartialInfo>,
    /// Remarks.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Format details.
    pub details: Details,
}

/// Analysis options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalyzeOptions {
    /// Make a preview PNG (images).
    pub preview: bool,
    /// Longest side of the preview.
    pub preview_side: u32,
    /// Make the partial copy.
    pub partial: bool,
}

impl Default for AnalyzeOptions {
    fn default() -> Self {
        AnalyzeOptions {
            preview: true,
            preview_side: PREVIEW_SIDE,
            partial: true,
        }
    }
}

/// Analysis plus the files to write.
#[derive(Debug, Clone, PartialEq)]
pub struct Salvage {
    /// The report.
    pub analysis: Analysis,
    /// Preview PNG bytes.
    pub preview: Option<Vec<u8>>,
    /// Partial copy bytes (see [`Analysis::partial`]).
    pub partial: Option<Vec<u8>>,
}

/// What a format module returns.
pub(crate) struct Outcome {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub usable: Option<Usable>,
    pub seconds: Option<f64>,
    pub summary: String,
    pub notes: Vec<String>,
    pub details: Details,
    pub preview: Option<Vec<u8>>,
    pub partial: Option<(Vec<u8>, String)>,
}

impl Outcome {
    pub(crate) fn failed(summary: impl Into<String>, details: Details) -> Self {
        Outcome {
            width: None,
            height: None,
            usable: None,
            seconds: None,
            summary: summary.into(),
            notes: Vec::new(),
            details,
            preview: None,
            partial: None,
        }
    }
}

/// Whether the file name's extension is one of the formats analysed (used to
/// pick intact files worth previewing).
pub fn known_extension(name: &str) -> bool {
    matches!(
        ext_of(name).as_str(),
        "jpg"
            | "jpeg"
            | "jpe"
            | "jfif"
            | "png"
            | "gif"
            | "mp3"
            | "mp2"
            | "mp1"
            | "mpa"
            | "mpg"
            | "mpeg"
            | "vob"
            | "dat"
            | "m2p"
            | "mpe"
    )
}

fn ext_of(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Format from the magic number, else (when the first bytes are damaged) from
/// the extension. Returns the format and how it was found.
pub fn detect(name: &str, data: &[u8], holes: &Holes) -> (Format, &'static str) {
    let head_ok = |n: usize| data.len() >= n && !holes.overlaps(0, n);
    if head_ok(3) && data[..3] == [0xFF, 0xD8, 0xFF] {
        return (Format::Jpeg, "magic");
    }
    if head_ok(8) && data[..8] == png::SIGNATURE {
        return (Format::Png, "magic");
    }
    if head_ok(6) && (&data[..6] == b"GIF87a" || &data[..6] == b"GIF89a") {
        return (Format::Gif, "magic");
    }
    if head_ok(5) && data[..4] == [0, 0, 1, 0xBA] {
        return (Format::MpegPs, "magic");
    }
    if head_ok(10) && &data[..3] == b"ID3" {
        return (Format::MpegAudio, "magic");
    }
    if head_ok(4) && mpa::Header::parse(&data[..4]).is_some() {
        // A frame header at 0 confirmed by the next one.
        if mpa::confirmed_at(data, holes, 0) {
            return (Format::MpegAudio, "magic");
        }
    }
    let by_ext = match ext_of(name).as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => Format::Jpeg,
        "png" => Format::Png,
        "gif" => Format::Gif,
        "mp3" | "mp2" | "mp1" | "mpa" => Format::MpegAudio,
        "mpg" | "mpeg" | "vob" | "dat" | "m2p" | "mpe" => Format::MpegPs,
        _ => Format::Unknown,
    };
    if by_ext != Format::Unknown && !data.is_empty() && holes.overlaps(0, 16) {
        return (by_ext, "extension");
    }
    if by_ext == Format::MpegPs && mpegps::find_pack(data, holes, 0).is_some() {
        // Video CD .dat files read through ISO 9660 start with a RIFF header.
        return (Format::MpegPs, "extension");
    }
    if by_ext == Format::MpegAudio && mpa::find_sync(data, holes, 0, data.len()).is_some() {
        return (Format::MpegAudio, "extension");
    }
    (Format::Unknown, "none")
}

/// Analyse one file. `data` holds its bytes with unrescued bytes zeroed;
/// `damaged` lists the unrescued ranges (file offsets).
pub fn analyze(name: &str, data: &[u8], damaged: &[Span], opts: &AnalyzeOptions) -> Salvage {
    let holes = Holes::new(damaged, data.len());
    let (format, by) = detect(name, data, &holes);
    let o = match format {
        Format::Jpeg => jpeg::analyze(data, &holes, opts),
        Format::Png => png::analyze(data, &holes, opts),
        Format::Gif => gif::analyze(data, &holes, opts),
        Format::MpegAudio => mpa::analyze(data, &holes, opts),
        Format::MpegPs => mpegps::analyze(data, &holes, opts),
        Format::Unknown => {
            let mut o = Outcome::failed(
                match holes.first() {
                    Some(f) => format!("unknown format; {} bytes before the first damaged byte", f),
                    None => "unknown format; no damage".to_string(),
                },
                Details::None,
            );
            if opts.partial {
                if let Some(f) = holes.first() {
                    if f > 0 {
                        o.partial = Some((
                            data[..f].to_vec(),
                            format!(
                                "the first {f} bytes (everything before the first damaged byte)"
                            ),
                        ));
                    }
                }
            }
            o
        }
    };
    let mut notes = o.notes;
    if by == "extension" {
        notes.insert(
            0,
            "the start of the file is damaged; format taken from the file name".into(),
        );
    }
    let partial_info = o.partial.as_ref().map(|(b, m)| PartialInfo {
        bytes: b.len() as u64,
        method: m.clone(),
    });
    Salvage {
        analysis: Analysis {
            format,
            detected_by: by,
            size: data.len() as u64,
            damaged_bytes: holes.total(),
            first_damaged_offset: holes.first().map(|f| f as u64),
            width: o.width,
            height: o.height,
            usable: o.usable,
            seconds_before_damage: o.seconds,
            summary: o.summary,
            partial: partial_info,
            notes,
            details: o.details,
        },
        preview: if opts.preview { o.preview } else { None },
        partial: if opts.partial {
            o.partial.map(|p| p.0)
        } else {
            None
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holes_merge_clip_and_query() {
        let h = Holes::new(
            &[
                Span::new(10, 20),
                Span::new(15, 30),
                Span::new(50, 60),
                Span::new(90, 200),
                Span::new(5, 5),
            ],
            100,
        );
        assert_eq!(
            h.spans(),
            [Span::new(10, 30), Span::new(50, 60), Span::new(90, 100)]
        );
        assert_eq!(h.first(), Some(10));
        assert_eq!(h.total(), 40);
        assert!(!h.overlaps(0, 10));
        assert!(h.overlaps(0, 11));
        assert!(!h.overlaps(30, 50));
        assert!(h.overlaps(59, 61));
        assert!(!h.overlaps(20, 20));
        assert_eq!(h.skip(12), 30);
        assert_eq!(h.skip(30), 30);
        assert_eq!(h.next_from(31), Some(50));
        assert_eq!(h.next_from(55), Some(55));
        assert_eq!(Holes::new(&[], 10).next_from(0), None);
    }

    #[test]
    fn detects_by_magic_then_extension() {
        let none = Holes::none();
        assert_eq!(
            detect("x", &[0xFF, 0xD8, 0xFF, 0xE0], &none).0,
            Format::Jpeg
        );
        assert_eq!(detect("x", &png::SIGNATURE, &none).0, Format::Png);
        assert_eq!(detect("x", b"GIF89a", &none).0, Format::Gif);
        let d = vec![0u8; 64];
        let h = Holes::new(&[Span::new(0, 64)], 64);
        assert_eq!(detect("a.JPG", &d, &h), (Format::Jpeg, "extension"));
        assert_eq!(detect("a.txt", &d, &h).0, Format::Unknown);
        assert_eq!(detect("a.jpg", &d, &none).0, Format::Unknown);
    }

    #[test]
    fn unknown_format_reports_first_damage_and_prefix() {
        let mut d = vec![7u8; 100];
        d[40..60].fill(0);
        let s = analyze(
            "x.bin",
            &d,
            &[Span::new(40, 60)],
            &AnalyzeOptions::default(),
        );
        assert_eq!(s.analysis.format, Format::Unknown);
        assert_eq!(s.analysis.first_damaged_offset, Some(40));
        assert_eq!(s.analysis.damaged_bytes, 20);
        assert_eq!(s.partial.as_deref(), Some(&d[..40]));
        assert!(s.preview.is_none());
    }
}
