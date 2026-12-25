// SPDX-License-Identifier: GPL-3.0-or-later
//! A read-only byte view of one disk or partition of one backup version.
//!
//! The data map (header slot 1) lists extents: key `{u64 stream, u64 offset,
//! u24 length, u32 version, u64 extent id}`, value `{u64 chunk (segment) id,
//! u16 index}` (big-endian). Ours, on our incremental and differential
//! samples: the key's u32 is the version that wrote the extent, and a
//! version sees every extent of its streams written by it or an earlier
//! version, the newest winning where they overlap; chunk 0 means zeros (data
//! removed in that version); index `0xFFFF` is the whole chunk, otherwise the
//! extent starts `16 * index` bytes into the decoded chunk.
//!
//! The chunk map (slot 2) gives each chunk `{u32 page count (little-endian),
//! u32 first page, u32 flags, SHA-1 of the decoded chunk}`. A chunk's pages
//! hold `"SG\0\1"` (`"SE"` when encrypted), u32 decoded and stored length,
//! u32 key id, u16 compression (high byte 3 Zstandard, 0 stored), then from body
//! offset `0x24` the stored bytes, continued in the bodies of the following
//! pages. Ours: the SHA-1 covers the decoded chunk.
//!
//! Bytes of chunks that are missing, fail their page checksums, do not
//! decode or fail their SHA-1 are bad ranges of the view and read as zeros
//! only where the caller asked for a copy with a mapfile; nothing is
//! invented.
//!
//! Provenance: the tibreader note `Format-Tibx.md` and the acronis-tib-reader write-up `FORMAT_TIBX.md` (prose only); field meanings worked out on our own samples, as detailed above.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use drivesalvage_discfs::{BadRanges, ByteRange};
use sha1::{Digest, Sha1};

use super::crypt::Crypt;
use super::store::{Store, BODY, PAGE, T_DATA};
use crate::util::be;

/// Largest decoded chunk accepted.
pub const MAX_CHUNK: u64 = 64 << 20;
/// Most pages one chunk may span.
const MAX_CHUNK_PAGES: u32 = (MAX_CHUNK as usize / BODY + 2) as u32;

/// A chunk (segment) of the chunk map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegInfo {
    /// Pages it spans.
    pub pages: u32,
    /// First global page.
    pub first: u64,
    /// SHA-1 of the decoded bytes.
    pub sha1: [u8; 20],
}

/// One data-map extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// Stream id.
    pub stream: u64,
    /// Offset in the stream.
    pub off: u64,
    /// Bytes.
    pub len: u64,
    /// Version that wrote it.
    pub version: u32,
    /// Chunk id (0: zeros).
    pub seg: u64,
    /// Index (16-byte units) in the chunk; `0xFFFF` the whole chunk.
    pub idx: u16,
}

impl Extent {
    /// From a data-map cell.
    pub fn parse(k: &[u8], v: &[u8]) -> Option<Extent> {
        if k.len() != 31 || v.len() != 10 {
            return None;
        }
        Some(Extent {
            stream: be(k, 0, 8)?,
            off: be(k, 8, 8)?,
            len: be(k, 16, 3)?,
            version: be(k, 19, 4)? as u32,
            seg: be(v, 0, 8)?,
            idx: be(v, 8, 2)? as u16,
        })
    }
}

/// Where a run's bytes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Src {
    Zero,
    Seg { seg: u64, at: u64 },
    Bad,
}

/// A run of the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    start: u64,
    end: u64,
    src: Src,
}

/// A stream placed in the view.
#[derive(Debug, Clone, Default)]
pub struct Layer {
    /// View offset of stream byte 0.
    pub at: u64,
    /// Stream bytes.
    pub len: u64,
    /// Its extents, any order.
    pub extents: Vec<Extent>,
    /// Stream byte ranges whose extents could not be read (damaged map).
    pub lost: Vec<(u64, u64)>,
}

/// Overlay map of runs.
#[derive(Default)]
struct RunMap {
    m: BTreeMap<u64, (u64, Src)>,
}

