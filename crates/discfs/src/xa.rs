// SPDX-License-Identifier: GPL-3.0-or-later
//! Raw CD images (2352-byte sectors): the 2048-byte user-data view the file
//! system readers need, and files stored in CD-ROM XA Mode 2 Form 2 sectors
//! (Video CD, Picture CD, CD-i).
//!
//! # Provenance
//!
//! Original code from public sector-layout facts. ECMA-130 2nd edition (1996),
//! clause 14: a data sector starts with a 12-byte sync pattern (00h, ten FFh,
//! 00h) and a 4-byte header whose last byte is the mode; Mode 1 carries 2048
//! user bytes at offset 16. The CD-ROM XA extension (Philips/Sony "System
//! Description CD-ROM XA", 1991, as summarised in ECMA-130 annex and public
//! write-ups) adds an 8-byte subheader at offset 16 (file, channel, submode,
//! coding information, repeated); submode bit 5 (20h) set means Form 2 (2324
//! user bytes at offset 24), clear means Form 1 (2048 user bytes at offset
//! 24). Video CD tools store a Form 2 file as 2324 bytes per sector, which is
//! what [`write_xa_file`] writes. This module replaces the UI's own `xa.rs`
//! (moved here so the CLI and the app share it).
//!
//! The 2048-byte view ([`UserView`]) maps disc sector N to byte N * 2048, so
//! the absolute sector numbers in ISO 9660 / UDF structures work unchanged.
//! Sectors that hold no 2048-byte user data (Form 2, audio, no sync, not
//! recovered, outside the image) are bad in that view ([`UserView::bad`]).
//! [`resolve_xa`] then re-assesses every file that lies in Form 2 sectors from
//! the raw sectors, so such files are intact when the raw image holds them.

use std::io::{self, Read, Seek, SeekFrom, Write};

use serde::Serialize;

use crate::image::{BadRanges, ByteRange, SECTOR};
use crate::report::{Entry, EntryKind, ExtentKind, Status, Summary};
use crate::DiscReport;

/// Bytes per raw CD sector (ECMA-130 clause 14).
pub const RAW: u64 = 2352;
/// User bytes of a Form 2 sector.
pub const FORM2: u64 = 2324;
/// The sync pattern that starts every data sector.
pub const SYNC: [u8; 12] = [
    0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0,
];

/// What a raw sector holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Not recovered, not stored, or outside the image.
    Unread,
    /// No sync pattern or an unknown mode: audio, or garbage.
    NotData,
    /// Mode 1: 2048 user bytes at 16.
    Mode1,
    /// Mode 2 Form 1: 2048 user bytes at 24.
    Form1,
    /// Mode 2 Form 2: 2324 user bytes at 24.
    Form2,
}

impl Kind {
    fn code(self) -> u8 {
        self as u8
    }

    fn from_code(c: u8) -> Kind {
        match c {
            1 => Kind::NotData,
            2 => Kind::Mode1,
            3 => Kind::Form1,
            4 => Kind::Form2,
            _ => Kind::Unread,
        }
    }

    /// Whether the sector has 2048 bytes of user data.
    pub fn has_2048(self) -> bool {
        matches!(self, Kind::Mode1 | Kind::Form1)
    }
}

/// Classify a raw sector (ECMA-130 14.1-14.3; XA submode bit 5).
pub fn classify(s: &[u8]) -> Kind {
    if s.len() < RAW as usize || s[..12] != SYNC {
        return Kind::NotData;
    }
    match s[15] & 3 {
        1 => Kind::Mode1,
        // The submode is recorded twice (bytes 18 and 22); either copy may be
        // the one that survived, so a Form 2 flag in either wins only when
        // they agree or the other is zero.
        2 => {
            let (a, b) = (s[18] & 0x20 != 0, s[22] & 0x20 != 0);
            if a || (b && s[18] == 0) {
                Kind::Form2
            } else {
                Kind::Form1
            }
        }
        _ => Kind::NotData,
    }
}

/// The user data of a raw sector of kind `k` (empty unless it is data).
pub fn user_data(s: &[u8], k: Kind) -> &[u8] {
    let (off, len) = match k {
        Kind::Mode1 => (16, SECTOR as usize),
        Kind::Form1 => (24, SECTOR as usize),
        Kind::Form2 => (24, FORM2 as usize),
        _ => return &[],
    };
    s.get(off..off + len).unwrap_or(&[])
}

