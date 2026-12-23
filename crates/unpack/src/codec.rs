// SPDX-License-Identifier: GPL-3.0-or-later
//! bzip2, xz and zstd layers with damage: each stream (bzip2, xz) or frame
//! (zstd) is decoded up to its first hole or corrupt byte; then the input is
//! searched for the next stream or frame magic.
//!
//! A decoder runs on its own thread and hands decoded chunks over a bounded
//! channel, so memory stays bounded and a decoder that fails on hostile
//! input ends only its own stream.
//!
//! Provenance: container layouts from the public format descriptions:
//! RFC 8878 (zstd frames 3.1.1, skippable frames 3.1.2), "The .xz File
//! Format" 1.2.1 (stream header and padding, 2.1 and 2.2) and the bzip2
//! stream header (`BZh` + level, then 48-bit block or end-of-stream magic)
//! as described in public format write-ups. Decoding by `ruzstd`, `lzma-rs`
//! and `bzip2` (libbz2-rs-sys). Block-level bzip2 resync (searching the bit
//! stream for the block magic) is not done.

use std::collections::VecDeque;
use std::io::{self, BufRead, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;

use crate::detect::{container_magic, Container};
use crate::input::{Input, Run};
use crate::stream::{Piece, Stream};
use crate::{add_range, Layer, Limits, Range};

/// Reads good input bytes from a position until a hole or the end, and
/// counts what the decoder consumed.
pub struct RunReader {
    input: Input,
    pos: u64,
    buf: Vec<u8>,
    start: usize,
    end: usize,
    consumed: Arc<AtomicU64>,
}

impl RunReader {
    /// From `pos`; `consumed` counts the bytes the decoder used.
    pub fn new(input: Input, pos: u64, consumed: Arc<AtomicU64>) -> Self {
        RunReader {
            input,
            pos,
            buf: vec![0u8; 1 << 16],
            start: 0,
            end: 0,
            consumed,
        }
    }
}

impl Read for RunReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = {
            let b = self.fill_buf()?;
            let n = b.len().min(out.len());
            out[..n].copy_from_slice(&b[..n]);
            n
        };
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for RunReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.start == self.end {
            let n = self.input.read_at(self.pos, &mut self.buf)?;
            self.pos += n as u64;
            self.start = 0;
            self.end = n;
        }
        Ok(&self.buf[self.start..self.end])
    }

    fn consume(&mut self, n: usize) {
        let n = n.min(self.end - self.start);
        self.start += n;
        self.consumed.fetch_add(n as u64, Ordering::Relaxed);
    }
}

enum Msg {
    Data(Vec<u8>),
    End,
    Fail(String),
}

struct ChanWriter {
    tx: SyncSender<Msg>,
    buf: Vec<u8>,
}

impl ChanWriter {
    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let b = std::mem::take(&mut self.buf);
        self.tx
            .send(Msg::Data(b))
            .map_err(|_| io::Error::other("reader gone"))
    }
}

impl Write for ChanWriter {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(b);
        if self.buf.len() >= 1 << 16 {
            self.send()?;
        }
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send()
    }
}

/// Decoded bytes from a decoder thread.
struct ChanReader {
    rx: Receiver<Msg>,
    cur: Vec<u8>,
    at: usize,
    done: bool,
}

impl Read for ChanReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.at < self.cur.len() {
                let n = (self.cur.len() - self.at).min(out.len());
                out[..n].copy_from_slice(&self.cur[self.at..self.at + n]);
                self.at += n;
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            match self.rx.recv() {
                Ok(Msg::Data(v)) => {
                    self.cur = v;
                    self.at = 0;
                }
                Ok(Msg::End) => self.done = true,
                Ok(Msg::Fail(e)) => {
                    self.done = true;
                    return Err(io::Error::other(e));
                }
                Err(_) => {
                    self.done = true;
                    return Err(io::Error::other("the decoder stopped"));
                }
            }
        }
    }
}

