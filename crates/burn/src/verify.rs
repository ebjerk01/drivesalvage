// SPDX-License-Identifier: GPL-3.0-or-later
//! Reading a burned disc back and comparing it with the source: every
//! block, a SHA-256 of each track on both sides, the blocks that differ or
//! do not read, and (for an ISO 9660/UDF data track at the start of the
//! disc) the files those blocks belong to.
//!
//! Data tracks are read with READ (10) (2048-byte user data), audio tracks
//! with READ CD (CD-DA user data). Audio is compared sample-exact at the
//! shift where it matches: the shift is searched near the expected one (the
//! read offset, plus the drive's write offset minus the correction applied)
//! on an informative block, then every block is compared at that shift.
//! The report gives the shift found raw and after read-offset correction.
//! A raw read on the burning drive alone cannot see a write offset: its own
//! read offset can cancel it (docs/BURN.md). Read-only commands only.
//!
//! Provenance: MMC-3 READ (10), READ CD; FIPS 180-4 SHA-256 via the `sha2`
//! crate; the file listing from `drivesalvage-discfs`. Original code.

use std::sync::atomic::Ordering;

use drivesalvage_core::pcm::{self, SAMPLE_BYTES, SECTOR_BYTES, SECTOR_SAMPLES};
use drivesalvage_discfs::{BadRanges, DiscImage, EntryKind};
use drivesalvage_transport::mmc::{C2Field, MainChannel, ReadCdRequest, SectorType, Subchannel};
use drivesalvage_transport::{MmcCommand, Transport};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::exec::{Event, StopFlag, WrittenTrack};
use crate::program::{ProgramData, TrackKind, TrackReader};
use crate::Error;

/// Bad blocks listed per track (the count is always complete).
pub const MAX_LISTED: usize = 64;

/// One track's comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrackVerify {
    pub number: u8,
    pub kind: TrackKind,
    pub start: i64,
    pub blocks: u64,
    /// Blocks compared (fewer than `blocks` when stopped).
    pub compared: u64,
    pub source_sha256: String,
    pub disc_sha256: String,
    /// Blocks that read but differ.
    pub mismatched: u64,
    /// Blocks the drive could not read.
    pub unreadable: u64,
    /// The first bad blocks (disc LBAs).
    pub bad: Vec<i64>,
}

/// The comparison of a disc with its source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyReport {
    /// Every block of every track compared equal.
    pub ok: bool,
    pub cancelled: bool,
    pub tracks: Vec<TrackVerify>,
    /// Files listed in the data track (0 when it has no file system or it
    /// was not examined).
    pub files_checked: u64,
    /// Files with a block that differs or does not read.
    pub bad_files: Vec<String>,
    /// Where the audio was found against the source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_shift: Option<AudioShift>,
    pub notes: Vec<String>,
}

/// What is known about the drive's audio offsets, for the audio comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioOffsets {
    /// The drive's read offset in samples (AccurateRip convention), if known.
    pub read_offset: Option<i32>,
    /// The write offset the burn corrected ([`crate::Plan::write_offset`]).
    pub write_offset_applied: i32,
    /// The drive's write offset, if known (drive database). Unknown means
    /// the applied correction is taken as right.
    pub drive_write_offset: Option<i32>,
    /// Each audio track is its own stream (track at once, where the drive
    /// writes a gap between tracks); otherwise adjacent audio tracks are
    /// one stream (session at once).
    pub tracks_apart: bool,
}

/// Shifts searched around the expected one, in samples.
pub const MAX_SHIFT: i64 = 3000;

