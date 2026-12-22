// SPDX-License-Identifier: GPL-3.0-or-later
//! Catalog reconstruction: scanning disc areas for catalog leaf nodes when the
//! catalog B-tree cannot be walked.
//!
//! Provenance: original code. The node layout (descriptor with kind -1 and
//! height 1 for a leaf, record offsets at the end of the node) is from Apple
//! Technical Note TN1150 "HFS Plus Volume Format" and Inside Macintosh: Files,
//! chapter 2. No implementation source code was read.
//!
//! B-tree nodes are whole multiples of 512 bytes and start on 512-byte
//! boundaries of the disc (allocation blocks are multiples of 512 bytes and
//! volumes start on 512-byte boundaries), so every 512-byte boundary of the
//! scanned area is tried with each candidate node size. A node is accepted
//! only when its descriptor says leaf, its offset table is strictly increasing
//! and inside the node, and every record parses as a catalog record. The scan
//! reads in 1 MiB windows (unrescued bytes are skipped, never parsed) and stops
//! after [`MAX_SCAN_BYTES`] or [`MAX_SCAN_SECS`].

use std::io::{Read, Seek};
use std::time::{Duration, Instant};

use super::be16;
use super::btree::{parse_node, LEAF};
use super::catalog::{Origin, Records};
use super::volume::Fmt;
use crate::image::{ByteRange, DiscImage};

/// Most bytes one reconstruction scans.
pub const MAX_SCAN_BYTES: u64 = 64 << 30;
/// Longest a reconstruction scan runs.
pub const MAX_SCAN_SECS: u64 = 600;
const WINDOW: u64 = 1 << 20;
const MAX_NODE: u64 = 32768;

/// Candidate node sizes: HFS uses 512 only; HFS+ 512 .. 32768.
pub fn node_sizes(fmt: Fmt) -> Vec<u32> {
    match fmt {
        Fmt::Hfs => vec![512],
        Fmt::Plus => (9..=15).map(|s| 1u32 << s).collect(),
    }
}

/// What a scan did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// Leaf nodes accepted.
    pub leaves: u32,
    /// Records taken from them.
    pub records: usize,
    /// Bytes scanned.
    pub bytes: u64,
    /// Stopped early (byte or time limit).
    pub truncated: bool,
    /// Disc positions of B-tree header nodes seen (they start their file, so
    /// they sit on allocation block boundaries).
    pub headers: Vec<u64>,
}

/// `len` bytes at `pos`, with the unrescued parts zeroed and listed (relative).
fn read_lenient<R: Read + Seek>(
    img: &mut DiscImage<R>,
    pos: u64,
    len: u64,
) -> (Vec<u8>, Vec<(u64, u64)>) {
    let end = pos.saturating_add(len).min(img.size());
    if end <= pos {
        return (Vec::new(), Vec::new());
    }
    let mut buf = vec![0u8; (end - pos) as usize];
    let holes = img.bad_in(pos, end);
    let mut bad: Vec<(u64, u64)> = holes.iter().map(|b| (b.start - pos, b.end - pos)).collect();
    let mut q = pos;
    for b in holes.iter().chain([&ByteRange::new(end, end)]) {
        if b.start > q {
            let s = (q - pos) as usize;
            let t = (b.start - pos) as usize;
            if img.read_raw(q, &mut buf[s..t]).is_err() {
                bad.push((q - pos, b.start - pos));
            }
        }
        q = q.max(b.end);
    }
    (buf, bad)
}

/// The node size of a B-tree header node starting `b`, if it is one.
fn header_node(b: &[u8]) -> Option<u64> {
    let ns = u64::from(be16(b, 32)?);
    if !ns.is_power_of_two() || !(512..=MAX_NODE).contains(&ns) {
        return None;
    }
    let v = parse_node(b.get(..ns as usize)?)?;
    (v.records.len() == 3 && v.records[0].1 - v.records[0].0 >= 106).then_some(ns)
}

/// Scan the disc areas `runs` (`(disc offset, bytes)`) for catalog leaf nodes
/// of format `fmt` with one of the node sizes `sizes`, adding their records to
/// `recs` as scanned.
pub fn scan<R: Read + Seek>(
    img: &mut DiscImage<R>,
    runs: &[(u64, u64)],
    fmt: Fmt,
    sizes: &[u32],
    recs: &mut Records,
) -> Stats {
    let mut st = Stats::default();
    let deadline = Instant::now() + Duration::from_secs(MAX_SCAN_SECS);
    let origin = Origin { scanned: true };
    'runs: for &(start, len) in runs {
        let mut w = 0u64;
        // Bytes of the next window still inside a node already taken.
        let mut carry = 0u64;
        while w < len {
            if st.bytes >= MAX_SCAN_BYTES || Instant::now() > deadline || recs.truncated {
                st.truncated = true;
                break 'runs;
            }
            let step = WINDOW.min(len - w);
            let (buf, bad) = read_lenient(img, start + w, (step + MAX_NODE).min(len - w));
            if buf.is_empty() {
                break;
            }
            st.bytes += step;
            let clean = |a: u64, b: u64| !bad.iter().any(|&(s, e)| s < b && a < e);
            let mut q = carry;
            while q < step && (q as usize) + 512 <= buf.len() {
                let at = q as usize;
                if buf[at + 8] == 1 && buf[at + 9] == 0 && st.headers.len() < 64 {
                    if let Some(ns) = header_node(&buf[at..]) {
                        if clean(q, q + ns) {
                            st.headers.push(start + w + q);
                        }
                    }
                }
                if buf[at + 8] as i8 != LEAF || buf[at + 9] != 1 {
                    q += 512;
                    continue;
                }
                let mut took = 0u64;
                for &ns in sizes {
                    let ns = u64::from(ns);
                    let Some(node) = buf.get(at..at + ns as usize) else {
                        break;
                    };
                    if !clean(q, q + ns) {
                        continue;
                    }
                    let Some(v) = parse_node(node) else { continue };
                    if v.kind != LEAF || v.height != 1 {
                        continue;
                    }
                    let n = recs.add_leaf(fmt, node, &v, origin, true);
                    if n > 0 {
                        st.leaves += 1;
                        st.records += n;
                        took = ns;
                        break;
                    }
                }
                q += took.max(512);
            }
            carry = q.saturating_sub(step);
            w += step;
        }
    }
    st
}