/// Raw sectors by LBA.
pub trait RawSource {
    /// LBAs the source may hold: `[first, end)`.
    fn lba_range(&self) -> (i64, i64);
    /// Read the sector at `lba` into `buf`. `Ok(false)` when the sector was
    /// not recovered or is not stored (the buffer is then undefined).
    fn read_sector(&mut self, lba: i64, buf: &mut [u8; RAW as usize]) -> io::Result<bool>;
}

/// A single file of 2352-byte sectors (a BIN, or a raw `.img`), whose byte 0
/// is LBA `first_lba`, with the byte ranges its ddrescue mapfile marks as
/// finished (`None`: everything is recovered).
pub struct RawFile<R> {
    inner: R,
    first_lba: i64,
    sectors: u64,
    good: Option<Vec<(u64, u64)>>,
}

impl<R: Read + Seek> RawFile<R> {
    /// Wrap a raw image. `good` are `[start, end)` byte ranges of the file
    /// that were rescued, sorted or not.
    pub fn new(mut inner: R, first_lba: i64, good: Option<Vec<(u64, u64)>>) -> io::Result<Self> {
        let len = inner.seek(SeekFrom::End(0))?;
        let good = good.map(|mut g| {
            g.sort_unstable();
            g
        });
        Ok(RawFile {
            inner,
            first_lba,
            sectors: len / RAW,
            good,
        })
    }

    fn recovered(&self, i: u64) -> bool {
        let (a, b) = (i * RAW, (i + 1) * RAW);
        match &self.good {
            None => true,
            Some(g) => {
                let k = g.partition_point(|&(_, e)| e <= a);
                g[k..]
                    .iter()
                    .take_while(|&&(s, _)| s <= a)
                    .any(|&(_, e)| e >= b)
            }
        }
    }
}

impl<R: Read + Seek> RawSource for RawFile<R> {
    fn lba_range(&self) -> (i64, i64) {
        (
            self.first_lba,
            self.first_lba.saturating_add(self.sectors as i64),
        )
    }

    fn read_sector(&mut self, lba: i64, buf: &mut [u8; RAW as usize]) -> io::Result<bool> {
        let Ok(i) = u64::try_from(lba - self.first_lba) else {
            return Ok(false);
        };
        if i >= self.sectors || !self.recovered(i) {
            return Ok(false);
        }
        self.inner.seek(SeekFrom::Start(i * RAW))?;
        self.inner.read_exact(buf)?;
        Ok(true)
    }
}

/// Counts of sector kinds in the view.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RawStats {
    /// First LBA of the raw source.
    pub first_lba: i64,
    /// Sectors the raw source spans.
    pub sectors: u64,
    /// Mode 1 sectors.
    pub mode1: u64,
    /// Mode 2 Form 1 sectors.
    pub form1: u64,
    /// Mode 2 Form 2 sectors.
    pub form2: u64,
    /// Recovered sectors that are not data sectors (audio, no sync).
    pub not_data: u64,
    /// Sectors not recovered (or not stored).
    pub unread: u64,
}

/// The 2048-byte user-data view of a raw source: disc sector N is at byte
/// N * 2048. Implements `Read + Seek` for [`crate::DiscImage`].
pub struct UserView<S> {
    src: S,
    first: i64,
    end: i64,
    /// One kind code per LBA in `[max(first, 0), end)`.
    kinds: Vec<u8>,
    base: i64,
    pos: u64,
    cache: Option<(i64, Box<[u8; RAW as usize]>)>,
    stats: RawStats,
}

/// Most sectors classified (a BD-sized raw image is far beyond any CD).
const MAX_SECTORS: i64 = 1 << 26;