/// Where the audio on the disc lies against the source (shift convention
/// of `drivesalvage_core::pcm`: positive means later on the disc).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AudioShift {
    /// Shift of the raw read (no read-offset correction).
    pub raw_samples: i64,
    /// The shift expected from the offsets given.
    pub expected_raw_samples: i64,
    /// The shift was found in the audio (false: none matched, so the
    /// expected one was used).
    pub detected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_offset: Option<i32>,
    /// After read-offset correction: where an offset-corrected rip finds
    /// the audio. 0 means it sits where the source puts it; otherwise the
    /// burn carries that write offset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrected_samples: Option<i64>,
    pub write_offset_applied: i32,
    /// Samples not compared because the shift moves them past the ends of
    /// the audio.
    pub edge_samples: u64,
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn read_cmd(kind: TrackKind, lba: i64, n: u32) -> MmcCommand {
    match kind {
        TrackKind::Data => MmcCommand::read10(lba as u32, n as u16),
        TrackKind::Audio => MmcCommand::read_cd(
            lba as i32,
            n,
            ReadCdRequest {
                sector_type: SectorType::CdDa,
                main: MainChannel::UserData,
                c2: C2Field::None,
                sub: Subchannel::None,
            },
        ),
    }
}

/// Reads `n` blocks at `lba`; per block `None` where it does not read.
fn read_blocks<T: Transport + ?Sized>(
    t: &mut T,
    kind: TrackKind,
    lba: i64,
    n: u32,
) -> Vec<Option<Vec<u8>>> {
    let size = kind.block_size();
    let mut buf = vec![0u8; n as usize * size];
    if t.mmc_in(&read_cmd(kind, lba, n), &mut buf).is_ok() {
        return buf.chunks(size).map(|c| Some(c.to_vec())).collect();
    }
    (0..n)
        .map(|k| {
            let mut one = vec![0u8; size];
            t.mmc_in(&read_cmd(kind, lba + i64::from(k), 1), &mut one)
                .ok()
                .map(|_| one)
        })
        .collect()
}

/// Compares the written tracks with the source. `chunk`: blocks per read.
/// Audio is compared at the shift found (no offsets known: near 0).
pub fn verify<T: Transport + ?Sized, D: ProgramData + ?Sized>(
    t: &mut T,
    data: &mut D,
    written: &[WrittenTrack],
    chunk: u32,
    stop: &StopFlag,
    ev: &mut dyn FnMut(Event),
) -> Result<VerifyReport, Error> {
    verify_with(t, data, written, chunk, stop, ev, &AudioOffsets::default())
}

