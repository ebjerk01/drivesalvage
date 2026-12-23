// SPDX-License-Identifier: GPL-3.0-or-later
//! ISO BMFF / QuickTime box headers and a damage-aware walk of the top level.
//!
//! Provenance: the box header (32-bit size, four-character type, `size == 1`
//! followed by a 64-bit `largesize`, `size == 0` meaning "to the end of the
//! file", 16 extra bytes for `uuid`) is ISO/IEC 14496-12 clause 4.2; the same
//! atom header is in Apple's QuickTime File Format Specification ("Atoms").
//! The resynchronisation after a damaged header is original: it looks for the
//! next known top-level type with a plausible size.

use std::io;

use serde::Serialize;

use crate::source::{ReadAt, Window};
use crate::Holes;

/// A big-endian reader over a slice that returns `None` past the end.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Be<'a> {
    pub b: &'a [u8],
    pub p: usize,
}

impl<'a> Be<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Be { b, p: 0 }
    }
    pub fn at(b: &'a [u8], p: usize) -> Self {
        Be { b, p }
    }
    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let e = self.p.checked_add(n)?;
        let s = self.b.get(self.p..e)?;
        self.p = e;
        Some(s)
    }
    pub fn skip(&mut self, n: usize) -> Option<()> {
        self.take(n).map(|_| ())
    }
    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|s| s[0])
    }
    pub fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|s| u16::from_be_bytes([s[0], s[1]]))
    }
    pub fn u24(&mut self) -> Option<u32> {
        self.take(3)
            .map(|s| u32::from_be_bytes([0, s[0], s[1], s[2]]))
    }
    pub fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    pub fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|s| {
            let mut a = [0u8; 8];
            a.copy_from_slice(s);
            u64::from_be_bytes(a)
        })
    }
    pub fn rest(&self) -> &'a [u8] {
        self.b.get(self.p..).unwrap_or(&[])
    }
}

/// A box inside a buffer: its type, its payload and where it starts.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Atom<'a> {
    pub typ: [u8; 4],
    /// The whole box (header included).
    pub full: &'a [u8],
    /// The payload.
    pub body: &'a [u8],
}

/// Whether four bytes look like a box type (printable ASCII, or the
/// QuickTime copyright sign 0xA9 for user-data atoms).
pub(crate) fn plausible_type(t: &[u8]) -> bool {
    t.len() == 4 && t.iter().all(|&c| (0x20..=0x7E).contains(&c) || c == 0xA9)
}

/// The boxes in `b`, in order, stopping at the first that does not fit.
pub(crate) fn atoms(b: &[u8]) -> Vec<Atom<'_>> {
    let mut v = Vec::new();
    let mut p = 0usize;
    while p + 8 <= b.len() {
        let size = u32::from_be_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]) as u64;
        let mut typ = [0u8; 4];
        typ.copy_from_slice(&b[p + 4..p + 8]);
        let (hdr, total) = match size {
            0 => (8u64, (b.len() - p) as u64),
            1 => {
                if p + 16 > b.len() {
                    break;
                }
                let mut a = [0u8; 8];
                a.copy_from_slice(&b[p + 8..p + 16]);
                (16, u64::from_be_bytes(a))
            }
            s => (8, s),
        };
        let hdr = if &typ == b"uuid" { hdr + 16 } else { hdr };
        if total < hdr || total > (b.len() - p) as u64 || !plausible_type(&typ) {
            break;
        }
        let total = total as usize;
        v.push(Atom {
            typ,
            full: &b[p..p + total],
            body: &b[p + hdr as usize..p + total],
        });
        p += total;
    }
    v
}

/// The first child of type `t`.
pub(crate) fn child<'a>(b: &'a [u8], t: &[u8; 4]) -> Option<Atom<'a>> {
    atoms(b).into_iter().find(|a| &a.typ == t)
}

/// Follow a path of types from `b`.
#[cfg(test)]
pub(crate) fn path<'a>(b: &'a [u8], p: &[&[u8; 4]]) -> Option<Atom<'a>> {
    let mut cur: Option<Atom<'a>> = None;
    let mut buf = b;
    for t in p {
        let a = child(buf, t)?;
        buf = a.body;
        cur = Some(a);
    }
    cur
}

/// A box with a 32-bit (or, when needed, 64-bit) size.
pub(crate) fn make_box(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let total = body.len() as u64 + 8;
    let mut v = Vec::with_capacity(body.len() + 16);
    if total > u32::MAX as u64 {
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(typ);
        v.extend_from_slice(&(total + 8).to_be_bytes());
    } else {
        v.extend_from_slice(&(total as u32).to_be_bytes());
        v.extend_from_slice(typ);
    }
    v.extend_from_slice(body);
    v
}

