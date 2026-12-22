// SPDX-License-Identifier: GPL-3.0-or-later
//! Sample-exact comparison of a rip with its source, with automatic shift
//! detection (`drivesalvage audio compare SOURCE RIP`).
//!
//! Both sides are streams of CD audio samples (16-bit stereo, 44.1 kHz),
//! read from WAV or FLAC files, raw PCM, a folder of track files (in name
//! order), or a disc image (cue sheet, CloneCD and the other formats of
//! `drivesalvage-formats`: the audio tracks in disc order). The shift between
//! them is found on the first informative stretch of the source
//! ([`drivesalvage_core::pcm::find_shift`]); then both streams are compared
//! sample by sample at that shift, in constant memory. Samples one side has
//! and the other does not (the shift at the edges, a longer rip) are counted
//! apart, not as differences.
//!
//! Shift convention ([`drivesalvage_core::pcm`]): the rip is at shift `S`
//! from the source when source sample `p` appears as rip sample `p + S`.
//!
//! Provenance: original code. WAV per the public RIFF WAVE layout ([`crate::wav`]),
//! FLAC through the crate's own decoder ([`crate::flac`]), images through
//! `drivesalvage-formats`.

use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use drivesalvage_core::pcm::{find_shift, informative, SAMPLE_BYTES, SECTOR_SAMPLES};
use drivesalvage_formats::source::Content;
use drivesalvage_formats::{SectorSource, TrackMode};
use serde::Serialize;

use crate::flac::Decoder;

/// Default largest shift searched, in samples (write and read offsets
/// together stay well inside it).
pub const DEFAULT_MAX_SHIFT: i64 = 6000;
/// Samples of each side held for the shift search (30 s).
const HEAD: usize = 30 * 44_100;
/// Informative needles tried before giving up.
const NEEDLES: usize = 64;
/// Mismatch ranges kept in the report.
const MAX_RANGES: usize = 100;

/// What kind of input a path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputKind {
    Wav,
    Flac,
    Raw,
    Folder,
    Image,
}

/// One side of the comparison as opened.
pub struct Input {
    pub path: PathBuf,
    pub kind: InputKind,
    /// Files read, in order (a folder or a single file).
    pub files: Vec<PathBuf>,
    reader: Box<dyn Read>,
}

impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Input")
            .field("path", &self.path)
            .field("kind", &self.kind)
            .field("files", &self.files)
            .finish()
    }
}

