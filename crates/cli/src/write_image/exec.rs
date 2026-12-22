// SPDX-License-Identifier: GPL-3.0-or-later
//! Writing the image and reading it back.
//!
//! The image is written front to back in aligned chunks, the last one padded
//! with zeros to the next logical block (nothing past that is written), then
//! flushed (`fsync`: the kernel's and the device's caches) and, unless turned
//! off, read back with `O_DIRECT` and compared byte for byte with the image.
//! A stop request is honoured between chunks: what was written is flushed and
//! the outcome says how far it got.
//!
//! Provenance: original code.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::time::Instant;

use serde::Serialize;

use drivesalvage_transport::blockdev::{AlignedBuf, BlockWriter};

/// Bytes per write and per read-back request (a multiple of every logical block
/// size).
pub const CHUNK: usize = 4 << 20;

/// Where the image goes: the block device, or a fake in tests.
pub trait Sink {
    fn logical_block_size(&self) -> u32;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), String>;
    fn flush(&mut self) -> Result<(), String>;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), String>;
}

impl Sink for BlockWriter {
    fn logical_block_size(&self) -> u32 {
        BlockWriter::logical_block_size(self)
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), String> {
        BlockWriter::write_at(self, offset, buf).map_err(|e| e.to_string())
    }
    fn flush(&mut self) -> Result<(), String> {
        BlockWriter::flush(self).map_err(|e| e.to_string())
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
        BlockWriter::read_at(self, offset, buf).map_err(|e| e.to_string())
    }
}

/// Which phase a progress event belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Write,
    Flush,
    Verify,
}

/// A progress report.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ProgressEvent {
    pub phase: Phase,
    pub done_bytes: u64,
    pub total_bytes: u64,
    /// Average rate of this phase so far, bytes per second.
    pub rate_bps: u64,
}

/// The read-back comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verify {
    /// Bytes read back and compared.
    pub compared_bytes: u64,
    /// Logical blocks that differ from the image.
    pub mismatched_blocks: u64,
    /// Byte offset of the first difference.
    pub first_mismatch: Option<u64>,
    /// The whole written range was compared and matched.
    pub ok: bool,
}

/// What happened.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Outcome {
    /// Bytes written (including the padding of the last block), all flushed
    /// when `flushed` is true.
    pub written_bytes: u64,
    pub total_bytes: u64,
    pub flushed: bool,
    /// A stop request ended the run early (writing or verifying).
    pub stopped: bool,
    pub verify: Option<Verify>,
    pub error: Option<String>,
    pub seconds: f64,
}

impl Outcome {
    /// Everything written, flushed and (when asked) verified.
    pub fn complete(&self, verify_wanted: bool) -> bool {
        self.error.is_none()
            && !self.stopped
            && self.flushed
            && self.written_bytes == self.total_bytes
            && (!verify_wanted || self.verify.as_ref().is_some_and(|v| v.ok))
    }
}

fn rate(done: u64, start: Instant) -> u64 {
    let s = start.elapsed().as_secs_f64();
    if s > 0.0 {
        (done as f64 / s) as u64
    } else {
        0
    }
}

/// Fills `buf` with the image bytes at `offset`, zero after the image's end.
fn image_chunk(image: &File, image_len: u64, offset: u64, buf: &mut [u8]) -> Result<(), String> {
    let avail = image_len.saturating_sub(offset).min(buf.len() as u64) as usize;
    image
        .read_exact_at(&mut buf[..avail], offset)
        .map_err(|e| format!("reading the image at byte {offset}: {e}"))?;
    buf[avail..].fill(0);
    Ok(())
}

