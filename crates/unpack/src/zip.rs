// SPDX-License-Identifier: GPL-3.0-or-later
//! zip with damage.
//!
//! The central directory is used when it can be read (also behind a
//! self-extractor stub or other prepended data, and in ZIP64 form). When it
//! is missing, damaged or only partly readable, the input is scanned for
//! local file headers, whose data extent is known from the header, from a
//! deflate stream's end (data descriptors), or from the data descriptor
//! signature (stored members with descriptors). Members found both ways
//! are merged by their offset.
//!
//! Stored and deflated members are decoded and their CRC-32 verified; a
//! hole in stored data damages exactly those bytes, a hole in deflate data
//! damages everything after it (deflate cannot resume). Other methods are
//! listed, not decoded. Encrypted members (traditional PKWARE, strong
//! encryption, WinZip AES) are listed as encrypted and never attacked.
//!
//! Provenance: written from PKWARE APPNOTE.TXT 6.3.10 (4.3.6 overall
//! format, 4.3.7 local header, 4.3.9 data descriptor, 4.3.12 central
//! header, 4.3.14-4.3.16 ZIP64 and end records, 4.4 field meanings,
//! 4.5.3 ZIP64 extra field, 4.6.9 Info-ZIP Unicode Path, Appendix D code
//! page 437) and the Info-ZIP "extended timestamp" extra field description
//! in APPNOTE 4.6.x. No Info-ZIP or 7-Zip source was read; Info-ZIP zip
//! 3.0 and bsdtar made the test archives.

use std::collections::BTreeMap;

use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

use crate::input::{Input, Run};
use crate::{Kind, Member, Options, Progress, Report, Sink, Status};

const SIG_LOCAL: &[u8; 4] = b"PK\x03\x04";
const SIG_CENTRAL: &[u8; 4] = b"PK\x01\x02";
const SIG_EOCD: &[u8; 4] = b"PK\x05\x06";
const SIG_EOCD64: &[u8; 4] = b"PK\x06\x06";
const SIG_LOC64: &[u8; 4] = b"PK\x06\x07";
const SIG_DD: &[u8; 4] = b"PK\x07\x08";
/// Largest central directory read into memory.
const MAX_CD: u64 = 256 << 20;