impl RunMap {
    fn put(&mut self, start: u64, end: u64, src: Src) {
        if end <= start {
            return;
        }
        // Cut the run that starts before `start` and reaches into it.
        if let Some((&s, &(e, sr))) = self.m.range(..start).next_back() {
            if e > start {
                self.m.insert(s, (start, sr));
                if e > end {
                    self.m.insert(end, (e, shift(sr, end - s)));
                }
            }
        }
        // Remove or trim runs starting inside [start, end).
        let inside: Vec<u64> = self.m.range(start..end).map(|(&s, _)| s).collect();
        for s in inside {
            let (e, sr) = self.m.remove(&s).unwrap_or((s, Src::Zero));
            if e > end {
                self.m.insert(end, (e, shift(sr, end - s)));
            }
        }
        self.m.insert(start, (end, src));
    }
}

fn shift(src: Src, by: u64) -> Src {
    match src {
        Src::Seg { seg, at } => Src::Seg { seg, at: at + by },
        s => s,
    }
}

/// Damage found by [`View::check`].
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CheckReport {
    /// Chunks checked.
    pub chunks: u64,
    /// Chunks that failed, with why.
    pub failed: Vec<(u64, String)>,
    /// Bytes of the view now marked bad.
    pub bad_bytes: u64,
    /// The check was cancelled.
    pub cancelled: bool,
}

/// A cache of decoded chunks.
struct Cache {
    map: HashMap<u64, Arc<Vec<u8>>>,
    order: std::collections::VecDeque<u64>,
    bytes: u64,
}

const CACHE_BYTES: u64 = 64 << 20;

/// How [`View::fill`] treats unreadable bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// An error.
    Strict,
    /// Zeros when already in [`View::bad`], else an error.
    Known,
    /// Zeros, and the range is reported.
    Lax,
}

/// A byte view of a disk or partition of one version.
pub struct View {
    store: Arc<Store>,
    crypt: Option<Arc<Crypt>>,
    segs: Arc<HashMap<u64, SegInfo>>,
    runs: Vec<Run>,
    size: u64,
    bad: BadRanges,
    pos: u64,
    cache: Cache,
    failed: HashMap<u64, String>,
    /// Chunks whose failure was known when [`View::zeros_for_known_bad`]
    /// was called (their bytes are in [`View::bad`]).
    known: Option<HashSet<u64>>,
    /// What the view is ("version 3, disk1").
    pub label: String,
    /// Observations.
    pub notes: Vec<String>,
}

impl std::fmt::Debug for View {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "View({}, {} bytes)", self.label, self.size)
    }
}

/// Why a chunk could not be decoded.
pub fn decode_segment(
    store: &Store,
    crypt: Option<&Crypt>,
    info: &SegInfo,
    verify: bool,
) -> Result<Vec<u8>, String> {
    if info.pages == 0 || info.pages > MAX_CHUNK_PAGES {
        return Err(format!("chunk of {} pages is implausible", info.pages));
    }
    let mut raw = Vec::with_capacity(info.pages as usize * BODY);
    let mut buf = vec![0u8; PAGE];
    for k in 0..u64::from(info.pages) {
        store
            .page_into(info.first + k, &mut buf)
            .map_err(|e| format!("page {}: {e}", info.first + k))?;
        if buf[1] != T_DATA {
            return Err(format!("page {} is not a data page", info.first + k));
        }
        raw.extend_from_slice(&buf[8..]);
    }
    let magic = &raw[0..4];
    let encrypted = match magic {
        b"SG\0\x01" => false,
        b"SE\0\x01" | b"SE\0\0" => true,
        _ => return Err("no chunk header".into()),
    };
    let dec = be(&raw, 4, 4).unwrap_or(0);
    let sto = be(&raw, 8, 4).unwrap_or(0) as usize;
    let comp = be(&raw, 16, 2).unwrap_or(0) as u16;
    if dec > MAX_CHUNK {
        return Err(format!("chunk declares {dec} bytes"));
    }
    let stored = raw.get(0x24..0x24 + sto).ok_or_else(|| {
        format!(
            "chunk of {sto} stored bytes does not fit its {} pages",
            info.pages
        )
    })?;
    let plain;
    let data: &[u8] = if encrypted {
        let c = crypt.ok_or("encrypted chunk and no key")?;
        plain = c.decrypt_cbc_padded(stored)?;
        &plain
    } else {
        stored
    };
    // High byte: the method (0 stored, 3 Zstandard); the low byte varies
    // (0 to 3 seen with either) and does not change how it is read (ours).
    let out = match comp >> 8 {
        0 => {
            if data.len() as u64 != dec {
                return Err("stored chunk of a wrong length".into());
            }
            data.to_vec()
        }
        3 => zstd(data, dec as usize)?,
        _ => return Err(format!("chunk compression {comp:#06x} is not supported")),
    };
    if verify && info.sha1 != [0u8; 20] {
        let h: [u8; 20] = Sha1::digest(&out).into();
        if h != info.sha1 {
            return Err("SHA-1 mismatch".into());
        }
    }
    Ok(out)
}

