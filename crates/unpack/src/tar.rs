// SPDX-License-Identifier: GPL-3.0-or-later
//! tar with damage: v7, POSIX ustar, GNU (long names, old sparse,
//! multi-volume, volume labels) and POSIX pax (path, size, times, owners,
//! extended attributes, GNU sparse 0.0/0.1/1.0).
//!
//! The archive is walked once. Every header's checksum is verified. A
//! header that is missing (in a hole) or fails its checksum is skipped by
//! searching forward, byte by byte and across holes, for the next valid
//! header; the bytes skipped are reported as a lost region. A member whose
//! data runs into a hole of known length keeps its alignment, so only the
//! bytes in the hole are damaged; after a hole of unknown length (a damaged
//! compressed member) the rest of the member is damaged and the reader
//! resyncs.
//!
//! Provenance: written from IEEE Std 1003.1-2008 (POSIX.1) `pax`, sections
//! "ustar Interchange Format" (header fields, octal numbers, checksum,
//! typeflags, prefix) and "pax Interchange Format" (extended header
//! records, global headers, keywords), and the GNU tar manual (1.35),
//! appendix "Tar Internals" (GNU header extensions: `L`/`K` long names,
//! `S` old sparse with extension blocks, `M` multi-volume continuation with
//! the offset field, `V` volume labels, `D` dumpdirs, base-256 numbers) and
//! "Storing Sparse Files" (GNU.sparse.* pax formats 0.0, 0.1 and 1.0). No
//! tar source was read; GNU tar 1.35 and bsdtar 3.7 made the test archives.

use crate::stream::{self, member_data, take, Feed, Passed};
use crate::{Kind, LostRegion, Member, Options, Progress, Report, Sink};

const BLOCK: u64 = 512;
/// Largest GNU long name or link.
const MAX_NAME: u64 = 1 << 20;
/// Largest pax extended header.
const MAX_PAX: u64 = 16 << 20;
/// Most sparse map entries.
const MAX_SPARSE: usize = 1 << 20;

/// A numeric field: octal text, or GNU base-256 (top bit of the first byte).
pub fn number(f: &[u8]) -> Option<u64> {
    let first = *f.first()?;
    if first & 0x80 != 0 {
        if first == 0xff {
            // Negative base-256 (times before 1970): not used for sizes.
            return None;
        }
        let mut v: u64 = (first & 0x7f) as u64;
        for &b in &f[1..] {
            v = v.checked_mul(256)?.checked_add(b as u64)?;
        }
        return Some(v);
    }
    let mut v: u64 = 0;
    let mut i = 0;
    while i < f.len() && (f[i] == b' ' || f[i] == 0) {
        if f[i] == 0 && f[i..].iter().all(|&b| b == 0) {
            return Some(0);
        }
        i += 1;
    }
    while i < f.len() && (b'0'..=b'7').contains(&f[i]) {
        v = v.checked_mul(8)?.checked_add((f[i] - b'0') as u64)?;
        i += 1;
    }
    if f[i..].iter().all(|&b| b == b' ' || b == 0) {
        Some(v)
    } else {
        None
    }
}

fn checksum_field(f: &[u8]) -> Option<u64> {
    let mut i = 0;
    while i < f.len() && f[i] == b' ' {
        i += 1;
    }
    let s = i;
    let mut v = 0u64;
    while i < f.len() && (b'0'..=b'7').contains(&f[i]) {
        v = v * 8 + (f[i] - b'0') as u64;
        i += 1;
    }
    if i == s || !f[i..].iter().all(|&b| b == b' ' || b == 0) {
        return None;
    }
    Some(v)
}

/// Whether a 512-byte block is a tar header with a valid checksum (the
/// unsigned sum, or the signed sum some old tars wrote).
pub fn header_ok(h: &[u8]) -> bool {
    if h.len() < 512 {
        return false;
    }
    let Some(want) = checksum_field(&h[148..156]) else {
        return false;
    };
    let mut u: u64 = 0;
    let mut s: i64 = 0;
    for (i, &b) in h[..512].iter().enumerate() {
        let b = if (148..156).contains(&i) { b' ' } else { b };
        u += b as u64;
        s += b as i8 as i64;
    }
    want == u || want as i64 == s
}

