// SPDX-License-Identifier: GPL-3.0-or-later
//! A whole rip: read the audio, settle the metadata from the Q sub-channel,
//! write the tracks (WAV or FLAC), the single-file image with its cue sheet,
//! a human-readable log and a JSON report, and compare with AccurateRip.
//!
//! Outputs are written to temporary files and renamed into place together at
//! the end; existing files are never replaced unless `force` is set
//! (`drivesalvage_formats::fsio`). The raw PCM of the rip is kept in a
//! temporary file in the output directory and removed afterwards.
//!
//! Provenance: the CDRWIN cue sheet keywords as documented publicly (through
//! `drivesalvage_formats::cue`); Vorbis comment field names as recommended by
//! the Xiph.org "Ogg Vorbis I format specification: comment field and header
//! specification"; the log layout is our own. Original code.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_formats::cue::{self, CueFile, CueIndex, CueSheet, CueTrack, CueTrackType};
use drivesalvage_formats::fsio::{check_outputs, Outputs};
use drivesalvage_formats::{CdText, FileKind, Flags};
use drivesalvage_merge::crc32::Crc32;
use drivesalvage_transport::Transport;

use crate::accuraterip::{self, ArCrc, DiscId, TrackMatch};
use crate::disc::{apply_q, DiscInfo, DriveInfo};
use crate::flac::Encoder;
use crate::rip::{rip_pcm, Event, PcmReport, RipMode, RipOptions, SPS};
use crate::wav;

/// Output audio format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioFormat {
    Wav,
    Flac,
}

impl AudioFormat {
    pub fn ext(self) -> &'static str {
        match self {
            AudioFormat::Wav => "wav",
            AudioFormat::Flac => "flac",
        }
    }

    pub fn parse(s: &str) -> Option<AudioFormat> {
        match s {
            "wav" => Some(AudioFormat::Wav),
            "flac" => Some(AudioFormat::Flac),
            _ => None,
        }
    }
}

/// What to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputOptions {
    pub dir: PathBuf,
    /// Base name of the image, cue sheet and logs.
    pub name: String,
    pub format: AudioFormat,
    /// One file per track (gaps appended to the previous track) and a cue
    /// sheet for them.
    pub per_track: bool,
    /// One file for the whole audio session and a cue sheet for it.
    pub image: bool,
    /// Rip hidden track one audio into its own file (when not silent).
    pub htoa: bool,
    pub force: bool,
    /// Only these tracks (per-track files only; the image is always whole).
    pub only: Option<Vec<u8>>,
    /// Data tracks already written by the data path: `(track, file name in
    /// dir, raw 2352-byte sectors)`, for the cue sheets.
    pub data_files: Vec<(u8, String)>,
}

/// How each track came out.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrackResult {
    /// Track number; 0 for hidden track one audio.
    pub number: u8,
    /// LBA range of the file (index 01 to the next track's index 01).
    pub start: i64,
    pub end: i64,
    pub pregap_sectors: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_crc: Option<String>,
    pub copy_crc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuraterip_v1: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuraterip_v2: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuraterip: Option<TrackMatch>,
    /// Highest absolute sample, percent of full scale.
    pub peak_percent: f64,
    pub silent: bool,
    pub suspicious: Vec<SuspectOut>,
    pub status: String,
}

/// A suspicious stretch within a track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SuspectOut {
    /// Time from the track's index 01, `m:ss.mmm`.
    pub from: String,
    pub to: String,
    pub samples: i64,
    pub reason: String,
}

/// The AccurateRip part of a result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArOut {
    pub id: DiscId,
    pub url: String,
    pub looked_up: bool,
    /// The disc is in the database.
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The outcome of a rip.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RipResult {
    pub tool: &'static str,
    pub version: &'static str,
    pub drive: DriveInfo,
    pub disc: DiscInfo,
    pub options: RipOptions,
    pub read: PcmReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub htoa: Option<TrackResult>,
    pub tracks: Vec<TrackResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_copy_crc: Option<String>,
    /// LBA of the image's first sector.
    pub image_start: i64,
    pub cue_sheets: Vec<String>,
    pub log: String,
    pub report: String,
    pub accuraterip: ArOut,
    /// `ok`, `unverified` (no error seen, but the drive's C2 cannot be
    /// trusted and AccurateRip did not confirm every track), `suspicious` or
    /// `stopped`.
    pub status: String,
    /// What the reader must know before trusting the rip.
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
}