fn zstd(data: &[u8], dec: usize) -> Result<Vec<u8>, String> {
    let mut src = data;
    let mut d =
        ruzstd::decoding::StreamingDecoder::new(&mut src).map_err(|e| format!("zstd: {e}"))?;
    let mut out = Vec::with_capacity(dec);
    (&mut d)
        .take(dec as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("zstd: {e}"))?;
    if out.len() != dec {
        return Err(format!(
            "zstd chunk decoded to {} bytes, {dec} declared",
            out.len()
        ));
    }
    Ok(out)
}

/// The pages-only check of a chunk: present, checksums, header sane.
fn check_pages(store: &Store, info: &SegInfo) -> Result<(), String> {
    if info.pages == 0 || info.pages > MAX_CHUNK_PAGES {
        return Err(format!("chunk of {} pages is implausible", info.pages));
    }
    let mut buf = vec![0u8; PAGE];
    for k in 0..u64::from(info.pages) {
        store
            .page_into(info.first + k, &mut buf)
            .map_err(|e| format!("page {}: {e}", info.first + k))?;
        if buf[1] != T_DATA {
            return Err(format!("page {} is not a data page", info.first + k));
        }
        if k == 0 {
            let ok = matches!(&buf[8..12], b"SG\0\x01" | b"SE\0\x01" | b"SE\0\0");
            let sto = be(&buf, 16, 4).unwrap_or(u64::MAX);
            if !ok || sto > u64::from(info.pages) * BODY as u64 {
                return Err("no valid chunk header".into());
            }
        }
    }
    Ok(())
}

impl View {
    /// Build a view of `size` bytes from `layers` (later layers win).
    pub(crate) fn build(
        store: Arc<Store>,
        crypt: Option<Arc<Crypt>>,
        segs: Arc<HashMap<u64, SegInfo>>,
        layers: &[Layer],
        size: u64,
        label: String,
    ) -> View {
        let mut map = RunMap::default();
        let mut notes = Vec::new();
        let mut unknown = 0u64;
        for l in layers {
            let mut ex = l.extents.clone();
            ex.sort_by_key(|e| (e.version, e.off));
            for e in ex {
                if e.off >= l.len {
                    continue;
                }
                let end = e.off.saturating_add(e.len).min(l.len);
                let src = if e.seg == 0 {
                    Src::Zero
                } else if segs.contains_key(&e.seg) {
                    let at = if e.idx == 0xFFFF {
                        0
                    } else {
                        u64::from(e.idx) * 16
                    };
                    Src::Seg { seg: e.seg, at }
                } else {
                    unknown += 1;
                    Src::Bad
                };
                map.put(l.at + e.off, l.at + end, src);
            }
            for &(s, e) in &l.lost {
                map.put(l.at + s.min(l.len), l.at + e.min(l.len), Src::Bad);
            }
        }
        if unknown > 0 {
            notes.push(format!(
                "{unknown} extents name chunks the chunk map does not have: their bytes are unreadable"
            ));
        }
        // Fill gaps with zeros (space the backup did not store).
        let mut runs = Vec::with_capacity(map.m.len() * 2 + 1);
        let mut p = 0u64;
        for (&s, &(e, src)) in &map.m {
            if s >= size {
                break;
            }
            if s > p {
                runs.push(Run {
                    start: p,
                    end: s,
                    src: Src::Zero,
                });
            }
            runs.push(Run {
                start: s,
                end: e.min(size),
                src,
            });
            p = e.min(size);
        }
        if p < size {
            runs.push(Run {
                start: p,
                end: size,
                src: Src::Zero,
            });
        }
        let mut v = View {
            store,
            crypt,
            segs,
            runs,
            size,
            bad: BadRanges::new(),
            pos: 0,
            cache: Cache {
                map: HashMap::new(),
                order: Default::default(),
                bytes: 0,
            },
            failed: HashMap::new(),
            known: None,
            label,
            notes,
        };
        v.rebuild_bad();
        v
    }