/// [`verify`] with what is known about the drive's audio offsets.
pub fn verify_with<T: Transport + ?Sized, D: ProgramData + ?Sized>(
    t: &mut T,
    data: &mut D,
    written: &[WrittenTrack],
    chunk: u32,
    stop: &StopFlag,
    ev: &mut dyn FnMut(Event),
    offsets: &AudioOffsets,
) -> Result<VerifyReport, Error> {
    let total: u64 = written.iter().map(|w| w.blocks).sum();
    let mut done = 0u64;
    let chunk = chunk.clamp(1, 64);
    let mut report = VerifyReport {
        ok: true,
        cancelled: false,
        tracks: Vec::new(),
        files_checked: 0,
        bad_files: Vec::new(),
        audio_shift: None,
        notes: Vec::new(),
    };
    let mut bad_rel: Vec<u64> = Vec::new();
    let audio = AudioRange::of(written, offsets.tracks_apart);
    let mut shift = None;
    if let Some(range) = audio.as_ref() {
        let s = find_audio_shift(t, data, written, range, offsets)?;
        if !s.detected {
            report.notes.push(format!(
                "the audio did not match the source at any shift within {MAX_SHIFT} samples of \
                 {}; compared at that shift",
                s.expected_raw_samples
            ));
        }
        shift = Some(s);
    }
    for w in written {
        ev(Event::Phase {
            phase: "verify",
            detail: format!("track {} ({} blocks at {})", w.number, w.blocks, w.start),
        });
        let size = w.kind.block_size();
        let mut src_hash = Sha256::new();
        let mut disc_hash = Sha256::new();
        let mut tv = TrackVerify {
            number: w.number,
            kind: w.kind,
            start: w.start,
            blocks: w.blocks,
            compared: 0,
            source_sha256: String::new(),
            disc_sha256: String::new(),
            mismatched: 0,
            unreadable: 0,
            bad: Vec::new(),
        };
        let mut src = vec![0u8; size];
        let mut i = 0u64;
        while i < w.blocks {
            if stop.load(Ordering::Relaxed) {
                report.cancelled = true;
                break;
            }
            let n = u64::from(chunk).min(w.blocks - i) as u32;
            let got = match (w.kind, shift.as_mut(), audio.as_ref()) {
                (TrackKind::Audio, Some(s), Some(a)) => {
                    read_shifted(t, w.start + i as i64, n, s.raw_samples, a)
                        .into_iter()
                        .map(|(d, edge)| {
                            s.edge_samples += edge;
                            Some(d)
                        })
                        .collect::<Vec<_>>()
                }
                _ => read_blocks(t, w.kind, w.start + i as i64, n)
                    .into_iter()
                    .map(|d| d.map(Part::whole))
                    .collect(),
            };
            for (k, d) in got.into_iter().enumerate() {
                let rel = i + k as u64;
                data.block(w.track, rel as i64, &mut src)?;
                src_hash.update(&src);
                let bad = match &d {
                    Some(d) if d.unreadable => {
                        disc_hash.update(&d.bytes);
                        tv.unreadable += 1;
                        true
                    }
                    Some(d) => {
                        disc_hash.update(&d.bytes);
                        if !d.same(&src) {
                            tv.mismatched += 1;
                            true
                        } else {
                            false
                        }
                    }
                    None => {
                        disc_hash.update(vec![0u8; size]);
                        tv.unreadable += 1;
                        true
                    }
                };
                if bad {
                    if tv.bad.len() < MAX_LISTED {
                        tv.bad.push(w.start + rel as i64);
                    }
                    if w.track == 0 && w.kind == TrackKind::Data {
                        bad_rel.push(rel);
                    }
                }
            }
            i += u64::from(n);
            tv.compared = i;
            done += u64::from(n);
            ev(Event::Progress {
                phase: "verify",
                done,
                total,
            });
        }
        tv.source_sha256 = hex(&src_hash.finalize());
        tv.disc_sha256 = hex(&disc_hash.finalize());
        if tv.mismatched > 0 || tv.unreadable > 0 || tv.compared < tv.blocks {
            report.ok = false;
        }
        if tv.kind == TrackKind::Audio && tv.mismatched == tv.compared && tv.compared > 0 {
            report.notes.push(format!(
                "every block of audio track {} differs at the shift used: compare with an \
                 offset-corrected rip or another drive (docs/BURN.md)",
                tv.number
            ));
        }
        report.tracks.push(tv);
        if report.cancelled {
            break;
        }
    }
    if let Some(s) = shift {
        if let Some(c) = s.corrected_samples.filter(|&c| c != 0 && s.detected) {
            report.notes.push(format!(
                "after read offset correction the audio is {} samples {} than the source: the \
                 drive's write offset appears to be {}; burn with --write-offset {} for \
                 sample-exact audio (docs/BURN.md)",
                c.abs(),
                if c < 0 { "earlier" } else { "later" },
                c + i64::from(s.write_offset_applied),
                c + i64::from(s.write_offset_applied)
            ));
        }
        if s.read_offset.is_none() {
            report.notes.push(
                "the drive's read offset is not known: the shift is the raw one, and a write \
                 offset cannot be told from it (docs/BURN.md)"
                    .into(),
            );
        }
        report.audio_shift = Some(s);
    }
    // Files hit by bad blocks, when the first track is a data track that
    // starts the disc.
    if let Some(w) = written.first().filter(|w| w.kind == TrackKind::Data) {
        if w.start != 0 {
            report
                .notes
                .push("files are not mapped for a track appended after another session".into());
        } else {
            let reader = TrackReader::new(data, w.track, w.blocks);
            match DiscImage::new(reader, 0, BadRanges::new()) {
                Ok(mut img) => {
                    let r = drivesalvage_discfs::analyze(&mut img);
                    for e in r.entries.iter().filter(|e| e.kind == EntryKind::File) {
                        report.files_checked += 1;
                        let hit = e.extents.iter().any(|x| {
                            x.start_sector.is_some_and(|s| {
                                let i = bad_rel.partition_point(|&b| b < s);
                                bad_rel.get(i).is_some_and(|&b| b < s + x.sectors)
                            })
                        });
                        if hit {
                            report.bad_files.push(e.path.clone());
                        }
                    }
                }
                Err(e) => report.notes.push(format!("file listing skipped: {e}")),
            }
        }
    }
    Ok(report)
}