impl<S: RawSource> UserView<S> {
    /// Classify every sector of `src` (one sequential pass). `cancel` is
    /// polled every few thousand sectors; returning `true` stops with an
    /// `Interrupted` error.
    pub fn new(mut src: S, cancel: &mut dyn FnMut(u64, u64) -> bool) -> io::Result<Self> {
        let (first, end) = src.lba_range();
        let base = first.max(0);
        let end = end.min(base.saturating_add(MAX_SECTORS));
        let n = (end - base).max(0) as u64;
        let mut kinds = vec![0u8; n as usize];
        let mut stats = RawStats {
            first_lba: first,
            sectors: (end - first).max(0) as u64,
            ..RawStats::default()
        };
        let mut buf = Box::new([0u8; RAW as usize]);
        for (i, k) in kinds.iter_mut().enumerate() {
            if i % 4096 == 0 && cancel(i as u64, n) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let kind = if src.read_sector(base + i as i64, &mut buf)? {
                classify(&buf[..])
            } else {
                Kind::Unread
            };
            match kind {
                Kind::Unread => stats.unread += 1,
                Kind::NotData => stats.not_data += 1,
                Kind::Mode1 => stats.mode1 += 1,
                Kind::Form1 => stats.form1 += 1,
                Kind::Form2 => stats.form2 += 1,
            }
            *k = kind.code();
        }
        Ok(UserView {
            src,
            first,
            end,
            kinds,
            base,
            pos: 0,
            cache: None,
            stats,
        })
    }

    /// What the raw source holds at `lba`.
    pub fn kind(&self, lba: i64) -> Kind {
        if lba < self.base || lba >= self.end {
            return Kind::Unread;
        }
        Kind::from_code(self.kinds[(lba - self.base) as usize])
    }

    /// Sector counts.
    pub fn stats(&self) -> &RawStats {
        &self.stats
    }

    /// First LBA of the raw source (may be negative, or later than 0 for a
    /// track read on its own).
    pub fn first_lba(&self) -> i64 {
        self.first
    }

    /// Byte ranges of the view without 2048-byte user data: Form 2, audio,
    /// unread, and everything before the source starts.
    pub fn bad(&self) -> BadRanges {
        let mut v = Vec::new();
        if self.base > 0 {
            v.push(ByteRange::new(0, self.base as u64 * SECTOR));
        }
        let mut run: Option<u64> = None;
        for (i, &k) in self.kinds.iter().enumerate() {
            let lba = self.base as u64 + i as u64;
            let good = Kind::from_code(k).has_2048();
            match (good, run) {
                (false, None) => run = Some(lba),
                (true, Some(s)) => {
                    v.push(ByteRange::new(s * SECTOR, lba * SECTOR));
                    run = None;
                }
                _ => {}
            }
        }
        if let Some(s) = run {
            v.push(ByteRange::new(s * SECTOR, self.end.max(0) as u64 * SECTOR));
        }
        BadRanges::from_ranges(v)
    }

    /// The raw sector at `lba`, when recovered.
    pub fn raw(&mut self, lba: i64) -> io::Result<Option<&[u8; RAW as usize]>> {
        if self.kind(lba) == Kind::Unread {
            return Ok(None);
        }
        if self.cache.as_ref().map(|c| c.0) != Some(lba) {
            let mut b = self
                .cache
                .take()
                .map_or_else(|| Box::new([0u8; RAW as usize]), |c| c.1);
            if !self.src.read_sector(lba, &mut b)? {
                return Ok(None);
            }
            self.cache = Some((lba, b));
        }
        Ok(self.cache.as_ref().map(|c| &*c.1))
    }
}

impl<S: RawSource> Read for UserView<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.end.max(0) as u64 * SECTOR;
        if self.pos >= size || buf.is_empty() {
            return Ok(0);
        }
        let lba = (self.pos / SECTOR) as i64;
        let within = (self.pos % SECTOR) as usize;
        let n = buf.len().min(SECTOR as usize - within);
        let k = self.kind(lba);
        let out = &mut buf[..n];
        out.fill(0);
        if k.has_2048() {
            if let Some(s) = self.raw(lba)? {
                let d = user_data(&s[..], k);
                out.copy_from_slice(&d[within..within + n]);
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl<S: RawSource> Seek for UserView<S> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let size = self.end.max(0) as u64 * SECTOR;
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = p.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad seek"))?;
        Ok(self.pos)
    }
}

