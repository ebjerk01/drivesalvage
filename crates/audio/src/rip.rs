// SPDX-License-Identifier: GPL-3.0-or-later
//! The read engine: audio sectors through READ CD with C2 error pointers and
//! formatted Q, read offset correction, and three ways of making sure.
//!
//! - **burst**: one pass. Failed reads are retried; C2-flagged sectors are
//!   reported as suspicious.
//! - **test & copy**: two passes; per-sector and per-track CRC-32 of both
//!   passes are compared. Differences are reported, not repaired.
//! - **paranoid**: test and copy, then every sector that differed, had C2
//!   errors or failed is read again in rounds (after reading elsewhere to empty
//!   the drive's cache) until `confirm` C2-clean reads agree; otherwise the
//!   reads are combined by a per-byte weighted vote (the merge engine,
//!   `drivesalvage_merge::Merger`) and the samples the vote is unsure of are
//!   reported with their positions.
//! - **verify reads** (`verify_reads`, any mode, off by default): N more full
//!   reads after the copy pass; a sector whose verify read differs from the
//!   copy is a suspect (paranoid: it is re-read and voted, the verify reads
//!   counting as votes). This catches a drive that conceals an error once
//!   and reads it right (or differently) another time. A drive that returns
//!   the same wrong samples on every read, without C2 flags, cannot be
//!   caught by any number of reads on that drive: only AccurateRip or a rip
//!   on another drive can show it.
//!
//! The lead-out: a read never spans the last program-area sector and the
//! lead-out, and a lead-out sector the drive does not read is silence in
//! the file (reported as "lead-out not readable"), never an unreadable
//! sector of the last track.
//!
//! Offsets: with a read offset correction of `V` samples, the true sample `t`
//! is read at drive position `t + V` (drive positions are LBA x 588 + n). The
//! engine reads the drive sectors that cover the wanted true samples; sectors
//! before LBA 0 or past the session's lead-out are read only if the drive can
//! (one probing read), else their samples are written as silence and counted.
//!
//! The output is raw PCM (16-bit little-endian stereo) for true samples
//! `[start, end)`, written at byte `(t - start) x 4` of the writer.
//!
//! Provenance: MMC-6 6.19 READ CD (CD-DA sector type, C2 error pointers Table
//! 355, formatted Q Table 357); read offsets and test & copy as publicly
//! described for secure rippers (Hydrogenaudio Knowledgebase: "Exact Audio
//! Copy", "Read offset"). Original code; no other ripper's code was read.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Seek, SeekFrom, Write};
use std::ops::Range;
use std::time::Instant;

use serde::Serialize;

use drivesalvage_formats::qcode::{self, QFrame};
use drivesalvage_merge::crc32::{crc32, Crc32};
use drivesalvage_merge::{MergeConfig, Merger, NoCheck, ReadSample, SourceId};
use drivesalvage_transport::mmc::{
    C2Field, MainChannel, MmcCommand, ReadCdRequest, SectorType, Subchannel, KEY_HARDWARE_ERROR,
    KEY_ILLEGAL_REQUEST, KEY_MEDIUM_ERROR, KEY_UNIT_ATTENTION,
};
use drivesalvage_transport::{Transport, TransportError};

/// Samples per sector.
pub const SPS: i64 = 588;
/// Bytes of audio per sector.
pub const SECTOR: usize = 2352;
const C2_LEN: usize = 294;

/// How hard to try.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RipMode {
    Burst,
    TestCopy,
    Paranoid,
}

impl RipMode {
    pub fn parse(s: &str) -> Option<RipMode> {
        match s {
            "burst" => Some(RipMode::Burst),
            "test-copy" | "test-and-copy" | "testcopy" => Some(RipMode::TestCopy),
            "paranoid" | "secure" => Some(RipMode::Paranoid),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            RipMode::Burst => "burst",
            RipMode::TestCopy => "test-copy",
            RipMode::Paranoid => "paranoid",
        }
    }
}