/// A disc block as compared: its bytes (zeros where nothing was read) and
/// which bytes count.
struct Part {
    bytes: Vec<u8>,
    /// Bytes `[from, to)` are compared; the rest lie past the audio's ends.
    from: usize,
    to: usize,
    unreadable: bool,
}

impl Part {
    fn whole(bytes: Vec<u8>) -> Part {
        let to = bytes.len();
        Part {
            bytes,
            from: 0,
            to,
            unreadable: false,
        }
    }

    fn same(&self, src: &[u8]) -> bool {
        self.bytes[self.from..self.to] == src[self.from..self.to]
    }
}

/// The written audio: LBA ranges of runs of adjacent audio tracks (gaps
/// between them included, a data track ends a run).
struct AudioRange {
    runs: Vec<(i64, i64)>,
}

impl AudioRange {
    fn of(written: &[WrittenTrack], apart: bool) -> Option<AudioRange> {
        let mut runs: Vec<(i64, i64)> = Vec::new();
        let mut prev_audio = false;
        for w in written {
            if w.kind != TrackKind::Audio {
                prev_audio = false;
                continue;
            }
            let end = w.start + w.blocks as i64;
            match runs.last_mut() {
                Some(r) if prev_audio && !apart && w.start >= r.1 => r.1 = end,
                _ => runs.push((w.start, end)),
            }
            prev_audio = true;
        }
        (!runs.is_empty()).then_some(AudioRange { runs })
    }

    /// The run holding `lba`.
    fn run(&self, lba: i64) -> Option<(i64, i64)> {
        self.runs.iter().copied().find(|r| r.0 <= lba && lba < r.1)
    }
}

/// Reads `n` audio blocks from `lba` as they compare against the source at
/// raw shift `shift`: block k holds the disc samples from `(lba + k) * 588 +
/// shift`. Returns each block and the samples not compared (past the run).
fn read_shifted<T: Transport + ?Sized>(
    t: &mut T,
    lba: i64,
    n: u32,
    shift: i64,
    audio: &AudioRange,
) -> Vec<(Part, u64)> {
    let (lo, hi) = audio.run(lba).unwrap_or((lba, lba + i64::from(n)));
    let first_byte = lba * SECTOR_BYTES as i64 + shift * SAMPLE_BYTES as i64;
    let b0 = first_byte.div_euclid(SECTOR_BYTES as i64);
    let inner = first_byte.rem_euclid(SECTOR_BYTES as i64) as usize;
    let count = i64::from(n) + i64::from(inner > 0);
    // Raw blocks b0 .. b0+count, those inside the run.
    let a = b0.max(lo);
    let z = (b0 + count).min(hi);
    let mut raw: Vec<Option<Vec<u8>>> = vec![None; count as usize];
    let mut inside = vec![false; count as usize];
    if a < z {
        let got = read_blocks(t, TrackKind::Audio, a, (z - a) as u32);
        for (k, d) in got.into_iter().enumerate() {
            let idx = (a - b0) as usize + k;
            raw[idx] = d;
            inside[idx] = true;
        }
    }
    let mut out = Vec::with_capacity(n as usize);
    for k in 0..n as usize {
        let mut bytes = vec![0u8; SECTOR_BYTES];
        let mut from = SECTOR_BYTES;
        let mut to = 0;
        let mut unreadable = false;
        // Two pieces: [inner..] of raw block k, then [..inner] of block k+1.
        let pieces = [
            (k, inner, SECTOR_BYTES, 0),
            (k + 1, 0, inner, SECTOR_BYTES - inner),
        ];
        for (b, s, e, at) in pieces {
            if s >= e {
                continue;
            }
            if !inside[b] {
                continue;
            }
            from = from.min(at);
            to = to.max(at + (e - s));
            match &raw[b] {
                Some(d) => bytes[at..at + (e - s)].copy_from_slice(&d[s..e]),
                None => unreadable = true,
            }
        }
        if from >= to {
            from = 0;
            to = 0;
        }
        let edge = ((SECTOR_BYTES - (to - from)) / SAMPLE_BYTES) as u64;
        out.push((
            Part {
                bytes,
                from,
                to,
                unreadable,
            },
            edge,
        ));
    }
    out
}