    fn rebuild_bad(&mut self) {
        self.bad = BadRanges::from_ranges(
            self.runs
                .iter()
                .filter(|r| match r.src {
                    Src::Bad => true,
                    Src::Seg { seg, .. } => self.failed.contains_key(&seg),
                    Src::Zero => false,
                })
                .map(|r| ByteRange::new(r.start, r.end)),
        );
    }

    /// Bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Bytes that cannot be read (damaged or missing chunks).
    pub fn bad(&self) -> &BadRanges {
        &self.bad
    }

    /// Distinct chunks the view uses, by first page.
    fn chunks(&self) -> Vec<(u64, SegInfo)> {
        let mut seen = HashSet::new();
        let mut v: Vec<(u64, SegInfo)> = self
            .runs
            .iter()
            .filter_map(|r| match r.src {
                Src::Seg { seg, .. } if seen.insert(seg) => self.segs.get(&seg).map(|i| (seg, *i)),
                _ => None,
            })
            .collect();
        v.sort_by_key(|x| x.1.first);
        v
    }

    /// Check every chunk the view uses: pages present with good checksums,
    /// and with `full` also decoded and their SHA-1 compared. Failed chunks
    /// become bad ranges. `progress(done, total)` returning false cancels.
    pub fn check(&mut self, full: bool, progress: &mut dyn FnMut(u64, u64) -> bool) -> CheckReport {
        let chunks = self.chunks();
        let total = chunks.len() as u64;
        let mut rep = CheckReport::default();
        for (i, (seg, info)) in chunks.iter().enumerate() {
            if !progress(i as u64, total) {
                rep.cancelled = true;
                break;
            }
            rep.chunks += 1;
            let r = if full {
                decode_segment(&self.store, self.crypt.as_deref(), info, true).map(|_| ())
            } else {
                check_pages(&self.store, info)
            };
            if let Err(e) = r {
                self.failed.insert(*seg, e.clone());
                rep.failed.push((*seg, e));
            }
        }
        self.rebuild_bad();
        if self.known.is_some() {
            self.known = Some(self.failed.keys().copied().collect());
        }
        rep.bad_bytes = self.bad.total_below(self.size);
        rep
    }

    /// From now on, reading bytes already in [`View::bad`] gives zeros (for
    /// readers that skip bad ranges themselves, like a disk image with a
    /// mapfile); a chunk that fails later is still a read error, never
    /// zeros that would pass for data.
    pub fn zeros_for_known_bad(&mut self) {
        self.rebuild_bad();
        self.known = Some(self.failed.keys().copied().collect());
    }

    /// Chunks known to have failed, with why.
    pub fn failures(&self) -> Vec<(u64, String)> {
        let mut v: Vec<(u64, String)> = self.failed.iter().map(|(k, v)| (*k, v.clone())).collect();
        v.sort();
        v
    }

    fn segment(&mut self, seg: u64) -> Result<Arc<Vec<u8>>, String> {
        if let Some(d) = self.cache.map.get(&seg) {
            return Ok(d.clone());
        }
        if let Some(e) = self.failed.get(&seg) {
            return Err(e.clone());
        }
        let info = *self.segs.get(&seg).ok_or("unknown chunk")?;
        match decode_segment(&self.store, self.crypt.as_deref(), &info, true) {
            Ok(d) => {
                let d = Arc::new(d);
                self.cache.bytes += d.len() as u64;
                self.cache.map.insert(seg, d.clone());
                self.cache.order.push_back(seg);
                while self.cache.bytes > CACHE_BYTES {
                    let Some(old) = self.cache.order.pop_front() else {
                        break;
                    };
                    if let Some(x) = self.cache.map.remove(&old) {
                        self.cache.bytes -= x.len() as u64;
                    }
                }
                Ok(d)
            }
            Err(e) => {
                self.failed.insert(seg, e.clone());
                Err(e)
            }
        }
    }

    fn run_at(&self, off: u64) -> Option<usize> {
        let i = self.runs.partition_point(|r| r.end <= off);
        (i < self.runs.len() && self.runs[i].start <= off).then_some(i)
    }

