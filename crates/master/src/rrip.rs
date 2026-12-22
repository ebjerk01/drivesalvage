// SPDX-License-Identifier: GPL-3.0-or-later
//! System Use Sharing Protocol and Rock Ridge entries.
//!
//! # Provenance
//!
//! Written from IEEE P1281 "System Use Sharing Protocol" draft 1.12 and IEEE P1282
//! "Rock Ridge Interchange Protocol" draft 1.12 (both public):
//! - SUSP 4.1 entry layout (signature, length, version 1, data); 5.1 `CE`
//!   (block, offset, length, each both-byte order; a continuation area lies in one
//!   logical block); 5.3 `SP` (check bytes BE EF, `LEN_SKP`; first entry of the
//!   root's `.` record); 5.5 `ER` (identifier, descriptor, source, version).
//! - RRIP 4.1.1 `PX` (mode, links, uid, gid, serial number: the 1.12 form), 4.1.2
//!   `PN` (device number high and low), 4.1.3 `SL` (component records with flags
//!   CONTINUE 1, CURRENT 2, PARENT 4, ROOT 8; entry flag CONTINUE), 4.1.4 `NM`
//!   (flag CONTINUE), 4.1.5 `CL` / `PL` / `RE` (relocated directories), 4.1.6 `TF`
//!   (flags: CREATION 1, MODIFY 2, ACCESS 4, ATTRIBUTES 8; seven-byte dates), and
//!   5.1 / 5.2 the `ER` identifier `IEEE_P1282` with version 1.
//! - ECMA-119 9.1.13: the System Use field, and 9.1.1 a record is at most 255
//!   bytes.
//!
//! No Rock Ridge implementation's source was read. Original code.

use crate::bytes::{both32, SECTOR};
use crate::time::Time;

fn entry(sig: &[u8; 2], data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + data.len());
    v.extend_from_slice(sig);
    v.push((4 + data.len()) as u8);
    v.push(1);
    v.extend_from_slice(data);
    v
}

/// `SP`, with `LEN_SKP` 0.
pub(crate) fn sp() -> Vec<u8> {
    entry(b"SP", &[0xBE, 0xEF, 0])
}

/// `ER` for RRIP 1.12.
pub(crate) fn er() -> Vec<u8> {
    let id = b"IEEE_P1282";
    let des = b"THE IEEE P1282 PROTOCOL PROVIDES SUPPORT FOR POSIX FILE SYSTEM SEMANTICS.";
    let src = b"PLEASE CONTACT THE IEEE STANDARDS DEPARTMENT, PISCATAWAY, NJ, USA FOR THE P1282 SPECIFICATION.";
    let mut d = vec![id.len() as u8, des.len() as u8, src.len() as u8, 1];
    d.extend_from_slice(id);
    d.extend_from_slice(des);
    d.extend_from_slice(src);
    entry(b"ER", &d)
}

/// `PX` (RRIP 1.12 form with the file serial number).
pub(crate) fn px(mode: u32, nlink: u32, uid: u32, gid: u32, serial: u32) -> Vec<u8> {
    let mut d = Vec::with_capacity(40);
    for v in [mode, nlink, uid, gid, serial] {
        d.extend_from_slice(&both32(v));
    }
    entry(b"PX", &d)
}

/// `TF` with modify, access and attribute-change times.
pub(crate) fn tf(t: Time) -> Vec<u8> {
    let mut d = vec![0x02 | 0x04 | 0x08];
    for _ in 0..3 {
        d.extend_from_slice(&t.iso7());
    }
    entry(b"TF", &d)
}

/// `PN` for a device.
pub(crate) fn pn(major: u32, minor: u32) -> Vec<u8> {
    let mut d = both32(major).to_vec();
    d.extend_from_slice(&both32(minor));
    entry(b"PN", &d)
}

/// `CL` (child link) to a relocated directory's first block.
pub(crate) fn cl(block: u32) -> Vec<u8> {
    entry(b"CL", &both32(block))
}

/// `PL` (parent link) to the original parent's first block.
pub(crate) fn pl(block: u32) -> Vec<u8> {
    entry(b"PL", &both32(block))
}

