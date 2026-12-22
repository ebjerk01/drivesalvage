// SPDX-License-Identifier: GPL-3.0-or-later
//! FLAC encoder and decoder for CD audio (RFC 9639).
//!
//! Provenance: written from RFC 9639 ("Free Lossless Audio Codec", IETF,
//! 2024) only; no other implementation's source was read. Checked against the
//! `flac` command-line tool as a black-box oracle (files written here pass
//! `flac -t` and decode bit-exactly with `flac -d`; files written by `flac`
//! decode bit-exactly here). The RFC's appendix D example streams are unit
//! tests.
//!
//! Encoder: fixed format (44100 Hz, 2 channels, 16 bits), fixed block size
//! stream with 4096-sample blocks. Per frame it tries independent, left/side,
//! side/right and mid/side stereo; per subframe CONSTANT, VERBATIM, FIXED
//! orders 0-4 and LPC orders 1-12 (Levinson-Durbin on a Tukey-windowed
//! autocorrelation, 14-bit quantized coefficients), with partitioned Rice
//! coding (partition order 0-8, 4- or 5-bit parameters, escaped all-zero
//! partitions) and wasted-bits detection, keeping the smallest.
//!
//! Decoder: everything RFC 9639 allows for 16-bit mono/stereo streams (all
//! subframe types, Rice/Rice2/escaped partitions, wasted bits, all stereo
//! modes, fixed and variable block size streams, every block size and sample
//! rate coding). Hostile input yields [`FlacError`], never a panic, hang or
//! unbounded allocation: frame buffers are bounded by the 16-bit block size,
//! metadata blocks by their 24-bit length, Vorbis comment counts are capped.

use crate::md5::Md5;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};

/// Encoder block size (samples per channel per frame).
const BLOCK_SIZE: usize = 4096;
/// Size of the PADDING block the encoder leaves for later tag edits.
const PADDING_LEN: usize = 4096;
const SAMPLE_RATE: u32 = 44_100;
const MAX_LPC_ORDER: usize = 12;
const LPC_PRECISION: u32 = 14;
const MAX_PARTITION_ORDER: u32 = 8;
/// STREAMINFO stores the total sample count in 36 bits.
const MAX_TOTAL_SAMPLES: u64 = (1 << 36) - 1;
/// Metadata block lengths are 24-bit.
const MAX_METADATA_LEN: usize = (1 << 24) - 1;
/// Decoder caps for hostile input.
const MAX_TAGS: usize = 65_536;
const MAX_METADATA_BLOCKS: usize = 4096;
/// Marks an escaped all-zero partition in a [`RicePlan`].
const ESCAPE_ZERO: u8 = 0xFF;

// ---------------------------------------------------------------------------
// CRCs (RFC 9639 sections 9.1.8 and 9.3)
// ---------------------------------------------------------------------------