/// The warning for a drive whose C2 error pointers cannot be trusted.
pub const C2_UNRELIABLE_WARNING: &str = "this drive can return wrong audio without reporting it; \
     verify with AccurateRip or a second drive (`audio compare`)";

/// Fetches a URL: `Ok(None)` for "not found".
pub type Fetch<'a> = &'a dyn Fn(&str) -> Result<Option<Vec<u8>>, String>;

/// Track-relative time of a sample count.
pub fn time(samples: i64) -> String {
    let neg = samples < 0;
    let s = samples.unsigned_abs();
    let ms = s * 1000 / 44_100;
    format!(
        "{}{}:{:02}.{:03}",
        if neg { "-" } else { "" },
        ms / 60_000,
        ms / 1000 % 60,
        ms % 1000
    )
}

fn sanitize(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let t = t.trim().trim_matches('.').to_string();
    t.chars().take(80).collect()
}

/// The file name of track `n` (0: hidden track one audio).
pub fn track_file_name(n: u8, title: Option<&str>, ext: &str) -> String {
    let t = title.map(sanitize).filter(|t| !t.is_empty());
    match (n, t) {
        (0, _) => format!("00 - Hidden track one audio.{ext}"),
        (n, Some(t)) => format!("{n:02} - {t}.{ext}"),
        (n, None) => format!("{n:02} - Track {n:02}.{ext}"),
    }
}

/// Removes a file on drop unless disarmed.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn read_at(f: &mut File, at: u64, len: usize) -> io::Result<Vec<u8>> {
    f.seek(SeekFrom::Start(at))?;
    let mut v = vec![0u8; len];
    f.read_exact(&mut v)?;
    Ok(v)
}

/// Streams `[a, b)` true samples of the PCM file to `sink` in pieces.
fn each_piece(
    pcm: &mut File,
    base: i64,
    a: i64,
    b: i64,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut t = a;
    while t < b {
        let n = (b - t).min(SPS * 64);
        let piece = read_at(pcm, ((t - base) * 4) as u64, (n * 4) as usize)?;
        sink(&piece)?;
        t += n;
    }
    Ok(())
}

struct Stats {
    crc: Crc32,
    ar: Option<ArCrc>,
    peak: u16,
}

impl Stats {
    fn feed(&mut self, b: &[u8]) {
        self.crc.update(b);
        if let Some(a) = &mut self.ar {
            a.update(b);
        }
        for s in b.as_chunks::<2>().0 {
            let v = i16::from_le_bytes([s[0], s[1]]).unsigned_abs();
            self.peak = self.peak.max(v);
        }
    }
}

fn vorbis_tags(info: &DiscInfo, n: u8, total: usize) -> Vec<(String, String)> {
    let mut t: Vec<(String, String)> = Vec::new();
    let tr = info.track(n);
    let mut put = |k: &str, v: Option<&str>| {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            t.push((k.into(), v.into()));
        }
    };
    put("TITLE", tr.and_then(|t| t.title.as_deref()));
    put(
        "ARTIST",
        tr.and_then(|t| t.performer.as_deref())
            .or(info.performer.as_deref()),
    );
    put("ALBUM", info.title.as_deref());
    put("ALBUMARTIST", info.performer.as_deref());
    put("COMPOSER", tr.and_then(|t| t.composer.as_deref()));
    put("ISRC", tr.and_then(|t| t.isrc.as_deref()));
    put("CATALOGNUMBER", info.mcn.as_deref());
    if n > 0 {
        t.push(("TRACKNUMBER".into(), n.to_string()));
        t.push(("TRACKTOTAL".into(), total.to_string()));
    }
    t
}