/// Engine settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RipOptions {
    pub mode: RipMode,
    /// Read offset correction in samples.
    pub offset: i32,
    /// Sectors per READ CD.
    pub chunk: u32,
    /// Re-reads of a sector whose read failed, in every mode.
    pub retries: u32,
    /// Paranoid: most reads of a suspect sector, the first two passes included.
    pub max_reads: u32,
    /// Paranoid: identical C2-clean reads that settle a sector.
    pub confirm: u32,
    /// Paranoid: one C2-clean read settles a sector that the test and copy
    /// passes disagree on.
    pub trust_c2: bool,
    /// Ask the drive for C2 error pointers (when it reports them).
    pub use_c2: bool,
    /// Sectors read away from a suspect area before each round of re-reads,
    /// to empty the drive's cache.
    pub cache_defeat: u32,
    /// Extra full reads after the copy pass, each compared with it byte for
    /// byte (by CRC per sector); sectors that differ are suspects (paranoid:
    /// re-read and voted). Finds concealment that varies between reads; a
    /// drive that conceals the same way on every read is not caught.
    pub verify_reads: u32,
}

impl Default for RipOptions {
    fn default() -> Self {
        RipOptions {
            mode: RipMode::Paranoid,
            offset: 0,
            chunk: 16,
            retries: 3,
            max_reads: 16,
            confirm: 2,
            trust_c2: false,
            use_c2: true,
            cache_defeat: 1024,
            verify_reads: 0,
        }
    }
}

impl RipOptions {
    pub fn check(&self) -> Result<(), String> {
        if self.chunk == 0 || self.chunk > 64 {
            return Err("--chunk must be 1 to 64 sectors".into());
        }
        if self.confirm == 0 || self.confirm > 16 {
            return Err("--confirm must be 1 to 16".into());
        }
        if self.max_reads < 2 || self.max_reads > 200 {
            return Err("--max-reads must be 2 to 200".into());
        }
        if self.retries > 50 {
            return Err("--retries must be at most 50".into());
        }
        if self.verify_reads > 8 {
            return Err("--verify-reads must be 0 to 8".into());
        }
        if self.offset.unsigned_abs() > 588 * 75 {
            return Err("--offset must be within one second (44100 samples)".into());
        }
        Ok(())
    }
}

/// Progress and findings, as they happen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Event {
    PassStart {
        pass: String,
        sectors: u64,
    },
    Progress {
        pass: String,
        done: u64,
        total: u64,
        lba: i64,
    },
    ReadFailed {
        pass: String,
        lba: i64,
        sense: Option<(u8, u8, u8)>,
    },
    Note {
        message: String,
    },
}

/// A suspicious stretch of true samples.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Suspect {
    /// True sample positions `[start, end)`.
    pub start: i64,
    pub end: i64,
    pub reason: String,
}

/// What the engine did.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct PcmReport {
    pub mode: String,
    pub offset: i32,
    /// Drive sectors read for the range.
    pub sectors: u64,
    pub read_commands: u64,
    pub c2_used: bool,
    pub q_used: bool,
    /// Samples written as silence because the drive cannot read before LBA 0.
    pub padded_start: u64,
    /// Samples written as silence because the drive cannot read past the
    /// lead-out.
    pub padded_end: u64,
    pub lead_in_read: bool,
    pub lead_out_read: bool,
    /// Sectors with C2 errors in any pass.
    pub c2_sectors: u64,
    /// Sectors whose test and copy reads differed.
    pub mismatched_sectors: u64,
    /// Sectors that failed in the last pass that read them.
    pub failed_sectors: u64,
    /// Paranoid: sectors settled by re-reads.
    pub settled_sectors: u64,
    /// Paranoid: sectors taken from a vote.
    pub voted_sectors: u64,
    /// Paranoid: re-read rounds.
    pub rounds: u32,
    /// `--verify-reads` passes made.
    pub verify_passes: u32,
    /// Sectors where a verify read differed from the copy.
    pub verify_mismatched_sectors: u64,
    /// CRC-32 of each requested bound in the test pass.
    pub test_crcs: Vec<Option<u32>>,
    pub suspects: Vec<Suspect>,
    pub seconds: f64,
    pub stopped: bool,
    pub notes: Vec<String>,
    /// Q frames by drive LBA (not serialized: large).
    #[serde(skip)]
    pub q: Vec<(i64, QFrame)>,
}