/// Writes `image` (`image_len` bytes) to `sink` from byte 0, then verifies.
/// `stop` is polled between chunks; `progress` gets one event per chunk.
pub fn execute(
    image: &File,
    image_len: u64,
    sink: &mut dyn Sink,
    verify: bool,
    stop: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(ProgressEvent),
) -> Outcome {
    let t0 = Instant::now();
    let lbs = u64::from(sink.logical_block_size().max(1));
    let total = image_len.div_ceil(lbs) * lbs;
    let mut out = Outcome {
        written_bytes: 0,
        total_bytes: total,
        flushed: false,
        stopped: false,
        verify: None,
        error: None,
        seconds: 0.0,
    };
    let mut buf = AlignedBuf::new(CHUNK);
    let start = Instant::now();
    while out.written_bytes < total {
        if stop() {
            out.stopped = true;
            break;
        }
        let off = out.written_bytes;
        let n = (total - off).min(CHUNK as u64) as usize;
        let chunk = &mut buf.as_mut_slice()[..n];
        if let Err(e) = image_chunk(image, image_len, off, chunk) {
            out.error = Some(e);
            break;
        }
        if let Err(e) = sink.write_at(off, &buf.as_slice()[..n]) {
            out.error = Some(format!("writing at byte {off}: {e}"));
            break;
        }
        out.written_bytes += n as u64;
        progress(ProgressEvent {
            phase: Phase::Write,
            done_bytes: out.written_bytes,
            total_bytes: total,
            rate_bps: rate(out.written_bytes, start),
        });
    }
    // Flush whatever was written, on every path.
    progress(ProgressEvent {
        phase: Phase::Flush,
        done_bytes: out.written_bytes,
        total_bytes: total,
        rate_bps: 0,
    });
    match sink.flush() {
        Ok(()) => out.flushed = true,
        Err(e) => {
            let msg = format!("flushing the written data: {e}");
            out.error = Some(match out.error.take() {
                Some(prev) => format!("{prev}; {msg}"),
                None => msg,
            });
        }
    }
    if verify && out.error.is_none() && !out.stopped {
        let v = read_back(image, image_len, total, sink, stop, progress, &mut out);
        out.verify = Some(v);
    }
    out.seconds = t0.elapsed().as_secs_f64();
    out
}