/// A cheap test before [`header_ok`] for the byte-by-byte search.
fn quick(h: &[u8]) -> bool {
    if h.len() < 512 {
        return false;
    }
    let f = &h[148..156];
    f.iter()
        .all(|&b| b == 0 || b == b' ' || (b'0'..=b'7').contains(&b))
        && f.iter().any(|b| (b'1'..=b'7').contains(b))
        && h[0] != 0
}

fn cstr(f: &[u8]) -> String {
    let n = f.iter().position(|&b| b == 0).unwrap_or(f.len());
    String::from_utf8_lossy(&f[..n]).into_owned()
}

/// The header variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Variant {
    V7,
    Ustar,
    Gnu,
}

fn variant(h: &[u8]) -> Variant {
    if &h[257..263] == b"ustar\0" {
        Variant::Ustar
    } else if &h[257..265] == b"ustar  \0" {
        Variant::Gnu
    } else {
        Variant::V7
    }
}

/// Metadata waiting for the member it applies to.
#[derive(Default)]
struct Pending {
    long_name: Option<String>,
    long_link: Option<String>,
    pax: Vec<(String, String)>,
    damaged: Vec<String>,
}

/// Parse pax extended header records ("%d %s=%s\n").
pub fn pax_records(b: &[u8]) -> (Vec<(String, String)>, Option<String>) {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0 {
            break;
        }
        let Some(sp) = b[i..].iter().take(20).position(|&c| c == b' ') else {
            return (out, Some(format!("bad pax record at byte {i}")));
        };
        let Some(len) = std::str::from_utf8(&b[i..i + sp])
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        else {
            return (out, Some(format!("bad pax record length at byte {i}")));
        };
        if len <= sp + 1 || i + len > b.len() || b[i + len - 1] != b'\n' {
            return (out, Some(format!("bad pax record at byte {i}")));
        }
        let rec = &b[i + sp + 1..i + len - 1];
        let Some(eq) = rec.iter().position(|&c| c == b'=') else {
            return (out, Some(format!("pax record without '=' at byte {i}")));
        };
        out.push((
            String::from_utf8_lossy(&rec[..eq]).into_owned(),
            String::from_utf8_lossy(&rec[eq + 1..]).into_owned(),
        ));
        i += len;
    }
    (out, None)
}

fn pax_time(v: &str) -> Option<i64> {
    let int = v.split('.').next()?;
    int.parse::<i64>().ok()
}

struct Reader<'f, 'a> {
    feed: &'f mut Feed<'a>,
    sink: &'f mut dyn Sink,
    report: &'f mut Report,
    opts: &'f Options,
    global: Vec<(String, String)>,
    pending: Pending,
    resynced: bool,
    /// (member index, stream start of data, stored length) for the gzip
    /// CRC check afterwards.
    spans: Vec<(usize, u64, u64)>,
    stop: bool,
    variant: Option<Variant>,
    pax_seen: bool,
}

enum Next {
    Continue,
    Resync,
    End,
}

/// Read a tar stream.
pub fn read(feed: &mut Feed<'_>, opts: &Options, sink: &mut dyn Sink, report: &mut Report) {
    let mut r = Reader {
        feed,
        sink,
        report,
        opts,
        global: Vec::new(),
        pending: Pending::default(),
        resynced: false,
        spans: Vec::new(),
        stop: false,
        variant: None,
        pax_seen: false,
    };
    r.run();
    // Read to the end so a compression layer checks its last trailer.
    if !r.stop && r.report.complete && !r.feed.layer().kind.is_empty() {
        let sink = &*r.sink;
        if !r.feed.drain(&|| sink.cancelled()) {
            r.report.complete = false;
        }
    }
    r.report.variant = match (r.pax_seen, r.variant) {
        (true, _) => Some("pax".into()),
        (_, Some(Variant::Gnu)) => Some("GNU".into()),
        (_, Some(Variant::Ustar)) => Some("ustar".into()),
        (_, Some(Variant::V7)) => Some("v7".into()),
        (_, None) => None,
    };
    let layer = r.feed.layer();
    let spans = std::mem::take(&mut r.spans);
    for (idx, start, len) in spans {
        let hit = layer
            .suspect
            .iter()
            .any(|s| s.start < start + len && start < s.end);
        if hit {
            if let Some(m) = r.report.members.get_mut(idx) {
                m.checksum_ok = Some(false);
                m.notes.push(
                    "its data is in a compressed member whose CRC-32 does not match: may be \
                     corrupt"
                        .into(),
                );
                m.settle();
                r.sink.amend(m);
            }
        }
    }
    if let Some(e) = r.feed.error.take() {
        r.report.notes.push(e);
        r.report.complete = false;
    }
}

