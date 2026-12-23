// SPDX-License-Identifier: GPL-3.0-or-later
//! Byte streams with holes, and the buffered reader the archive parsers use.
//!
//! A [`Stream`] yields data and holes in order. A hole has a length in
//! stream bytes; when `exact` is false the true length is not known (a
//! damaged compressed member: what it would have decoded to is gone), so a
//! parser loses its alignment there and has to resync byte by byte.
//!
//! Provenance: original code.

use std::io;

use crate::input::{Input, Run};
use crate::{Layer, Member, Progress, Sink};

/// One piece of a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    /// `n` bytes were put into the buffer.
    Data(usize),
    /// Missing bytes.
    Hole {
        /// Stream bytes the hole stands for (0 when unknown).
        len: u64,
        /// The length is the true length.
        exact: bool,
    },
    /// The end of the stream.
    End,
}

/// A stream of bytes with holes.
pub trait Stream {
    /// The next piece; data goes into `buf` (`Data(n)` has `n > 0`).
    fn read(&mut self, buf: &mut [u8]) -> io::Result<Piece>;
    /// Input bytes consumed so far (for progress).
    fn src_pos(&self) -> u64;
    /// The compression layer's account (empty for a raw input).
    fn layer(&self) -> Layer {
        Layer::default()
    }
}

/// The input itself, holes as they are.
pub struct RawStream {
    input: Input,
    pos: u64,
}

impl RawStream {
    /// From the start of `input`.
    pub fn new(input: Input) -> Self {
        RawStream { input, pos: 0 }
    }
}

impl Stream for RawStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<Piece> {
        match self.input.run_at(self.pos) {
            Run::End => Ok(Piece::End),
            Run::Hole { len, exact } => {
                self.pos += len;
                Ok(Piece::Hole { len, exact })
            }
            Run::Data(_) => {
                let n = self.input.read_at(self.pos, buf)?;
                if n == 0 {
                    // The file is shorter than it was: treat the rest as gone.
                    let rest = self.input.len() - self.pos;
                    self.pos = self.input.len();
                    return Ok(Piece::Hole {
                        len: rest,
                        exact: true,
                    });
                }
                self.pos += n as u64;
                Ok(Piece::Data(n))
            }
        }
    }

    fn src_pos(&self) -> u64 {
        self.pos
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pend {
    None,
    Hole { len: u64, exact: bool },
    End,
}

const CHUNK: usize = 1 << 16;

/// Buffered access to a stream: look ahead, consume, step over holes.
pub struct Feed<'a> {
    s: &'a mut dyn Stream,
    buf: Vec<u8>,
    start: usize,
    pend: Pend,
    pos: u64,
    tmp: Vec<u8>,
    total: u64,
    /// An I/O error ended the stream.
    pub error: Option<String>,
}

impl<'a> Feed<'a> {
    /// Over `s`; `total` is the input size (for progress).
    pub fn new(s: &'a mut dyn Stream, total: u64) -> Self {
        Feed {
            s,
            buf: Vec::new(),
            start: 0,
            pend: Pend::None,
            pos: 0,
            tmp: vec![0u8; CHUNK],
            total,
            error: None,
        }
    }

    /// Stream position of the next byte.
    pub fn pos(&self) -> u64 {
        self.pos
    }

    /// Input position (progress).
    pub fn src_pos(&self) -> u64 {
        self.s.src_pos()
    }

    /// Input size (progress).
    pub fn total(&self) -> u64 {
        self.total
    }

    /// The layer's account.
    pub fn layer(&self) -> Layer {
        self.s.layer()
    }

    /// Buffered contiguous data.
    pub fn data(&self) -> &[u8] {
        &self.buf[self.start..]
    }