/// How a file in Form 2 sectors is stored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct XaFile {
    /// Form 2 sectors (2324 bytes each in the file).
    pub form2_sectors: u64,
    /// Form 1 / Mode 1 sectors (2048 bytes each).
    pub form1_sectors: u64,
    /// Sectors not recovered, counted at the size of the file's other
    /// sectors and zero-filled on extraction.
    pub unread_sectors: u64,
    /// Size the file system records (2048 bytes per sector).
    pub recorded_size: u64,
}

/// The disc sectors of a file in order, when every extent is recorded data
/// starting on a sector boundary.
fn file_lbas(e: &Entry) -> Option<Vec<i64>> {
    let mut x: Vec<_> = e.extents.iter().collect();
    x.sort_by_key(|x| x.file_offset);
    let mut out = Vec::new();
    for x in x {
        if x.kind != ExtentKind::Data {
            return None;
        }
        let d = x.disc_offset?;
        if d % SECTOR != 0 {
            return None;
        }
        let s = (d / SECTOR) as i64;
        if out.len() as u64 + x.sectors > MAX_SECTORS as u64 {
            return None;
        }
        out.extend(s..s + x.sectors as i64);
    }
    Some(out)
}

/// Sector sizes of a file in its XA form: `None` unless it has a Form 2
/// sector.
fn xa_layout<S: RawSource>(v: &UserView<S>, lbas: &[i64]) -> Option<(Vec<(Kind, u64)>, XaFile)> {
    let kinds: Vec<Kind> = lbas.iter().map(|&l| v.kind(l)).collect();
    let form2 = kinds.iter().filter(|k| **k == Kind::Form2).count() as u64;
    if form2 == 0 {
        return None;
    }
    let form1 = kinds.iter().filter(|k| k.has_2048()).count() as u64;
    // A sector that cannot be read takes the size of the others: Form 2
    // unless the file mixes forms.
    let guess = if form1 == 0 { FORM2 } else { SECTOR };
    let mut info = XaFile {
        form2_sectors: form2,
        form1_sectors: form1,
        ..XaFile::default()
    };
    let sizes = kinds
        .into_iter()
        .map(|k| {
            let n = match k {
                Kind::Form2 => FORM2,
                Kind::Mode1 | Kind::Form1 => SECTOR,
                _ => {
                    info.unread_sectors += 1;
                    guess
                }
            };
            (k, n)
        })
        .collect();
    Some((sizes, info))
}

/// Re-assess every file of `report` that lies (partly) in Form 2 sectors:
/// its size becomes the XA size (2324 bytes per Form 2 sector), its status
/// follows the raw sectors, and [`Entry::xa`] is set; [`write_xa_file`]
/// writes it. Returns the number of such files.
pub fn resolve_xa<S: RawSource>(report: &mut DiscReport, view: &UserView<S>) -> u64 {
    let mut n = 0;
    for e in report.entries.iter_mut() {
        if e.kind != EntryKind::File || e.is_unknown() {
            continue;
        }
        let Some(lbas) = file_lbas(e) else { continue };
        let Some((sizes, mut info)) = xa_layout(view, &lbas) else {
            continue;
        };
        info.recorded_size = e.size.unwrap_or(0);
        let mut bad = Vec::new();
        let mut off = 0u64;
        for (k, s) in &sizes {
            if !matches!(k, Kind::Form2 | Kind::Form1 | Kind::Mode1) {
                bad.push(ByteRange::new(off, off + s));
            }
            off += s;
        }
        let bad = BadRanges::from_ranges(bad).ranges().to_vec();
        e.size = Some(off);
        e.status = if bad.is_empty() {
            Status::Intact
        } else {
            Status::Damaged {
                bad_bytes: bad.iter().map(ByteRange::len).sum(),
                bad_byte_ranges: bad,
            }
        };
        e.notes.push(format!(
            "CD-ROM XA: {} Form 2 sector(s) of 2324 bytes, read from the raw image; the file \
             system records {} bytes",
            info.form2_sectors, info.recorded_size
        ));
        e.xa = Some(info);
        n += 1;
    }
    if n > 0 {
        report.summary = Summary::of(&report.entries);
    }
    n
}