const fn make_crc8_table() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x80 != 0 {
                (c << 1) ^ 0x07
            } else {
                c << 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

const fn make_crc16_table() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000 != 0 {
                (c << 1) ^ 0x8005
            } else {
                c << 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

/// CRC-8, polynomial x^8 + x^2 + x + 1, initial value 0.
static CRC8_TABLE: [u8; 256] = make_crc8_table();
/// CRC-16, polynomial x^16 + x^15 + x^2 + 1, initial value 0.
static CRC16_TABLE: [u16; 256] = make_crc16_table();

fn crc8_byte(crc: u8, b: u8) -> u8 {
    CRC8_TABLE[(crc ^ b) as usize]
}

fn crc16_byte(crc: u16, b: u8) -> u16 {
    (crc << 8) ^ CRC16_TABLE[((crc >> 8) as u8 ^ b) as usize]
}

fn crc8(data: &[u8]) -> u8 {
    data.iter().fold(0, |c, &b| crc8_byte(c, b))
}

fn crc16(data: &[u8]) -> u16 {
    data.iter().fold(0, |c, &b| crc16_byte(c, b))
}

fn mask(n: u32) -> u64 {
    if n >= 64 {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

/// Folds a signed residual into the unsigned Rice domain (zigzag).
fn zigzag(r: i64) -> u64 {
    ((r << 1) ^ (r >> 63)) as u64
}

// ---------------------------------------------------------------------------
// Bit writer
// ---------------------------------------------------------------------------

#[derive(Default)]
struct BitWriter {
    buf: Vec<u8>,
    acc: u64,
    nacc: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self::default()
    }

    fn bit_len(&self) -> u64 {
        self.buf.len() as u64 * 8 + u64::from(self.nacc)
    }

    /// Appends the low `n` (<= 32) bits of `v`, most significant first.
    fn put(&mut self, v: u64, n: u32) {
        debug_assert!(n <= 32);
        if n == 0 {
            return;
        }
        self.acc = (self.acc << n) | (v & mask(n));
        self.nacc += n;
        while self.nacc >= 8 {
            self.nacc -= 8;
            self.buf.push((self.acc >> self.nacc) as u8);
        }
        self.acc &= mask(self.nacc);
    }

    fn put_signed(&mut self, v: i64, n: u32) {
        self.put(v as u64, n);
    }

    /// `q` zero bits followed by a one bit.
    fn put_unary(&mut self, mut q: u64) {
        while q >= 32 {
            self.put(0, 32);
            q -= 32;
        }
        self.put(1, q as u32 + 1);
    }

    fn put_rice(&mut self, u: u64, param: u32) {
        let q = u >> param;
        if q + 1 + u64::from(param) <= 32 {
            self.put((1 << param) | (u & mask(param)), q as u32 + 1 + param);
        } else {
            self.put_unary(q);
            self.put(u & mask(param), param);
        }
    }

    fn align(&mut self) {
        if self.nacc > 0 {
            self.put(0, 8 - self.nacc);
        }
    }

    fn append(&mut self, other: &BitWriter) {
        if self.nacc == 0 {
            self.buf.extend_from_slice(&other.buf);
        } else {
            for &b in &other.buf {
                self.put(u64::from(b), 8);
            }
        }
        self.put(other.acc, other.nacc);
    }
}

// ---------------------------------------------------------------------------
// Encoder
// ---------------------------------------------------------------------------

/// Streaming FLAC encoder for CD audio (44100 Hz, stereo, 16-bit).
pub struct Encoder<W: Write + Seek> {
    w: W,
    /// Position of the "fLaC" signature.
    base: u64,
    /// Position just past the last byte written.
    end: u64,
    pending: Vec<u8>,
    md5: Md5,
    total_samples: u64,
    frame_number: u64,
    min_frame: u32,
    max_frame: u32,
    window: Vec<f64>,
}

fn invalid_input(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

impl<W: Write + Seek> Encoder<W> {
    /// Writes "fLaC", STREAMINFO (patched in [`Encoder::finish`]), a
    /// VORBIS_COMMENT block with `vendor` and `tags` (KEY=value, UTF-8), and a
    /// 4096-byte PADDING block (last). Format fixed: 44100 Hz, 2 channels,
    /// 16 bits, block size 4096 samples.
    ///
    /// Tag keys must be non-empty printable ASCII (0x20-0x7D) without '=';
    /// otherwise, or if the comment block would exceed 16 MiB, an
    /// `InvalidInput` error is returned.
    pub fn new(mut w: W, vendor: &str, tags: &[(String, String)]) -> io::Result<Self> {
        let base = w.stream_position()?;
        let comment = vorbis_comment(vendor, tags)?;
        let mut head = Vec::with_capacity(4 + 4 + 34 + 4 + comment.len() + 4 + PADDING_LEN);
        head.extend_from_slice(b"fLaC");
        head.extend_from_slice(&block_header(false, 0, 34));
        head.extend_from_slice(&streaminfo_bytes(
            BLOCK_SIZE as u16,
            BLOCK_SIZE as u16,
            0,
            0,
            0,
            [0; 16],
        ));
        head.extend_from_slice(&block_header(false, 4, comment.len()));
        head.extend_from_slice(&comment);
        head.extend_from_slice(&block_header(true, 1, PADDING_LEN));
        head.resize(head.len() + PADDING_LEN, 0);
        w.write_all(&head)?;
        Ok(Encoder {
            w,
            base,
            end: base + head.len() as u64,
            pending: Vec::with_capacity(BLOCK_SIZE * 4),
            md5: Md5::new(),
            total_samples: 0,
            frame_number: 0,
            min_frame: 0,
            max_frame: 0,
            window: tukey_window(BLOCK_SIZE),
        })
    }

    /// Interleaved 16-bit little-endian stereo PCM (CD-DA byte order, L then
    /// R), any length that is a multiple of 4 bytes; buffered internally
    /// across calls.
    pub fn write_pcm(&mut self, le: &[u8]) -> io::Result<()> {
        if le.len() & 3 != 0 {
            return Err(invalid_input(
                "PCM length is not a multiple of 4 bytes (16-bit stereo)",
            ));
        }
        let total = self
            .total_samples
            .checked_add((le.len() / 4) as u64)
            .filter(|&t| t <= MAX_TOTAL_SAMPLES)
            .ok_or_else(|| invalid_input("too many samples for one FLAC stream"))?;
        self.total_samples = total;
        self.md5.update(le);

        let frame_bytes = BLOCK_SIZE * 4;
        let mut data = le;
        if !self.pending.is_empty() {
            let take = (frame_bytes - self.pending.len()).min(data.len());
            self.pending.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.pending.len() == frame_bytes {
                let block = std::mem::take(&mut self.pending);
                let res = self.encode_block(&block);
                self.pending = block;
                self.pending.clear();
                res?;
            }
        }
        while data.len() >= frame_bytes {
            self.encode_block(&data[..frame_bytes])?;
            data = &data[frame_bytes..];
        }
        self.pending.extend_from_slice(data);
        Ok(())
    }

    /// Encodes the last (short) block, seeks back and patches STREAMINFO
    /// (block sizes, frame sizes, total samples, MD5 of the PCM), and returns
    /// the writer positioned at the end of the stream.
    pub fn finish(mut self) -> io::Result<W> {
        if !self.pending.is_empty() {
            let block = std::mem::take(&mut self.pending);
            self.encode_block(&block)?;
        }
        let info = streaminfo_bytes(
            BLOCK_SIZE as u16,
            BLOCK_SIZE as u16,
            self.min_frame,
            self.max_frame,
            self.total_samples,
            self.md5.finalize(),
        );
        self.w.seek(SeekFrom::Start(self.base + 8))?;
        self.w.write_all(&info)?;
        self.w.seek(SeekFrom::Start(self.end))?;
        self.w.flush()?;
        Ok(self.w)
    }

    fn encode_block(&mut self, pcm: &[u8]) -> io::Result<()> {
        let frame = encode_frame(pcm, self.frame_number, false, &self.window);
        self.w.write_all(&frame)?;
        let size = frame.len() as u32;
        if self.frame_number == 0 {
            self.min_frame = size;
            self.max_frame = size;
        } else {
            self.min_frame = self.min_frame.min(size);
            self.max_frame = self.max_frame.max(size);
        }
        self.frame_number += 1;
        self.end += frame.len() as u64;
        Ok(())
    }
}

fn block_header(last: bool, kind: u8, len: usize) -> [u8; 4] {
    debug_assert!(len <= MAX_METADATA_LEN);
    let l = (len as u32).to_be_bytes();
    [(u8::from(last) << 7) | kind, l[1], l[2], l[3]]
}

fn streaminfo_bytes(
    min_block: u16,
    max_block: u16,
    min_frame: u32,
    max_frame: u32,
    total: u64,
    md5: [u8; 16],
) -> [u8; 34] {
    let mut s = [0u8; 34];
    s[0..2].copy_from_slice(&min_block.to_be_bytes());
    s[2..4].copy_from_slice(&max_block.to_be_bytes());
    s[4..7].copy_from_slice(&min_frame.min(0xFF_FFFF).to_be_bytes()[1..]);
    s[7..10].copy_from_slice(&max_frame.min(0xFF_FFFF).to_be_bytes()[1..]);
    // 20 bits sample rate, 3 bits channels-1, 5 bits bits-1, 36 bits total.
    let packed = (u64::from(SAMPLE_RATE) << 44) | (1 << 41) | (15 << 36) | total;
    s[10..18].copy_from_slice(&packed.to_be_bytes());
    s[18..34].copy_from_slice(&md5);
    s
}

fn vorbis_comment(vendor: &str, tags: &[(String, String)]) -> io::Result<Vec<u8>> {
    fn push_str(out: &mut Vec<u8>, s: &[u8]) -> io::Result<()> {
        let len = u32::try_from(s.len()).map_err(|_| invalid_input("tag too long"))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(s);
        Ok(())
    }
    let mut out = Vec::new();
    push_str(&mut out, vendor.as_bytes())?;
    let count = u32::try_from(tags.len()).map_err(|_| invalid_input("too many tags"))?;
    out.extend_from_slice(&count.to_le_bytes());
    for (key, value) in tags {
        let key_ok =
            !key.is_empty() && key.bytes().all(|b| (0x20..=0x7D).contains(&b) && b != b'=');
        if !key_ok {
            return Err(invalid_input(
                "tag key must be non-empty printable ASCII without '='",
            ));
        }
        let mut entry = Vec::with_capacity(key.len() + 1 + value.len());
        entry.extend_from_slice(key.as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(value.as_bytes());
        push_str(&mut out, &entry)?;
        if out.len() > MAX_METADATA_LEN {
            return Err(invalid_input("Vorbis comment block exceeds 16 MiB"));
        }
    }
    if out.len() > MAX_METADATA_LEN {
        return Err(invalid_input("Vorbis comment block exceeds 16 MiB"));
    }
    Ok(out)
}

/// Tukey window (alpha 0.5) for LPC analysis.
fn tukey_window(n: usize) -> Vec<f64> {
    use std::f64::consts::PI;
    if n < 2 {
        return vec![1.0; n];
    }
    let last = (n - 1) as f64;
    let m = 0.25 * last;
    (0..n)
        .map(|i| {
            let x = i as f64;
            if x < m {
                0.5 - 0.5 * (PI * x / m).cos()
            } else if x > last - m {
                0.5 - 0.5 * (PI * (last - x) / m).cos()
            } else {
                1.0
            }
        })
        .collect()
}

fn block_size_code(n: usize) -> (u64, Option<(u64, u32)>) {
    match n {
        192 => (1, None),
        576 => (2, None),
        1152 => (3, None),
        2304 => (4, None),
        4608 => (5, None),
        256 => (8, None),
        512 => (9, None),
        1024 => (10, None),
        2048 => (11, None),
        4096 => (12, None),
        8192 => (13, None),
        16384 => (14, None),
        32768 => (15, None),
        _ if n <= 256 => (6, Some((n as u64 - 1, 8))),
        _ => (7, Some((n as u64 - 1, 16))),
    }
}

/// UTF-8-like coded number (RFC 9639 section 9.1.5), up to 36 bits.
fn put_coded_number(w: &mut BitWriter, v: u64) {
    if v < 0x80 {
        w.put(v, 8);
        return;
    }
    let bytes: u32 = if v < 0x800 {
        2
    } else if v < 0x1_0000 {
        3
    } else if v < 0x20_0000 {
        4
    } else if v < 0x400_0000 {
        5
    } else if v < 0x8000_0000 {
        6
    } else {
        7
    };
    let cont = bytes - 1;
    let lead = (0xFF00u64 >> bytes) & 0xFF;
    w.put(lead | (v >> (6 * cont)), 8);
    for i in (0..cont).rev() {
        w.put(0x80 | ((v >> (6 * i)) & 0x3F), 8);
    }
}

/// Encodes one frame of interleaved 16-bit LE stereo PCM (1..=65535
/// samples). `number` is the frame number (fixed block size stream) or the
/// first sample number (`variable`).
fn encode_frame(pcm: &[u8], number: u64, variable: bool, window: &[f64]) -> Vec<u8> {
    let n = pcm.len() / 4;
    debug_assert!((1..=65535).contains(&n));
    let mut left = Vec::with_capacity(n);
    let mut right = Vec::with_capacity(n);
    for c in pcm.as_chunks::<4>().0 {
        left.push(i32::from(i16::from_le_bytes([c[0], c[1]])));
        right.push(i32::from(i16::from_le_bytes([c[2], c[3]])));
    }
    let mid: Vec<i32> = left
        .iter()
        .zip(&right)
        .map(|(&l, &r)| (l + r) >> 1)
        .collect();
    let side: Vec<i32> = left.iter().zip(&right).map(|(&l, &r)| l - r).collect();

    let own_window;
    let window = if window.len() == n {
        window
    } else {
        own_window = tukey_window(n);
        &own_window
    };
    let sl = encode_subframe(&left, 16, window);
    let sr = encode_subframe(&right, 16, window);
    let sm = encode_subframe(&mid, 16, window);
    let ss = encode_subframe(&side, 17, window);
    let options = [
        (1u64, &sl, &sr),
        (8, &sl, &ss),
        (9, &ss, &sr),
        (10, &sm, &ss),
    ];
    let mut best = options[0];
    for opt in &options[1..] {
        if opt.1.bit_len() + opt.2.bit_len() < best.1.bit_len() + best.2.bit_len() {
            best = *opt;
        }
    }
    let (channels, first, second) = best;

    let mut w = BitWriter::new();
    w.put(if variable { 0xFFF9 } else { 0xFFF8 }, 16);
    let (bs_code, uncommon) = block_size_code(n);
    w.put(bs_code, 4);
    w.put(9, 4); // 44.1 kHz
    w.put(channels, 4);
    w.put(4, 3); // 16 bits per sample
    w.put(0, 1);
    put_coded_number(&mut w, number);
    if let Some((v, bits)) = uncommon {
        w.put(v, bits);
    }
    let crc = crc8(&w.buf);
    w.put(u64::from(crc), 8);
    w.append(first);
    w.append(second);
    w.align();
    let crc = crc16(&w.buf);
    w.put(u64::from(crc), 16);
    w.buf
}

fn put_subframe_header(w: &mut BitWriter, kind: u64, wasted: u32) {
    w.put(0, 1);
    w.put(kind, 6);
    if wasted > 0 {
        w.put(1, 1);
        w.put_unary(u64::from(wasted - 1));
    } else {
        w.put(0, 1);
    }
}

/// Partitioned Rice coding choice for one residual.
struct RicePlan {
    order: u32,
    /// Rice parameter per partition, or [`ESCAPE_ZERO`].
    params: Vec<u8>,
    rice2: bool,
}

enum Predictor {
    Fixed(usize),
    Lpc { coefs: Vec<i32>, shift: u32 },
}

struct Candidate {
    bits: u64,
    predictor: Predictor,
    residual: Vec<i64>,
    plan: RicePlan,
}

/// Encodes one channel of a block (`bps` is 16, or 17 for a side channel).
fn encode_subframe(x: &[i32], bps: u32, window: &[f64]) -> BitWriter {
    let n = x.len();
    let mut w = BitWriter::new();
    let first = x[0];
    if x.iter().all(|&v| v == first) {
        put_subframe_header(&mut w, 0, 0);
        w.put_signed(i64::from(first), bps);
        return w;
    }
    let or = x.iter().fold(0i32, |a, &v| a | v);
    let wasted = or.trailing_zeros().min(bps - 1);
    let ebps = bps - wasted;
    let s: Vec<i64> = x.iter().map(|&v| i64::from(v >> wasted)).collect();
    let header_bits = 8 + u64::from(wasted);
    let verbatim_bits = header_bits + n as u64 * u64::from(ebps);

    let mut best: Option<Candidate> = None;
    let mut consider = |c: Candidate| match &best {
        Some(b) if b.bits <= c.bits => {}
        _ => best = Some(c),
    };

    for order in 0..=4usize.min(n - 1) {
        let residual = fixed_residual(&s, order);
        let (rbits, plan) = plan_rice(&residual, n, order);
        consider(Candidate {
            bits: header_bits + order as u64 * u64::from(ebps) + rbits,
            predictor: Predictor::Fixed(order),
            residual,
            plan,
        });
    }

    let max_order = MAX_LPC_ORDER.min(n - 1);
    if n >= 32 && max_order >= 1 {
        for a in lpc_coefficients(&s, window, max_order) {
            let order = a.len();
            let Some((coefs, shift)) = quantize(&a, LPC_PRECISION) else {
                continue;
            };
            let Some(residual) = lpc_residual(&s, &coefs, shift) else {
                continue;
            };
            let (rbits, plan) = plan_rice(&residual, n, order);
            consider(Candidate {
                bits: header_bits + order as u64 * u64::from(ebps + LPC_PRECISION) + 9 + rbits,
                predictor: Predictor::Lpc { coefs, shift },
                residual,
                plan,
            });
        }
    }

    if let Some(c) = best {
        if c.bits < verbatim_bits {
            match &c.predictor {
                Predictor::Fixed(order) => {
                    put_subframe_header(&mut w, 8 + *order as u64, wasted);
                    for &v in &s[..*order] {
                        w.put_signed(v, ebps);
                    }
                    write_residual(&mut w, &c.residual, n, *order, &c.plan);
                }
                Predictor::Lpc { coefs, shift } => {
                    let order = coefs.len();
                    put_subframe_header(&mut w, 31 + order as u64, wasted);
                    for &v in &s[..order] {
                        w.put_signed(v, ebps);
                    }
                    w.put(u64::from(LPC_PRECISION - 1), 4);
                    w.put(u64::from(*shift), 5);
                    for &q in coefs {
                        w.put_signed(i64::from(q), LPC_PRECISION);
                    }
                    write_residual(&mut w, &c.residual, n, order, &c.plan);
                }
            }
            if w.bit_len() < verbatim_bits {
                return w;
            }
            w = BitWriter::new();
        }
    }
    put_subframe_header(&mut w, 1, wasted);
    for &v in &s {
        w.put_signed(v, ebps);
    }
    w
}

fn fixed_residual(s: &[i64], order: usize) -> Vec<i64> {
    (order..s.len())
        .map(|i| {
            let pred = match order {
                0 => 0,
                1 => s[i - 1],
                2 => 2 * s[i - 1] - s[i - 2],
                3 => 3 * s[i - 1] - 3 * s[i - 2] + s[i - 3],
                _ => 4 * s[i - 1] - 6 * s[i - 2] + 4 * s[i - 3] - s[i - 4],
            };
            s[i] - pred
        })
        .collect()
}

/// Windowed autocorrelation + Levinson-Durbin; returns the predictor
/// coefficients for orders 1..=max_order (coefficient j multiplies the sample
/// j+1 positions back).
fn lpc_coefficients(s: &[i64], window: &[f64], max_order: usize) -> Vec<Vec<f64>> {
    let xw: Vec<f64> = s.iter().zip(window).map(|(&v, &w)| v as f64 * w).collect();
    let mut r = vec![0.0f64; max_order + 1];
    for (lag, rl) in r.iter_mut().enumerate() {
        *rl = xw[lag..].iter().zip(&xw).map(|(a, b)| a * b).sum();
    }
    let mut out = Vec::new();
    if r[0] <= 0.0 || !r[0].is_finite() {
        return out;
    }
    // Tiny lag-0 bias for numerical robustness on near-singular input.
    r[0] *= 1.0 + 1e-9;
    let mut a: Vec<f64> = Vec::with_capacity(max_order);
    let mut err = r[0];
    for i in 0..max_order {
        // a[j] is the coefficient for lag j + 1.
        let acc = r[i + 1]
            - a.iter()
                .zip(r[1..=i].iter().rev())
                .map(|(x, y)| x * y)
                .sum::<f64>();
        let k = acc / err;
        if !k.is_finite() {
            break;
        }
        let next: Vec<f64> = a
            .iter()
            .zip(a.iter().rev())
            .map(|(&x, &y)| x - k * y)
            .chain(std::iter::once(k))
            .collect();
        a = next;
        out.push(a.clone());
        err *= 1.0 - k * k;
        if err.is_nan() || err <= 0.0 {
            break;
        }
    }
    out
}

/// Quantizes coefficients to `precision`-bit signed integers with a
/// non-negative shift of at most 15.
fn quantize(a: &[f64], precision: u32) -> Option<(Vec<i32>, u32)> {
    let cmax = a.iter().fold(0.0f64, |m, &c| m.max(c.abs()));
    if cmax <= 0.0 || !cmax.is_finite() {
        return None;
    }
    // Smallest l with cmax < 2^l.
    let l = cmax.log2().floor() as i32 + 1;
    let shift = (precision as i32 - 1 - l).min(15);
    if shift < 0 {
        return None;
    }
    let lim = 1i64 << (precision - 1);
    let scale = f64::from(1u32 << shift);
    let mut carry = 0.0;
    let q: Vec<i32> = a
        .iter()
        .map(|&c| {
            let v = c * scale + carry;
            let qi = (v.round() as i64).clamp(-lim, lim - 1);
            carry = v - qi as f64;
            qi as i32
        })
        .collect();
    if q.iter().all(|&c| c == 0) {
        return None;
    }
    Some((q, shift as u32))
}

/// LPC residual; `None` if any residual falls outside the RFC's 32-bit limit.
fn lpc_residual(s: &[i64], coefs: &[i32], shift: u32) -> Option<Vec<i64>> {
    let order = coefs.len();
    let mut out = Vec::with_capacity(s.len() - order);
    for i in order..s.len() {
        let sum: i64 = coefs
            .iter()
            .zip(s[i - order..i].iter().rev())
            .map(|(&c, &v)| i64::from(c) * v)
            .sum();
        let r = s[i] - (sum >> shift);
        if r.unsigned_abs() >= 1 << 31 {
            return None;
        }
        out.push(r);
    }
    Some(out)
}

/// Estimated cost and parameter for one partition.
fn best_param(sum: u64, count: u64) -> (u64, u8) {
    if count == 0 {
        return (0, 0);
    }
    if sum == 0 {
        // Escape with 0-bit samples costs 5 bits; Rice parameter 0 costs 1 bit
        // per sample.
        return if count > 5 {
            (5, ESCAPE_ZERO)
        } else {
            (count, 0)
        };
    }
    let mean = sum / count;
    let guess = if mean == 0 {
        0
    } else {
        63 - mean.leading_zeros()
    };
    let mut best = (u64::MAX, 0u8);
    for p in guess.saturating_sub(1)..=(guess + 1).min(30) {
        let bits = count * (u64::from(p) + 1) + (sum >> p);
        if bits < best.0 {
            best = (bits, p as u8);
        }
    }
    best
}

/// Chooses the partition order and Rice parameters for `res` (the residual of
/// a block of `n` samples with predictor order `order`). Returns the estimated
/// size in bits including the residual header.
fn plan_rice(res: &[i64], n: usize, order: usize) -> (u64, RicePlan) {
    let mut max_po = 0u32;
    while max_po < MAX_PARTITION_ORDER {
        let next = max_po + 1;
        if n & ((1 << next) - 1) != 0 || (n >> next) <= order {
            break;
        }
        max_po = next;
    }
    let parts = 1usize << max_po;
    let plen = n >> max_po;
    let mut sums = Vec::with_capacity(parts);
    let mut counts = Vec::with_capacity(parts);
    let mut idx = 0;
    for p in 0..parts {
        let cnt = if p == 0 { plen - order } else { plen };
        sums.push(res[idx..idx + cnt].iter().map(|&r| zigzag(r)).sum::<u64>());
        counts.push(cnt as u64);
        idx += cnt;
    }
    let evaluate = |sums: &[u64], counts: &[u64], order: u32| {
        let mut bits = 0u64;
        let mut params = Vec::with_capacity(sums.len());
        let mut rice2 = false;
        for (&sum, &cnt) in sums.iter().zip(counts) {
            let (b, p) = best_param(sum, cnt);
            bits += b;
            if p != ESCAPE_ZERO && p > 14 {
                rice2 = true;
            }
            params.push(p);
        }
        bits += 6 + sums.len() as u64 * if rice2 { 5 } else { 4 };
        (
            bits,
            RicePlan {
                order,
                params,
                rice2,
            },
        )
    };
    let mut best = evaluate(&sums, &counts, max_po);
    for po in (0..max_po).rev() {
        sums = sums.chunks(2).map(|c| c.iter().sum()).collect();
        counts = counts.chunks(2).map(|c| c.iter().sum()).collect();
        let cand = evaluate(&sums, &counts, po);
        if cand.0 < best.0 {
            best = cand;
        }
    }
    best
}

fn write_residual(w: &mut BitWriter, res: &[i64], n: usize, order: usize, plan: &RicePlan) {
    let pbits = if plan.rice2 { 5 } else { 4 };
    let escape = mask(pbits);
    w.put(u64::from(plan.rice2), 2);
    w.put(u64::from(plan.order), 4);
    let plen = n >> plan.order;
    let mut idx = 0;
    for (k, &p) in plan.params.iter().enumerate() {
        let cnt = if k == 0 { plen - order } else { plen };
        if p == ESCAPE_ZERO {
            w.put(escape, pbits);
            w.put(0, 5);
        } else {
            w.put(u64::from(p), pbits);
            for &r in &res[idx..idx + cnt] {
                w.put_rice(zigzag(r), u32::from(p));
            }
        }
        idx += cnt;
    }
}

// ---------------------------------------------------------------------------
// Decoder
// ---------------------------------------------------------------------------

/// Malformed, unsupported or unreadable FLAC input.
#[derive(Debug)]
pub struct FlacError(pub String);

impl fmt::Display for FlacError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FLAC: {}", self.0)
    }
}

impl std::error::Error for FlacError {}

fn fail<T>(msg: impl Into<String>) -> Result<T, FlacError> {
    Err(FlacError(msg.into()))
}

/// The STREAMINFO metadata block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    pub min_block: u16,
    pub max_block: u16,
    pub sample_rate: u32,
    pub channels: u8,
    pub bits: u8,
    pub total_samples: u64,
    pub md5: [u8; 16],
}

/// Buffered byte source.
struct Source<R> {
    r: R,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
}

impl<R: Read> Source<R> {
    fn new(r: R) -> Self {
        Source {
            r,
            buf: vec![0; 1 << 16],
            pos: 0,
            len: 0,
        }
    }

    /// Ensures at least one buffered byte; `false` at end of input.
    fn fill(&mut self) -> Result<bool, FlacError> {
        while self.pos >= self.len {
            match self.r.read(&mut self.buf) {
                Ok(0) => return Ok(false),
                Ok(k) => {
                    self.pos = 0;
                    self.len = k.min(self.buf.len());
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return fail(format!("read error: {e}")),
            }
        }
        Ok(true)
    }

    fn byte(&mut self) -> Result<Option<u8>, FlacError> {
        if !self.fill()? {
            return Ok(None);
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(Some(b))
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), FlacError> {
        let mut done = 0;
        while done < out.len() {
            if !self.fill()? {
                return fail("unexpected end of stream");
            }
            let k = (self.len - self.pos).min(out.len() - done);
            out[done..done + k].copy_from_slice(&self.buf[self.pos..self.pos + k]);
            self.pos += k;
            done += k;
        }
        Ok(())
    }

    /// Reads `n` bytes, growing the buffer only as data actually arrives.
    fn read_vec(&mut self, n: usize) -> Result<Vec<u8>, FlacError> {
        let mut v = Vec::with_capacity(n.min(1 << 16));
        while v.len() < n {
            if !self.fill()? {
                return fail("unexpected end of stream in metadata");
            }
            let k = (self.len - self.pos).min(n - v.len());
            v.extend_from_slice(&self.buf[self.pos..self.pos + k]);
            self.pos += k;
        }
        Ok(v)
    }

    fn skip(&mut self, mut n: u64) -> Result<(), FlacError> {
        while n > 0 {
            if !self.fill()? {
                return fail("unexpected end of stream in metadata");
            }
            let k = ((self.len - self.pos) as u64).min(n);
            self.pos += k as usize;
            n -= k;
        }
        Ok(())
    }
}

/// One decoded frame, before conversion to PCM bytes.
struct RawFrame {
    channels: usize,
    bits: u32,
    block: usize,
    /// Channel-major samples: `samples[ch * block + i]`.
    samples: Vec<i64>,
}

/// Streaming FLAC decoder (16-bit mono/stereo output).
pub struct Decoder<R: Read> {
    src: Source<R>,
    info: StreamInfo,
    vendor: String,
    tags: Vec<(String, String)>,
    md5: Md5,
    decoded: u64,
    // Frame bit reader state.
    cache: u64,
    nbits: u32,
    crc8: u8,
    crc16: u16,
}

impl<R: Read> Decoder<R> {
    /// Reads the signature and all metadata blocks. A leading ID3v2 tag is
    /// skipped.
    pub fn new(r: R) -> Result<Self, FlacError> {
        let mut src = Source::new(r);
        let mut sig = [0u8; 4];
        src.read_exact(&mut sig)?;
        if sig[..3] == *b"ID3" {
            let mut h = [0u8; 6];
            src.read_exact(&mut h)?;
            if h[2..].iter().any(|&b| b & 0x80 != 0) {
                return fail("malformed ID3v2 tag");
            }
            let size = h[2..].iter().fold(0u64, |a, &b| (a << 7) | u64::from(b));
            let footer = if h[1] & 0x10 != 0 { 10 } else { 0 };
            src.skip(size + footer)?;
            src.read_exact(&mut sig)?;
        }
        if sig != *b"fLaC" {
            return fail("not a FLAC stream (missing fLaC signature)");
        }
        let mut info = None;
        let mut vendor = String::new();
        let mut tags = Vec::new();
        let mut blocks = 0usize;
        loop {
            let mut h = [0u8; 4];
            src.read_exact(&mut h)?;
            let last = h[0] & 0x80 != 0;
            let kind = h[0] & 0x7F;
            let len = u32::from_be_bytes([0, h[1], h[2], h[3]]) as usize;
            blocks += 1;
            if blocks > MAX_METADATA_BLOCKS {
                return fail("too many metadata blocks");
            }
            if info.is_none() && kind != 0 {
                return fail("first metadata block is not STREAMINFO");
            }
            match kind {
                0 => {
                    if info.is_some() {
                        return fail("duplicate STREAMINFO block");
                    }
                    if len != 34 {
                        return fail("STREAMINFO block has wrong length");
                    }
                    let mut b = [0u8; 34];
                    src.read_exact(&mut b)?;
                    info = Some(parse_streaminfo(&b));
                }
                4 => {
                    let data = src.read_vec(len)?;
                    parse_vorbis_comment(&data, &mut vendor, &mut tags)?;
                }
                127 => return fail("forbidden metadata block type 127"),
                _ => src.skip(len as u64)?,
            }
            if last {
                break;
            }
        }
        let Some(info) = info else {
            return fail("missing STREAMINFO block");
        };
        Ok(Decoder {
            src,
            info,
            vendor,
            tags,
            md5: Md5::new(),
            decoded: 0,
            cache: 0,
            nbits: 0,
            crc8: 0,
            crc16: 0,
        })
    }

    pub fn info(&self) -> &StreamInfo {
        &self.info
    }

    /// VORBIS_COMMENT entries split at the first '=' (entries without '=' are
    /// dropped; invalid UTF-8 is replaced lossily).
    pub fn tags(&self) -> &[(String, String)] {
        &self.tags
    }

    /// The VORBIS_COMMENT vendor string (empty if there is no such block).
    pub fn vendor(&self) -> &str {
        &self.vendor
    }

    /// Next frame as interleaved 16-bit LE PCM bytes, `None` at the end of the
    /// stream (end of input, or STREAMINFO's total sample count reached).
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, FlacError> {
        if self.info.bits != 16 || !(1..=2).contains(&self.info.channels) {
            return fail(format!(
                "unsupported format: {} channels, {} bits (only 16-bit mono/stereo)",
                self.info.channels, self.info.bits
            ));
        }
        let Some(f) = self.read_frame()? else {
            return Ok(None);
        };
        if f.bits != 16 {
            return fail(format!("frame bit depth {} is not 16", f.bits));
        }
        let mut out = Vec::with_capacity(f.block * f.channels * 2);
        for i in 0..f.block {
            for c in 0..f.channels {
                // In range: read_frame checked every sample against `bits`.
                let v = f.samples[c * f.block + i] as i16;
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        self.md5.update(&out);
        Ok(Some(out))
    }

    /// Decodes everything to the end. Returns the PCM and whether its MD5
    /// matches STREAMINFO (`None` when the stored MD5 is all zero). Errors if
    /// STREAMINFO states a total sample count and the stream holds a different
    /// number of samples.
    pub fn decode_all(mut self) -> Result<(Vec<u8>, Option<bool>), FlacError> {
        let mut pcm = Vec::new();
        while let Some(f) = self.next_frame()? {
            pcm.extend_from_slice(&f);
        }
        let total = self.info.total_samples;
        if total != 0 && self.decoded != total {
            return fail(format!(
                "stream holds {} samples, STREAMINFO says {total}",
                self.decoded
            ));
        }
        let matches = if self.info.md5 == [0; 16] {
            None
        } else {
            Some(self.md5.finalize() == self.info.md5)
        };
        Ok((pcm, matches))
    }

    // --- bit reader -------------------------------------------------------

    fn pull(&mut self) -> Result<u8, FlacError> {
        match self.src.byte()? {
            Some(b) => {
                self.crc8 = crc8_byte(self.crc8, b);
                self.crc16 = crc16_byte(self.crc16, b);
                Ok(b)
            }
            None => fail("unexpected end of stream inside a frame"),
        }
    }

    /// Reads `n` (<= 40) bits as an unsigned number.
    fn bits(&mut self, n: u32) -> Result<u64, FlacError> {
        if n == 0 {
            return Ok(0);
        }
        while self.nbits < n {
            self.cache = (self.cache << 8) | u64::from(self.pull()?);
            self.nbits += 8;
        }
        self.nbits -= n;
        let v = self.cache >> self.nbits;
        self.cache &= mask(self.nbits);
        Ok(v)
    }

    /// Reads `n` (<= 40) bits as a two's complement number.
    fn signed(&mut self, n: u32) -> Result<i64, FlacError> {
        if n == 0 {
            return Ok(0);
        }
        let v = self.bits(n)?;
        let sh = 64 - n;
        Ok(((v << sh) as i64) >> sh)
    }

    /// Counts zero bits up to the next one bit; errors past `limit` zeros.
    fn unary(&mut self, limit: u64) -> Result<u64, FlacError> {
        let mut count = 0u64;
        loop {
            if self.nbits == 0 {
                self.cache = u64::from(self.pull()?);
                self.nbits = 8;
            }
            if self.cache == 0 {
                count += u64::from(self.nbits);
                self.nbits = 0;
                if count > limit {
                    return fail("unary code too long");
                }
                continue;
            }
            let top = 63 - self.cache.leading_zeros();
            count += u64::from(self.nbits - 1 - top);
            self.nbits = top;
            self.cache &= mask(top);
            if count > limit {
                return fail("unary code too long");
            }
            return Ok(count);
        }
    }

    // --- frames -----------------------------------------------------------

    /// Decodes the next frame at any bit depth (4-32) and channel count.
    fn read_frame(&mut self) -> Result<Option<RawFrame>, FlacError> {
        let total = self.info.total_samples;
        if total != 0 && self.decoded >= total {
            return Ok(None);
        }
        self.cache = 0;
        self.nbits = 0;
        let Some(b0) = self.src.byte()? else {
            return Ok(None);
        };
        self.crc8 = crc8_byte(0, b0);
        self.crc16 = crc16_byte(0, b0);
        let b1 = self.pull()?;
        if b0 != 0xFF || b1 & 0xFE != 0xF8 {
            return fail("frame sync code not found");
        }
        let variable = b1 & 1 != 0;
        let b2 = self.pull()?;
        let b3 = self.pull()?;

        // Coded number (frame or sample number); validated, not used.
        let c0 = self.pull()?;
        let extra = match c0 {
            0x00..=0x7F => 0,
            0xC0..=0xDF => 1,
            0xE0..=0xEF => 2,
            0xF0..=0xF7 => 3,
            0xF8..=0xFB => 4,
            0xFC..=0xFD => 5,
            0xFE => 6,
            _ => return fail("invalid coded number in frame header"),
        };
        if extra == 6 && !variable {
            return fail("frame number exceeds 31 bits");
        }
        for _ in 0..extra {
            if self.pull()? & 0xC0 != 0x80 {
                return fail("invalid coded number in frame header");
            }
        }

        let block = match b2 >> 4 {
            0 => return fail("reserved block size code"),
            1 => 192,
            v @ 2..=5 => 144usize << v,
            6 => usize::from(self.pull()?) + 1,
            7 => {
                let hi = usize::from(self.pull()?);
                ((hi << 8) | usize::from(self.pull()?)) + 1
            }
            v => 1usize << v,
        };
        if block > 65535 {
            return fail("block size 65536 is forbidden");
        }
        match b2 & 0x0F {
            12 => {
                self.pull()?;
            }
            13 | 14 => {
                self.pull()?;
                self.pull()?;
            }
            15 => return fail("forbidden sample rate code"),
            _ => {}
        }
        let assignment = b3 >> 4;
        let channels = match assignment {
            0..=7 => usize::from(assignment) + 1,
            8..=10 => 2,
            _ => return fail("reserved channel assignment"),
        };
        let bits: u32 = match (b3 >> 1) & 7 {
            0 => u32::from(self.info.bits),
            1 => 8,
            2 => 12,
            3 => return fail("reserved bit depth code"),
            4 => 16,
            5 => 20,
            6 => 24,
            _ => 32,
        };
        if b3 & 1 != 0 {
            return fail("reserved frame header bit set");
        }
        let expect = self.crc8;
        if self.pull()? != expect {
            return fail("frame header CRC-8 mismatch");
        }
        if channels != usize::from(self.info.channels) {
            return fail("frame channel count differs from STREAMINFO");
        }
        if !(4..=32).contains(&bits) {
            return fail("unsupported bit depth");
        }

        let mut samples = vec![0i64; block * channels];
        for (ch, out) in samples.chunks_exact_mut(block).enumerate() {
            let side = matches!((assignment, ch), (8, 1) | (9, 0) | (10, 1));
            self.decode_subframe(out, bits + u32::from(side))?;
        }

        // Undo stereo decorrelation.
        if assignment >= 8 {
            let (a, b) = samples.split_at_mut(block);
            for (x, y) in a.iter_mut().zip(b.iter_mut()) {
                let (l, r) = match assignment {
                    8 => (*x, *x - *y),
                    9 => (*x + *y, *y),
                    _ => {
                        let mid = (*x << 1) | (*y & 1);
                        ((mid + *y) >> 1, (mid - *y) >> 1)
                    }
                };
                *x = l;
                *y = r;
            }
        }
        let lo = -(1i64 << (bits - 1));
        let hi = (1i64 << (bits - 1)) - 1;
        if samples.iter().any(|v| !(lo..=hi).contains(v)) {
            return fail("decoded sample exceeds the frame bit depth");
        }

        // Footer: zero padding to a byte boundary, then CRC-16.
        self.nbits = 0;
        self.cache = 0;
        let expect = self.crc16;
        let hi_byte = self.pull()?;
        let lo_byte = self.pull()?;
        if u16::from_be_bytes([hi_byte, lo_byte]) != expect {
            return fail("frame CRC-16 mismatch");
        }
        self.decoded += block as u64;
        Ok(Some(RawFrame {
            channels,
            bits,
            block,
            samples,
        }))
    }

    fn decode_subframe(&mut self, out: &mut [i64], bps: u32) -> Result<(), FlacError> {
        let n = out.len();
        if self.bits(1)? != 0 {
            return fail("subframe padding bit set");
        }
        let kind = self.bits(6)? as usize;
        let wasted = if self.bits(1)? == 1 {
            self.unary(u64::from(bps))? + 1
        } else {
            0
        };
        if wasted >= u64::from(bps) {
            return fail("wasted bits leave no sample bits");
        }
        let wasted = wasted as u32;
        let ebps = bps - wasted;
        match kind {
            0 => {
                let v = self.signed(ebps)?;
                out.fill(v);
            }
            1 => {
                for o in out.iter_mut() {
                    *o = self.signed(ebps)?;
                }
            }
            8..=12 => {
                let order = kind - 8;
                if order > n {
                    return fail("predictor order exceeds block size");
                }
                for o in out[..order].iter_mut() {
                    *o = self.signed(ebps)?;
                }
                self.decode_residual(out, order)?;
                restore_fixed(out, order, ebps)?;
            }
            32..=63 => {
                let order = kind - 31;
                if order > n {
                    return fail("predictor order exceeds block size");
                }
                for o in out[..order].iter_mut() {
                    *o = self.signed(ebps)?;
                }
                let precision = self.bits(4)? as u32;
                if precision == 15 {
                    return fail("forbidden coefficient precision");
                }
                let precision = precision + 1;
                let shift = self.signed(5)?;
                if shift < 0 {
                    return fail("negative LPC shift");
                }
                let mut coefs = [0i64; 32];
                for c in coefs[..order].iter_mut() {
                    *c = self.signed(precision)?;
                }
                self.decode_residual(out, order)?;
                restore_lpc(out, &coefs[..order], shift as u32, ebps)?;
            }
            _ => return fail("reserved subframe type"),
        }
        if wasted > 0 {
            for o in out.iter_mut() {
                *o <<= wasted;
            }
        }
        Ok(())
    }

    /// Decodes the coded residual into `out[order..]`.
    fn decode_residual(&mut self, out: &mut [i64], order: usize) -> Result<(), FlacError> {
        let n = out.len();
        let pbits = match self.bits(2)? {
            0 => 4,
            1 => 5,
            _ => return fail("reserved residual coding method"),
        };
        let escape = mask(pbits);
        let po = self.bits(4)? as u32;
        let parts = 1usize << po;
        if n & (parts - 1) != 0 {
            return fail("block size not divisible by partition count");
        }
        let plen = n >> po;
        if plen < order {
            return fail("first partition shorter than predictor order");
        }
        let mut idx = order;
        for p in 0..parts {
            let cnt = if p == 0 { plen - order } else { plen };
            let param = self.bits(pbits)?;
            let dst = &mut out[idx..idx + cnt];
            if param == escape {
                let width = self.bits(5)? as u32;
                for o in dst.iter_mut() {
                    *o = self.signed(width)?;
                }
            } else {
                let param = param as u32;
                // Folded values must stay below 2^32 (RFC 9639 9.2.7.3).
                let limit = (1u64 << (32 - param)) - 1;
                for o in dst.iter_mut() {
                    let q = self.unary(limit)?;
                    let u = (q << param) | self.bits(param)?;
                    if u >> 32 != 0 {
                        return fail("residual exceeds 32 bits");
                    }
                    *o = (u >> 1) as i64 ^ -((u & 1) as i64);
                }
            }
            idx += cnt;
        }
        Ok(())
    }
}

fn check_range(v: i64, bps: u32) -> Result<i64, FlacError> {
    let half = 1i64 << (bps - 1);
    if !(-half..half).contains(&v) {
        return fail("predicted sample exceeds the subframe bit depth");
    }
    Ok(v)
}

fn restore_fixed(s: &mut [i64], order: usize, bps: u32) -> Result<(), FlacError> {
    for i in order..s.len() {
        let pred = match order {
            0 => 0,
            1 => s[i - 1],
            2 => 2 * s[i - 1] - s[i - 2],
            3 => 3 * s[i - 1] - 3 * s[i - 2] + s[i - 3],
            _ => 4 * s[i - 1] - 6 * s[i - 2] + 4 * s[i - 3] - s[i - 4],
        };
        s[i] = check_range(s[i] + pred, bps)?;
    }
    Ok(())
}

fn restore_lpc(s: &mut [i64], coefs: &[i64], shift: u32, bps: u32) -> Result<(), FlacError> {
    let order = coefs.len();
    for i in order..s.len() {
        // |coef| <= 2^14, |sample| <= 2^32, order <= 32: no i64 overflow.
        let sum: i64 = coefs
            .iter()
            .zip(s[i - order..i].iter().rev())
            .map(|(&c, &v)| c * v)
            .sum();
        s[i] = check_range(s[i] + (sum >> shift), bps)?;
    }
    Ok(())
}

fn parse_streaminfo(b: &[u8; 34]) -> StreamInfo {
    let packed = u64::from_be_bytes([b[10], b[11], b[12], b[13], b[14], b[15], b[16], b[17]]);
    let mut md5 = [0u8; 16];
    md5.copy_from_slice(&b[18..34]);
    StreamInfo {
        min_block: u16::from_be_bytes([b[0], b[1]]),
        max_block: u16::from_be_bytes([b[2], b[3]]),
        sample_rate: (packed >> 44) as u32,
        channels: ((packed >> 41) & 7) as u8 + 1,
        bits: ((packed >> 36) & 31) as u8 + 1,
        total_samples: packed & MAX_TOTAL_SAMPLES,
        md5,
    }
}

fn parse_vorbis_comment(
    data: &[u8],
    vendor: &mut String,
    tags: &mut Vec<(String, String)>,
) -> Result<(), FlacError> {
    fn take<'a>(data: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], FlacError> {
        if data.len() - *pos < n {
            return fail("truncated Vorbis comment block");
        }
        let s = &data[*pos..*pos + n];
        *pos += n;
        Ok(s)
    }
    fn take_u32(data: &[u8], pos: &mut usize) -> Result<usize, FlacError> {
        let b = take(data, pos, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }
    let mut pos = 0;
    let len = take_u32(data, &mut pos)?;
    *vendor = String::from_utf8_lossy(take(data, &mut pos, len)?).into_owned();
    let count = take_u32(data, &mut pos)?;
    if count > MAX_TAGS || count > (data.len() - pos) / 4 {
        return fail("implausible Vorbis comment count");
    }
    for _ in 0..count {
        let len = take_u32(data, &mut pos)?;
        let entry = String::from_utf8_lossy(take(data, &mut pos, len)?);
        if let Some((k, v)) = entry.split_once('=') {
            if tags.len() >= MAX_TAGS {
                return fail("too many Vorbis comments");
            }
            tags.push((k.to_string(), v.to_string()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::md5::md5;
    use std::io::Cursor;

    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }

        fn sample(&mut self) -> i32 {
            i32::from(self.next() as u16 as i16)
        }
    }

    fn unhex(s: &str) -> Vec<u8> {
        let digits: Vec<u8> = s
            .bytes()
            .filter(u8::is_ascii_hexdigit)
            .map(|b| (b as char).to_digit(16).unwrap() as u8)
            .collect();
        digits.chunks(2).map(|p| (p[0] << 4) | p[1]).collect()
    }

    const KINDS: [&str; 9] = [
        "silence", "square", "sine", "noise", "mix", "wasted", "quiet", "burst", "sweep",
    ];

    /// Generated interleaved 16-bit LE stereo test signals.
    fn signal(kind: &str, n: usize, seed: u64) -> Vec<u8> {
        use std::f64::consts::PI;
        let mut rng = XorShift(seed | 1);
        let mut out = Vec::with_capacity(n * 4);
        for i in 0..n {
            let t = i as f64 / 44100.0;
            let (l, r) = match kind {
                "silence" => (0, 0),
                "square" => (
                    if (i / 50) & 1 == 0 { 32767 } else { -32768 },
                    if (i / 73) & 1 == 0 { -32768 } else { 32767 },
                ),
                "sine" => (
                    (12000.0 * (2.0 * PI * 440.0 * t).sin()) as i32,
                    (9000.0 * (2.0 * PI * 660.0 * t + 0.3).sin()) as i32,
                ),
                "noise" => (rng.sample(), rng.sample()),
                "mix" => (
                    (8000.0 * (2.0 * PI * 1000.0 * t).sin()) as i32 + (rng.sample() >> 8),
                    0,
                ),
                "wasted" => ((rng.sample() >> 4) << 4, (rng.sample() >> 6) << 6),
                "quiet" => (rng.below(7) as i32 - 3, rng.below(3) as i32 - 1),
                "burst" => {
                    if i % 4096 < 700 {
                        (rng.sample() >> 2, rng.sample() >> 3)
                    } else {
                        (0, 0)
                    }
                }
                "sweep" => {
                    let v = 40000.0 * (2.0 * PI * (100.0 + 4000.0 * t) * t).sin();
                    let v = v.clamp(-32768.0, 32767.0) as i32;
                    (v, (v >> 1) + (rng.sample() >> 10))
                }
                _ => unreachable!("unknown signal {kind}"),
            };
            out.extend_from_slice(&(l.clamp(-32768, 32767) as i16).to_le_bytes());
            out.extend_from_slice(&(r.clamp(-32768, 32767) as i16).to_le_bytes());
        }
        out
    }

    fn encode_with(pcm: &[u8], chunk: usize, tags: &[(String, String)]) -> Vec<u8> {
        let mut e = Encoder::new(Cursor::new(Vec::new()), "flacdev test", tags).unwrap();
        for c in pcm.chunks(chunk) {
            e.write_pcm(c).unwrap();
        }
        e.finish().unwrap().into_inner()
    }

    fn encode(pcm: &[u8]) -> Vec<u8> {
        encode_with(pcm, usize::MAX, &[])
    }

    /// A variable block size stream built from `encode_frame` directly.
    fn variable_stream(pcm: &[u8], sizes: &[usize]) -> Vec<u8> {
        let total: usize = sizes.iter().sum();
        assert_eq!(total * 4, pcm.len());
        let body = &sizes[..sizes.len() - 1];
        let min = body.iter().copied().min().unwrap_or(sizes[0]);
        let max = sizes.iter().copied().max().unwrap();
        let mut out = b"fLaC".to_vec();
        out.extend_from_slice(&block_header(true, 0, 34));
        out.extend_from_slice(&streaminfo_bytes(
            min as u16,
            max as u16,
            0,
            0,
            total as u64,
            md5(pcm),
        ));
        let mut off = 0;
        for &s in sizes {
            out.extend(encode_frame(
                &pcm[off * 4..(off + s) * 4],
                off as u64,
                true,
                &[],
            ));
            off += s;
        }
        out
    }

    const VARIABLE_SIZES: [usize; 11] = [576, 4608, 17, 255, 256, 257, 192, 1000, 16, 65535, 3];

    fn check_roundtrip(pcm: &[u8], file: &[u8]) {
        let n = (pcm.len() / 4) as u64;
        let d = Decoder::new(file).unwrap();
        assert_eq!(d.info().total_samples, n);
        assert_eq!(d.info().sample_rate, 44100);
        assert_eq!(d.info().channels, 2);
        assert_eq!(d.info().bits, 16);
        assert_eq!(d.info().md5, md5(pcm));
        let (out, ok) = d.decode_all().unwrap();
        assert!(out == pcm, "decoded PCM differs ({n} samples)");
        assert_eq!(ok, Some(true));
    }

    #[test]
    fn roundtrip_all_signals_and_lengths() {
        for kind in KINDS {
            for n in [
                0usize, 1, 2, 15, 16, 17, 31, 32, 33, 4095, 4096, 4097, 8192, 44100,
            ] {
                let pcm = signal(kind, n, 42 + n as u64);
                let file = encode(&pcm);
                check_roundtrip(&pcm, &file);
                let d = Decoder::new(&file[..]).unwrap();
                assert_eq!(d.info().min_block, 4096);
                assert_eq!(d.info().max_block, 4096);
            }
        }
    }

    #[test]
    fn frames_have_the_fixed_block_size() {
        let pcm = signal("sine", 4096 * 3 + 5, 1);
        let file = encode(&pcm);
        let mut d = Decoder::new(&file[..]).unwrap();
        let mut sizes = Vec::new();
        while let Some(f) = d.next_frame().unwrap() {
            sizes.push(f.len() / 4);
        }
        assert_eq!(sizes, vec![4096, 4096, 4096, 5]);
    }

    #[test]
    fn chunked_input_gives_identical_output() {
        let pcm = signal("sweep", 20000, 9);
        let whole = encode(&pcm);
        for chunk in [4usize, 400, 16380, 16384, 16388, 65536] {
            assert!(encode_with(&pcm, chunk, &[]) == whole, "chunk {chunk}");
        }
    }

    #[test]
    fn empty_stream_is_valid() {
        let file = encode(&[]);
        let d = Decoder::new(&file[..]).unwrap();
        assert_eq!(d.info().total_samples, 0);
        let (pcm, ok) = d.decode_all().unwrap();
        assert!(pcm.is_empty());
        assert_eq!(ok, Some(true));
    }

    #[test]
    fn rejects_partial_samples() {
        let mut e = Encoder::new(Cursor::new(Vec::new()), "v", &[]).unwrap();
        for len in [1usize, 2, 3, 5, 4099] {
            let err = e.write_pcm(&vec![0; len]).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        e.write_pcm(&[1, 0, 2, 0]).unwrap();
        let file = e.finish().unwrap().into_inner();
        let (pcm, _) = Decoder::new(&file[..]).unwrap().decode_all().unwrap();
        assert_eq!(pcm, vec![1, 0, 2, 0]);
    }

    #[test]
    fn rejects_bad_tag_keys() {
        for key in ["", "A=B", "TAB\t", "\u{e9}"] {
            let tags = [(key.to_string(), "x".to_string())];
            let err = Encoder::new(Cursor::new(Vec::new()), "v", &tags)
                .err()
                .expect("bad key accepted");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn tags_roundtrip() {
        let tags = [
            (
                "TITLE".to_string(),
                "Ein Lied \u{2013} \u{1F3B5}".to_string(),
            ),
            ("ARTIST".to_string(), "a=b=c".to_string()),
            ("TRACKNUMBER".to_string(), "7".to_string()),
            ("EMPTY".to_string(), String::new()),
        ];
        let pcm = signal("sine", 1000, 3);
        let file = encode_with(&pcm, usize::MAX, &tags);
        let d = Decoder::new(&file[..]).unwrap();
        assert_eq!(d.tags(), &tags[..]);
        assert_eq!(d.vendor(), "flacdev test");
        check_roundtrip(&pcm, &file);
    }

    #[test]
    fn writer_position_and_prefix_are_respected() {
        let mut cur = Cursor::new(b"PREFIX".to_vec());
        cur.seek(SeekFrom::End(0)).unwrap();
        let pcm = signal("noise", 5000, 5);
        let mut e = Encoder::new(cur, "v", &[]).unwrap();
        e.write_pcm(&pcm).unwrap();
        let mut cur = e.finish().unwrap();
        let end = cur.stream_position().unwrap();
        let data = cur.into_inner();
        assert_eq!(end, data.len() as u64);
        assert_eq!(&data[..6], b"PREFIX");
        check_roundtrip(&pcm, &data[6..]);
    }

    #[test]
    fn compression_sanity() {
        let pcm = signal("sine", 44100, 1);
        let file = encode(&pcm);
        let ratio = file.len() as f64 / pcm.len() as f64;
        println!(
            "sine: {} -> {} bytes ({:.1} %)",
            pcm.len(),
            file.len(),
            ratio * 100.0
        );
        assert!(ratio < 0.5, "sine ratio {ratio}");
        let pcm = signal("sweep", 44100, 1);
        let file = encode(&pcm);
        println!(
            "sweep: {} -> {} bytes ({:.1} %)",
            pcm.len(),
            file.len(),
            file.len() as f64 * 100.0 / pcm.len() as f64
        );
        // White noise is incompressible; it must not grow much either.
        let pcm = signal("noise", 44100, 1);
        let file = encode(&pcm);
        println!("noise: {} -> {} bytes", pcm.len(), file.len());
        assert!(file.len() < pcm.len() + pcm.len() / 100 + 8192);
        let pcm = signal("silence", 44100, 1);
        let file = encode(&pcm);
        assert!(file.len() < 4096 + 1000, "silence {} bytes", file.len());
    }

    #[test]
    fn variable_block_size_stream_decodes() {
        let total: usize = VARIABLE_SIZES.iter().sum();
        let pcm = signal("sweep", total, 77);
        let file = variable_stream(&pcm, &VARIABLE_SIZES);
        let mut d = Decoder::new(&file[..]).unwrap();
        let mut sizes = Vec::new();
        let mut out = Vec::new();
        while let Some(f) = d.next_frame().unwrap() {
            sizes.push(f.len() / 4);
            out.extend_from_slice(&f);
        }
        assert_eq!(sizes, VARIABLE_SIZES.to_vec());
        assert!(out == pcm);
        check_roundtrip(&pcm, &file);
    }

    #[test]
    fn coded_numbers() {
        for (v, want) in [
            (0u64, "00"),
            (0x7F, "7f"),
            (0x80, "c280"),
            (0x7FF, "dfbf"),
            (0x800, "e0a080"),
            (51_000_000_000, "feaf9fb5a3b880"),
        ] {
            let mut w = BitWriter::new();
            put_coded_number(&mut w, v);
            assert_eq!(w.buf, unhex(want), "{v}");
        }
    }

    // RFC 9639 appendix D.1: one stereo sample, VERBATIM subframes with
    // wasted bits.
    const RFC_EX1: &str = "664c6143800000221000100000000f00000f0ac442f000000001\
        3e84b41807dc690307586a3dad1a2e0ffff869180000bf0358fd03128baa9a";
    // RFC 9639 appendix D.2: seek table, Vorbis comment, padding, two frames
    // with FIXED subframes and stereo decorrelation.
    const RFC_EX2: &str = "664c614300000022001000100000170000440ac442f000000013\
        d5b0564975e98b8d8b930422757b8103030000120000000000000000000000000000\
        000000100400003a200000007265666572656e6365206c6962464c414320312e332e\
        33203230313930383034010000000e0000005449544c453dd7a9d79cd795d79d8100\
        0006000000000000fff86998000f9912086701623d1442998f5df70d6fe00c17caeb\
        21000ee7a77a24a1590c1217b603097b784faa9a33d285e070ad5b1b4851b4010d99\
        d2cd1a68f1e6b810fff869180102a402c382c40bc14a03ee48dd03b67c1330";
    const RFC_EX2_PCM: &str = "8428B6177946312 95E3A2722D445D1280B3DB723EB45DF28\
        723f1E259D464929B84170265747B8298F438127AEC714DF\
        9FC441DD54C7E4DEA5C440DD1EC633DE82C390DC0BC402DD4AC13EDB";
    // RFC 9639 appendix D.3: 8-bit mono, LPC subframe with an escaped
    // partition.
    const RFC_EX3: &str = "664c6143800000221000100000001f00001f07d0007000000018\
        f8f9e396f5cbcfc6dc807f9977906b32fff868020017e944004f6f313d1047d227cb\
        6d090831452bdc2822228057a3";

    #[test]
    fn rfc_example_1() {
        let file = unhex(RFC_EX1);
        let d = Decoder::new(&file[..]).unwrap();
        assert_eq!(d.info().total_samples, 1);
        assert_eq!(d.info().min_block, 4096);
        let (pcm, ok) = d.decode_all().unwrap();
        let mut want = 25588i16.to_le_bytes().to_vec();
        want.extend_from_slice(&10416i16.to_le_bytes());
        assert_eq!(pcm, want);
        assert_eq!(ok, Some(true));
    }

    #[test]
    fn rfc_example_2() {
        let file = unhex(RFC_EX2);
        let d = Decoder::new(&file[..]).unwrap();
        assert_eq!(d.info().total_samples, 19);
        assert_eq!(d.tags().len(), 1);
        assert_eq!(d.tags()[0].0, "TITLE");
        assert_eq!(d.tags()[0].1, "\u{5e9}\u{5dc}\u{5d5}\u{5dd}");
        assert_eq!(d.vendor(), "reference libFLAC 1.3.3 20190804");
        let (pcm, ok) = d.decode_all().unwrap();
        assert_eq!(pcm, unhex(RFC_EX2_PCM));
        assert_eq!(ok, Some(true));
    }

    #[test]
    fn rfc_example_3_lpc_8bit() {
        let file = unhex(RFC_EX3);
        let mut d = Decoder::new(&file[..]).unwrap();
        assert_eq!(d.info().bits, 8);
        assert_eq!(d.info().channels, 1);
        let f = d.read_frame().unwrap().unwrap();
        assert_eq!((f.block, f.bits, f.channels), (24, 8, 1));
        assert!(d.read_frame().unwrap().is_none());
        let bytes: Vec<u8> = f.samples.iter().map(|&v| v as i8 as u8).collect();
        assert_eq!(md5(&bytes), d.info().md5);
        // The public 16-bit API refuses 8-bit streams.
        let mut d = Decoder::new(&file[..]).unwrap();
        assert!(d.next_frame().is_err());
    }

    #[test]
    fn hand_built_verbatim_stream() {
        // Mono, 16 bit, one 3-sample frame with a VERBATIM subframe.
        let samples = [1234i16, -32768, 32767];
        let mut w = BitWriter::new();
        w.put(0xFFF8, 16);
        w.put(6, 4); // 8-bit uncommon block size
        w.put(0, 4); // sample rate from STREAMINFO
        w.put(0, 4); // mono
        w.put(0, 3); // bit depth from STREAMINFO
        w.put(0, 1);
        w.put(0, 8); // frame number 0
        w.put(2, 8); // block size 3
        let crc = crc8(&w.buf);
        w.put(u64::from(crc), 8);
        w.put(0, 1);
        w.put(1, 6); // VERBATIM
        w.put(0, 1);
        for s in samples {
            w.put_signed(i64::from(s), 16);
        }
        w.align();
        let crc = crc16(&w.buf);
        w.put(u64::from(crc), 16);

        let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut info = streaminfo_bytes(16, 16, 0, 0, 3, md5(&pcm));
        info[12] &= !0x0E; // channels - 1 = 0 (mono)
        let mut file = b"fLaC".to_vec();
        file.extend_from_slice(&block_header(true, 0, 34));
        file.extend_from_slice(&info);
        file.extend_from_slice(&w.buf);
        let d = Decoder::new(&file[..]).unwrap();
        assert_eq!(d.info().channels, 1);
        let (out, ok) = d.decode_all().unwrap();
        assert_eq!(out, pcm);
        assert_eq!(ok, Some(true));

        // A flipped payload bit must fail the CRC-16 check.
        let mut bad = file.clone();
        let last = bad.len() - 4;
        bad[last] ^= 0x10;
        let err = Decoder::new(&bad[..]).unwrap().decode_all().unwrap_err();
        assert!(err.0.contains("CRC-16"), "{err}");
    }

    #[test]
    fn decoder_rejects_garbage() {
        assert!(Decoder::new(&b""[..]).is_err());
        assert!(Decoder::new(&b"RIFF\0\0\0\0WAVE"[..]).is_err());
        assert!(Decoder::new(&b"fLaC\x81\0\0\0"[..]).is_err());
        // Truncated in the middle of a frame.
        let file = encode(&signal("noise", 5000, 2));
        let err = Decoder::new(&file[..file.len() - 10])
            .unwrap()
            .decode_all()
            .unwrap_err();
        assert!(err.0.contains("end of stream"), "{err}");
    }

    #[test]
    fn fuzz_mutated_streams_never_panic() {
        let tags = [("TITLE".to_string(), "fuzz".to_string())];
        let total: usize = [1000usize, 17, 1983].iter().sum();
        let bases = [
            encode_with(&signal("sweep", 9000, 3), usize::MAX, &tags),
            encode(&signal("burst", 5000, 4)),
            unhex(RFC_EX2),
            variable_stream(&signal("noise", total, 5), &[1000, 17, 1983]),
        ];
        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
        let mut outcomes = [0usize; 2];
        for iter in 0..4000 {
            let mut f = bases[iter % bases.len()].clone();
            match rng.below(7) {
                0 => {
                    let cut = rng.below(f.len());
                    f.truncate(cut);
                }
                1 => {
                    for _ in 0..=rng.below(8) {
                        let i = rng.below(f.len());
                        f[i] ^= 1 << rng.below(8);
                    }
                }
                2 => {
                    for _ in 0..=rng.below(4) {
                        let i = rng.below(f.len());
                        f[i] = rng.next() as u8;
                    }
                }
                3 => {
                    let i = rng.below(f.len().min(160));
                    f[i] ^= 1 << rng.below(8);
                }
                4 => {
                    let i = rng.below(f.len());
                    if rng.below(2) == 0 {
                        f.remove(i);
                    } else {
                        f.insert(i, rng.next() as u8);
                    }
                }
                5 => {
                    // Valid metadata followed by random frame bytes.
                    let keep = rng.below(f.len());
                    f.truncate(keep);
                    for _ in 0..rng.below(3000) {
                        f.push(rng.next() as u8);
                    }
                }
                _ => {
                    // Long zero / one runs (unary codes, huge partitions).
                    let i = rng.below(f.len());
                    let fill = if rng.below(2) == 0 { 0 } else { 0xFF };
                    let end = (i + rng.below(4000)).min(f.len());
                    f[i..end].fill(fill);
                }
            }
            match Decoder::new(&f[..]).and_then(|d| d.decode_all()) {
                Ok(_) => outcomes[0] += 1,
                Err(_) => outcomes[1] += 1,
            }
            if let Ok(mut d) = Decoder::new(&f[..]) {
                for _ in 0..64 {
                    match d.read_frame() {
                        Ok(Some(_)) => {}
                        _ => break,
                    }
                }
            }
        }
        println!("fuzz: {} ok, {} errors", outcomes[0], outcomes[1]);
        assert!(outcomes[1] > 0);
    }

    // --- black-box oracle checks against the `flac` tool (run manually) ---

    /// Writes FLAC files (ours) plus their source PCM, and raw-only inputs
    /// for the `flac` encoder, into `$FLACDEV_OUT`.
    #[test]
    #[ignore = "writes oracle files into $FLACDEV_OUT"]
    fn oracle_write() {
        let dir = std::path::PathBuf::from(std::env::var("FLACDEV_OUT").expect("FLACDEV_OUT"));
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let tags = [("TITLE".to_string(), "oracle \u{1F3B5}".to_string())];
        for kind in KINDS {
            for n in [0usize, 1, 4095, 4097, 132_300] {
                let pcm = signal(kind, n, 11);
                let file = encode_with(&pcm, 12_345 * 4, &tags);
                std::fs::write(dir.join(format!("{kind}-{n}.flac")), &file).unwrap();
                std::fs::write(dir.join(format!("{kind}-{n}.raw")), &pcm).unwrap();
            }
        }
        let total: usize = VARIABLE_SIZES.iter().sum();
        let pcm = signal("sweep", total, 12);
        std::fs::write(
            dir.join("variable.flac"),
            variable_stream(&pcm, &VARIABLE_SIZES),
        )
        .unwrap();
        std::fs::write(dir.join("variable.raw"), &pcm).unwrap();

        // Inputs for the reference encoder.
        let mut music = signal("sweep", 88200, 21);
        music.extend(signal("mix", 44100, 22));
        music.extend(signal("burst", 44100, 23));
        music.extend(signal("square", 22050, 24));
        std::fs::write(src.join("music.raw"), &music).unwrap();
        let start = std::time::Instant::now();
        let file = encode_with(&music, 2352 * 10, &tags);
        let secs = start.elapsed().as_secs_f64();
        println!(
            "music: {} -> {} bytes ({:.1} %), encoded {:.1} s of audio in {secs:.3} s",
            music.len(),
            file.len(),
            file.len() as f64 * 100.0 / music.len() as f64,
            music.len() as f64 / 4.0 / 44100.0
        );
        std::fs::write(dir.join("music.flac"), &file).unwrap();
        std::fs::write(dir.join("music.raw"), &music).unwrap();
        std::fs::write(src.join("wasted.raw"), signal("wasted", 50000, 25)).unwrap();
        std::fs::write(src.join("quiet.raw"), signal("quiet", 50000, 26)).unwrap();
        std::fs::write(src.join("noise.raw"), signal("noise", 50000, 27)).unwrap();
        let mono: Vec<u8> = music
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|c| [c[0], c[1]])
            .collect();
        std::fs::write(src.join("mono.raw"), mono).unwrap();
    }

    /// Decodes every `*.flac` in `$FLACDEV_IN` and compares it with the
    /// matching `*.raw` (16-bit LE PCM).
    #[test]
    #[ignore = "reads oracle files from $FLACDEV_IN"]
    fn oracle_read() {
        let dir = std::env::var("FLACDEV_IN").expect("FLACDEV_IN");
        let mut paths: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "flac"))
            .collect();
        paths.sort();
        assert!(!paths.is_empty());
        for path in &paths {
            let file = std::fs::read(path).unwrap();
            let raw = std::fs::read(path.with_extension("raw")).unwrap();
            let d = Decoder::new(&file[..]).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let info = d.info().clone();
            let (pcm, ok) = d
                .decode_all()
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(pcm == raw, "{}: PCM differs", path.display());
            assert_eq!(ok, Some(true), "{}: MD5", path.display());
            println!(
                "ok {} ({} ch, {} samples, blocks {}-{}, {} bytes)",
                path.display(),
                info.channels,
                info.total_samples,
                info.min_block,
                info.max_block,
                file.len()
            );
        }
        println!("{} files decoded bit-exactly", paths.len());
    }
}