/// One sector as read.
#[derive(Debug, Clone)]
struct Got {
    data: Vec<u8>,
    c2: Option<Vec<u8>>,
    q: Option<[u8; 12]>,
}

impl Got {
    fn c2_count(&self) -> u32 {
        self.c2
            .as_ref()
            .map_or(0, |c| c.iter().map(|b| b.count_ones()).sum())
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct State {
    test: Option<u32>,
    copy: Option<u32>,
    test_clean: bool,
    copy_clean: bool,
    c2: bool,
    failed: bool,
    /// A verify re-read differed from the copy.
    verify_diff: bool,
    /// A lead-out sector the drive did not read (silence, not damage).
    lead_out: bool,
}

/// What a pass is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassKind {
    Test,
    Copy,
    /// `--verify-reads`: another full read, compared with the copy.
    Verify,
}

fn sense_of(e: &TransportError) -> Option<(u8, u8, u8)> {
    match e {
        TransportError::Sense { key, asc, ascq } => Some((*key, *asc, *ascq)),
        _ => None,
    }
}

/// A read that failed on the medium (worth retrying, or a sector to give up
/// on), as opposed to a drive or host problem that ends the rip.
fn medium_failure(e: &TransportError) -> bool {
    matches!(
        e,
        TransportError::Sense { key, .. }
            if *key == KEY_MEDIUM_ERROR || *key == KEY_HARDWARE_ERROR || *key == KEY_ILLEGAL_REQUEST
    ) || matches!(e, TransportError::ShortTransfer { .. })
}

struct Reader<'a, T: Transport + ?Sized> {
    dev: &'a mut T,
    req: ReadCdRequest,
    commands: u64,
}

impl<T: Transport + ?Sized> Reader<'_, T> {
    fn per(&self) -> usize {
        self.req.bytes_per_sector().unwrap_or(SECTOR)
    }

    fn read(&mut self, lba: i64, n: u32) -> Result<Vec<Got>, TransportError> {
        let per = self.per();
        let mut buf = vec![0u8; per * n as usize];
        let l = i32::try_from(lba).map_err(|_| TransportError::BadRequest("LBA".into()))?;
        let cmd = MmcCommand::read_cd(l, n, self.req);
        self.commands += 1;
        let r = self.dev.mmc_in(&cmd, &mut buf);
        let r = match r {
            Err(TransportError::Sense { key, .. }) if key == KEY_UNIT_ATTENTION => {
                self.commands += 1;
                self.dev.mmc_in(&cmd, &mut buf)
            }
            r => r,
        };
        r?;
        let c2 = self.req.c2 != C2Field::None;
        let q = self.req.sub == Subchannel::Q;
        Ok(buf
            .chunks_exact(per)
            .map(|s| Got {
                data: s[..SECTOR].to_vec(),
                c2: c2.then(|| s[SECTOR..SECTOR + C2_LEN].to_vec()),
                q: q.then(|| {
                    let at = SECTOR + if c2 { C2_LEN } else { 0 };
                    let mut f = [0u8; 12];
                    f.copy_from_slice(&s[at..at + 12]);
                    f
                }),
            })
            .collect())
    }
}

/// Where the read is going: true samples, the drive sectors behind them.
struct Geometry {
    start: i64,
    end: i64,
    offset: i64,
    /// Drive sectors to read.
    sectors: Range<i64>,
    /// Of those, the readable ones.
    readable: Range<i64>,
}

impl Geometry {
    /// The part of drive sector `l` that falls into the true range: (byte
    /// offset in the output, byte range in the sector).
    fn overlap(&self, l: i64) -> Option<(u64, Range<usize>)> {
        let first = l * SPS - self.offset;
        let s0 = first.max(self.start);
        let s1 = (first + SPS).min(self.end);
        if s0 >= s1 {
            return None;
        }
        Some((
            ((s0 - self.start) * 4) as u64,
            ((s0 - first) * 4) as usize..((s1 - first) * 4) as usize,
        ))
    }
}

/// Writes at byte offsets with as few seeks as possible.
struct At<'w, W: Write + Seek> {
    w: &'w mut W,
    pos: Option<u64>,
}