/// Writes PCM `[a, b)` as an audio file through `outs`.
#[allow(clippy::too_many_arguments)]
fn write_audio(
    outs: &mut Outputs,
    path: &Path,
    fmt: AudioFormat,
    pcm: &mut File,
    base: i64,
    a: i64,
    b: i64,
    tags: &[(String, String)],
    stats: &mut Stats,
) -> Result<(), String> {
    let e = |x: io::Error| format!("{}: {x}", path.display());
    let mut w = outs.create(path).map_err(|e| e.to_string())?;
    match fmt {
        AudioFormat::Wav => {
            let len = ((b - a) * 4) as u64;
            if len > wav::MAX_DATA {
                return Err(format!(
                    "{}: too long for a WAV file; use --format flac",
                    path.display()
                ));
            }
            w.write_all(&wav::header(len as u32)).map_err(e)?;
            each_piece(pcm, base, a, b, &mut |p| {
                stats.feed(p);
                w.write_all(p)
            })
            .map_err(e)?;
        }
        AudioFormat::Flac => {
            let vendor = format!("drivesalvage {}", env!("CARGO_PKG_VERSION"));
            let mut enc = Encoder::new(&mut w, &vendor, tags).map_err(e)?;
            each_piece(pcm, base, a, b, &mut |p| {
                stats.feed(p);
                enc.write_pcm(p)
            })
            .map_err(e)?;
            enc.finish().map_err(e)?;
        }
    }
    Outputs::finish(w, path).map_err(|e| e.to_string())
}

fn flags(t: &crate::disc::TrackInfo) -> Flags {
    Flags {
        dcp: t.copy_permitted,
        four_channel: t.four_channel,
        pre_emphasis: t.pre_emphasis,
        scms: false,
    }
}

fn cdtext_of(t: &crate::disc::TrackInfo) -> CdText {
    CdText {
        title: t.title.clone(),
        performer: t.performer.clone(),
        songwriter: t.songwriter.clone(),
    }
}

fn cue_head(info: &DiscInfo) -> CueSheet {
    CueSheet {
        catalog: info.mcn.clone(),
        cdtext_file: None,
        cdtext: CdText {
            title: info.title.clone(),
            performer: info.performer.clone(),
            songwriter: None,
        },
        rems: vec![
            format!("DISCID {:08X}", info.accuraterip.cddb),
            format!("COMMENT \"drivesalvage {}\"", env!("CARGO_PKG_VERSION")),
        ],
        files: Vec::new(),
        tracks: Vec::new(),
        warnings: Vec::new(),
    }
}

fn data_track(info: &DiscInfo, sheet: &mut CueSheet, n: u8, name: &str) {
    let Some(t) = info.track(n) else { return };
    sheet.files.push(CueFile {
        name: name.into(),
        kind: FileKind::Binary,
        line: 0,
    });
    let f = sheet.files.len() - 1;
    sheet.tracks.push(CueTrack {
        number: n,
        kind: CueTrackType::Mode1Raw,
        file: f,
        session: t.session,
        flags: Flags::default(),
        isrc: None,
        cdtext: CdText::default(),
        pregap: 0,
        postgap: 0,
        indexes: vec![CueIndex {
            number: 1,
            file: f,
            frames: 0,
            line: 0,
        }],
        rems: Vec::new(),
        line: 0,
    });
}

fn audio_cue_track(t: &crate::disc::TrackInfo, file: usize, indexes: Vec<CueIndex>) -> CueTrack {
    CueTrack {
        number: t.number,
        kind: CueTrackType::Audio,
        file,
        session: t.session,
        flags: flags(t),
        isrc: t.isrc.clone(),
        cdtext: cdtext_of(t),
        pregap: 0,
        postgap: 0,
        indexes,
        rems: Vec::new(),
        line: 0,
    }
}

fn idx(number: u8, file: usize, frames: i64) -> CueIndex {
    CueIndex {
        number,
        file,
        frames: frames.max(0) as u32,
        line: 0,
    }
}

/// The cue sheet of the single-file image starting at LBA `base`.
pub fn image_cue(
    info: &DiscInfo,
    audio: &[u8],
    image: &str,
    base: i64,
    o: &OutputOptions,
) -> String {
    let mut s = cue_head(info);
    let mut image_file = None;
    for t in &info.tracks {
        if !t.audio {
            if let Some((_, name)) = o.data_files.iter().find(|(n, _)| *n == t.number) {
                data_track(info, &mut s, t.number, name);
            }
            continue;
        }
        if !audio.contains(&t.number) {
            continue;
        }
        let f = *image_file.get_or_insert_with(|| {
            s.files.push(CueFile {
                name: image.into(),
                kind: FileKind::Wave,
                line: 0,
            });
            s.files.len() - 1
        });
        let mut ix = Vec::new();
        if let Some(p) = t.pregap_start.filter(|&p| p < t.start && p >= base) {
            ix.push(idx(0, f, p - base));
        }
        ix.push(idx(1, f, t.start - base));
        for &(n, l) in &t.indexes {
            ix.push(idx(n, f, l - base));
        }
        s.tracks.push(audio_cue_track(t, f, ix));
    }
    cue::to_text(&s, true)
}