/// A full box (version and flags before the body).
pub(crate) fn make_full(typ: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(body.len() + 4);
    b.push(version);
    b.extend_from_slice(&flags.to_be_bytes()[1..]);
    b.extend_from_slice(body);
    make_box(typ, &b)
}

/// Top-level types the walk resynchronises on.
pub(crate) const TOP_TYPES: [&[u8; 4]; 12] = [
    b"ftyp", b"moov", b"mdat", b"moof", b"mfra", b"free", b"skip", b"wide", b"sidx", b"styp",
    b"uuid", b"meta",
];

/// One top-level box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopBox {
    /// Four-character type.
    #[serde(rename = "type")]
    pub typ: String,
    /// File offset of the header.
    pub offset: u64,
    /// Header length (8, 16, or more for `uuid`).
    pub header: u64,
    /// Size as declared (resolved for `size == 0`).
    pub size: u64,
    /// The box claims more bytes than the file has.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Some of its bytes were not rescued.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub damaged: bool,
    /// Found by searching after a damaged or invalid header.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub resynced: bool,
    /// The size field was zero, or impossible for an `mdat`, and the box is
    /// taken to run to the end of the file.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub open_ended: bool,
}

impl TopBox {
    pub(crate) fn is(&self, t: &[u8; 4]) -> bool {
        self.typ.as_bytes() == t
    }
    /// End offset (clamped to `len`).
    pub(crate) fn end(&self, len: u64) -> u64 {
        self.offset.saturating_add(self.size).min(len)
    }
    pub(crate) fn body_start(&self) -> u64 {
        self.offset + self.header
    }
}

/// Most top-level boxes reported.
const MAX_TOP: usize = 1_000_000;

/// Header of a top-level box at `p`, if plausible.
fn header_at(w: &mut Window<'_>, p: u64, len: u64) -> io::Result<Option<TopBox>> {
    let b = w.get(p, 32)?;
    if b.len() < 8 {
        return Ok(None);
    }
    let size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64;
    let typ: [u8; 4] = [b[4], b[5], b[6], b[7]];
    if !plausible_type(&typ) {
        return Ok(None);
    }
    let mut hdr = 8u64;
    let mut open = false;
    let mut total = match size {
        0 => {
            open = true;
            len - p
        }
        1 => {
            if b.len() < 16 {
                return Ok(None);
            }
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[8..16]);
            hdr = 16;
            u64::from_be_bytes(a)
        }
        s => s,
    };
    if &typ == b"uuid" {
        hdr += 16;
    }
    if total < hdr {
        if &typ == b"mdat" {
            // Recorders that never finished write a placeholder size.
            open = true;
            total = len - p;
        } else {
            return Ok(None);
        }
    }
    Ok(Some(TopBox {
        typ: String::from_utf8_lossy(&typ).into_owned(),
        offset: p,
        header: hdr,
        size: total,
        truncated: p.saturating_add(total) > len,
        damaged: false,
        resynced: false,
        open_ended: open,
    }))
}

/// The next plausible known top-level box at or after `from`, searching at
/// most `limit` bytes. `moof` needs an `mfhd` first child and `moov` an
/// `mvhd`, `trak` or `udta` one, so random bytes rarely match.
pub(crate) fn resync(
    src: &dyn ReadAt,
    holes: &Holes,
    from: u64,
    limit: u64,
) -> io::Result<Option<TopBox>> {
    let len = src.size();
    let mut w = Window::new(src, 4 << 20);
    let mut p = from;
    let stop = from.saturating_add(limit).min(len);
    while p + 8 <= stop {
        let q = holes.skip(p as usize) as u64;
        if q != p {
            p = q;
            continue;
        }
        let b = w.get(p, 1 << 20)?;
        if b.len() < 8 {
            break;
        }
        // Look for a type at i + 4.
        let mut found = None;
        let n = b.len() - 7;
        for i in 0..n {
            let t = &b[i + 4..i + 8];
            if TOP_TYPES.iter().any(|k| &k[..] == t) {
                found = Some(p + i as u64);
                break;
            }
        }
        let Some(c) = found else {
            p += n as u64;
            continue;
        };
        if !holes.overlaps(c as usize, c as usize + 16) {
            if let Some(mut h) = header_at(&mut w, c, len)? {
                if confirm(&mut w, &h, len)? {
                    h.resynced = true;
                    return Ok(Some(h));
                }
            }
        }
        p = c + 1;
    }
    Ok(None)
}