    /// Buffer until `want` data bytes are available or a hole or the end
    /// comes first.
    pub fn fill(&mut self, want: usize) {
        while self.buf.len() - self.start < want && self.pend == Pend::None {
            if self.start > 0 && (self.start >= CHUNK || self.start * 2 >= self.buf.len()) {
                self.buf.drain(..self.start);
                self.start = 0;
            }
            match self.s.read(&mut self.tmp) {
                Ok(Piece::Data(n)) => self.buf.extend_from_slice(&self.tmp[..n]),
                Ok(Piece::Hole { len, exact }) => {
                    if len == 0 && exact {
                        continue;
                    }
                    self.pend = Pend::Hole { len, exact };
                }
                Ok(Piece::End) => self.pend = Pend::End,
                Err(e) => {
                    self.error = Some(format!("read error: {e}"));
                    self.pend = Pend::End;
                }
            }
        }
    }

    /// Drop `n` buffered bytes.
    pub fn consume(&mut self, n: usize) {
        let n = n.min(self.buf.len() - self.start);
        self.start += n;
        self.pos += n as u64;
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
    }

    /// With no data buffered and a hole next: its remaining length and
    /// whether that is exact.
    pub fn hole(&self) -> Option<(u64, bool)> {
        match self.pend {
            Pend::Hole { len, exact } if self.start == self.buf.len() => Some((len, exact)),
            _ => None,
        }
    }

    /// More data may follow the buffered data contiguously (no hole or end
    /// is pending).
    pub fn more(&self) -> bool {
        self.pend == Pend::None
    }

    /// No data buffered and the stream has ended.
    pub fn at_end(&self) -> bool {
        self.start == self.buf.len() && self.pend == Pend::End
    }

    /// Read the rest of the stream and drop it (so a compression layer
    /// checks its trailers); false if cancelled.
    pub fn drain(&mut self, cancelled: &dyn Fn() -> bool) -> bool {
        loop {
            if cancelled() {
                return false;
            }
            self.consume(self.data().len());
            if self.hole().is_some() {
                self.skip_hole(u64::MAX);
                continue;
            }
            if self.at_end() {
                return true;
            }
            self.fill(CHUNK);
        }
    }

    /// Step over up to `max` bytes of the hole next (all of it when its
    /// length is not exact). Returns the stream bytes stepped over.
    pub fn skip_hole(&mut self, max: u64) -> u64 {
        match self.hole() {
            Some((len, exact)) => {
                let k = if exact { len.min(max) } else { len };
                self.pos += k;
                self.pend = if exact && k < len {
                    Pend::Hole {
                        len: len - k,
                        exact,
                    }
                } else {
                    Pend::None
                };
                k
            }
            None => 0,
        }
    }
}

/// How passing over `n` bytes of a member's data ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Passed {
    /// All `n` bytes passed (some may have been holes of known length).
    Complete,
    /// A hole of unknown length at data offset `at`: alignment is lost.
    LostSync(u64),
    /// The stream ended at data offset `at`.
    Truncated(u64),
    /// The callback asked to stop at data offset `at`.
    Stopped(u64),
}

/// A piece of member data.
pub enum Chunk<'b> {
    /// Bytes at data offset `off`.
    Data(u64, &'b [u8]),
    /// Missing bytes at data offset `off`, `len` long.
    Hole(u64, u64),
    /// Progress: the input position (every few MiB of a long member).
    Tick(u64),
}