    /// Fill `buf` from `off`. Bad bytes: an error (`lax`: zeros, and the
    /// failed range is returned). Returns bytes filled.
    fn fill(
        &mut self,
        off: u64,
        buf: &mut [u8],
        mode: Mode,
        bad: &mut Vec<ByteRange>,
    ) -> io::Result<usize> {
        let mut done = 0usize;
        while done < buf.len() {
            let p = off + done as u64;
            let Some(i) = self.run_at(p) else { break };
            let r = self.runs[i];
            let n = ((r.end - p) as usize).min(buf.len() - done);
            let out = &mut buf[done..done + n];
            let fail = |e: String| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "bytes {}..{} of the backup are unreadable: {e}",
                        r.start, r.end
                    ),
                )
            };
            // Whether a failed chunk may read as zeros: always when copying
            // with a mapfile, else only when it was already listed as bad.
            let zero_ok = |seg: Option<u64>, known: &Option<HashSet<u64>>| match mode {
                Mode::Lax => true,
                Mode::Strict => false,
                Mode::Known => match (seg, known) {
                    (None, _) => true,
                    (Some(s), Some(k)) => k.contains(&s),
                    (Some(_), None) => false,
                },
            };
            match r.src {
                Src::Zero => out.fill(0),
                Src::Bad => {
                    if !zero_ok(None, &self.known) {
                        return Err(fail("damaged or missing chunk".into()));
                    }
                    out.fill(0);
                    bad.push(ByteRange::new(p, p + n as u64));
                }
                Src::Seg { seg, at } => match self.segment(seg) {
                    Ok(d) => {
                        let s = (at + (p - r.start)) as usize;
                        match d.get(s..s + n) {
                            Some(x) => out.copy_from_slice(x),
                            None => {
                                let e = "extent runs past its chunk".to_string();
                                self.failed.insert(seg, e.clone());
                                if !zero_ok(Some(seg), &self.known) {
                                    return Err(fail(e));
                                }
                                out.fill(0);
                                bad.push(ByteRange::new(p, p + n as u64));
                            }
                        }
                    }
                    Err(e) => {
                        if !zero_ok(Some(seg), &self.known) {
                            return Err(fail(e));
                        }
                        out.fill(0);
                        bad.push(ByteRange::new(p, p + n as u64));
                    }
                },
            }
            done += n;
        }
        Ok(done)
    }

    /// Copy the whole view to `w`: unreadable bytes are written as zeros and
    /// returned as bad ranges (for a mapfile). `progress(done, total)`
    /// returning false stops; the bytes written so far are returned.
    pub fn copy_to(
        &mut self,
        w: &mut dyn Write,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<(u64, BadRanges)> {
        let mut bad = Vec::new();
        let mut buf = vec![0u8; 4 << 20];
        let mut done = 0u64;
        while done < self.size {
            if !progress(done, self.size) {
                break;
            }
            let n = (self.size - done).min(buf.len() as u64) as usize;
            let got = self.fill(done, &mut buf[..n], Mode::Lax, &mut bad)?;
            if got == 0 {
                break;
            }
            w.write_all(&buf[..got])?;
            done += got as u64;
        }
        progress(done, self.size);
        self.rebuild_bad();
        let mut all: Vec<ByteRange> = self.bad.ranges().to_vec();
        all.extend(bad);
        Ok((done, BadRanges::from_ranges(all)))
    }
}

impl Read for View {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let n = ((self.size - self.pos) as usize).min(buf.len());
        let mut bad = Vec::new();
        let mode = if self.known.is_some() {
            Mode::Known
        } else {
            Mode::Strict
        };
        let got = self.fill(self.pos, &mut buf[..n], mode, &mut bad)?;
        self.pos += got as u64;
        Ok(got)
    }
}

impl Seek for View {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(o) => i128::from(o),
            SeekFrom::End(o) => i128::from(self.size) + i128::from(o),
            SeekFrom::Current(o) => i128::from(self.pos) + i128::from(o),
        };
        if p < 0 || p > i128::from(u64::MAX) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek out of range",
            ));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runmap_overlay() {
        let mut m = RunMap::default();
        m.put(0, 100, Src::Seg { seg: 1, at: 0 });
        m.put(40, 60, Src::Seg { seg: 2, at: 0 });
        m.put(90, 120, Src::Zero);
        m.put(10, 20, Src::Bad);
        let v: Vec<(u64, u64, Src)> = m.m.iter().map(|(&s, &(e, x))| (s, e, x)).collect();
        assert_eq!(
            v,
            vec![
                (0, 10, Src::Seg { seg: 1, at: 0 }),
                (10, 20, Src::Bad),
                (20, 40, Src::Seg { seg: 1, at: 20 }),
                (40, 60, Src::Seg { seg: 2, at: 0 }),
                (60, 90, Src::Seg { seg: 1, at: 60 }),
                (90, 120, Src::Zero),
            ]
        );
    }
}