fn read_back(
    image: &File,
    image_len: u64,
    total: u64,
    sink: &mut dyn Sink,
    stop: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(ProgressEvent),
    out: &mut Outcome,
) -> Verify {
    let lbs = u64::from(sink.logical_block_size().max(1));
    let mut v = Verify {
        compared_bytes: 0,
        mismatched_blocks: 0,
        first_mismatch: None,
        ok: false,
    };
    let mut disk = AlignedBuf::new(CHUNK);
    let mut want = vec![0u8; CHUNK];
    let start = Instant::now();
    while v.compared_bytes < total {
        if stop() {
            out.stopped = true;
            return v;
        }
        let off = v.compared_bytes;
        let n = (total - off).min(CHUNK as u64) as usize;
        if let Err(e) = image_chunk(image, image_len, off, &mut want[..n]) {
            out.error = Some(e);
            return v;
        }
        if let Err(e) = sink.read_at(off, &mut disk.as_mut_slice()[..n]) {
            out.error = Some(format!("reading back at byte {off}: {e}"));
            return v;
        }
        let got = &disk.as_slice()[..n];
        if got != &want[..n] {
            for (i, (g, w)) in got
                .chunks(lbs as usize)
                .zip(want[..n].chunks(lbs as usize))
                .enumerate()
            {
                if g != w {
                    v.mismatched_blocks += 1;
                    if v.first_mismatch.is_none() {
                        let p = g.iter().zip(w).position(|(a, b)| a != b).unwrap_or(0);
                        v.first_mismatch = Some(off + i as u64 * lbs + p as u64);
                    }
                }
            }
        }
        v.compared_bytes += n as u64;
        progress(ProgressEvent {
            phase: Phase::Verify,
            done_bytes: v.compared_bytes,
            total_bytes: total,
            rate_bps: rate(v.compared_bytes, start),
        });
    }
    v.ok = v.mismatched_blocks == 0;
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::cell::Cell;

    /// An in-memory disk.
    struct Mem {
        data: Vec<u8>,
        lbs: u32,
        writes: Vec<(u64, usize)>,
        flushes: usize,
        fail_write_at: Option<u64>,
        corrupt: Option<u64>,
    }

    impl Mem {
        fn new(size: usize, lbs: u32) -> Mem {
            Mem {
                data: vec![0xEE; size],
                lbs,
                writes: Vec::new(),
                flushes: 0,
                fail_write_at: None,
                corrupt: None,
            }
        }
    }

    impl Sink for Mem {
        fn logical_block_size(&self) -> u32 {
            self.lbs
        }
        fn write_at(&mut self, off: u64, buf: &[u8]) -> Result<(), String> {
            assert_eq!(off % u64::from(self.lbs), 0);
            assert_eq!(buf.len() % self.lbs as usize, 0);
            assert_eq!(buf.as_ptr() as usize % 4096, 0, "aligned for O_DIRECT");
            if self.fail_write_at == Some(off) {
                return Err("Input/output error".into());
            }
            let o = off as usize;
            self.data[o..o + buf.len()].copy_from_slice(buf);
            if let Some(c) = self.corrupt {
                if (off..off + buf.len() as u64).contains(&c) {
                    self.data[c as usize] ^= 0x55;
                }
            }
            self.writes.push((off, buf.len()));
            Ok(())
        }
        fn flush(&mut self) -> Result<(), String> {
            self.flushes += 1;
            Ok(())
        }
        fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
            let o = off as usize;
            buf.copy_from_slice(&self.data[o..o + buf.len()]);
            Ok(())
        }
    }

    fn image(t: &TempDir, len: usize) -> (File, Vec<u8>) {
        let data: Vec<u8> = (0..len).map(|i| (i * 7 + i / 513) as u8).collect();
        let p = t.join("img");
        std::fs::write(&p, &data).unwrap();
        (File::open(&p).unwrap(), data)
    }

    #[test]
    fn writes_pads_flushes_and_verifies() {
        let t = TempDir::new("wi-exec");
        let len = CHUNK + 1000;
        let (f, data) = image(&t, len);
        let mut m = Mem::new(16 << 20, 512);
        let mut events = Vec::new();
        let o = execute(&f, len as u64, &mut m, true, &|| false, &mut |e| {
            events.push(e)
        });
        assert!(o.complete(true), "{o:?}");
        assert_eq!(o.total_bytes, (CHUNK + 1024) as u64);
        assert_eq!(o.written_bytes, o.total_bytes);
        assert_eq!(&m.data[..len], &data[..]);
        // Padding: zeros to the end of the last block, nothing written after it.
        assert!(m.data[len..CHUNK + 1024].iter().all(|&b| b == 0));
        assert!(m.data[CHUNK + 1024..].iter().all(|&b| b == 0xEE));
        assert_eq!(m.writes, [(0, CHUNK), (CHUNK as u64, 1024)]);
        assert_eq!(m.flushes, 1);
        let v = o.verify.unwrap();
        assert_eq!((v.compared_bytes, v.mismatched_blocks), (o.total_bytes, 0));
        assert!(events.iter().any(|e| e.phase == Phase::Verify));
        assert_eq!(events.last().unwrap().done_bytes, o.total_bytes);
    }

    #[test]
    fn verify_finds_a_bad_block() {
        let t = TempDir::new("wi-exec");
        let (f, _) = image(&t, 8192);
        let mut m = Mem::new(1 << 20, 4096);
        m.corrupt = Some(5000);
        let o = execute(&f, 8192, &mut m, true, &|| false, &mut |_| {});
        let v = o.verify.clone().unwrap();
        assert!(!v.ok);
        assert_eq!(v.mismatched_blocks, 1);
        assert_eq!(v.first_mismatch, Some(5000));
        assert!(!o.complete(true));
        // Without verify the same run counts as complete.
        let mut m = Mem::new(1 << 20, 4096);
        let o = execute(&f, 8192, &mut m, false, &|| false, &mut |_| {});
        assert!(o.complete(false) && o.verify.is_none());
    }

    #[test]
    fn stop_between_chunks_flushes_and_reports() {
        let t = TempDir::new("wi-exec");
        let len = 3 * CHUNK;
        let (f, _) = image(&t, len);
        let mut m = Mem::new(len, 512);
        let calls = Cell::new(0);
        let stop = || {
            calls.set(calls.get() + 1);
            calls.get() > 1
        };
        let o = execute(&f, len as u64, &mut m, true, &stop, &mut |_| {});
        assert!(o.stopped && o.flushed && o.error.is_none());
        assert_eq!(o.written_bytes, CHUNK as u64);
        assert!(o.verify.is_none());
        assert_eq!(m.flushes, 1);
        assert!(!o.complete(true));
    }

    #[test]
    fn write_error_stops_and_still_flushes() {
        let t = TempDir::new("wi-exec");
        let len = 2 * CHUNK;
        let (f, _) = image(&t, len);
        let mut m = Mem::new(len, 512);
        m.fail_write_at = Some(CHUNK as u64);
        let o = execute(&f, len as u64, &mut m, true, &|| false, &mut |_| {});
        assert_eq!(o.written_bytes, CHUNK as u64);
        assert!(o
            .error
            .as_deref()
            .unwrap()
            .contains("writing at byte 4194304"));
        assert!(o.flushed && o.verify.is_none());
    }
}