/// The cue sheet of per-track files (gaps appended to the previous track).
pub fn tracks_cue(
    info: &DiscInfo,
    files: &[(u8, String)],
    htoa_file: Option<&str>,
    o: &OutputOptions,
) -> String {
    let mut s = cue_head(info);
    let mut prev: Option<(usize, i64)> = None; // file index, its start LBA
    for t in &info.tracks {
        if !t.audio {
            if let Some((_, name)) = o.data_files.iter().find(|(n, _)| *n == t.number) {
                data_track(info, &mut s, t.number, name);
            }
            prev = None;
            continue;
        }
        let Some((_, name)) = files.iter().find(|(n, _)| *n == t.number) else {
            prev = None;
            continue;
        };
        let mut ix = Vec::new();
        let mut pregap_frames = 0u32;
        match (t.number, htoa_file, t.pregap_start, prev) {
            (1, Some(h), _, _) if t.start > 0 => {
                s.files.push(CueFile {
                    name: h.into(),
                    kind: FileKind::Wave,
                    line: 0,
                });
                ix.push(idx(0, s.files.len() - 1, 0));
            }
            (1, None, _, _) if t.start > 0 => pregap_frames = t.start as u32,
            (_, _, Some(p), Some((pf, ps))) if p < t.start && p >= ps => {
                ix.push(idx(0, pf, p - ps));
            }
            (_, _, Some(p), None) if p < t.start => pregap_frames = (t.start - p) as u32,
            _ => {}
        }
        s.files.push(CueFile {
            name: name.clone(),
            kind: FileKind::Wave,
            line: 0,
        });
        let f = s.files.len() - 1;
        ix.push(idx(1, f, 0));
        for &(n, l) in &t.indexes {
            ix.push(idx(n, f, l - t.start));
        }
        let mut ct = audio_cue_track(t, ix.first().map_or(f, |i| i.file), ix);
        ct.pregap = pregap_frames;
        s.tracks.push(ct);
        prev = Some((f, t.start));
    }
    cue::to_text(&s, true)
}

fn hex(v: u32) -> String {
    format!("{v:08X}")
}

/// The audio session ripped: track numbers, true-sample range and the
/// session's lead-out LBA.
pub fn audio_span(info: &DiscInfo, htoa: bool) -> Result<(Vec<u8>, Range<i64>, i64), String> {
    let first = info
        .tracks
        .iter()
        .find(|t| t.audio)
        .ok_or("the disc has no audio tracks")?;
    let session = first.session;
    let tracks: Vec<&crate::disc::TrackInfo> = info
        .tracks
        .iter()
        .filter(|t| t.audio && t.session == session)
        .collect();
    let last = tracks.last().ok_or("no audio tracks")?;
    let mut start = first.pregap_start.unwrap_or(first.start).min(first.start);
    if first.number == 1 && !htoa {
        start = start.min(first.start);
    }
    let session_end = last.end;
    Ok((
        tracks.iter().map(|t| t.number).collect(),
        start * SPS..last.end * SPS,
        session_end,
    ))
}

