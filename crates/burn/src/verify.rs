// SPDX-License-Identifier: GPL-3.0-or-later
//! Reading a burned disc back and comparing it with the source: every
//! block, a SHA-256 of each track on both sides, the blocks that differ or
//! do not read, and (for an ISO 9660/UDF data track at the start of the
//! disc) the files those blocks belong to.
//!
//! Data tracks are read with READ (10) (2048-byte user data), audio tracks
//! with READ CD (CD-DA user data). A drive whose audio reads carry a sample
//! offset reports every audio block as different; docs/BURN.md says how to
//! tell. Read-only commands only.
//!
//! Provenance: MMC-3 READ (10), READ CD; FIPS 180-4 SHA-256 via the `sha2`
//! crate; the file listing from `drivesalvage-discfs`. Original code.

use std::sync::atomic::Ordering;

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
    pub notes: Vec<String>,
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
pub fn verify<T: Transport + ?Sized, D: ProgramData + ?Sized>(
    t: &mut T,
    data: &mut D,
    written: &[WrittenTrack],
    chunk: u32,
    stop: &StopFlag,
    ev: &mut dyn FnMut(Event),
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
        notes: Vec::new(),
    };
    let mut bad_rel: Vec<u64> = Vec::new();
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
            let got = read_blocks(t, w.kind, w.start + i as i64, n);
            for (k, d) in got.into_iter().enumerate() {
                let rel = i + k as u64;
                data.block(w.track, rel as i64, &mut src)?;
                src_hash.update(&src);
                let bad = match &d {
                    Some(d) => {
                        disc_hash.update(d);
                        if d[..] != src[..] {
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
                "every block of audio track {} differs: if the drive reads audio with a sample \
                 offset this is expected; compare with another drive (docs/BURN.md)",
                tv.number
            ));
        }
        report.tracks.push(tv);
        if report.cancelled {
            break;
        }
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