fn confirm(w: &mut Window<'_>, h: &TopBox, len: u64) -> io::Result<bool> {
    let first_child = |w: &mut Window<'_>| -> io::Result<Option<[u8; 4]>> {
        let b = w.get(h.body_start(), 8)?;
        Ok((b.len() == 8).then(|| [b[4], b[5], b[6], b[7]]))
    };
    Ok(match h.typ.as_bytes() {
        b"moof" => first_child(w)? == Some(*b"mfhd") && h.size < (64 << 20),
        b"moov" => matches!(
            first_child(w)?.as_ref().map(|t| &t[..]),
            Some(b"mvhd" | b"trak" | b"udta" | b"iods" | b"meta" | b"prfl")
        ),
        b"mdat" => true,
        b"ftyp" | b"styp" => h.size >= 16 && h.size < 4096,
        b"mfra" => first_child(w)? == Some(*b"tfra") || first_child(w)? == Some(*b"mfro"),
        b"sidx" => h.size < (16 << 20),
        // free/skip/wide/uuid/meta: plausible when they end inside the file.
        _ => h.offset + h.size <= len && h.size < (64 << 20),
    })
}

/// The top-level walk: boxes in order, resynchronising after damaged or
/// impossible headers. Returns the boxes and how many bytes were skipped.
pub(crate) fn walk(src: &dyn ReadAt, holes: &Holes) -> io::Result<(Vec<TopBox>, u64)> {
    let len = src.size();
    let mut w = Window::new(src, 1 << 16);
    let mut v: Vec<TopBox> = Vec::new();
    let mut skipped = 0u64;
    let mut p = 0u64;
    while p + 8 <= len && v.len() < MAX_TOP {
        let hdr_ok = !holes.overlaps(p as usize, (p + 16).min(len) as usize);
        let h = if hdr_ok {
            header_at(&mut w, p, len)?
        } else {
            None
        };
        let h = match h {
            Some(h) => Some(h),
            None => {
                let r = resync(src, holes, p + 1, u64::MAX)?;
                if let Some(r) = &r {
                    skipped += r.offset - p;
                } else {
                    skipped += len - p;
                }
                r
            }
        };
        let Some(mut h) = h else { break };
        let end = h.end(len);
        h.damaged = holes.overlaps(h.offset as usize, end as usize);
        let next = h.offset.saturating_add(h.size);
        v.push(h);
        if next <= p {
            break;
        }
        p = next;
    }
    Ok((v, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Span;

    fn bx(t: &[u8; 4], n: usize) -> Vec<u8> {
        make_box(t, &vec![7u8; n])
    }

    #[test]
    fn atoms_and_paths() {
        let inner = [bx(b"aaaa", 3), bx(b"bbbb", 0)].concat();
        let outer = make_box(b"moov", &inner);
        let a = atoms(&outer);
        assert_eq!(a.len(), 1);
        assert_eq!(&a[0].typ, b"moov");
        assert_eq!(path(&outer, &[b"moov", b"bbbb"]).unwrap().body.len(), 0);
        assert_eq!(path(&outer, &[b"moov", b"aaaa"]).unwrap().body, &[7, 7, 7]);
        assert!(path(&outer, &[b"moov", b"cccc"]).is_none());
        // A size larger than the buffer stops the walk.
        let mut bad = outer.clone();
        bad[3] = 0xFF;
        assert!(atoms(&bad).is_empty());
    }

    #[test]
    fn walk_resyncs_after_a_damaged_header() {
        let mut f = [
            bx(b"ftyp", 16),
            bx(b"free", 100),
            bx(b"mdat", 1000),
            make_box(b"moov", &bx(b"mvhd", 100)),
        ]
        .concat();
        let (v, sk) = walk(&f, &Holes::none()).unwrap();
        let t: Vec<&str> = v.iter().map(|b| b.typ.as_str()).collect();
        assert_eq!(t, ["ftyp", "free", "mdat", "moov"]);
        assert_eq!(sk, 0);
        // Zero the free box header: resync finds mdat.
        f[24..32].fill(0);
        let h = Holes::new(&[Span::new(24, 32)], f.len());
        let (v, sk) = walk(&f, &h).unwrap();
        let t: Vec<&str> = v.iter().map(|b| b.typ.as_str()).collect();
        assert_eq!(t, ["ftyp", "mdat", "moov"]);
        assert!(v[1].resynced);
        assert_eq!(sk, 108);
        // Truncate inside mdat.
        let (v, _) = walk(&f[..600].to_vec(), &Holes::none()).unwrap();
        assert!(v.last().unwrap().truncated);
    }

    #[test]
    fn mdat_with_placeholder_size_runs_to_the_end() {
        let mut f = bx(b"ftyp", 16);
        f.extend_from_slice(&[0, 0, 0, 0, b'm', b'd', b'a', b't']);
        f.extend_from_slice(&[1u8; 50]);
        let (v, _) = walk(&f, &Holes::none()).unwrap();
        assert!(v[1].open_ended);
        assert_eq!(v[1].end(f.len() as u64), f.len() as u64);
        f[27] = 4; // size 4 < header
        let (v, _) = walk(&f, &Holes::none()).unwrap();
        assert!(v[1].open_ended);
    }
}