impl<W: Write + Seek> At<'_, W> {
    fn write_at(&mut self, at: u64, b: &[u8]) -> io::Result<()> {
        if self.pos != Some(at) {
            self.w.seek(SeekFrom::Start(at))?;
        }
        self.w.write_all(b)?;
        self.pos = Some(at + b.len() as u64);
        Ok(())
    }
}

/// Feeds the true samples from `t_first` (`data`, 4 bytes each) to the CRC of
/// every bound they fall into.
fn feed_bounds(bounds: &[Range<i64>], crcs: &mut [Crc32], t_first: i64, data: &[u8]) {
    let n = (data.len() / 4) as i64;
    for (b, c) in bounds.iter().zip(crcs.iter_mut()) {
        let a = t_first.max(b.start);
        let z = (t_first + n).min(b.end);
        if a < z {
            c.update(&data[((a - t_first) * 4) as usize..((z - t_first) * 4) as usize]);
        }
    }
}

/// Runs of consecutive LBAs.
fn runs(lbas: &[i64]) -> Vec<Range<i64>> {
    let mut out: Vec<Range<i64>> = Vec::new();
    for &l in lbas {
        match out.last_mut() {
            Some(r) if r.end == l => r.end += 1,
            _ => out.push(l..l + 1),
        }
    }
    out
}

/// Merges suspicious sample ranges that touch.
fn coalesce(mut v: Vec<Suspect>) -> Vec<Suspect> {
    v.sort_by_key(|s| (s.start, s.end));
    let mut out: Vec<Suspect> = Vec::new();
    for s in v {
        match out.last_mut() {
            Some(l) if s.start <= l.end => {
                l.end = l.end.max(s.end);
                if !l.reason.contains(&s.reason) {
                    l.reason = format!("{}; {}", l.reason, s.reason);
                }
            }
            _ => out.push(s),
        }
    }
    out
}