/// FLAC as a byte stream.
struct FlacRead {
    dec: Decoder<BufReader<File>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for FlacRead {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.buf.len() {
            match self.dec.next_frame() {
                Ok(Some(f)) => {
                    self.buf = f;
                    self.pos = 0;
                }
                Ok(None) => return Ok(0),
                Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, e.0)),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// The audio tracks of a disc image, sector by sector.
struct ImageRead {
    src: Box<dyn SectorSource>,
    lbas: std::vec::IntoIter<i64>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ImageRead {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.buf.len() {
            let Some(lba) = self.lbas.next() else {
                return Ok(0);
            };
            let s = self
                .src
                .read(lba)
                .map_err(|e| io::Error::other(e.to_string()))?;
            self.buf = match s.content {
                Content::Raw(b) => b.to_vec(),
                // Pregaps the image does not store are silence.
                Content::Unstored => vec![0u8; 2352],
                Content::Missing => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("the image's file ends before LBA {lba}"),
                    ))
                }
                _ => return Err(io::Error::other(format!("LBA {lba} is not audio"))),
            };
            self.pos = 0;
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn ext(p: &Path) -> String {
    p.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn open_file(p: &Path) -> Result<(InputKind, Box<dyn Read>), String> {
    let err = |e: io::Error| format!("{}: {e}", p.display());
    match ext(p).as_str() {
        "wav" | "wave" => {
            let mut f = File::open(p).map_err(err)?;
            let (off, len) =
                crate::wav::locate(&mut f).map_err(|e| format!("{}: {e}", p.display()))?;
            f.seek(SeekFrom::Start(off)).map_err(err)?;
            Ok((InputKind::Wav, Box::new(BufReader::new(f).take(len))))
        }
        "flac" => {
            let f = File::open(p).map_err(err)?;
            let dec =
                Decoder::new(BufReader::new(f)).map_err(|e| format!("{}: {}", p.display(), e.0))?;
            let i = dec.info();
            if i.channels != 2 || i.sample_rate != 44_100 || i.bits != 16 {
                return Err(format!(
                    "{}: not CD audio ({} channels, {} Hz, {} bits)",
                    p.display(),
                    i.channels,
                    i.sample_rate,
                    i.bits
                ));
            }
            Ok((
                InputKind::Flac,
                Box::new(FlacRead {
                    dec,
                    buf: Vec::new(),
                    pos: 0,
                }),
            ))
        }
        "cue" | "ccd" | "toc" | "mds" | "nrg" | "cdi" | "chd" => {
            let img = drivesalvage_formats::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
            let l = &img.layout;
            let mut lbas: Vec<i64> = l
                .extents
                .iter()
                .filter(|e| {
                    l.tracks
                        .get(e.track)
                        .is_some_and(|t| t.mode == TrackMode::Audio)
                })
                .flat_map(|e| e.start..e.end())
                .collect();
            lbas.sort_unstable();
            lbas.dedup();
            if lbas.is_empty() {
                return Err(format!("{}: the image has no audio tracks", p.display()));
            }
            let src = img.source().map_err(|e| format!("{}: {e}", p.display()))?;
            Ok((
                InputKind::Image,
                Box::new(ImageRead {
                    src,
                    lbas: lbas.into_iter(),
                    buf: Vec::new(),
                    pos: 0,
                }),
            ))
        }
        _ => {
            let f = File::open(p).map_err(err)?;
            Ok((InputKind::Raw, Box::new(BufReader::new(f))))
        }
    }
}

/// Opens a WAV, FLAC, raw PCM file, disc image, or a folder of WAV/FLAC
/// track files (read in name order, concatenated).
pub fn open(p: &Path) -> Result<Input, String> {
    let meta = fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
    if meta.is_dir() {
        let mut files: Vec<PathBuf> = fs::read_dir(p)
            .map_err(|e| format!("{}: {e}", p.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|f| f.is_file() && matches!(ext(f).as_str(), "wav" | "wave" | "flac"))
            .collect();
        files.sort();
        if files.is_empty() {
            return Err(format!(
                "{}: no WAV or FLAC files in the folder",
                p.display()
            ));
        }
        let mut reader: Box<dyn Read> = Box::new(io::empty());
        for f in &files {
            reader = Box::new(reader.chain(open_file(f)?.1));
        }
        return Ok(Input {
            path: p.to_path_buf(),
            kind: InputKind::Folder,
            files,
            reader,
        });
    }
    let (kind, reader) = open_file(p)?;
    Ok(Input {
        path: p.to_path_buf(),
        kind,
        files: vec![p.to_path_buf()],
        reader,
    })
}

/// Reads until `buf` is full or the stream ends; returns the bytes read.
fn fill(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Comparison options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Largest shift searched, in samples.
    pub max_shift: i64,
    /// Compare at this shift instead of searching.
    pub shift: Option<i64>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_shift: DEFAULT_MAX_SHIFT,
            shift: None,
        }
    }
}

/// Samples of one side that have no counterpart on the other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Uncompared {
    /// Before the first compared sample.
    pub lead: u64,
    /// After the last.
    pub tail: u64,
}

/// One side in the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Side {
    pub path: String,
    pub kind: InputKind,
    pub files: usize,
    /// Samples read (a trailing partial sample is ignored).
    pub samples: u64,
    pub uncompared: Uncompared,
}

/// The comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Comparison {
    pub source: Side,
    pub rip: Side,
    /// The shift compared at (rip sample = source sample + shift).
    pub shift_samples: i64,
    /// Whether the shift was found (or given), as opposed to assumed 0.
    pub shift_found: bool,
    /// Where the shift was found (source sample of the matching stretch).
    pub matched_at: Option<u64>,
    pub compared_samples: u64,
    pub mismatched_samples: u64,
    /// Mismatches where the rip holds digital silence and the source does
    /// not (dropouts, unread sectors filled with zeros).
    pub zeroed_samples: u64,
    /// Runs of mismatching samples, in source sample positions `[from, to)`,
    /// the first 100.
    pub mismatch_ranges: Vec<[u64; 2]>,
    /// More runs than listed.
    pub more_ranges: bool,
    /// Sample-exact over every compared sample.
    pub identical: bool,
}

fn head(r: &mut dyn Read) -> io::Result<Vec<u8>> {
    let mut b = vec![0u8; HEAD * SAMPLE_BYTES];
    let n = fill(r, &mut b)?;
    b.truncate(n - n % SAMPLE_BYTES);
    Ok(b)
}

/// The shift of `rip` against `src` from their heads: needles of one sector
/// from informative stretches of the source.
fn search(src: &[u8], rip: &[u8], max: i64) -> Option<(i64, u64)> {
    let block = SECTOR_SAMPLES * SAMPLE_BYTES;
    let mut tried = 0;
    let mut p = 0usize;
    while (p + 1) * block <= src.len() && tried < NEEDLES {
        let needle = &src[p * block..(p + 1) * block];
        if informative(needle) {
            tried += 1;
            let at = (p * SECTOR_SAMPLES) as i64;
            if let Some(s) = find_shift(needle, at, rip, 0, max, 0) {
                return Some((s, at as u64));
            }
        }
        p += 1;
    }
    None
}