fn u16le(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn u64le(b: &[u8], i: usize) -> u64 {
    let mut x = [0u8; 8];
    x.copy_from_slice(&b[i..i + 8]);
    u64::from_le_bytes(x)
}

const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// A name: UTF-8 when flagged (or valid), else code page 437.
fn name_text(b: &[u8], utf8: bool) -> String {
    if utf8 {
        return String::from_utf8_lossy(b).into_owned();
    }
    if b.is_ascii() {
        return String::from_utf8_lossy(b).into_owned();
    }
    let high: Vec<char> = CP437_HIGH.chars().collect();
    b.iter()
        .map(|&c| {
            if c < 0x80 {
                c as char
            } else {
                high.get((c - 0x80) as usize).copied().unwrap_or('?')
            }
        })
        .collect()
}

fn method_name(m: u16) -> String {
    match m {
        0 => "stored".into(),
        1 => "shrunk".into(),
        2..=5 => format!("reduced-{}", m - 1),
        6 => "imploded".into(),
        8 => "deflate".into(),
        9 => "deflate64".into(),
        12 => "bzip2".into(),
        14 => "lzma".into(),
        93 => "zstd".into(),
        95 => "xz".into(),
        96 => "jpeg".into(),
        97 => "wavpack".into(),
        98 => "ppmd".into(),
        99 => "aes".into(),
        n => format!("method {n}"),
    }
}

/// One member as the directory or a local header describes it.
#[derive(Debug, Clone, Default)]
struct Entry {
    name: String,
    flags: u16,
    method: u16,
    crc: u32,
    csize: Option<u64>,
    usize: Option<u64>,
    local: u64,
    mtime: Option<i64>,
    /// Unix mode from the external attributes (made on Unix).
    unix_mode: Option<u32>,
    from_cd: bool,
    /// Data start when known (local scan).
    data: Option<u64>,
    notes: Vec<String>,
}

impl Entry {
    fn encrypted(&self) -> bool {
        self.flags & 1 != 0 || self.flags & 0x40 != 0 || self.method == 99
    }
}

/// Values of the extra fields that matter here.
#[derive(Default)]
struct Extra {
    zip64: Option<Vec<u8>>,
    mtime: Option<i64>,
    unicode_name: Option<(u32, String)>,
}

fn extra(b: &[u8]) -> Extra {
    let mut e = Extra::default();
    let mut i = 0;
    while i + 4 <= b.len() {
        let id = u16le(b, i);
        let n = u16le(b, i + 2) as usize;
        let Some(d) = b.get(i + 4..i + 4 + n) else {
            break;
        };
        match id {
            0x0001 => e.zip64 = Some(d.to_vec()),
            0x5455 if !d.is_empty() && d[0] & 1 != 0 && d.len() >= 5 => {
                e.mtime = Some(u32le(d, 1) as i32 as i64);
            }
            0x7075 if d.len() >= 5 && d[0] == 1 => {
                e.unicode_name = Some((u32le(d, 1), String::from_utf8_lossy(&d[5..]).into_owned()));
            }
            _ => {}
        }
        i += 4 + n;
    }
    e
}

/// Apply the ZIP64 extra field: only the fields that are all-ones in the
/// header are present, in order.
fn apply_zip64(z: &[u8], usize: &mut u64, csize: &mut u64, local: Option<&mut u64>) {
    let mut i = 0;
    if *usize == 0xffff_ffff && i + 8 <= z.len() {
        *usize = u64le(z, i);
        i += 8;
    }
    if *csize == 0xffff_ffff && i + 8 <= z.len() {
        *csize = u64le(z, i);
        i += 8;
    }
    if let Some(l) = local {
        if *l == 0xffff_ffff && i + 8 <= z.len() {
            *l = u64le(z, i);
        }
    }
}

fn set_name(e: &mut Entry, raw: &[u8], ex: &Extra) {
    e.name = name_text(raw, e.flags & 0x800 != 0);
    if let Some((crc, n)) = &ex.unicode_name {
        if *crc == crc32fast::hash(raw) {
            e.name = n.clone();
        }
    }
}

/// The end of central directory record: its position and bytes.
pub fn find_eocd(input: &Input) -> Option<(u64, Vec<u8>)> {
    let len = input.len();
    if len < 22 {
        return None;
    }
    let start = len.saturating_sub(22 + 65535);
    let tail = input.read_prefix(start, (len - start) as usize).ok()?;
    // The tail may stop at a hole: search what is there, from the end.
    let mut i = tail.len().checked_sub(22)?;
    loop {
        if &tail[i..i + 4] == SIG_EOCD {
            let clen = u16le(&tail, i + 20) as usize;
            if i + 22 + clen <= tail.len() {
                return Some((start + i as u64, tail[i..i + 22].to_vec()));
            }
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

/// What the end records say.
struct Dir {
    entries: u64,
    size: u64,
    offset: u64,
    eocd: u64,
}

fn end_records(input: &Input, notes: &mut Vec<String>) -> Option<Dir> {
    let (pos, e) = find_eocd(input)?;
    let mut d = Dir {
        entries: u16le(&e, 10) as u64,
        size: u32le(&e, 12) as u64,
        offset: u32le(&e, 16) as u64,
        eocd: pos,
    };
    if u16le(&e, 4) != 0 || u16le(&e, 6) != 0 {
        notes.push("a multi-disk (spanned) zip: only the members on this disk can be read".into());
    }
    if (d.entries == 0xffff || d.size == 0xffff_ffff || d.offset == 0xffff_ffff) && pos >= 20 {
        {
            if let Ok(Some(l)) = input.read_good(pos - 20, 20) {
                if &l[..4] == SIG_LOC64 {
                    let at = u64le(&l, 8);
                    if let Ok(Some(r)) = input.read_good(at, 56) {
                        if &r[..4] == SIG_EOCD64 {
                            d.entries = u64le(&r, 32);
                            d.size = u64le(&r, 40);
                            d.offset = u64le(&r, 48);
                        }
                    } else {
                        notes.push("the ZIP64 end record is missing".into());
                    }
                }
            }
        }
    }
    Some(d)
}

/// Parse the central directory; returns the entries, the shift of all
/// offsets (prepended data) and whether all of it was read.
fn central(input: &Input, d: &Dir, notes: &mut Vec<String>) -> (Vec<Entry>, i64, bool) {
    let mut shift: i64 = 0;
    let mut start = d.offset;
    let sig_at = |p: u64| {
        input
            .read_good(p, 4)
            .ok()
            .flatten()
            .is_some_and(|s| s == SIG_CENTRAL)
    };
    if d.entries > 0 && !sig_at(start) {
        // Data before the archive (a self-extractor): the directory ends
        // where the end record starts.
        if let Some(real) = d.eocd.checked_sub(d.size) {
            if sig_at(real) {
                shift = real as i64 - d.offset as i64;
                start = real;
                notes.push(format!(
                    "{} bytes of other data before the archive (self-extractor?)",
                    shift.unsigned_abs()
                ));
            }
        }
    }
    let size = d.size.min(MAX_CD).min(input.len().saturating_sub(start));
    let buf = input.read_prefix(start, size as usize).unwrap_or_default();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut complete = true;
    while (out.len() as u64) < d.entries {
        if i + 46 > buf.len() || &buf[i..i + 4] != SIG_CENTRAL {
            complete = false;
            notes.push(format!(
                "the central directory is damaged after {} of {} entries",
                out.len(),
                d.entries
            ));
            break;
        }
        let b = &buf[i..];
        let made_by = u16le(b, 4);
        let flags = u16le(b, 8);
        let method = u16le(b, 10);
        let time = u16le(b, 12);
        let date = u16le(b, 14);
        let crc = u32le(b, 16);
        let mut csize = u32le(b, 20) as u64;
        let mut usize = u32le(b, 24) as u64;
        let n = u16le(b, 28) as usize;
        let m = u16le(b, 30) as usize;
        let k = u16le(b, 32) as usize;
        let ext = u32le(b, 38);
        let mut local = u32le(b, 42) as u64;
        if 46 + n + m + k > b.len() {
            complete = false;
            notes.push("the central directory is cut short".into());
            break;
        }
        let raw = &b[46..46 + n];
        let ex = extra(&b[46 + n..46 + n + m]);
        if let Some(z) = &ex.zip64 {
            apply_zip64(z, &mut usize, &mut csize, Some(&mut local));
        }
        let mut e = Entry {
            flags,
            method,
            crc,
            csize: Some(csize),
            usize: Some(usize),
            local: (local as i64 + shift).max(0) as u64,
            mtime: ex.mtime.or_else(|| crate::time::dos(date, time)),
            unix_mode: (made_by >> 8 == 3).then_some(ext >> 16).filter(|&x| x != 0),
            from_cd: true,
            ..Entry::default()
        };
        set_name(&mut e, raw, &ex);
        out.push(e);
        i += 46 + n + m + k;
    }
    (out, shift, complete)
}

/// Decoded data of one member.
struct Decoded {
    /// Compressed bytes used (deflate: up to the stream end).
    used: u64,
    produced: u64,
    crc: u32,
    /// Every byte decoded (no hole, stream end reached).
    complete: bool,
    stopped: Option<String>,
}

struct Ctx<'a> {
    input: &'a Input,
    sink: &'a mut dyn Sink,
    total_out: u64,
    max_out: u64,
    members: u64,
}

impl Ctx<'_> {
    /// Decode a member's data at `start`, `csize` compressed bytes (or up
    /// to the deflate stream end), to the sink when `want`.
    fn decode(
        &mut self,
        start: u64,
        csize: Option<u64>,
        e: &Entry,
        m: &mut Member,
        want: bool,
    ) -> Decoded {
        let mut d = Decoded {
            used: 0,
            produced: 0,
            crc: 0,
            complete: false,
            stopped: None,
        };
        let mut h = crc32fast::Hasher::new();
        let end = csize.map_or(self.input.len(), |c| {
            start.saturating_add(c).min(self.input.len())
        });
        let cap = e.usize.unwrap_or(u64::MAX);
        let mut buf = vec![0u8; 1 << 16];
        let total = self.input.len();
        let mut ticks = 0u32;
        match e.method {
            0 => {
                let mut p = start;
                while p < end {
                    ticks += 1;
                    if ticks.is_multiple_of(64) {
                        self.sink.progress(Progress {
                            done: p,
                            total,
                            members: self.members,
                        });
                        if self.sink.cancelled() {
                            d.stopped = Some("interrupted".into());
                            return d;
                        }
                    }
                    match self.input.run_at(p) {
                        Run::End => break,
                        Run::Hole { len, .. } => {
                            let k = len.min(end - p);
                            m.damage(p - start, p - start + k);
                            p += k;
                        }
                        Run::Data(_) => {
                            let want_n = ((end - p) as usize).min(buf.len());
                            let k = match self.input.read_at(p, &mut buf[..want_n]) {
                                Ok(0) | Err(_) => {
                                    m.damage(p - start, end - start);
                                    break;
                                }
                                Ok(k) => k,
                            };
                            h.update(&buf[..k]);
                            if want {
                                if let Err(err) = self.sink.data(p - start, &buf[..k]) {
                                    d.stopped = Some(err);
                                    return d;
                                }
                            }
                            self.total_out += k as u64;
                            p += k as u64;
                        }
                    }
                }
                d.used = p - start;
                d.produced = p - start;
                d.complete = m.damaged.is_empty() && csize.is_some() && p == end;
            }
            _ => {
                let mut st = InflateState::new_boxed(DataFormat::Raw);
                let mut inb = vec![0u8; 1 << 16];
                let mut p = start;
                let mut out_off = 0u64;
                'outer: loop {
                    ticks += 1;
                    if ticks.is_multiple_of(64) {
                        self.sink.progress(Progress {
                            done: p,
                            total,
                            members: self.members,
                        });
                        if self.sink.cancelled() {
                            d.stopped = Some("interrupted".into());
                            return d;
                        }
                    }
                    if p >= end {
                        m.notes
                            .push("the compressed data ends before the deflate stream".into());
                        break;
                    }
                    let lim = ((end - p) as usize).min(inb.len());
                    let k = match self.input.run_at(p) {
                        Run::Data(_) => self.input.read_at(p, &mut inb[..lim]).unwrap_or(0),
                        _ => 0,
                    };
                    let mut i = 0;
                    if k == 0 {
                        // Output the decoder still holds.
                        loop {
                            let r = inflate(&mut st, &[], &mut buf, MZFlush::None);
                            let w = r.bytes_written;
                            if w == 0 {
                                break;
                            }
                            let room = cap.saturating_sub(out_off);
                            let keep = (w as u64).min(room) as usize;
                            h.update(&buf[..keep]);
                            if want && keep > 0 {
                                if let Err(err) = self.sink.data(out_off, &buf[..keep]) {
                                    d.stopped = Some(err);
                                    return d;
                                }
                            }
                            out_off += keep as u64;
                            self.total_out += w as u64;
                            if r.status == Ok(MZStatus::StreamEnd) {
                                d.used = p - start;
                                d.complete = true;
                                break 'outer;
                            }
                        }
                        m.notes.push(format!(
                            "compressed data missing at input byte {p}: the rest of the file is lost"
                        ));
                        break;
                    }
                    while i < k {
                        let r = inflate(&mut st, &inb[i..k], &mut buf, MZFlush::None);
                        i += r.bytes_consumed;
                        let w = r.bytes_written;
                        let room = cap.saturating_sub(out_off);
                        let keep = (w as u64).min(room) as usize;
                        h.update(&buf[..keep]);
                        if want && keep > 0 {
                            if let Err(err) = self.sink.data(out_off, &buf[..keep]) {
                                d.stopped = Some(err);
                                return d;
                            }
                        }
                        out_off += keep as u64;
                        self.total_out += w as u64;
                        if keep < w {
                            m.notes
                                .push("more data than the recorded size (cut)".into());
                            d.used = p + i as u64 - start;
                            break 'outer;
                        }
                        if self.total_out > self.max_out {
                            d.stopped = Some(format!(
                                "stopped at the limit of {} decoded bytes",
                                self.max_out
                            ));
                            d.produced = out_off;
                            return d;
                        }
                        match r.status {
                            Ok(MZStatus::StreamEnd) => {
                                d.used = p + i as u64 - start;
                                d.complete = true;
                                break 'outer;
                            }
                            Ok(_) => {
                                if r.bytes_consumed == 0 && w == 0 {
                                    m.notes.push("the deflate data is invalid".into());
                                    break 'outer;
                                }
                            }
                            Err(MZError::Buf) => break,
                            Err(_) => {
                                m.notes.push(format!(
                                    "the deflate data is invalid near input byte {}",
                                    p + i as u64
                                ));
                                break 'outer;
                            }
                        }
                    }
                    p += k as u64;
                    d.used = p - start;
                }
                d.produced = out_off;
            }
        }
        d.crc = h.finalize();
        d
    }
}

/// Parse a local header at `p`: the entry and its data start.
fn local_header(input: &Input, p: u64) -> Option<(Entry, u64)> {
    let b = input.read_good(p, 30).ok()??;
    if &b[..4] != SIG_LOCAL {
        return None;
    }
    let flags = u16le(&b, 6);
    let method = u16le(&b, 8);
    let time = u16le(&b, 10);
    let date = u16le(&b, 12);
    let crc = u32le(&b, 14);
    let mut csize = u32le(&b, 18) as u64;
    let mut usize = u32le(&b, 22) as u64;
    let n = u16le(&b, 26) as usize;
    let m = u16le(&b, 28) as usize;
    if n == 0 {
        return None;
    }
    let v = input.read_good(p + 30, n + m).ok()??;
    let raw = &v[..n];
    if raw.contains(&0) {
        return None;
    }
    let ex = extra(&v[n..]);
    if let Some(z) = &ex.zip64 {
        apply_zip64(z, &mut usize, &mut csize, None);
    }
    let descriptor = flags & 8 != 0;
    let mut e = Entry {
        flags,
        method,
        crc,
        csize: (!descriptor || csize != 0).then_some(csize),
        usize: (!descriptor || usize != 0).then_some(usize),
        local: p,
        mtime: ex.mtime.or_else(|| crate::time::dos(date, time)),
        data: Some(p + 30 + (n + m) as u64),
        ..Entry::default()
    };
    if descriptor && csize == 0 {
        e.crc = 0;
    }
    set_name(&mut e, raw, &ex);
    Some((e, p + 30 + (n + m) as u64))
}

/// Every local header signature in the good data, in order.
fn scan_locals(input: &Input, sink: &mut dyn Sink) -> Vec<u64> {
    let mut out = Vec::new();
    let mut p = 0u64;
    let mut buf = vec![0u8; 1 << 20];
    while p < input.len() {
        if sink.cancelled() {
            break;
        }
        match input.run_at(p) {
            Run::End => break,
            Run::Hole { len, .. } => p += len,
            Run::Data(_) => {
                let k = input.read_at(p, &mut buf).unwrap_or(0);
                if k == 0 {
                    break;
                }
                // Overlap 3 bytes so a signature across chunks is found.
                for i in 0..k {
                    if buf[i] == b'P' {
                        let s = if i + 4 <= k {
                            buf[i..i + 4].to_vec()
                        } else {
                            input.read_prefix(p + i as u64, 4).unwrap_or_default()
                        };
                        if s == SIG_LOCAL {
                            out.push(p + i as u64);
                        }
                    }
                }
                p += k as u64;
                sink.progress(Progress {
                    done: p,
                    total: input.len(),
                    members: 0,
                });
            }
        }
    }
    out
}

/// A stored member with a data descriptor: find the descriptor whose
/// compressed size equals its distance from the data start.
fn stored_extent(input: &Input, data: u64) -> Option<u64> {
    let mut p = data;
    let mut buf = vec![0u8; 1 << 20];
    while p < input.len() {
        let k = input.read_at(p, &mut buf).ok()?;
        if k == 0 {
            return None;
        }
        for (i, &x) in buf[..k].iter().enumerate() {
            if x != b'P' {
                continue;
            }
            let at = p + i as u64;
            let s = input.read_prefix(at, 24).unwrap_or_default();
            if s.len() >= 16 && &s[..4] == SIG_DD {
                let c32 = u32le(&s, 8) as u64;
                let c64 = if s.len() >= 24 {
                    u64le(&s, 8)
                } else {
                    u64::MAX
                };
                if c32 == at - data || c64 == at - data {
                    return Some(at - data);
                }
            }
        }
        p += k as u64;
    }
    None
}

/// Read a zip.
pub fn read(input: &Input, opts: &Options, sink: &mut dyn Sink, report: &mut Report) {
    let mut notes = Vec::new();
    let mut entries: BTreeMap<u64, Entry> = BTreeMap::new();
    let mut cd_ok = false;
    match end_records(input, &mut notes) {
        Some(d) => {
            let (v, _shift, complete) = central(input, &d, &mut notes);
            cd_ok = complete;
            for e in v {
                entries.entry(e.local).or_insert(e);
            }
            report.variant = Some("central directory".into());
        }
        None => notes.push(
            "no end of central directory record (the end of the file is missing or damaged): \
             scanning for local headers"
                .into(),
        ),
    }
    let mut scanned = 0;
    if !cd_ok {
        // Local header scan for what the directory does not give.
        let cands = scan_locals(input, sink);
        let mut next_free = 0u64;
        // Data ranges of directory entries, to skip signatures inside them.
        let known: Vec<(u64, u64)> = entries
            .values()
            .map(|e| (e.local, e.local + 30 + e.csize.unwrap_or(0)))
            .collect();
        for c in cands {
            if c < next_free || entries.contains_key(&c) {
                continue;
            }
            if known.iter().any(|&(s, e)| c > s && c < e) {
                continue;
            }
            let Some((mut e, data)) = local_header(input, c) else {
                continue;
            };
            // Data extent.
            let extent = match e.csize {
                Some(cs) => Some(cs),
                None if e.method == 8 && !e.encrypted() => {
                    let mut ns = crate::NullSink;
                    let mut probe = Ctx {
                        input,
                        sink: &mut ns,
                        total_out: 0,
                        max_out: opts.limits.max_decoded,
                        members: 0,
                    };
                    let mut m = Member::new("", Kind::File);
                    m.size = u64::MAX;
                    let d = probe.decode(data, None, &e, &mut m, false);
                    d.complete.then_some(d.used)
                }
                None if e.method == 0 => stored_extent(input, data),
                None => None,
            };
            match extent {
                Some(cs) => {
                    e.csize = Some(cs);
                    next_free = data + cs;
                    if e.flags & 8 != 0 {
                        // The descriptor gives the CRC and sizes.
                        let dd = input.read_prefix(data + cs, 24).unwrap_or_default();
                        if dd.len() >= 16 {
                            let o = if &dd[..4] == SIG_DD { 4 } else { 0 };
                            e.crc = u32le(&dd, o);
                            let u32size = u32le(&dd, o + 8) as u64;
                            if e.usize.is_none() {
                                e.usize = Some(u32size);
                            }
                        }
                    }
                }
                None => {
                    e.notes
                        .push("the size of its data is unknown (data descriptor not found)".into());
                    next_free = data;
                }
            }
            scanned += 1;
            entries.insert(c, e);
        }
        if scanned > 0 {
            notes.push(format!(
                "{scanned} members found by scanning for local headers"
            ));
            report.variant = Some(if cd_ok {
                "central directory".into()
            } else {
                "local header scan".into()
            });
        }
    }
    report.notes.extend(notes);

    let mut ctx = Ctx {
        input,
        sink,
        total_out: 0,
        max_out: opts.limits.max_decoded,
        members: 0,
    };
    for (_, e) in entries {
        if ctx.sink.cancelled() {
            report.complete = false;
            report.notes.push("interrupted".into());
            break;
        }
        if report.members.len() as u64 >= opts.limits.max_members {
            report.complete = false;
            report.notes.push(format!(
                "stopped at the limit of {} members",
                opts.limits.max_members
            ));
            break;
        }
        ctx.members = report.members.len() as u64;
        let stop = member(&mut ctx, e, report);
        if let Some(s) = stop {
            report.complete = false;
            report.notes.push(s);
            break;
        }
    }
}

fn member(ctx: &mut Ctx<'_>, mut e: Entry, report: &mut Report) -> Option<String> {
    let mode = e.unix_mode;
    let is_dir = e.name.ends_with('/') || mode.is_some_and(|x| x & 0o170000 == 0o040000);
    let is_link = mode.is_some_and(|x| x & 0o170000 == 0o120000);
    let kind = if is_dir {
        Kind::Dir
    } else if is_link {
        Kind::Symlink
    } else {
        Kind::File
    };
    let mut m = Member::new(e.name.trim_end_matches('/'), kind);
    m.offset = e.local;
    m.mtime = e.mtime;
    m.mode = mode.unwrap_or(if is_dir { 0o755 } else { 0o644 });
    m.notes.append(&mut e.notes);
    if e.method != 0 {
        m.method = Some(method_name(e.method));
    }
    if !e.from_cd {
        m.notes
            .push("found by scanning (not in the central directory)".into());
        m.resynced = true;
    }
    m.size = if kind == Kind::File {
        e.usize.unwrap_or(0)
    } else {
        0
    };
    if is_dir {
        ctx.sink.begin(&m);
        ctx.sink.end(&m);
        report.members.push(m);
        return None;
    }
    if e.encrypted() {
        m.encrypted = true;
        m.status = Status::Encrypted;
        m.notes.push("encrypted: listed only, not decrypted".into());
        ctx.sink.begin(&m);
        ctx.sink.end(&m);
        report.members.push(m);
        return None;
    }
    // Where the data starts: from the local header.
    let data = match e.data {
        Some(d) => Some(d),
        None => match local_header(ctx.input, e.local) {
            Some((l, d)) => {
                if l.name != e.name && !l.name.is_empty() {
                    m.notes
                        .push(format!("the local header names it {:?}", l.name));
                }
                Some(d)
            }
            None => None,
        },
    };
    let Some(data) = data else {
        m.notes.push(format!(
            "its local header at input byte {} is missing or damaged",
            e.local
        ));
        if m.size > 0 {
            m.damage(0, m.size);
        }
        m.status = Status::Lost;
        if m.size == 0 {
            m.settle();
        }
        ctx.sink.begin(&m);
        ctx.sink.end(&m);
        report.members.push(m);
        return None;
    };
    if !matches!(e.method, 0 | 8) {
        m.status = Status::Unsupported;
        m.notes.push(format!(
            "compression method {} is not decoded",
            method_name(e.method)
        ));
        ctx.sink.begin(&m);
        ctx.sink.end(&m);
        report.members.push(m);
        return None;
    }
    let want = if kind == Kind::Symlink {
        false
    } else {
        ctx.sink.begin(&m)
    };
    if kind == Kind::Symlink {
        // The target is the data.
        let mut grab = Grab::default();
        let mut g = Ctx {
            input: ctx.input,
            sink: &mut grab,
            total_out: 0,
            max_out: 1 << 16,
            members: 0,
        };
        let d = g.decode(data, e.csize, &e, &mut m, true);
        if d.complete {
            m.link = Some(String::from_utf8_lossy(&grab.0).into_owned());
        } else {
            m.notes.push("the symlink target is damaged".into());
            m.status = Status::Lost;
        }
        m.size = 0;
        m.damaged.clear();
        ctx.sink.begin(&m);
        ctx.sink.end(&m);
        report.members.push(m);
        return None;
    }
    let d = ctx.decode(data, e.csize, &e, &mut m, want);
    if let Some(s) = d.stopped {
        m.notes.push(format!("stopped: {s}"));
        m.damage(d.produced, m.size);
        m.settle();
        ctx.sink.end(&m);
        report.members.push(m);
        return Some(s);
    }
    if e.usize.is_none() {
        m.size = d.produced;
        if !d.complete {
            m.notes
                .push("its size is unknown; only the bytes before the damage are known".into());
            m.status = Status::Damaged;
        }
    }
    if d.produced < m.size {
        m.damage(d.produced, m.size);
    }
    if d.complete && m.damaged.is_empty() {
        if d.produced != m.size {
            m.notes.push(format!(
                "decoded {} bytes, the directory says {}",
                d.produced, m.size
            ));
            m.checksum_ok = Some(false);
        } else if e.flags & 8 != 0 && e.crc == 0 && !e.from_cd {
            m.notes
                .push("no CRC-32 to check (data descriptor not read)".into());
        } else {
            m.checksum_ok = Some(d.crc == e.crc);
            if d.crc != e.crc {
                m.notes.push(format!(
                    "CRC-32 mismatch (recorded {:08x}, data {:08x}): corrupt somewhere",
                    e.crc, d.crc
                ));
            }
        }
    }
    let unknown = m.status == Status::Damaged && e.usize.is_none();
    m.settle();
    if unknown {
        m.status = Status::Damaged;
    }
    ctx.sink.end(&m);
    report.members.push(m);
    None
}

/// Collects a small member's data (symlink targets).
#[derive(Default)]
struct Grab(Vec<u8>);

impl Sink for Grab {
    fn begin(&mut self, _m: &Member) -> bool {
        true
    }
    fn data(&mut self, _off: u64, bytes: &[u8]) -> Result<(), String> {
        if self.0.len() + bytes.len() > 1 << 16 {
            return Err("too long".into());
        }
        self.0.extend_from_slice(bytes);
        Ok(())
    }
    fn end(&mut self, _m: &Member) {}
}