/// Finds the raw shift of the written audio against the source: on up to
/// three informative source blocks (from the first 2000 of the audio),
/// searched within [`MAX_SHIFT`] of the expected shift.
fn find_audio_shift<T: Transport + ?Sized, D: ProgramData + ?Sized>(
    t: &mut T,
    data: &mut D,
    written: &[WrittenTrack],
    audio: &AudioRange,
    o: &AudioOffsets,
) -> Result<AudioShift, Error> {
    let r = i64::from(o.read_offset.unwrap_or(0));
    let applied = i64::from(o.write_offset_applied);
    let wd = o.drive_write_offset.map_or(applied, i64::from);
    let expected = r + wd - applied;
    let mut found = None;
    let mut tries = 0;
    let mut src = vec![0u8; SECTOR_BYTES];
    let span = (MAX_SHIFT + expected.abs()) / SECTOR_SAMPLES as i64 + 2;
    'tracks: for w in written.iter().filter(|w| w.kind == TrackKind::Audio) {
        for rel in 0..w.blocks.min(2000) {
            data.block(w.track, rel as i64, &mut src)?;
            if !pcm::informative(&src) {
                continue;
            }
            let lba = w.start + rel as i64;
            let Some((lo, hi)) = audio.run(lba) else {
                continue;
            };
            let a = (lba - span).max(lo);
            let z = (lba + span + 1).min(hi);
            let got = read_blocks(t, TrackKind::Audio, a, (z - a) as u32);
            // The longest readable stretch holding the block.
            let mut hay = Vec::new();
            let mut hay_at = a;
            for (k, d) in got.into_iter().enumerate() {
                match d {
                    Some(d) => hay.extend_from_slice(&d),
                    None if a + (k as i64) < lba => {
                        hay.clear();
                        hay_at = a + k as i64 + 1;
                    }
                    None => break,
                }
            }
            let s = pcm::find_shift(
                &src,
                lba * SECTOR_SAMPLES as i64,
                &hay,
                hay_at * SECTOR_SAMPLES as i64,
                MAX_SHIFT + expected.abs(),
                expected,
            );
            if s.is_some() {
                found = s;
                break 'tracks;
            }
            tries += 1;
            if tries >= 3 {
                break 'tracks;
            }
        }
    }
    let raw = found.unwrap_or(expected);
    Ok(AudioShift {
        raw_samples: raw,
        expected_raw_samples: expected,
        detected: found.is_some(),
        read_offset: o.read_offset,
        corrected_samples: o.read_offset.map(|r| raw - i64::from(r)),
        write_offset_applied: o.write_offset_applied,
        edge_samples: 0,
    })
}
