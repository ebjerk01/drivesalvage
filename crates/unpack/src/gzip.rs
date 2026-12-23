// SPDX-License-Identifier: GPL-3.0-or-later
//! gzip with damage: every member decoded up to its first hole or corrupt
//! byte, then a resync to the next member.
//!
//! A member (RFC 1952 2.3) is a header, a raw deflate stream (RFC 1951) and
//! an 8-byte trailer (CRC-32 and the size modulo 2^32). Deflate cannot be
//! resumed in the middle, so the data of a damaged member after the damage
//! is lost; the next member starts a fresh stream. After damage the input is
//! searched for the next header (1F 8B 08, valid flags), and a candidate is
//! accepted only if its deflate data decodes. When the 8 bytes before the
//! new member are rescued they are the damaged member's trailer, whose size
//! field gives the exact length of what was lost, so an archive inside keeps
//! its alignment.
//!
//! Provenance: written from RFC 1952 (gzip file format 4.3) and RFC 1951
//! (deflate); decoding by `miniz_oxide`, CRC-32 by `crc32fast`. Behaviour
//! of multi-member files checked against GNU gzip 1.13 and pigz as black
//! boxes.

use std::collections::VecDeque;
use std::io;

use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

use crate::input::{Input, Run};
use crate::stream::{Piece, Stream};
use crate::{add_range, Layer, Limits, Range};

const FTEXT_MASK: u8 = 0xe0;
const FHCRC: u8 = 2;
const FEXTRA: u8 = 4;
const FNAME: u8 = 8;
const FCOMMENT: u8 = 16;
const INBUF: usize = 1 << 16;

/// A parsed member header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Header {
    /// Header length and the original name.
    Ok(usize, Option<String>),
    /// The bytes end before the header does.
    Incomplete,
    /// Not a valid header.
    Invalid,
}