/// Discards `n` samples; returns how many there were.
fn skip(r: &mut dyn Read, n: u64) -> io::Result<u64> {
    let got = io::copy(&mut r.take(n * SAMPLE_BYTES as u64), &mut io::sink())?;
    Ok(got / SAMPLE_BYTES as u64)
}

/// Counts the samples left.
fn rest(r: &mut dyn Read) -> io::Result<u64> {
    Ok(io::copy(r, &mut io::sink())? / SAMPLE_BYTES as u64)
}

fn io_err(p: &Path) -> impl Fn(io::Error) -> String + '_ {
    move |e| format!("{}: {e}", p.display())
}

/// Compares `rip` with `source`.
pub fn compare(mut source: Input, mut rip: Input, o: Options) -> Result<Comparison, String> {
    let (sp, rp) = (source.path.clone(), rip.path.clone());
    let sh = head(&mut source.reader).map_err(io_err(&sp))?;
    let rh = head(&mut rip.reader).map_err(io_err(&rp))?;
    let (shift, found, matched_at) = match o.shift {
        Some(s) => (s, true, None),
        None => match search(&sh, &rh, o.max_shift) {
            Some((s, at)) => (s, true, Some(at)),
            None => (0, false, None),
        },
    };
    // Streams with their heads put back.
    let mut s: Box<dyn Read> = Box::new(io::Cursor::new(sh).chain(source.reader));
    let mut r: Box<dyn Read> = Box::new(io::Cursor::new(rh).chain(rip.reader));
    let mut su = Uncompared::default();
    let mut ru = Uncompared::default();
    if shift > 0 {
        ru.lead = skip(&mut r, shift as u64).map_err(io_err(&rp))?;
    } else if shift < 0 {
        su.lead = skip(&mut s, shift.unsigned_abs()).map_err(io_err(&sp))?;
    }
    let chunk = 1 << 20;
    let (mut a, mut b) = (vec![0u8; chunk], vec![0u8; chunk]);
    let (mut compared, mut mismatched, mut zeroed) = (0u64, 0u64, 0u64);
    let mut ranges: Vec<[u64; 2]> = Vec::new();
    let mut more = false;
    let (mut s_total, mut r_total) = (su.lead, ru.lead);
    loop {
        let na = fill(&mut s, &mut a).map_err(io_err(&sp))? / SAMPLE_BYTES;
        let nb = fill(&mut r, &mut b).map_err(io_err(&rp))? / SAMPLE_BYTES;
        let n = na.min(nb);
        for i in 0..n {
            let x = &a[i * SAMPLE_BYTES..(i + 1) * SAMPLE_BYTES];
            let y = &b[i * SAMPLE_BYTES..(i + 1) * SAMPLE_BYTES];
            if x != y {
                mismatched += 1;
                if y == [0u8; SAMPLE_BYTES] {
                    zeroed += 1;
                }
                // Source sample position.
                let pos = su.lead + compared + i as u64;
                let full = ranges.len() >= MAX_RANGES;
                match ranges.last_mut() {
                    Some(l) if l[1] == pos => l[1] = pos + 1,
                    _ if !full => ranges.push([pos, pos + 1]),
                    _ => more = true,
                }
            }
        }
        compared += n as u64;
        s_total += na as u64;
        r_total += nb as u64;
        if na > n {
            su.tail = (na - n) as u64 + rest(&mut s).map_err(io_err(&sp))?;
            s_total += su.tail - (na - n) as u64;
            break;
        }
        if nb > n {
            ru.tail = (nb - n) as u64 + rest(&mut r).map_err(io_err(&rp))?;
            r_total += ru.tail - (nb - n) as u64;
            break;
        }
        if n * SAMPLE_BYTES < chunk {
            break;
        }
    }
    let src_side = Side {
        path: source.path.display().to_string(),
        kind: source.kind,
        files: source.files.len(),
        samples: s_total,
        uncompared: su,
    };
    let rip_side = Side {
        path: rip.path.display().to_string(),
        kind: rip.kind,
        files: rip.files.len(),
        samples: r_total,
        uncompared: ru,
    };
    Ok(Comparison {
        source: src_side,
        rip: rip_side,
        shift_samples: shift,
        shift_found: found,
        matched_at,
        compared_samples: compared,
        mismatched_samples: mismatched,
        zeroed_samples: zeroed,
        mismatch_ranges: ranges,
        more_ranges: more,
        identical: found && compared > 0 && mismatched == 0,
    })
}