/// Reads true samples `[start, end)` into `out`.
///
/// `session_end` is the lead-out LBA of the session the samples are in;
/// `bounds` are true-sample ranges (tracks) whose test-pass CRC-32 is wanted.
/// `c2` says whether the drive reports C2 pointers. `stop` is polled between
/// commands.
#[allow(clippy::too_many_arguments)]
pub fn rip_pcm<T: Transport + ?Sized, W: Write + Seek>(
    dev: &mut T,
    start: i64,
    end: i64,
    session_end: i64,
    bounds: &[Range<i64>],
    c2: bool,
    o: &RipOptions,
    out: &mut W,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
) -> Result<PcmReport, String> {
    o.check()?;
    if end <= start {
        return Err("nothing to read".into());
    }
    let t0 = Instant::now();
    let offset = i64::from(o.offset);
    let sectors = (start + offset).div_euclid(SPS)..(end + offset + SPS - 1).div_euclid(SPS);
    let mut rep = PcmReport {
        mode: o.mode.name().into(),
        offset: o.offset,
        sectors: (sectors.end - sectors.start) as u64,
        test_crcs: vec![None; bounds.len()],
        ..PcmReport::default()
    };
    // Pick the READ CD form: C2 and Q, then without Q, then without C2.
    let mut forms = Vec::new();
    let use_c2 = c2 && o.use_c2;
    for (c, q) in [
        (use_c2, true),
        (use_c2, false),
        (false, true),
        (false, false),
    ] {
        if !forms.contains(&(c, q)) && (use_c2 || !c) {
            forms.push((c, q));
        }
    }
    let probe_lba = sectors.start.max(0).min(session_end - 1);
    let mut chosen = None;
    for (c, q) in forms {
        let req = ReadCdRequest {
            sector_type: SectorType::CdDa,
            main: MainChannel::Raw,
            c2: if c { C2Field::Flags } else { C2Field::None },
            sub: if q { Subchannel::Q } else { Subchannel::None },
        };
        let mut r = Reader {
            dev: &mut *dev,
            req,
            commands: 0,
        };
        let ok = r.read(probe_lba, 1);
        rep.read_commands += r.commands;
        match ok {
            Ok(_) => {
                chosen = Some(req);
                break;
            }
            Err(e) if sense_of(&e).is_some_and(|s| s.0 == KEY_ILLEGAL_REQUEST && s.1 == 0x24) => {
                continue
            }
            Err(e) if medium_failure(&e) => {
                // The probe sector itself is bad; take the full form.
                chosen = Some(req);
                break;
            }
            Err(e) => return Err(format!("READ CD at LBA {probe_lba} failed: {e}")),
        }
    }
    let req = chosen.ok_or("the drive refuses READ CD of audio sectors in every form")?;
    rep.c2_used = req.c2 != C2Field::None;
    rep.q_used = req.sub == Subchannel::Q;
    if c2 && o.use_c2 && !rep.c2_used {
        rep.notes
            .push("the drive did not accept C2 pointers with this read; read without".into());
    }
    if !c2 && o.use_c2 {
        rep.notes.push(
            "the drive does not report C2 error pointers; errors are found by comparing reads only"
                .into(),
        );
    }
    let mut rd = Reader {
        dev,
        req,
        commands: 0,
    };
    // Over-read: probe the lead-in and lead-out only when needed.
    let mut lo = 0i64;
    let mut hi = session_end;
    if sectors.start < 0 && rd.read(sectors.start, 1).is_ok() {
        lo = sectors.start;
        rep.lead_in_read = true;
    }
    if sectors.end > session_end
        && rd
            .read(session_end, (sectors.end - session_end) as u32)
            .is_ok()
    {
        hi = sectors.end;
        rep.lead_out_read = true;
    }
    let g = Geometry {
        start,
        end,
        offset,
        readable: sectors.start.max(lo)..sectors.end.min(hi),
        sectors: sectors.clone(),
    };
    for l in g.sectors.clone() {
        if !g.readable.contains(&l) {
            if let Some((_, r)) = g.overlap(l) {
                let n = (r.len() / 4) as u64;
                if l < g.readable.start {
                    rep.padded_start += n;
                } else {
                    rep.padded_end += n;
                }
            }
        }
    }
    if rep.padded_start > 0 {
        rep.notes.push(format!(
            "the drive cannot read before LBA 0: the first {} samples are silence",
            rep.padded_start
        ));
    }
    if rep.padded_end > 0 {
        rep.notes.push(format!(
            "lead-out not readable on this drive: the last {} samples rely on the drive's \
             offset and are silence in the rip",
            rep.padded_end
        ));
    }
    let readable = g.readable.clone();
    let n = readable.end - readable.start;
    let mut state = vec![State::default(); n.max(0) as usize];
    let mut w = At { w: out, pos: None };
    // The output is all silence until written.
    let total = ((end - start) * 4) as u64;
    w.w.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let zeros = vec![0u8; 1 << 16];
    let mut left = total;
    while left > 0 {
        let k = left.min(zeros.len() as u64) as usize;
        w.w.write_all(&zeros[..k]).map_err(|e| e.to_string())?;
        left -= k as u64;
    }
    w.pos = Some(total);

    let mut passes: Vec<(String, PassKind)> = match o.mode {
        RipMode::Burst => vec![("copy".into(), PassKind::Copy)],
        _ => vec![
            ("test".into(), PassKind::Test),
            ("copy".into(), PassKind::Copy),
        ],
    };
    for k in 1..=o.verify_reads {
        passes.push((format!("verify {k}"), PassKind::Verify));
    }
    let mut q_frames: BTreeMap<i64, QFrame> = BTreeMap::new();
    // Verify reads that differ from the copy, kept for the paranoid vote.
    let mut verify_got: HashMap<i64, Vec<Got>> = HashMap::new();
    for (name, kind) in passes {
        let copy = kind == PassKind::Copy;
        let verify = kind == PassKind::Verify;
        if verify {
            rep.verify_passes += 1;
        }
        events(Event::PassStart {
            pass: name.clone(),
            sectors: n.max(0) as u64,
        });
        let mut crcs: Vec<Crc32> = vec![Crc32::new(); bounds.len()];
        // Samples the drive cannot reach are silence in the file: the test
        // CRC counts them the same way.
        let silence = [0u8; SECTOR];
        let pad = |crcs: &mut [Crc32], l: i64| {
            if let Some((at, r)) = g.overlap(l) {
                feed_bounds(bounds, crcs, start + (at / 4) as i64, &silence[..r.len()]);
            }
        };
        if kind == PassKind::Test {
            for l in g.sectors.start..readable.start {
                pad(&mut crcs, l);
            }
        }
        let mut lba = readable.start;
        while lba < readable.end {
            if stop() {
                rep.stopped = true;
                break;
            }
            // A read never spans the end of the program area and the
            // lead-out: a drive that cannot read the lead-out must not fail
            // the last real sectors with it.
            let lim = if lba < session_end {
                session_end.min(readable.end)
            } else {
                readable.end
            };
            let in_lead_out = lba >= session_end;
            let k = (lim - lba).min(i64::from(o.chunk)) as u32;
            let got = match rd.read(lba, k) {
                Ok(v) => v.into_iter().map(Some).collect::<Vec<_>>(),
                // The lead-out: no retries; what fails there is silence.
                Err(e) if medium_failure(&e) && in_lead_out => vec![None; k as usize],
                Err(e) if medium_failure(&e) => {
                    // One sector at a time, with retries (verify passes:
                    // one attempt).
                    let tries = if verify { 0 } else { o.retries };
                    let mut v = Vec::new();
                    for l in lba..lba + i64::from(k) {
                        let mut one = None;
                        for _ in 0..=tries {
                            match rd.read(l, 1) {
                                Ok(mut s) => {
                                    one = s.pop();
                                    break;
                                }
                                Err(e) if medium_failure(&e) => {
                                    events(Event::ReadFailed {
                                        pass: name.clone(),
                                        lba: l,
                                        sense: sense_of(&e),
                                    });
                                }
                                Err(e) => return Err(format!("READ CD at LBA {l}: {e}")),
                            }
                            if stop() {
                                break;
                            }
                        }
                        v.push(one);
                    }
                    v
                }
                Err(e) => return Err(format!("READ CD at LBA {lba}: {e}")),
            };
            for (i, s) in got.into_iter().enumerate() {
                let l = lba + i as i64;
                let st = &mut state[(l - readable.start) as usize];
                if verify {
                    // A verify read only compares with the copy.
                    if let Some(s) = s {
                        let crc = crc32(&s.data);
                        if !st.failed && st.copy.is_some_and(|c| c != crc) {
                            if !st.verify_diff {
                                rep.verify_mismatched_sectors += 1;
                            }
                            st.verify_diff = true;
                            verify_got.entry(l).or_default().push(s);
                        }
                    }
                    continue;
                }
                let Some(s) = s else {
                    st.failed = true;
                    if !copy {
                        pad(&mut crcs, l);
                    }
                    continue;
                };
                st.failed = false;
                let crc = crc32(&s.data);
                let clean = s.c2_count() == 0;
                st.c2 |= !clean;
                if copy {
                    st.copy = Some(crc);
                    st.copy_clean = clean;
                    if let Some(f) = s.q.as_ref().and_then(|q| {
                        qcode::decode(q).or_else(|| {
                            (q[10] == 0 && q[11] == 0)
                                .then(|| qcode::decode_unchecked(q))
                                .flatten()
                        })
                    }) {
                        q_frames.insert(l, f);
                    }
                } else {
                    st.test = Some(crc);
                    st.test_clean = clean;
                }
                if let Some((at, r)) = g.overlap(l) {
                    if copy {
                        w.write_at(at, &s.data[r.clone()])
                            .map_err(|e| e.to_string())?;
                    } else {
                        // Test pass: feed the bounds this piece falls into.
                        feed_bounds(bounds, &mut crcs, start + (at / 4) as i64, &s.data[r]);
                    }
                }
            }
            lba += i64::from(k);
            events(Event::Progress {
                pass: name.clone(),
                done: (lba - readable.start) as u64,
                total: n as u64,
                lba,
            });
        }
        if rep.stopped {
            break;
        }
        if kind == PassKind::Test {
            for l in readable.end.max(readable.start)..g.sectors.end {
                pad(&mut crcs, l);
            }
            rep.test_crcs = crcs.into_iter().map(|c| Some(c.finish())).collect();
        }
    }
    rep.q = q_frames.into_iter().collect();

    // The lead-out: sectors the drive did not read there are silence in the
    // file (as when it refuses the lead-out at once), not unreadable audio.
    let mut lead_out_lost = 0u64;
    for l in session_end.max(readable.start)..readable.end {
        let st = &mut state[(l - readable.start) as usize];
        if !st.failed {
            continue;
        }
        st.lead_out = true;
        rep.lead_out_read = false;
        if let Some((at, r)) = g.overlap(l) {
            let n = (r.len() / 4) as u64;
            lead_out_lost += n;
            // The test pass read it but the copy did not: the test CRC of
            // the tracks it touches no longer describes the file.
            if st.test.is_some() {
                let t0 = start + (at / 4) as i64;
                let t1 = t0 + n as i64;
                for (b, c) in bounds.iter().zip(rep.test_crcs.iter_mut()) {
                    if b.start < t1 && t0 < b.end {
                        *c = None;
                    }
                }
            }
        }
    }
    if lead_out_lost > 0 {
        rep.padded_end += lead_out_lost;
        rep.notes.push(format!(
            "lead-out not readable on this drive: the last {lead_out_lost} samples rely on the \
             drive's offset and are silence in the rip"
        ));
    }

    // Findings of the passes.
    let mut suspects: Vec<Suspect> = Vec::new();
    let mut redo: Vec<i64> = Vec::new();
    for (i, st) in state.iter().enumerate() {
        let l = readable.start + i as i64;
        if st.lead_out {
            continue;
        }
        let mismatch =
            (o.mode != RipMode::Burst && st.test.is_some() && st.test != st.copy) || st.verify_diff;
        rep.c2_sectors += u64::from(st.c2);
        rep.mismatched_sectors += u64::from(mismatch);
        if st.failed || st.c2 || mismatch {
            redo.push(l);
        }
    }
    let whole = |l: i64, why: &str| -> Option<Suspect> {
        g.overlap(l).map(|(at, r)| Suspect {
            start: start + (at / 4) as i64,
            end: start + (at / 4) as i64 + (r.len() / 4) as i64,
            reason: why.into(),
        })
    };
    if o.mode != RipMode::Paranoid || rep.stopped {
        for &l in &redo {
            let st = &state[(l - readable.start) as usize];
            let why = if st.failed {
                "read failed"
            } else if st.test.is_some() && st.test != st.copy {
                "test and copy differ"
            } else if st.verify_diff {
                "a verify re-read differed"
            } else {
                "C2 errors"
            };
            rep.failed_sectors += u64::from(st.failed);
            suspects.extend(whole(l, why));
        }
    } else {
        // Paranoid: rounds of re-reads.
        let mut samples: HashMap<i64, Vec<Got>> = verify_got;
        let mut open: Vec<i64> = redo.clone();
        let need = |st: &State, trust: bool| -> usize {
            if trust && !(st.test_clean && st.copy_clean && st.test != st.copy) {
                1
            } else {
                o.confirm as usize
            }
        };
        let source = SourceId::new("drive", 0, "read-cd");
        let mut round = 0;
        while !open.is_empty() && round + 2 < o.max_reads && !stop() {
            round += 1;
            rep.rounds = round;
            events(Event::PassStart {
                pass: format!("re-read {round}"),
                sectors: open.len() as u64,
            });
            // Empty the cache: read elsewhere first.
            if o.cache_defeat > 0 {
                let far = if open[0] - readable.start > readable.end - open[open.len() - 1] {
                    readable.start
                } else {
                    (readable.end - i64::from(o.cache_defeat)).max(readable.start)
                };
                let mut l = far;
                let stop_at = (far + i64::from(o.cache_defeat)).min(readable.end);
                while l < stop_at {
                    let k = (stop_at - l).min(i64::from(o.chunk)) as u32;
                    let _ = rd.read(l, k);
                    l += i64::from(k);
                }
            }
            for r in runs(&open) {
                let mut l = r.start;
                while l < r.end {
                    let k = (r.end - l).min(i64::from(o.chunk)) as u32;
                    match rd.read(l, k) {
                        Ok(v) => {
                            for (i, s) in v.into_iter().enumerate() {
                                samples.entry(l + i as i64).or_default().push(s);
                            }
                        }
                        Err(e) if medium_failure(&e) => {
                            for x in l..l + i64::from(k) {
                                if let Ok(mut s) = rd.read(x, 1) {
                                    if let Some(s) = s.pop() {
                                        samples.entry(x).or_default().push(s);
                                    }
                                } else {
                                    events(Event::ReadFailed {
                                        pass: format!("re-read {round}"),
                                        lba: x,
                                        sense: None,
                                    });
                                }
                            }
                        }
                        Err(e) => return Err(format!("READ CD at LBA {l}: {e}")),
                    }
                    l += i64::from(k);
                }
            }
            // Settle what can be settled.
            let mut still = Vec::new();
            for &l in &open {
                let st = state[(l - readable.start) as usize];
                let mut votes: HashMap<u32, (usize, Option<usize>)> = HashMap::new();
                if st.test_clean {
                    if let Some(c) = st.test {
                        votes.entry(c).or_insert((0, None)).0 += 1;
                    }
                }
                if st.copy_clean {
                    if let Some(c) = st.copy {
                        votes.entry(c).or_insert((0, None)).0 += 1;
                    }
                }
                let got = samples.get(&l).map_or(&[][..], |v| v.as_slice());
                for (i, s) in got.iter().enumerate() {
                    if s.c2_count() == 0 {
                        let e = votes.entry(crc32(&s.data)).or_insert((0, None));
                        e.0 += 1;
                        e.1.get_or_insert(i);
                    }
                }
                let mut best: Vec<(u32, (usize, Option<usize>))> = votes.into_iter().collect();
                best.sort_by_key(|b| std::cmp::Reverse(b.1 .0));
                let settled = match best.as_slice() {
                    [(crc, (k, idx)), rest @ ..]
                        if *k >= need(&st, o.trust_c2)
                            && rest.first().is_none_or(|r| r.1 .0 < *k) =>
                    {
                        if Some(*crc) != st.copy || st.failed {
                            // The file holds something else: write the winner.
                            match idx.and_then(|i| got.get(i)) {
                                Some(s) => {
                                    if let Some((at, r)) = g.overlap(l) {
                                        w.write_at(at, &s.data[r]).map_err(|e| e.to_string())?;
                                    }
                                    true
                                }
                                None => false,
                            }
                        } else {
                            true
                        }
                    }
                    _ => false,
                };
                if settled {
                    rep.settled_sectors += 1;
                } else {
                    still.push(l);
                }
            }
            open = still;
        }
        // Vote what is left.
        let merger = Merger::new(SECTOR, NoCheck, MergeConfig::default());
        for &l in &open {
            let got = samples.get(&l).map_or(&[][..], |v| v.as_slice());
            let st = state[(l - readable.start) as usize];
            if got.is_empty() {
                rep.failed_sectors += u64::from(st.failed);
                suspects.extend(whole(
                    l,
                    if st.failed {
                        "unreadable"
                    } else {
                        "no re-read succeeded"
                    },
                ));
                continue;
            }
            let rs: Vec<ReadSample> = got
                .iter()
                .map(|s| ReadSample::data(l, 0, source.clone(), s.data.clone(), s.c2.clone()))
                .collect();
            let res = merger.merge_sector(l, &rs);
            let Some(data) = res.data else {
                suspects.extend(whole(l, "no data"));
                continue;
            };
            rep.voted_sectors += 1;
            if let Some((at, r)) = g.overlap(l) {
                w.write_at(at, &data[r.clone()])
                    .map_err(|e| e.to_string())?;
                let first = start + (at / 4) as i64;
                let conf = res.confidence.unwrap_or_else(|| vec![0; SECTOR]);
                // A sample is suspicious if any of its bytes is.
                let mut k = r.start;
                while k < r.end {
                    if conf[k..k + 4].iter().any(|&c| c < 192) {
                        let t = first + ((k - r.start) / 4) as i64;
                        suspects.push(Suspect {
                            start: t,
                            end: t + 1,
                            reason: format!("reads disagree ({} reads, voted)", got.len()),
                        });
                    }
                    k += 4;
                }
            }
        }
    }
    w.w.flush().map_err(|e| e.to_string())?;
    rep.suspects = coalesce(suspects);
    rep.read_commands += rd.commands;
    rep.seconds = t0.elapsed().as_secs_f64();
    if rep.stopped {
        rep.notes.push("stopped before the end".into());
    }
    Ok(rep)
}