impl Reader<'_, '_> {
    fn note(&mut self, s: String) {
        if self.report.notes.len() < 1000 {
            self.report.notes.push(s);
        }
    }

    fn lost(&mut self, start: u64, end: u64, reason: &str) {
        if end > start && self.report.lost_regions.len() < 10000 {
            self.report.lost_regions.push(LostRegion {
                start,
                end,
                reason: reason.into(),
            });
        }
    }

    fn progress(&mut self) {
        let p = Progress {
            done: self.feed.src_pos(),
            total: self.feed.total(),
            members: self.report.members.len() as u64,
        };
        self.sink.progress(p);
    }

    fn run(&mut self) {
        let mut zeros = 0u32;
        let mut end_marker = false;
        loop {
            if self.stop || self.sink.cancelled() {
                self.report.complete = false;
                self.note("interrupted".into());
                return;
            }
            if self.report.members.len() as u64 >= self.opts.limits.max_members {
                self.report.complete = false;
                let n = self.opts.limits.max_members;
                self.note(format!("stopped at the limit of {n} members"));
                return;
            }
            if self.report.members.len().is_multiple_of(64) {
                self.progress();
            }
            self.feed.fill(BLOCK as usize);
            let hpos = self.feed.pos();
            let d = self.feed.data();
            if d.len() >= BLOCK as usize {
                let h: Vec<u8> = d[..BLOCK as usize].to_vec();
                if h.iter().all(|&b| b == 0) {
                    self.feed.consume(BLOCK as usize);
                    zeros += 1;
                    if zeros >= 2 {
                        // After damage, two zero blocks may be file data
                        // read out of place: look for a valid header
                        // further on (like GNU tar --ignore-zeros).
                        if self.damage_seen() && self.feed.more() {
                            let at = self.feed.pos();
                            let cancel = || false;
                            if stream::resync(
                                self.feed,
                                BLOCK as usize,
                                &mut |b| quick(b) && header_ok(b),
                                &cancel,
                            ) {
                                let to = self.feed.pos();
                                self.note(format!(
                                    "an end-of-archive marker before stream byte {at} after \
                                     damage, but a valid header follows at stream byte {to}: \
                                     reading on"
                                ));
                                self.lost(at, to, "after a zero-block end marker");
                                zeros = 0;
                                continue;
                            }
                        }
                        end_marker = true;
                        break;
                    }
                    continue;
                }
                if zeros == 1 {
                    self.note(format!("a lone zero block before stream byte {hpos}"));
                }
                zeros = 0;
                if !header_ok(&h) {
                    self.note(format!(
                        "the header at stream byte {hpos} is damaged (bad checksum): searching \
                         for the next one"
                    ));
                    self.feed.consume(1);
                    if !self.resync(hpos, "damaged header") {
                        break;
                    }
                    continue;
                }
                self.feed.consume(BLOCK as usize);
                match self.member(&h, hpos) {
                    Next::Continue => {}
                    Next::Resync => {
                        let at = self.feed.pos();
                        if !self.resync(at, "after damage inside a member") {
                            break;
                        }
                    }
                    Next::End => break,
                }
                continue;
            }
            // Less than a block before a hole or the end.
            if self.feed.hole().is_some() || (!d.is_empty() && !self.feed.more()) {
                let partial = d.len();
                self.feed.consume(partial);
                if self.feed.hole().is_some() {
                    let (len, exact) = self.feed.hole().unwrap_or((0, false));
                    self.note(format!(
                        "stream bytes {hpos}..{} are missing where a header should be{}",
                        hpos + partial as u64 + len,
                        if exact { "" } else { " (length unknown)" }
                    ));
                    self.feed.skip_hole(u64::MAX);
                    self.pending = Pending::default();
                    if !self.resync(hpos, "missing bytes") {
                        break;
                    }
                    continue;
                }
                if partial > 0 {
                    self.note(format!(
                        "the archive ends inside a header at stream byte {hpos}"
                    ));
                }
                break;
            }
            break;
        }
        if !end_marker && self.report.complete && !self.stop {
            self.note(
                "no end-of-archive marker: the archive is truncated or damaged at its end".into(),
            );
        }
    }