/// Decode one stream or frame of `kind` from `r` on a thread.
fn spawn(kind: Container, mut r: RunReader) -> ChanReader {
    let (tx, rx) = sync_channel::<Msg>(4);
    let tx2 = tx.clone();
    let job = move || {
        let mut w = ChanWriter {
            tx,
            buf: Vec::new(),
        };
        let res: Result<(), String> = match kind {
            Container::Bzip2 => {
                let mut d = bzip2::bufread::BzDecoder::new(&mut r);
                io::copy(&mut d, &mut w)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            Container::Zstd => match ruzstd::decoding::StreamingDecoder::new(&mut r) {
                Ok(mut d) => io::copy(&mut d, &mut w)
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            },
            Container::Xz => lzma_rs::xz_decompress(&mut r, &mut w).map_err(|e| format!("{e:?}")),
            _ => Err("not a codec layer".into()),
        };
        // What was decoded before an error is still good: send it first.
        let sent = w.send().map_err(|e| e.to_string());
        let res = res.and(sent);
        let _ = w.tx.send(match res {
            Ok(()) => Msg::End,
            Err(e) => Msg::Fail(e),
        });
    };
    if std::thread::Builder::new()
        .name("unpack-decode".into())
        .spawn(job)
        .is_err()
    {
        let _ = tx2.send(Msg::Fail("cannot start a decoder thread".into()));
    }
    drop(tx2);
    ChanReader {
        rx,
        cur: Vec::new(),
        at: 0,
        done: false,
    }
}

fn magic_len(kind: Container) -> usize {
    match kind {
        Container::Bzip2 => 10,
        Container::Xz => 6,
        _ => 4,
    }
}

fn first_byte(kind: Container) -> u8 {
    match kind {
        Container::Bzip2 => b'B',
        Container::Xz => 0xfd,
        _ => 0x28,
    }
}

/// A zstd skippable frame at the start of `b` (RFC 8878 3.1.2): its length.
fn skippable(b: &[u8]) -> Option<u64> {
    if b.len() >= 8 && b[1..4] == [0x2a, 0x4d, 0x18] && b[0] & 0xf0 == 0x50 {
        Some(8 + u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as u64)
    } else {
        None
    }
}

/// A bzip2, xz or zstd input decoded as a stream with holes.
pub struct CodecStream {
    input: Input,
    kind: Container,
    limits: Limits,
    pos: u64,
    dec: Option<ChanReader>,
    consumed: Arc<AtomicU64>,
    frame_start: u64,
    pending: VecDeque<Piece>,
    done: bool,
    layer: Layer,
}

impl CodecStream {
    /// Decode `input` (a `kind` layer) from its start.
    pub fn new(input: Input, kind: Container, limits: Limits) -> Self {
        CodecStream {
            input,
            kind,
            limits,
            pos: 0,
            dec: None,
            consumed: Arc::new(AtomicU64::new(0)),
            frame_start: 0,
            pending: VecDeque::new(),
            done: false,
            layer: Layer {
                kind: kind.name().into(),
                ..Layer::default()
            },
        }
    }

    fn note(&mut self, s: String) {
        if self.layer.notes.len() < 200 {
            self.layer.notes.push(s);
        }
    }

    fn start(&mut self) -> io::Result<()> {
        let p = self.pos;
        match self.input.run_at(p) {
            Run::End => {
                self.done = true;
                Ok(())
            }
            Run::Hole { len, .. } => {
                self.layer.damaged_members += 1;
                self.note(format!(
                    "input bytes {p}..{} are missing where a stream should start",
                    p + len
                ));
                self.resync(p, p + len, true)
            }
            Run::Data(_) => {
                let h = self.input.read_prefix(p, 16)?;
                if container_magic(&h) == Some(self.kind) {
                    self.consumed = Arc::new(AtomicU64::new(0));
                    let r = RunReader::new(self.input.clone(), p, self.consumed.clone());
                    self.dec = Some(spawn(self.kind, r));
                    self.frame_start = p;
                    self.layer.members += 1;
                    return Ok(());
                }
                if self.kind == Container::Zstd {
                    if let Some(n) = skippable(&h) {
                        self.pos = p + n;
                        return Ok(());
                    }
                }
                if p == 0 {
                    self.layer.damaged_members += 1;
                    self.note("the input does not start with a stream".into());
                    return self.resync(0, 1, true);
                }
                // Padding or trailing bytes after a stream.
                self.resync(p, p, false)
            }
        }
    }

    /// Find the next stream at or after `from`; `damage_at` is where the
    /// skipped stretch starts; `damaged`: decoded data was lost.
    fn resync(&mut self, damage_at: u64, from: u64, damaged: bool) -> io::Result<()> {
        let ml = magic_len(self.kind);
        let fb = first_byte(self.kind);
        let mut p = from;
        let mut zeros_only = true;
        let mut found = None;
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
                    for i in 0..k {
                        let b = chunk[i];
                        if b == fb {
                            let c = p + i as u64;
                            let h = if i + 16 <= k {
                                chunk[i..i + 16].to_vec()
                            } else {
                                self.input.read_prefix(c, 16)?
                            };
                            if h.len() >= ml && container_magic(&h) == Some(self.kind) {
                                found = Some(c);
                                break 'scan;
                            }
                        }
                        if b != 0 {
                            zeros_only = false;
                        }
                    }
                    p += k as u64;
                }
            }
        }
        let end = found.unwrap_or(self.input.len());
        let junk = damaged || !zeros_only;
        if junk && end > damage_at {
            add_range(&mut self.layer.skipped, Range::new(damage_at, end));
        }
        if !damaged && !zeros_only {
            self.note(format!(
                "input bytes {damage_at}..{end} are not {} data (skipped)",
                self.kind.name()
            ));
        }
        if junk {
            self.pending.push_back(Piece::Hole {
                len: 0,
                exact: false,
            });
        }
        match found {
            Some(c) => {
                if damaged {
                    self.note(format!("resynced at the stream at input byte {c}"));
                }
                self.pos = c;
            }
            None => {
                if damaged {
                    self.note("no further stream after the damage".into());
                }
                self.pos = self.input.len();
                self.done = true;
            }
        }
        Ok(())
    }

    fn limit_hit(&mut self) -> bool {
        let l = self.limits;
        let out = self.layer.decoded_bytes;
        let comp = self.layer.compressed_bytes + self.consumed.load(Ordering::Relaxed);
        let why = if out > l.max_decoded {
            Some(format!(
                "decompression stopped at the limit of {} decoded bytes",
                l.max_decoded
            ))
        } else if l.max_ratio > 0 && out > l.ratio_floor && out / comp.max(1) > l.max_ratio {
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
                self.dec = None;
                self.done = true;
                true
            }
            None => false,
        }
    }
}