/// Pass `n` bytes of the stream to `on`; `on` returns false to stop.
pub fn pass(feed: &mut Feed<'_>, n: u64, on: &mut dyn FnMut(Chunk<'_>) -> bool) -> Passed {
    let mut off = 0u64;
    let mut ticks = 0u32;
    while off < n {
        ticks += 1;
        if ticks.is_multiple_of(64) && !on(Chunk::Tick(feed.src_pos())) {
            return Passed::Stopped(off);
        }
        let want = (n - off).min(CHUNK as u64) as usize;
        feed.fill(want);
        let d = feed.data();
        if !d.is_empty() {
            let k = d.len().min(want);
            let go = on(Chunk::Data(off, &d[..k]));
            feed.consume(k);
            off += k as u64;
            if !go {
                return Passed::Stopped(off);
            }
            continue;
        }
        if let Some((_, exact)) = feed.hole() {
            if exact {
                let k = feed.skip_hole(n - off);
                on(Chunk::Hole(off, k));
                off += k;
                continue;
            }
            feed.skip_hole(u64::MAX);
            on(Chunk::Hole(off, n - off));
            return Passed::LostSync(off);
        }
        on(Chunk::Hole(off, n - off));
        return Passed::Truncated(off);
    }
    Passed::Complete
}

/// Pass a member's stored data to `sink` (when `want`): `chunks` map the
/// stored bytes in order to file offsets (`[(0, size)]` for a plain file).
/// Holes become damage of `m`; when the stream loses sync or ends, the
/// rest of the data is damaged too. Also returns a sink error.
pub(crate) fn member_data(
    feed: &mut Feed<'_>,
    sink: &mut dyn Sink,
    m: &mut Member,
    want: bool,
    chunks: &[(u64, u64)],
    members: u64,
) -> (Passed, Option<String>) {
    let mut err = None;
    let total = feed.total();
    for (ci, &(foff, len)) in chunks.iter().enumerate() {
        let r = pass(feed, len, &mut |c| match c {
            Chunk::Data(o, b) => {
                if want && err.is_none() {
                    if let Err(e) = sink.data(foff + o, b) {
                        err = Some(e);
                        return false;
                    }
                }
                true
            }
            Chunk::Hole(o, l) => {
                m.damage(foff + o, foff + o + l);
                true
            }
            Chunk::Tick(p) => {
                sink.progress(Progress {
                    done: p,
                    total,
                    members,
                });
                !sink.cancelled()
            }
        });
        if r != Passed::Complete {
            for &(f2, l2) in &chunks[ci + 1..] {
                m.damage(f2, f2 + l2);
            }
            return (r, err);
        }
    }
    (Passed::Complete, err)
}

/// Search forward, byte by byte and across holes, for a position where
/// `ok` accepts the bytes that follow (at least `need` of them when the
/// data goes on). Returns true positioned there, false at the end or when
/// cancelled.
pub(crate) fn resync(
    feed: &mut Feed<'_>,
    need: usize,
    ok: &mut dyn FnMut(&[u8]) -> bool,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    loop {
        if cancelled() {
            return false;
        }
        feed.fill(CHUNK + need);
        let d = feed.data();
        let n = d.len();
        let limit = if feed.more() {
            n.saturating_sub(need)
        } else {
            n
        };
        for i in 0..limit {
            if ok(&d[i..]) {
                feed.consume(i);
                return true;
            }
        }
        feed.consume(limit);
        if feed.data().is_empty() {
            if feed.hole().is_some() {
                feed.skip_hole(u64::MAX);
            } else if feed.at_end() {
                return false;
            }
        }
    }
}

/// Step over `n` bytes (padding): like [`pass`] without a callback.
pub fn skip(feed: &mut Feed<'_>, n: u64) -> Passed {
    pass(feed, n, &mut |_| true)
}

/// Read `n` bytes into memory (names, pax records): `None` if any byte is
/// missing; the stream is then positioned as after [`pass`].
pub fn take(feed: &mut Feed<'_>, n: u64) -> (Option<Vec<u8>>, Passed) {
    let mut v = Vec::with_capacity(n.min(1 << 20) as usize);
    let mut ok = true;
    let r = pass(feed, n, &mut |c| {
        match c {
            Chunk::Data(_, b) => v.extend_from_slice(b),
            Chunk::Hole(..) => ok = false,
            Chunk::Tick(_) => {}
        }
        true
    });
    (
        if ok && r == Passed::Complete {
            Some(v)
        } else {
            None
        },
        r,
    )
}