    /// Whether anything so far was damaged, lost or resynced.
    fn damage_seen(&self) -> bool {
        self.resynced
            || !self.report.lost_regions.is_empty()
            || self.report.members.iter().any(|m| !m.damaged.is_empty())
    }

    /// Search for the next header from the current position; the region
    /// from `from` to there is lost.
    fn resync(&mut self, from: u64, why: &str) -> bool {
        let cancel = || false;
        let found = stream::resync(
            self.feed,
            BLOCK as usize,
            &mut |b| quick(b) && header_ok(b),
            &cancel,
        );
        let to = self.feed.pos();
        self.lost(from, to, why);
        self.pending = Pending::default();
        self.resynced = found;
        if found {
            self.note(format!("resynced at a header at stream byte {to}"));
        }
        found
    }

    /// After passing data or padding: what next.
    fn after(&mut self, p: Passed, what: &str) -> Option<Next> {
        match p {
            Passed::Complete => None,
            Passed::LostSync(_) => Some(Next::Resync),
            Passed::Truncated(_) => {
                let at = self.feed.pos();
                self.note(format!(
                    "the archive ends inside {what} at stream byte {at}"
                ));
                Some(Next::End)
            }
            Passed::Stopped(_) => {
                self.stop = true;
                self.report.complete = false;
                Some(Next::End)
            }
        }
    }

    fn pad(n: u64) -> u64 {
        (BLOCK - n % BLOCK) % BLOCK
    }

    /// Read a metadata member's data (long name, pax header).
    fn meta(&mut self, size: u64, max: u64, what: &str) -> (Option<Vec<u8>>, Option<Next>) {
        if size > max {
            self.pending
                .damaged
                .push(format!("{what} of {size} bytes is too large (ignored)"));
            let p = stream::skip(self.feed, size + Self::pad(size));
            return (None, self.after(p, what));
        }
        let (b, p) = take(self.feed, size);
        if let Some(n) = self.after(p, what) {
            return (None, Some(n));
        }
        let p = stream::skip(self.feed, Self::pad(size));
        if b.is_none() {
            self.pending.damaged.push(format!("its {what} is damaged"));
        }
        (b, self.after(p, "padding"))
    }