/// `RE`: this record is a relocated directory.
pub(crate) fn re() -> Vec<u8> {
    entry(b"RE", &[])
}

/// `CE` continuation pointer.
fn ce(block: u32, offset: u32, len: u32) -> Vec<u8> {
    let mut d = both32(block).to_vec();
    d.extend_from_slice(&both32(offset));
    d.extend_from_slice(&both32(len));
    entry(b"CE", &d)
}

/// Bytes of a `CE` entry.
const CE_LEN: usize = 28;
/// Most data bytes in one entry (255 minus the 4-byte header and 1 flag byte).
const ENTRY_DATA: usize = 250;

/// `NM` entries for `name` (split with CONTINUE when longer than one entry).
pub(crate) fn nm(name: &str) -> Vec<Vec<u8>> {
    let b = name.as_bytes();
    let chunks: Vec<&[u8]> = if b.is_empty() {
        vec![b]
    } else {
        b.chunks(ENTRY_DATA).collect()
    };
    let n = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let mut d = vec![u8::from(i + 1 < n)];
            d.extend_from_slice(c);
            entry(b"NM", &d)
        })
        .collect()
}

/// `SL` entries for a symbolic link target.
pub(crate) fn sl(target: &str) -> Vec<Vec<u8>> {
    // Component records: (flags, content).
    let mut comps: Vec<(u8, Vec<u8>)> = Vec::new();
    if target.starts_with('/') {
        comps.push((0x08, Vec::new()));
    }
    for c in target.split('/').filter(|c| !c.is_empty()) {
        match c {
            "." => comps.push((0x02, Vec::new())),
            ".." => comps.push((0x04, Vec::new())),
            _ => {
                // A component longer than a record is split with CONTINUE.
                let parts: Vec<&[u8]> = c.as_bytes().chunks(ENTRY_DATA - 2).collect();
                let n = parts.len();
                for (i, p) in parts.into_iter().enumerate() {
                    comps.push((u8::from(i + 1 < n), p.to_vec()));
                }
            }
        }
    }
    if comps.is_empty() {
        comps.push((0x02, Vec::new()));
    }
    // Pack component records into entries of at most ENTRY_DATA data bytes.
    let mut groups: Vec<Vec<u8>> = vec![Vec::new()];
    for (flags, content) in comps {
        let rec_len = 2 + content.len();
        if groups
            .last()
            .is_some_and(|g| g.len() + rec_len > ENTRY_DATA - 1)
        {
            groups.push(Vec::new());
        }
        let g = groups.last_mut().expect("non-empty");
        g.push(flags);
        g.push(content.len() as u8);
        g.extend_from_slice(&content);
    }
    let n = groups.len();
    groups
        .into_iter()
        .enumerate()
        .map(|(i, g)| {
            let mut d = vec![u8::from(i + 1 < n)];
            d.extend_from_slice(&g);
            entry(b"SL", &d)
        })
        .collect()
}

/// Continuation areas of one directory tree, packed into whole blocks starting
/// at `start`. An area never crosses a block boundary (SUSP 5.1).
pub(crate) struct CePool {
    pub start: u64,
    pub data: Vec<u8>,
}

impl CePool {
    pub fn new(start: u64) -> CePool {
        CePool {
            start,
            data: Vec::new(),
        }
    }

    fn reserve(&mut self, len: usize) -> (u32, u32) {
        let s = SECTOR as usize;
        if self.data.len() % s + len > s {
            let pad = s - self.data.len() % s;
            self.data.resize(self.data.len() + pad, 0);
        }
        let pos = self.data.len();
        self.data.resize(pos + len, 0);
        ((self.start + (pos / s) as u64) as u32, (pos % s) as u32)
    }

    fn write(&mut self, at: (u32, u32), bytes: &[u8]) {
        let pos = (u64::from(at.0) - self.start) as usize * SECTOR as usize + at.1 as usize;
        self.data[pos..pos + bytes.len()].copy_from_slice(bytes);
    }

    /// Blocks used.
    pub fn blocks(&self) -> u64 {
        (self.data.len() as u64).div_ceil(SECTOR)
    }
}