/// Write the user data of a file [`resolve_xa`] marked (2048 bytes per
/// Form 1 / Mode 1 sector, 2324 per Form 2 sector, zeros for sectors not
/// recovered). Returns the bytes written.
pub fn write_xa_file<S: RawSource>(
    view: &mut UserView<S>,
    e: &Entry,
    w: &mut dyn Write,
) -> Result<u64, String> {
    let lbas = file_lbas(e).ok_or("the file has extents that are not plain data")?;
    let (sizes, _) = xa_layout(view, &lbas).ok_or("the file has no Form 2 sector")?;
    let mut bytes = 0u64;
    let zero = [0u8; FORM2 as usize];
    for (lba, (k, n)) in lbas.into_iter().zip(sizes) {
        let data: Vec<u8> = match view.raw(lba).map_err(|e| format!("sector {lba}: {e}"))? {
            Some(s) if k != Kind::Unread && k != Kind::NotData => user_data(&s[..], k).to_vec(),
            _ => zero[..n as usize].to_vec(),
        };
        w.write_all(&data)
            .map_err(|e| format!("write failed: {e}"))?;
        bytes += data.len() as u64;
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A raw sector of `mode` (1 or 2), Form 2 if `form2`, user data `fill`.
    pub(crate) fn sector(mode: u8, form2: bool, fill: u8) -> Vec<u8> {
        let mut s = vec![0u8; RAW as usize];
        s[..12].copy_from_slice(&SYNC);
        s[15] = mode;
        if form2 {
            s[18] = 0x20;
            s[22] = 0x20;
        }
        let (off, len) = match (mode, form2) {
            (1, _) => (16, 2048),
            (_, true) => (24, 2324),
            _ => (24, 2048),
        };
        s[off..off + len].fill(fill);
        s
    }

    #[test]
    fn classifies_and_maps_the_2048_view() {
        let mut b = Vec::new();
        b.extend(sector(2, false, 1)); // LBA 0: Form 1
        b.extend(sector(2, true, 2)); // LBA 1: Form 2
        b.extend(sector(1, false, 3)); // LBA 2: Mode 1
        b.extend(vec![7u8; RAW as usize]); // LBA 3: audio
        b.extend(sector(1, false, 5)); // LBA 4: not recovered
        let good = vec![(0, 4 * RAW)];
        let raw = RawFile::new(Cursor::new(b), 0, Some(good)).unwrap();
        let mut v = UserView::new(raw, &mut |_, _| false).unwrap();
        assert_eq!(
            (0..6).map(|l| v.kind(l)).collect::<Vec<_>>(),
            [
                Kind::Form1,
                Kind::Form2,
                Kind::Mode1,
                Kind::NotData,
                Kind::Unread,
                Kind::Unread
            ]
        );
        assert_eq!(
            v.bad().ranges(),
            &[
                ByteRange::new(SECTOR, 2 * SECTOR),
                ByteRange::new(3 * SECTOR, 5 * SECTOR)
            ]
        );
        let mut all = Vec::new();
        v.read_to_end(&mut all).unwrap();
        assert_eq!(all.len(), 5 * SECTOR as usize);
        assert!(all[..2048].iter().all(|&x| x == 1));
        assert!(all[2048..4096].iter().all(|&x| x == 0));
        assert!(all[4096..6144].iter().all(|&x| x == 3));
        let s = v.stats();
        assert_eq!(
            (s.form1, s.form2, s.mode1, s.not_data, s.unread),
            (1, 1, 1, 1, 1)
        );
        // A track starting later: earlier sectors are bad.
        let raw = RawFile::new(Cursor::new(sector(1, false, 9)), 3, None).unwrap();
        let v = UserView::new(raw, &mut |_, _| false).unwrap();
        assert_eq!(v.bad().ranges(), &[ByteRange::new(0, 3 * SECTOR)]);
        // Cancellation.
        let raw = RawFile::new(Cursor::new(sector(1, false, 9)), 0, None).unwrap();
        assert!(UserView::new(raw, &mut |_, _| true).is_err());
    }

    #[test]
    fn garbage_never_panics() {
        for k in 0..64u8 {
            let mut s = sector(2, k % 2 == 0, k);
            s[15] = k;
            s[18] = k.wrapping_mul(37);
            s[22] = k.wrapping_mul(11);
            let kind = classify(&s);
            let _ = user_data(&s, kind);
            assert_eq!(classify(&s[..100]), Kind::NotData);
        }
    }
}