    fn member(&mut self, h: &[u8], hpos: u64) -> Next {
        let ty = h[156];
        let var = variant(h);
        self.variant.get_or_insert(var);
        if matches!(ty, b'x' | b'g') {
            self.pax_seen = true;
        }
        let Some(size) = number(&h[124..136]) else {
            self.note(format!(
                "the header at stream byte {hpos} has an unreadable size"
            ));
            return Next::Resync;
        };
        match ty {
            b'L' | b'K' => {
                let (b, next) = self.meta(size, MAX_NAME, "GNU long name");
                if let Some(b) = b {
                    let s = cstr(&b);
                    if ty == b'L' {
                        self.pending.long_name = Some(s);
                    } else {
                        self.pending.long_link = Some(s);
                    }
                }
                return next.unwrap_or(Next::Continue);
            }
            b'x' | b'g' => {
                let (b, next) = self.meta(size, MAX_PAX, "pax extended header");
                if let Some(b) = b {
                    let (recs, err) = pax_records(&b);
                    if let Some(e) = err {
                        self.pending.damaged.push(format!("its pax header: {e}"));
                    }
                    if ty == b'g' {
                        for (k, v) in recs {
                            self.global.retain(|(gk, _)| *gk != k);
                            self.global.push((k, v));
                        }
                    } else {
                        self.pending.pax.extend(recs);
                    }
                }
                return next.unwrap_or(Next::Continue);
            }
            _ => {}
        }
        let pending = std::mem::take(&mut self.pending);
        let pax: Vec<(String, String)> = self
            .global
            .iter()
            .cloned()
            .chain(pending.pax.iter().cloned())
            .collect();
        let get = |k: &str| {
            pax.iter()
                .rev()
                .find(|(pk, _)| pk == k)
                .map(|(_, v)| v.as_str())
        };

        // Path.
        let mut path = cstr(&h[..100]);
        if var == Variant::Ustar {
            let prefix = cstr(&h[345..500]);
            if !prefix.is_empty() {
                path = format!("{prefix}/{path}");
            }
        }
        if let Some(n) = pending.long_name {
            path = n;
        }
        if let Some(p) = get("path") {
            path = p.to_string();
        }
        if let Some(n) = get("GNU.sparse.name") {
            path = n.to_string();
        }
        let mut link = cstr(&h[157..257]);
        if let Some(l) = pending.long_link {
            link = l;
        }
        if let Some(l) = get("linkpath") {
            link = l.to_string();
        }

        let kind = match ty {
            b'0' | b'7' => Kind::File,
            0 => {
                if path.ends_with('/') {
                    Kind::Dir
                } else {
                    Kind::File
                }
            }
            b'1' => Kind::Hardlink,
            b'2' => Kind::Symlink,
            b'3' => Kind::CharDevice,
            b'4' => Kind::BlockDevice,
            b'5' | b'D' => Kind::Dir,
            b'6' => Kind::Fifo,
            b'V' => Kind::VolumeLabel,
            b'S' | b'M' => Kind::File,
            _ => Kind::File,
        };
        let mut m = Member::new(path, kind);
        m.offset = hpos;
        m.resynced = std::mem::replace(&mut self.resynced, false);
        m.notes.extend(pending.damaged);
        if !matches!(ty, b'0'..=b'7' | 0 | b'S' | b'M' | b'V' | b'D') {
            m.notes.push(format!(
                "unknown type '{}': read as a regular file",
                (ty as char).escape_default()
            ));
        }
        m.mode = number(&h[100..108]).unwrap_or(0) as u32;
        m.uid = number(&h[108..116]).unwrap_or(0);
        m.gid = number(&h[116..124]).unwrap_or(0);
        m.mtime = number(&h[136..148]).map(|t| t as i64);
        if var != Variant::V7 {
            let u = cstr(&h[265..297]);
            let g = cstr(&h[297..329]);
            m.user = (!u.is_empty()).then_some(u);
            m.group = (!g.is_empty()).then_some(g);
            if matches!(kind, Kind::CharDevice | Kind::BlockDevice) {
                m.device = Some((
                    number(&h[329..337]).unwrap_or(0),
                    number(&h[337..345]).unwrap_or(0),
                ));
            }
        }
        if matches!(kind, Kind::Symlink | Kind::Hardlink) {
            m.link = Some(link);
        }
        // pax overrides.
        let mut stored = size;
        if let Some(v) = get("size").and_then(|v| v.parse::<u64>().ok()) {
            stored = v;
        }
        if let Some(t) = get("mtime").and_then(pax_time) {
            m.mtime = Some(t);
        }
        if let Some(v) = get("uid").and_then(|v| v.parse().ok()) {
            m.uid = v;
        }
        if let Some(v) = get("gid").and_then(|v| v.parse().ok()) {
            m.gid = v;
        }
        if let Some(v) = get("uname") {
            m.user = Some(v.to_string());
        }
        if let Some(v) = get("gname") {
            m.group = Some(v.to_string());
        }
        for (k, v) in &pending.pax {
            for pre in ["SCHILY.xattr.", "LIBARCHIVE.xattr."] {
                if let Some(name) = k.strip_prefix(pre) {
                    m.notes
                        .push(format!("extended attribute {name} ({} bytes)", v.len()));
                }
            }
            if k.starts_with("SCHILY.acl.") {
                m.notes.push(format!("ACL {k}"));
            }
        }
        // Data in the archive: none for links and devices.
        let data_len = match ty {
            b'1' | b'2' | b'3' | b'4' | b'6' => 0,
            _ => stored,
        };
        m.size = if matches!(kind, Kind::File) {
            data_len
        } else {
            0
        };
        let mut chunks: Vec<(u64, u64)> = vec![(0, data_len)];
        let mut lead: u64 = 0; // stored bytes before the file data (sparse 1.0 map)

        // Sparse files.
        let sparse_major = get("GNU.sparse.major");
        if ty == b'S' {
            match self.old_sparse(h, &mut m) {
                Ok(c) => chunks = c,
                Err(n) => {
                    self.push(m);
                    return n;
                }
            }
        } else if sparse_major == Some("1") {
            let real = get("GNU.sparse.realsize").and_then(|v| v.parse::<u64>().ok());
            match self.sparse_1_0(data_len) {
                Ok((map, used)) => {
                    lead = used;
                    m.size =
                        real.unwrap_or_else(|| map.iter().map(|c| c.0 + c.1).max().unwrap_or(0));
                    chunks = map;
                    m.notes.push("sparse file (GNU sparse 1.0)".into());
                }
                Err((why, n)) => {
                    m.size = real.unwrap_or(data_len);
                    m.notes.push(format!("sparse map unreadable: {why}"));
                    m.damage(0, m.size);
                    m.settle();
                    self.push(m);
                    return n;
                }
            }
        } else if let Some(map) = get("GNU.sparse.map") {
            let nums: Vec<u64> = map
                .split(',')
                .filter_map(|s| s.trim().parse().ok())
                .collect();
            chunks = nums
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| (c[0], c[1]))
                .collect();
            m.size = get("GNU.sparse.size")
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| chunks.iter().map(|c| c.0 + c.1).max().unwrap_or(0));
            m.notes.push("sparse file (GNU sparse 0.1)".into());
        } else if pending.pax.iter().any(|(k, _)| k == "GNU.sparse.offset") {
            let mut c = Vec::new();
            let mut off = None;
            for (k, v) in &pending.pax {
                match k.as_str() {
                    "GNU.sparse.offset" => off = v.parse::<u64>().ok(),
                    "GNU.sparse.numbytes" => {
                        if let (Some(o), Ok(n)) = (off.take(), v.parse::<u64>()) {
                            c.push((o, n));
                        }
                    }
                    _ => {}
                }
            }
            chunks = c;
            m.size = get("GNU.sparse.size")
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| chunks.iter().map(|c| c.0 + c.1).max().unwrap_or(0));
            m.notes.push("sparse file (GNU sparse 0.0)".into());
        }
        if !chunks.is_empty() && chunks.len() > 1 || ty == b'S' {
            // Sparse chunks must add up to the stored data.
            let sum: u64 = chunks.iter().map(|c| c.1).sum();
            if sum + lead != data_len {
                m.notes.push(format!(
                    "the sparse map covers {sum} bytes but {} are stored",
                    data_len - lead.min(data_len)
                ));
                chunks = vec![(0, data_len.saturating_sub(lead))];
                m.size = m.size.max(data_len - lead.min(data_len));
            }
        }
        if ty == b'M' {
            let off = number(&h[369..381]).unwrap_or(0);
            m.size = off + data_len;
            chunks = vec![(off, data_len)];
            m.damage(0, off);
            m.notes.push(format!(
                "GNU multi-volume continuation: bytes 0..{off} of this file are on the previous \
                 volume"
            ));
        }
        if ty == b'V' {
            m.notes.push("GNU tape volume label".into());
        }
        if ty == b'D' {
            m.notes
                .push("GNU dumpdir (directory listing data skipped)".into());
        }

        // Data.
        let carries = matches!(kind, Kind::File) && ty != b'V';
        let want = self.sink.begin(&m) && carries;
        let data_start = self.feed.pos() + lead;
        let stored_after_lead = data_len.saturating_sub(lead);
        let mut next = None;
        if carries {
            let n = self.report.members.len() as u64;
            let (p, err) = member_data(self.feed, self.sink, &mut m, want, &chunks, n);
            if let Some(e) = err {
                self.note(format!("extraction stopped: {e}"));
                self.stop = true;
                self.report.complete = false;
            }
            if !matches!(p, Passed::Complete) {
                let at = data_start
                    + match p {
                        Passed::LostSync(o) | Passed::Truncated(o) | Passed::Stopped(o) => o,
                        Passed::Complete => 0,
                    };
                if matches!(p, Passed::LostSync(_)) {
                    m.notes
                        .push(format!("data lost after stream byte {at} (length unknown)"));
                }
            }
            next = self.after(p, "member data");
        } else if data_len > 0 {
            let p = stream::skip(self.feed, stored_after_lead);
            next = self.after(p, "member data");
        }
        if next.is_none() {
            let p = stream::skip(self.feed, Self::pad(data_len));
            next = self.after(p, "padding");
        }
        m.settle();
        if carries && data_len > 0 {
            let idx = self.report.members.len();
            self.spans.push((idx, data_start, stored_after_lead));
        }
        self.sink.end(&m);
        self.report.members.push(m);
        next.unwrap_or(Next::Continue)
    }

    fn push(&mut self, mut m: Member) {
        m.settle();
        self.sink.begin(&m);
        self.sink.end(&m);
        self.report.members.push(m);
    }

    /// GNU old sparse: the map in the header and extension blocks.
    fn old_sparse(&mut self, h: &[u8], m: &mut Member) -> Result<Vec<(u64, u64)>, Next> {
        let mut chunks = Vec::new();
        let add = |b: &[u8], n: usize, chunks: &mut Vec<(u64, u64)>| {
            for i in 0..n {
                let e = &b[i * 24..i * 24 + 24];
                let (Some(o), Some(l)) = (number(&e[..12]), number(&e[12..])) else {
                    continue;
                };
                if o == 0 && l == 0 && e.iter().all(|&x| x == 0) {
                    continue;
                }
                if chunks.len() < MAX_SPARSE {
                    chunks.push((o, l));
                }
            }
        };
        add(&h[386..482], 4, &mut chunks);
        let mut ext = h[482] != 0;
        while ext {
            let (b, p) = take(self.feed, BLOCK);
            match b {
                Some(b) => {
                    add(&b[..504], 21, &mut chunks);
                    ext = b[504] != 0;
                }
                None => {
                    m.notes.push("a sparse extension block is damaged".into());
                    m.size = number(&h[483..495]).unwrap_or(0);
                    m.damage(0, m.size);
                    let n = self.after(p, "sparse map").unwrap_or(Next::Resync);
                    return Err(n);
                }
            }
        }
        m.size = number(&h[483..495])
            .unwrap_or_else(|| chunks.iter().map(|c| c.0 + c.1).max().unwrap_or(0));
        m.notes.push("sparse file (GNU old format)".into());
        Ok(chunks)
    }

    /// GNU sparse 1.0: a decimal map at the start of the data, padded to a
    /// block. Returns the map and the stored bytes it took.
    #[allow(clippy::type_complexity)]
    fn sparse_1_0(&mut self, data_len: u64) -> Result<(Vec<(u64, u64)>, u64), (String, Next)> {
        let mut text: Vec<u8> = Vec::new();
        let mut used = 0u64;
        loop {
            if used + BLOCK > data_len || used > (16 << 20) {
                let n = stream::skip(self.feed, data_len - used + Self::pad(data_len));
                return Err((
                    "the map is larger than the data".into(),
                    self.after(n, "padding").unwrap_or(Next::Continue),
                ));
            }
            let (b, p) = take(self.feed, BLOCK);
            used += BLOCK;
            let Some(b) = b else {
                let n = self.after(p, "sparse map").unwrap_or(Next::Resync);
                return Err(("the map is in missing bytes".into(), n));
            };
            text.extend_from_slice(&b);
            // Enough lines?
            let lines: Vec<&[u8]> = text.split(|&c| c == b'\n').collect();
            if lines.len() < 2 {
                continue;
            }
            let Some(count) = std::str::from_utf8(lines[0])
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
            else {
                let n = stream::skip(self.feed, data_len - used + Self::pad(data_len));
                return Err((
                    "bad entry count".into(),
                    self.after(n, "padding").unwrap_or(Next::Continue),
                ));
            };
            if count > MAX_SPARSE {
                let n = stream::skip(self.feed, data_len - used + Self::pad(data_len));
                return Err((
                    "too many entries".into(),
                    self.after(n, "padding").unwrap_or(Next::Continue),
                ));
            }
            // Complete lines are all but the last piece.
            if lines.len() - 1 < 1 + 2 * count {
                continue;
            }
            let mut map = Vec::with_capacity(count);
            for i in 0..count {
                let o = std::str::from_utf8(lines[1 + 2 * i])
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok());
                let l = std::str::from_utf8(lines[2 + 2 * i])
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok());
                match (o, l) {
                    (Some(o), Some(l)) => map.push((o, l)),
                    _ => {
                        let n = stream::skip(self.feed, data_len - used + Self::pad(data_len));
                        return Err((
                            "bad map entry".into(),
                            self.after(n, "padding").unwrap_or(Next::Continue),
                        ));
                    }
                }
            }
            return Ok((map, used));
        }
    }
}