/// Lay out `entries` in a System Use field of at most `avail` bytes, moving what
/// does not fit to continuation areas in `pool`. The result has even length.
pub(crate) fn fit(entries: Vec<Vec<u8>>, avail: usize, pool: &mut CePool) -> Vec<u8> {
    let avail = avail & !1;
    let total: usize = entries.iter().map(Vec::len).sum();
    let mut inline = Vec::new();
    if total <= avail {
        for e in entries {
            inline.extend_from_slice(&e);
        }
    } else {
        let mut it = entries.into_iter().peekable();
        while let Some(e) = it.peek() {
            if inline.len() + e.len() + CE_LEN > avail {
                break;
            }
            inline.extend_from_slice(e);
            it.next();
        }
        // Group the rest into areas of at most one block, chained by CE.
        let block = SECTOR as usize;
        let rest: Vec<Vec<u8>> = it.collect();
        let mut groups: Vec<Vec<Vec<u8>>> = vec![Vec::new()];
        let mut size = 0;
        for (i, e) in rest.iter().enumerate() {
            let more = i + 1 < rest.len();
            let need = e.len() + if more { CE_LEN } else { 0 };
            if size + need > block && !groups.last().is_some_and(Vec::is_empty) {
                groups.push(Vec::new());
                size = 0;
            }
            size += e.len();
            groups.last_mut().expect("non-empty").push(e.clone());
        }
        let n = groups.len();
        let sizes: Vec<usize> = groups
            .iter()
            .enumerate()
            .map(|(k, g)| {
                g.iter().map(Vec::len).sum::<usize>() + if k + 1 < n { CE_LEN } else { 0 }
            })
            .collect();
        let places: Vec<(u32, u32)> = sizes.iter().map(|&s| pool.reserve(s)).collect();
        for (k, g) in groups.iter().enumerate() {
            let mut bytes: Vec<u8> = g.concat();
            if k + 1 < n {
                let (b, o) = places[k + 1];
                bytes.extend(ce(b, o, sizes[k + 1] as u32));
            }
            pool.write(places[k], &bytes);
        }
        inline.extend(ce(places[0].0, places[0].1, sizes[0] as u32));
    }
    if inline.len() % 2 == 1 {
        inline.push(0);
    }
    inline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries() {
        assert_eq!(sp(), vec![b'S', b'P', 7, 1, 0xBE, 0xEF, 0]);
        assert_eq!(px(0o100644, 1, 0, 0, 7).len(), 44);
        assert_eq!(tf(Time::from_unix(0)).len(), 26);
        assert_eq!(re(), b"RE\x04\x01");
        let n = nm(&"x".repeat(300));
        assert_eq!(n.len(), 2);
        assert_eq!(n[0][4], 1);
        assert_eq!(n[1][4], 0);
        assert_eq!(n[0].len(), 255);
        let s = sl("/usr/../bin/./x");
        assert_eq!(s.len(), 1);
        assert_eq!(
            &s[0][4..],
            b"\x00\x08\x00\x00\x03usr\x04\x00\x00\x03bin\x02\x00\x00\x01x"
        );
        let s = sl(&"abcdefgh/".repeat(60));
        assert!(s.len() > 1);
        assert!(s.iter().all(|e| e.len() <= 255));
        assert_eq!(s[0][4], 1);
        assert_eq!(s.last().unwrap()[4], 0);
    }

    #[test]
    fn fitting_and_continuation() {
        let mut pool = CePool::new(100);
        let small = fit(vec![sp(), px(0, 1, 0, 0, 1)], 200, &mut pool);
        assert_eq!(small.len(), 52);
        assert!(pool.data.is_empty());
        let mut big = vec![sp(), px(0, 1, 0, 0, 1), tf(Time::from_unix(0)), er()];
        big.extend(nm(&"n".repeat(600)));
        let inline = fit(big, 150, &mut pool);
        assert!(inline.len() <= 150 && inline.len().is_multiple_of(2));
        assert_eq!(&inline[77..79], b"CE");
        assert_eq!(pool.blocks(), 1);
        // A second big field starts a new block when it does not fit.
        let mut more = vec![er(); 10];
        more.push(sp());
        let _ = fit(more, 40, &mut pool);
        assert_eq!(pool.blocks(), 2);
    }
}