impl Stream for CodecStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<Piece> {
        loop {
            if let Some(p) = self.pending.pop_front() {
                return Ok(p);
            }
            if self.done {
                return Ok(Piece::End);
            }
            let Some(d) = self.dec.as_mut() else {
                self.start()?;
                continue;
            };
            match d.read(buf) {
                Ok(0) => {
                    let used = self.consumed.load(Ordering::Relaxed);
                    self.layer.compressed_bytes += used;
                    self.pos = self.frame_start + used;
                    self.dec = None;
                }
                Ok(n) => {
                    self.layer.decoded_bytes += n as u64;
                    if self.limit_hit() {
                        self.pending.push_back(Piece::End);
                    }
                    return Ok(Piece::Data(n));
                }
                Err(e) => {
                    self.dec = None;
                    let used = self.consumed.load(Ordering::Relaxed);
                    self.layer.compressed_bytes += used;
                    self.layer.damaged_members += 1;
                    let at = self.frame_start + used;
                    let fs = self.frame_start;
                    self.note(format!(
                        "stream at input byte {fs}: damaged near input byte {at} ({e})"
                    ));
                    let from = match self.input.run_at(at) {
                        Run::Hole { len, .. } => at + len,
                        _ => at.saturating_sub(1 << 20).max(fs + 1),
                    };
                    self.resync(at, from, true)?;
                }
            }
        }
    }

    fn src_pos(&self) -> u64 {
        if self.dec.is_some() {
            self.frame_start + self.consumed.load(Ordering::Relaxed)
        } else {
            self.pos
        }
    }

    fn layer(&self) -> Layer {
        self.layer.clone()
    }
}