/// Rips the audio of the disc described by `info` (from
/// [`crate::disc::read_disc`]) with `drive` into `o.dir`.
#[allow(clippy::too_many_arguments)]
pub fn rip_disc<T: Transport + ?Sized>(
    dev: &mut T,
    drive: DriveInfo,
    mut info: DiscInfo,
    opts: &RipOptions,
    o: &OutputOptions,
    fetch: Option<Fetch<'_>>,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
) -> Result<RipResult, String> {
    opts.check()?;
    if !o.per_track && !o.image {
        return Err("nothing to write: choose per-track files, an image, or both".into());
    }
    let (audio, span, session_end) = audio_span(&info, true)?;
    let base = span.start / SPS;
    let mut notes = Vec::new();
    if info.tracks.iter().filter(|t| t.audio).count() > audio.len() {
        notes.push("audio tracks in later sessions are not ripped".into());
    }
    if let Some(only) = &o.only {
        if let Some(n) = only.iter().find(|n| !audio.contains(n)) {
            return Err(format!("track {n} is not an audio track of this disc"));
        }
    }
    let ext = o.format.ext();
    // Names first, so a clash is refused before any read.
    let wanted = |n: u8| o.only.as_ref().is_none_or(|v| v.contains(&n));
    let track_names: Vec<(u8, String)> = if o.per_track {
        audio
            .iter()
            .filter(|&&n| wanted(n))
            .map(|&n| {
                let title = info.track(n).and_then(|t| t.title.as_deref());
                (n, track_file_name(n, title, ext))
            })
            .collect()
    } else {
        Vec::new()
    };
    let htoa_name = track_file_name(0, None, ext);
    let image_name = format!("{}.{ext}", o.name);
    let image_cue_name = format!("{}.cue", o.name);
    let tracks_cue_name = format!("{} (tracks).cue", o.name);
    let log_name = format!("{}.log", o.name);
    let json_name = format!("{}.json", o.name);
    fs::create_dir_all(&o.dir).map_err(|e| format!("cannot create {}: {e}", o.dir.display()))?;
    let mut planned: Vec<PathBuf> = track_names.iter().map(|(_, n)| o.dir.join(n)).collect();
    let htoa_possible = o.htoa && o.per_track && info.htoa_sectors > 0 && wanted(1);
    if htoa_possible {
        planned.push(o.dir.join(&htoa_name));
    }
    if o.image {
        planned.push(o.dir.join(&image_name));
        planned.push(o.dir.join(&image_cue_name));
    }
    if o.per_track {
        planned.push(o.dir.join(&tracks_cue_name));
    }
    planned.push(o.dir.join(&log_name));
    planned.push(o.dir.join(&json_name));
    check_outputs(&planned, &[], o.force).map_err(|e| e.to_string())?;

    // The raw PCM of the session.
    let tmp_path = o
        .dir
        .join(format!(".{}.pcm.dspart-{}", o.name, std::process::id()));
    let mut pcm = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| format!("cannot create {}: {e}", tmp_path.display()))?;
    let _guard = TempFile(tmp_path.clone());
    let bounds: Vec<Range<i64>> = audio
        .iter()
        .filter_map(|&n| info.track(n))
        .map(|t| t.start * SPS..t.end * SPS)
        .collect();
    let read = rip_pcm(
        dev,
        span.start,
        span.end,
        session_end,
        &bounds,
        drive.c2,
        opts,
        &mut pcm,
        stop,
        events,
    )?;
    apply_q(&mut info, &read.q);

    let mut outs = Outputs::new(o.force);
    let total_tracks = audio.len();
    let ar_crcs_for = |info: &DiscInfo, n: u8| -> (bool, bool) {
        let i = info.ar_index(n).unwrap_or(0);
        (i == 0, i + 1 == info.tracks.len())
    };
    let mut tracks = Vec::new();
    let mut htoa = None;
    let mut written_tracks: Vec<(u8, String)> = Vec::new();
    // Hidden track one audio.
    if info.htoa_sectors > 0 && audio.first() == Some(&1) {
        let t1 = info.track(1).cloned().ok_or("track 1 missing")?;
        let (a, b) = (0, t1.start * SPS);
        let mut st = Stats {
            crc: Crc32::new(),
            ar: None,
            peak: 0,
        };
        let silent = {
            let mut all_zero = true;
            each_piece(
                &mut pcm,
                span.start / SPS * SPS,
                a.max(span.start),
                b,
                &mut |p| {
                    all_zero &= p.iter().all(|&x| x == 0);
                    Ok(())
                },
            )
            .map_err(|e| e.to_string())?;
            all_zero
        };
        let mut file = None;
        if htoa_possible && !silent {
            let path = o.dir.join(&htoa_name);
            write_audio(
                &mut outs,
                &path,
                o.format,
                &mut pcm,
                span.start,
                a.max(span.start),
                b,
                &vorbis_tags(&info, 0, total_tracks),
                &mut st,
            )?;
            file = Some(htoa_name.clone());
        } else {
            each_piece(&mut pcm, span.start, a.max(span.start), b, &mut |p| {
                st.feed(p);
                Ok(())
            })
            .map_err(|e| e.to_string())?;
            if silent {
                notes.push(format!(
                    "track 1 starts at LBA {}: the {} sectors before it (hidden track one audio) are silent and were not written separately",
                    t1.start, t1.start
                ));
            }
        }
        htoa = Some(TrackResult {
            number: 0,
            start: 0,
            end: t1.start,
            pregap_sectors: 0,
            file,
            test_crc: None,
            copy_crc: hex(st.crc.finish()),
            accuraterip_v1: None,
            accuraterip_v2: None,
            accuraterip: None,
            peak_percent: f64::from(st.peak) * 100.0 / 32768.0,
            silent,
            suspicious: Vec::new(),
            status: "ok".into(),
        });
    }
    let mut ar_crcs: Vec<Option<(u32, u32)>> = vec![None; info.tracks.len()];
    for (k, &n) in audio.iter().enumerate() {
        let t = info.track(n).cloned().ok_or("track missing")?;
        let (a, b) = (t.start * SPS, t.end * SPS);
        let (first, last) = ar_crcs_for(&info, n);
        let mut st = Stats {
            crc: Crc32::new(),
            ar: Some(ArCrc::new((b - a) as u32, first, last)),
            peak: 0,
        };
        let name = track_names
            .iter()
            .find(|(m, _)| *m == n)
            .map(|(_, s)| s.clone());
        match &name {
            Some(file) => {
                let path = o.dir.join(file);
                write_audio(
                    &mut outs,
                    &path,
                    o.format,
                    &mut pcm,
                    span.start,
                    a,
                    b,
                    &vorbis_tags(&info, n, total_tracks),
                    &mut st,
                )?;
                written_tracks.push((n, file.clone()));
            }
            None => each_piece(&mut pcm, span.start, a, b, &mut |p| {
                st.feed(p);
                Ok(())
            })
            .map_err(|e| e.to_string())?,
        }
        let (v1, v2) = st.ar.map(|x| x.finish()).unwrap_or((0, 0));
        if let Some(i) = info.ar_index(n) {
            ar_crcs[i] = Some((v1, v2));
        }
        let suspicious: Vec<SuspectOut> = read
            .suspects
            .iter()
            .filter(|s| s.end > a && s.start < b)
            .map(|s| SuspectOut {
                from: time(s.start.max(a) - a),
                to: time(s.end.min(b) - a),
                samples: s.end.min(b) - s.start.max(a),
                reason: s.reason.clone(),
            })
            .collect();
        let copy = st.crc.finish();
        let test = read.test_crcs.get(k).copied().flatten();
        let status = if !suspicious.is_empty() {
            "suspicious"
        } else if test.is_some_and(|t| t != copy) && opts.mode != RipMode::Paranoid {
            "test-copy-mismatch"
        } else {
            "ok"
        };
        tracks.push(TrackResult {
            number: n,
            start: t.start,
            end: t.end,
            pregap_sectors: t.pregap(),
            file: name,
            test_crc: test.map(hex),
            copy_crc: hex(copy),
            accuraterip_v1: Some(hex(v1)),
            accuraterip_v2: Some(hex(v2)),
            accuraterip: None,
            peak_percent: f64::from(st.peak) * 100.0 / 32768.0,
            silent: st.peak == 0,
            suspicious,
            status: status.into(),
        });
    }
    // The image.
    let mut image = None;
    let mut image_crc = None;
    let mut cues = Vec::new();
    if o.image {
        let path = o.dir.join(&image_name);
        let mut st = Stats {
            crc: Crc32::new(),
            ar: None,
            peak: 0,
        };
        let tags = {
            let mut t = vorbis_tags(&info, 0, total_tracks);
            t.retain(|(k, _)| k != "TITLE");
            if let Some(title) = &info.title {
                t.push(("TITLE".into(), title.clone()));
            }
            t
        };
        write_audio(
            &mut outs, &path, o.format, &mut pcm, span.start, span.start, span.end, &tags, &mut st,
        )?;
        image = Some(image_name.clone());
        image_crc = Some(hex(st.crc.finish()));
        let text = image_cue(&info, &audio, &image_name, base, o);
        write_text(&mut outs, &o.dir.join(&image_cue_name), &text)?;
        cues.push(image_cue_name.clone());
    }
    if o.per_track {
        let h = htoa.as_ref().and_then(|h| h.file.clone());
        let text = tracks_cue(&info, &written_tracks, h.as_deref(), o);
        write_text(&mut outs, &o.dir.join(&tracks_cue_name), &text)?;
        cues.push(tracks_cue_name.clone());
    }
    // AccurateRip.
    let id = info.accuraterip;
    let mut ar = ArOut {
        id,
        url: id.url(),
        looked_up: false,
        found: false,
        error: None,
    };
    if let Some(f) = fetch {
        ar.looked_up = true;
        match f(&ar.url) {
            Ok(Some(body)) => match accuraterip::parse_response(&body) {
                Ok(blocks) => {
                    ar.found = true;
                    let m = accuraterip::compare(&id, &blocks, &ar_crcs);
                    for tr in &mut tracks {
                        let pos = info.ar_index(tr.number).map(|i| i as u8 + 1);
                        tr.accuraterip = m.iter().find(|x| Some(x.track) == pos).cloned();
                    }
                }
                Err(e) => ar.error = Some(format!("unreadable AccurateRip response: {e}")),
            },
            Ok(None) => {}
            Err(e) => ar.error = Some(e),
        }
    }
    if opts.offset == 0 {
        notes.push(
            "no read offset correction was given (--offset): AccurateRip only matches when \
             the drive's read offset is 0"
                .into(),
        );
    }
    // A drive that conceals errors: a track nothing flagged is still only
    // "unverified" unless AccurateRip matched it.
    let mut warnings = Vec::new();
    if drive.c2_unreliable {
        warnings.push(C2_UNRELIABLE_WARNING.to_string());
        for t in tracks.iter_mut().filter(|t| t.status == "ok") {
            let matched = t
                .accuraterip
                .as_ref()
                .is_some_and(|m| m.confidence().is_some());
            if !matched {
                t.status = "unverified".into();
            }
        }
    }
    let status = if read.stopped {
        "stopped"
    } else if tracks
        .iter()
        .any(|t| t.status != "ok" && t.status != "unverified")
    {
        "suspicious"
    } else if tracks.iter().any(|t| t.status == "unverified") {
        "unverified"
    } else {
        "ok"
    };
    notes.extend(read.notes.iter().cloned());
    let mut result = RipResult {
        tool: "drivesalvage",
        version: env!("CARGO_PKG_VERSION"),
        drive,
        disc: info,
        options: opts.clone(),
        read,
        htoa,
        tracks,
        image,
        image_copy_crc: image_crc,
        image_start: base,
        cue_sheets: cues,
        log: log_name.clone(),
        report: json_name.clone(),
        accuraterip: ar,
        status: status.into(),
        warnings,
        notes,
    };
    let log = crate::log::render(&result);
    write_text(&mut outs, &o.dir.join(&log_name), &log)?;
    let json = serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?;
    write_text(&mut outs, &o.dir.join(&json_name), &json)?;
    if result.read.stopped {
        // Keep nothing from an interrupted rip: the temporary files go away.
        drop(outs);
        result.cue_sheets.clear();
        return Ok(result);
    }
    outs.commit().map_err(|e| e.to_string())?;
    Ok(result)
}

fn write_text(outs: &mut Outputs, path: &Path, text: &str) -> Result<(), String> {
    let mut w = outs.create(path).map_err(|e| e.to_string())?;
    w.write_all(text.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Outputs::finish(w, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_names() {
        assert_eq!(time(0), "0:00.000");
        assert_eq!(time(44_100 * 61 + 22_050), "1:01.500");
        assert_eq!(
            track_file_name(3, Some("A/B: c?"), "flac"),
            "03 - A_B_ c_.flac"
        );
        assert_eq!(track_file_name(12, None, "wav"), "12 - Track 12.wav");
        assert_eq!(track_file_name(5, Some(".."), "wav"), "05 - Track 05.wav");
    }
}