/// Parse a member header at the start of `h` (RFC 1952 2.3.1).
pub fn parse_header(h: &[u8]) -> Header {
    if h.len() < 10 {
        return if h.len() >= 3 && h[..3] != [0x1f, 0x8b, 8] {
            Header::Invalid
        } else {
            Header::Incomplete
        };
    }
    if h[..3] != [0x1f, 0x8b, 8] {
        return Header::Invalid;
    }
    let flg = h[3];
    if flg & FTEXT_MASK != 0 {
        return Header::Invalid;
    }
    let mut off = 10usize;
    if flg & FEXTRA != 0 {
        let Some(x) = h.get(off..off + 2) else {
            return Header::Incomplete;
        };
        off += 2 + u16::from_le_bytes([x[0], x[1]]) as usize;
        if off > h.len() {
            return Header::Incomplete;
        }
    }
    let mut name = None;
    for (flag, keep) in [(FNAME, true), (FCOMMENT, false)] {
        if flg & flag != 0 {
            let Some(z) = h[off..].iter().position(|&b| b == 0) else {
                return Header::Incomplete;
            };
            if keep {
                // ISO 8859-1.
                let s: String = h[off..off + z].iter().map(|&b| b as char).collect();
                if !s.is_empty() {
                    name = Some(s);
                }
            }
            off += z + 1;
        }
    }
    if flg & FHCRC != 0 {
        let Some(x) = h.get(off..off + 2) else {
            return Header::Incomplete;
        };
        let want = u16::from_le_bytes([x[0], x[1]]);
        let got = (crc32fast::hash(&h[..off]) & 0xffff) as u16;
        if want != got {
            return Header::Invalid;
        }
        off += 2;
    }
    Header::Ok(off, name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    Header,
    Body,
    Trailer,
    /// Search for the next member from this input byte.
    Resync(u64),
    Done,
}

/// A gzip file decoded as a stream with holes.
pub struct GzipStream {
    input: Input,
    limits: Limits,
    /// Input position of `inbuf[ib_start]` (or of the next byte to read).
    pos: u64,
    st: St,
    inf: Box<InflateState>,
    inbuf: Vec<u8>,
    ib_start: usize,
    ib_end: usize,
    crc: crc32fast::Hasher,
    member_start: u64,
    member_out: u64,
    /// Decoded stream position (data plus exact holes).
    spos: u64,
    member_spos: u64,
    pending: VecDeque<Piece>,
    /// The member before the resync was damaged after this many bytes.
    damaged_produced: Option<u64>,
    /// Where the last damage was found (for the skipped range).
    damage_at: u64,
    /// The resync follows a clean member end (trailing bytes).
    trailing: bool,
    first: bool,
    layer: Layer,
}

impl GzipStream {
    /// Decode `input` from its start.
    pub fn new(input: Input, limits: Limits) -> Self {
        GzipStream {
            input,
            limits,
            pos: 0,
            st: St::Header,
            inf: InflateState::new_boxed(DataFormat::Raw),
            inbuf: vec![0u8; INBUF],
            ib_start: 0,
            ib_end: 0,
            crc: crc32fast::Hasher::new(),
            member_start: 0,
            member_out: 0,
            spos: 0,
            member_spos: 0,
            pending: VecDeque::new(),
            damaged_produced: None,
            damage_at: 0,
            trailing: false,
            first: true,
            layer: Layer {
                kind: "gzip".into(),
                ..Layer::default()
            },
        }
    }

    fn note(&mut self, s: String) {
        if self.layer.notes.len() < 200 {
            self.layer.notes.push(s);
        }
    }

    fn header(&mut self) -> io::Result<()> {
        let p = self.pos;
        let first = std::mem::replace(&mut self.first, false);
        match self.input.run_at(p) {
            Run::End => {
                if first {
                    self.note("empty input".into());
                }
                self.st = St::Done;
                return Ok(());
            }
            Run::Hole { len, .. } => {
                self.note(format!(
                    "input bytes {p}..{} are missing where a member header should be",
                    p + len
                ));
                self.layer.damaged_members += 1;
                self.damaged_produced = None;
                self.damage_at = p;
                self.trailing = false;
                self.st = St::Resync(p + len);
                return Ok(());
            }
            Run::Data(_) => {}
        }
        let h = self.input.read_prefix(p, INBUF)?;
        match parse_header(&h) {
            Header::Ok(n, name) => {
                if first {
                    self.layer.name = name;
                }
                self.inf.reset(DataFormat::Raw);
                self.crc = crc32fast::Hasher::new();
                self.member_start = p;
                self.member_out = 0;
                self.member_spos = self.spos;
                self.layer.members += 1;
                self.pos = p + n as u64;
                self.ib_start = 0;
                self.ib_end = 0;
                self.st = St::Body;
            }
            Header::Incomplete if (h.len() as u64) < self.input.len() - p => {
                // The header runs into a hole.
                self.note(format!(
                    "member header at input byte {p} runs into missing bytes"
                ));
                self.layer.damaged_members += 1;
                self.damaged_produced = None;
                self.damage_at = p;
                self.trailing = false;
                self.st = St::Resync(p + 1);
            }
            _ if first => {
                self.note(format!("no gzip header at input byte {p}"));
                self.damage_at = p;
                self.trailing = false;
                self.st = St::Resync(p + 1);
            }
            _ => {
                // Bytes after a member that are not a member.
                self.damage_at = p;
                self.trailing = true;
                self.st = St::Resync(p);
            }
        }
        Ok(())
    }

    fn damage(&mut self, why: String, resume: u64) {
        self.layer.damaged_members += 1;
        let n = self.member_out;
        let at = self.member_start;
        self.note(format!(
            "member at input byte {at}: {why}; {n} bytes decoded before the damage"
        ));
        self.damaged_produced = Some(n);
        self.damage_at = self.pos;
        self.trailing = false;
        self.st = St::Resync(resume);
    }

    fn limit_hit(&mut self) -> bool {
        let l = &self.limits;
        let out = self.layer.decoded_bytes;
        let why = if out > l.max_decoded {
            Some(format!(
                "decompression stopped at the limit of {} decoded bytes",
                l.max_decoded
            ))
        } else if l.max_ratio > 0
            && out > l.ratio_floor
            && out / self.layer.compressed_bytes.max(1) > l.max_ratio
        {
            Some(format!(
                "decompression stopped: more than {}x expansion (possible decompression bomb; \
                 raise the ratio limit to go on)",
                l.max_ratio
            ))
        } else {
            None
        };
        match why {
            Some(w) => {
                self.note(w);
                self.layer.limited = true;
                self.st = St::Done;
                true
            }
            None => false,
        }
    }

    /// Decode some; `Some(n)` bytes were written to `buf`.
    fn body(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        if self.ib_start == self.ib_end && !matches!(self.input.run_at(self.pos), Run::Data(_)) {
            // Output the decoder still holds before calling it damage.
            let r = inflate(&mut self.inf, &[], buf, MZFlush::None);
            let w = r.bytes_written;
            if w > 0 {
                self.crc.update(&buf[..w]);
                self.member_out += w as u64;
                self.spos += w as u64;
                self.layer.decoded_bytes += w as u64;
                if r.status == Ok(MZStatus::StreamEnd) {
                    self.st = St::Trailer;
                }
                return Ok(Some(w));
            }
            if r.status == Ok(MZStatus::StreamEnd) {
                self.st = St::Trailer;
                return Ok(None);
            }
        }
        if self.ib_start == self.ib_end {
            match self.input.run_at(self.pos) {
                Run::Data(_) => {
                    let n = self.input.read_at(self.pos, &mut self.inbuf)?;
                    if n == 0 {
                        let at = self.pos;
                        self.damage(
                            format!("the input ends early at byte {at}"),
                            self.input.len(),
                        );
                        return Ok(None);
                    }
                    self.ib_start = 0;
                    self.ib_end = n;
                }
                Run::Hole { len, .. } => {
                    let at = self.pos;
                    self.damage(
                        format!("compressed bytes {at}..{} are missing", at + len),
                        at + len,
                    );
                    return Ok(None);
                }
                Run::End => {
                    self.damage("the input ends inside the member".into(), self.input.len());
                    return Ok(None);
                }
            }
        }
        let r = inflate(
            &mut self.inf,
            &self.inbuf[self.ib_start..self.ib_end],
            buf,
            MZFlush::None,
        );
        self.ib_start += r.bytes_consumed;
        self.pos += r.bytes_consumed as u64;
        self.layer.compressed_bytes += r.bytes_consumed as u64;
        let w = r.bytes_written;
        self.crc.update(&buf[..w]);
        self.member_out += w as u64;
        self.spos += w as u64;
        self.layer.decoded_bytes += w as u64;
        match r.status {
            Ok(MZStatus::StreamEnd) => self.st = St::Trailer,
            Ok(_) => {
                if w == 0 && r.bytes_consumed == 0 {
                    let resume = self.resume_point();
                    self.damage("the deflate data does not progress".into(), resume);
                }
            }
            Err(MZError::Buf) if self.ib_start == self.ib_end => {}
            Err(_) => {
                let resume = self.resume_point();
                let at = self.pos;
                self.damage(format!("invalid deflate data near input byte {at}"), resume);
            }
        }
        if self.limit_hit() {
            self.pending.push_back(Piece::End);
        }
        Ok((w > 0).then_some(w))
    }

    /// Where to look for the next member after corrupt data: the corruption
    /// is somewhat before where the decoder noticed it.
    fn resume_point(&self) -> u64 {
        self.pos.saturating_sub(1 << 20).max(self.member_start + 1)
    }

    fn trailer(&mut self) -> io::Result<()> {
        let p = self.pos;
        let crc = std::mem::replace(&mut self.crc, crc32fast::Hasher::new()).finalize();
        match self.input.read_good(p, 8)? {
            Some(t) => {
                let want = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
                let size = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
                if want != crc || size != self.member_out as u32 {
                    self.layer.damaged_members += 1;
                    let at = self.member_start;
                    self.note(format!(
                        "member at input byte {at}: the CRC-32 or size in the trailer does not \
                         match the data (decoded bytes {}..{} are corrupt somewhere)",
                        self.member_spos, self.spos
                    ));
                    add_range(
                        &mut self.layer.suspect,
                        Range::new(self.member_spos, self.spos),
                    );
                }
            }
            None => {
                let at = self.member_start;
                self.note(format!(
                    "member at input byte {at}: its trailer is missing, the CRC-32 is not checked"
                ));
            }
        }
        self.pos = p + 8;
        self.st = St::Header;
        Ok(())
    }

    /// A trial decode of a candidate member at `c`.
    fn plausible(&self, c: u64) -> io::Result<bool> {
        let h = self.input.read_prefix(c, INBUF)?;
        let Header::Ok(n, _) = parse_header(&h) else {
            return Ok(false);
        };
        let mut st = InflateState::new_boxed(DataFormat::Raw);
        let mut out = vec![0u8; 1 << 16];
        let mut at = c + n as u64;
        let mut total_out = 0usize;
        let mut inb = vec![0u8; 1 << 14];
        while total_out < (1 << 18) {
            let k = self.input.read_at(at, &mut inb)?;
            if k == 0 {
                // A hole or the end: plausible if something decoded.
                return Ok(total_out > 0);
            }
            let mut i = 0;
            while i < k {
                let r = inflate(&mut st, &inb[i..k], &mut out, MZFlush::None);
                i += r.bytes_consumed;
                total_out += r.bytes_written;
                match r.status {
                    Ok(MZStatus::StreamEnd) => return Ok(true),
                    Ok(_) => {
                        if r.bytes_consumed == 0 && r.bytes_written == 0 {
                            return Ok(false);
                        }
                    }
                    Err(MZError::Buf) => break,
                    Err(_) => return Ok(false),
                }
            }
            at += k as u64;
        }
        Ok(true)
    }

    fn resync(&mut self, from: u64) -> io::Result<()> {
        let mut p = from;
        let mut found = None;
        let mut zeros_only = true;
        let mut chunk = vec![0u8; 1 << 20];
        'scan: loop {
            match self.input.run_at(p) {
                Run::End => break,
                Run::Hole { len, .. } => {
                    zeros_only = false;
                    p += len;
                }
                Run::Data(_) => {
                    let k = self.input.read_at(p, &mut chunk)?;
                    if k == 0 {
                        break;
                    }
                    let b = &chunk[..k];
                    let mut i = 0;
                    while i < k {
                        let Some(j) = b[i..].iter().position(|&x| x == 0x1f) else {
                            if zeros_only && b[i..].iter().any(|&x| x != 0) {
                                zeros_only = false;
                            }
                            break;
                        };
                        if zeros_only && b[i..i + j].iter().any(|&x| x != 0) {
                            zeros_only = false;
                        }
                        let c = p + (i + j) as u64;
                        // Header bytes may straddle the chunk: re-read there.
                        let h = if i + j + 4 <= k {
                            b[i + j..i + j + 4].to_vec()
                        } else {
                            self.input.read_prefix(c, 4)?
                        };
                        if h.len() == 4
                            && h[1] == 0x8b
                            && h[2] == 8
                            && h[3] & FTEXT_MASK == 0
                            && self.plausible(c)?
                        {
                            found = Some(c);
                            break 'scan;
                        }
                        zeros_only = false;
                        i += j + 1;
                    }
                    p += k as u64;
                }
            }
        }
        let skipped_from = self.damage_at.min(from);
        match found {
            Some(c) => {
                if c > skipped_from && !(self.trailing && zeros_only) {
                    add_range(&mut self.layer.skipped, Range::new(skipped_from, c));
                }
                if self.trailing {
                    if !zeros_only {
                        self.note(format!(
                            "input bytes {skipped_from}..{c} between members are not gzip data \
                             (skipped)"
                        ));
                        self.pending.push_back(Piece::Hole {
                            len: 0,
                            exact: false,
                        });
                    }
                } else {
                    self.note(format!("resynced at the member at input byte {c}"));
                    let piece = self.lost_piece(c)?;
                    self.pending.push_back(piece);
                }
                self.pos = c;
                self.ib_start = 0;
                self.ib_end = 0;
                self.st = St::Header;
            }
            None => {
                if self.trailing {
                    if !zeros_only {
                        let end = self.input.len();
                        self.note(format!(
                            "input bytes {skipped_from}..{end} after the last member are not \
                             gzip data (ignored)"
                        ));
                    }
                } else {
                    let end = self.input.len();
                    if end > skipped_from {
                        add_range(&mut self.layer.skipped, Range::new(skipped_from, end));
                    }
                    self.note("no further member after the damage".into());
                    self.pending.push_back(Piece::Hole {
                        len: 0,
                        exact: false,
                    });
                }
                self.st = St::Done;
            }
        }
        self.damaged_produced = None;
        Ok(())
    }

    /// The hole standing for what a damaged member would have decoded to.
    fn lost_piece(&mut self, next: u64) -> io::Result<Piece> {
        if let Some(prod) = self.damaged_produced {
            if next >= 8 && next - 8 >= self.damage_at {
                if let Some(t) = self.input.read_good(next - 8, 8)? {
                    let size = u32::from_le_bytes([t[4], t[5], t[6], t[7]]) as u64;
                    // The trailer is this member's only if the compressed
                    // bytes left could hold the rest of its data: deflate
                    // needs at most 9 bits a byte (fixed codes) or 5 bytes
                    // per stored block. More means a whole member whose
                    // header was in the hole lies between: length unknown.
                    let tail = next - 8 - self.damage_at;
                    let fits = size >= prod && tail <= (size - prod) / 8 * 9 + 64;
                    if prod < (1 << 32) && fits {
                        let len = size - prod;
                        self.spos += len;
                        self.note(format!(
                            "{len} decoded bytes lost (the damaged member's trailer gives its size)"
                        ));
                        return Ok(Piece::Hole { len, exact: true });
                    }
                }
            }
        }
        Ok(Piece::Hole {
            len: 0,
            exact: false,
        })
    }
}

impl Stream for GzipStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<Piece> {
        loop {
            if let Some(p) = self.pending.pop_front() {
                if p == Piece::End {
                    self.st = St::Done;
                }
                return Ok(p);
            }
            match self.st {
                St::Done => return Ok(Piece::End),
                St::Header => self.header()?,
                St::Trailer => self.trailer()?,
                St::Resync(from) => self.resync(from)?,
                St::Body => {
                    if let Some(n) = self.body(buf)? {
                        return Ok(Piece::Data(n));
                    }
                }
            }
        }
    }

    fn src_pos(&self) -> u64 {
        self.pos
    }

    fn layer(&self) -> Layer {
        self.layer.clone()
    }
}
