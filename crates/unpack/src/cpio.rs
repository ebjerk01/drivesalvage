// SPDX-License-Identifier: GPL-3.0-or-later
//! cpio with damage: old binary (either byte order), odc (portable ASCII
//! octal), newc (SVR4 ASCII hex) and crc (newc with a data checksum).
//!
//! Walked once like tar: a header that is missing or invalid is skipped by
//! searching forward byte by byte for the next valid header (magic, digits,
//! a sane name size and the name's terminating NUL). In the crc format each
//! file's checksum (the 32-bit sum of its data bytes) is verified. newc
//! hard links carry their data in the last entry of the group; the empty
//! entries before it are listed as hard links to it.
//!
//! Provenance: written from the cpio(5) manual pages (the FreeBSD/libarchive
//! `cpio(5)` page describing the binary, odc, newc and crc headers, padding
//! and hard link conventions, and the GNU cpio manual's format list) and
//! POSIX.1-1988 `c_mode` file type bits. No cpio source was read; GNU cpio
//! 2.15 and bsdcpio made the test archives.

use std::collections::HashMap;

use crate::stream::{self, member_data, take, Feed, Passed};
use crate::{Kind, LostRegion, Member, Options, Progress, Report, Sink};

/// Largest name.
const MAX_NAME: u64 = 1 << 16;
/// Largest symlink target.
const MAX_LINK: u64 = 1 << 16;

/// Header variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    /// Old binary, little-endian words.
    BinLe,
    /// Old binary, big-endian words.
    BinBe,
    /// odc: ASCII octal.
    Odc,
    /// newc: ASCII hex.
    Newc,
    /// crc: newc with a checksum.
    Crc,
}

impl Variant {
    /// Name.
    pub fn name(self) -> &'static str {
        match self {
            Variant::BinLe => "binary little-endian",
            Variant::BinBe => "binary big-endian",
            Variant::Odc => "odc",
            Variant::Newc => "newc",
            Variant::Crc => "crc",
        }
    }

    fn header_len(self) -> usize {
        match self {
            Variant::BinLe | Variant::BinBe => 26,
            Variant::Odc => 76,
            Variant::Newc | Variant::Crc => 110,
        }
    }

    /// Alignment of the name end and data end.
    fn align(self) -> u64 {
        match self {
            Variant::BinLe | Variant::BinBe => 2,
            Variant::Odc => 1,
            Variant::Newc | Variant::Crc => 4,
        }
    }
}

/// A parsed header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Variant.
    pub variant: Variant,
    /// Device (major, minor) of the file.
    pub dev: (u64, u64),
    /// Inode.
    pub ino: u64,
    /// Mode.
    pub mode: u32,
    /// Owner.
    pub uid: u64,
    /// Group.
    pub gid: u64,
    /// Links.
    pub nlink: u64,
    /// Device number of a device node.
    pub rdev: (u64, u64),
    /// mtime.
    pub mtime: u64,
    /// Name size including the NUL.
    pub namesize: u64,
    /// Data size.
    pub filesize: u64,
    /// crc checksum.
    pub check: u64,
}

fn hex(f: &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for &b in f {
        v = v * 16 + (b as char).to_digit(16)? as u64;
    }
    Some(v)
}

fn oct(f: &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for &b in f {
        if !(b'0'..=b'7').contains(&b) {
            return None;
        }
        v = v * 8 + (b - b'0') as u64;
    }
    Some(v)
}

/// Parse a header at the start of `b` (needs the fixed part only).
pub fn parse_header(b: &[u8]) -> Option<Header> {
    if b.len() >= 110 && (&b[..6] == b"070701" || &b[..6] == b"070702") {
        let f = |i: usize| hex(&b[6 + i * 8..14 + i * 8]);
        return Some(Header {
            variant: if b[5] == b'1' {
                Variant::Newc
            } else {
                Variant::Crc
            },
            ino: f(0)?,
            mode: f(1)? as u32,
            uid: f(2)?,
            gid: f(3)?,
            nlink: f(4)?,
            mtime: f(5)?,
            filesize: f(6)?,
            dev: (f(7)?, f(8)?),
            rdev: (f(9)?, f(10)?),
            namesize: f(11)?,
            check: f(12)?,
        });
    }
    if b.len() >= 76 && &b[..6] == b"070707" {
        let dev = oct(&b[6..12])?;
        return Some(Header {
            variant: Variant::Odc,
            dev: (dev >> 8, dev & 0xff),
            ino: oct(&b[12..18])?,
            mode: oct(&b[18..24])? as u32,
            uid: oct(&b[24..30])?,
            gid: oct(&b[30..36])?,
            nlink: oct(&b[36..42])?,
            rdev: {
                let r = oct(&b[42..48])?;
                (r >> 8, r & 0xff)
            },
            mtime: oct(&b[48..59])?,
            namesize: oct(&b[59..65])?,
            filesize: oct(&b[65..76])?,
            check: 0,
        });
    }
    if b.len() >= 26 {
        let le = b[..2] == [0xc7, 0x71];
        let be = b[..2] == [0x71, 0xc7];
        if le || be {
            let w = |i: usize| -> u64 {
                let x = [b[i * 2], b[i * 2 + 1]];
                (if le {
                    u16::from_le_bytes(x)
                } else {
                    u16::from_be_bytes(x)
                }) as u64
            };
            let dev = w(1);
            let rdev = w(7);
            return Some(Header {
                variant: if le { Variant::BinLe } else { Variant::BinBe },
                dev: (dev >> 8, dev & 0xff),
                ino: w(2),
                mode: w(3) as u32,
                uid: w(4),
                gid: w(5),
                nlink: w(6),
                rdev: (rdev >> 8, rdev & 0xff),
                mtime: (w(8) << 16) | w(9),
                namesize: w(10),
                filesize: (w(11) << 16) | w(12),
                check: 0,
            });
        }
    }
    None
}

fn pad(len: u64, a: u64) -> u64 {
    (a - len % a) % a
}

/// A plausible header at the start of `b` for the byte-by-byte search.
fn candidate(b: &[u8]) -> bool {
    let Some(h) = parse_header(b) else {
        return false;
    };
    if h.namesize == 0 || h.namesize > MAX_NAME {
        return false;
    }
    let hl = h.variant.header_len();
    let end = hl + h.namesize as usize;
    match b.get(hl..end) {
        Some(name) => name[name.len() - 1] == 0 && !name[..name.len() - 1].contains(&0),
        // The name is beyond what is buffered: accept on the header alone.
        None => true,
    }
}

fn kind_of(mode: u32) -> Kind {
    match mode & 0o170000 {
        0o100000 => Kind::File,
        0o040000 => Kind::Dir,
        0o120000 => Kind::Symlink,
        0o020000 => Kind::CharDevice,
        0o060000 => Kind::BlockDevice,
        0o010000 => Kind::Fifo,
        0o140000 => Kind::Socket,
        0 => Kind::File,
        _ => Kind::Other,
    }
}

/// Sums the data (crc format) on the way to the real sink.
struct SumSink<'s> {
    inner: &'s mut dyn Sink,
    sum: u32,
    want: bool,
}

impl Sink for SumSink<'_> {
    fn begin(&mut self, m: &Member) -> bool {
        self.inner.begin(m)
    }
    fn data(&mut self, off: u64, bytes: &[u8]) -> Result<(), String> {
        for &b in bytes {
            self.sum = self.sum.wrapping_add(b as u32);
        }
        if self.want {
            self.inner.data(off, bytes)
        } else {
            Ok(())
        }
    }
    fn end(&mut self, m: &Member) {
        self.inner.end(m)
    }
    fn cancelled(&self) -> bool {
        self.inner.cancelled()
    }
    fn progress(&mut self, p: Progress) {
        self.inner.progress(p)
    }
}

struct Reader<'f, 'a> {
    feed: &'f mut Feed<'a>,
    sink: &'f mut dyn Sink,
    report: &'f mut Report,
    opts: &'f Options,
    variant: Option<Variant>,
    resynced: bool,
    stop: bool,
    /// newc hard links waiting for the entry with the data.
    deferred: HashMap<(u64, u64, u64), Vec<Member>>,
    /// (dev, ino) -> path of the entry that had the data.
    seen: HashMap<(u64, u64, u64), String>,
}

enum Next {
    Continue,
    Resync,
    End,
}

/// Read a cpio stream.
pub fn read(feed: &mut Feed<'_>, opts: &Options, sink: &mut dyn Sink, report: &mut Report) {
    let mut r = Reader {
        feed,
        sink,
        report,
        opts,
        variant: None,
        resynced: false,
        stop: false,
        deferred: HashMap::new(),
        seen: HashMap::new(),
    };
    r.run();
    // Read to the end so a compression layer checks its last trailer.
    if !r.stop && r.report.complete && !r.feed.layer().kind.is_empty() {
        let sink = &*r.sink;
        if !r.feed.drain(&|| sink.cancelled()) {
            r.report.complete = false;
        }
    }
    // Hard links whose data never came.
    let left: Vec<Member> = r.deferred.drain().flat_map(|(_, v)| v).collect();
    for mut m in left {
        m.notes
            .push("a hard link whose data entry was not found (lost or never written)".into());
        m.settle();
        r.sink.begin(&m);
        r.sink.end(&m);
        r.report.members.push(m);
    }
    if let Some(v) = r.variant {
        r.report.variant = Some(v.name().into());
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

    fn run(&mut self) {
        let mut trailer = false;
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
                let p = Progress {
                    done: self.feed.src_pos(),
                    total: self.feed.total(),
                    members: self.report.members.len() as u64,
                };
                self.sink.progress(p);
            }
            self.feed.fill(110);
            let hpos = self.feed.pos();
            let d = self.feed.data();
            if d.is_empty() {
                if self.feed.hole().is_some() {
                    self.feed.skip_hole(u64::MAX);
                    self.note(format!(
                        "bytes missing where a header should be at stream byte {hpos}"
                    ));
                    if !self.resync(hpos, "missing bytes") {
                        break;
                    }
                    continue;
                }
                break;
            }
            let h = match parse_header(d) {
                Some(h) if h.namesize > 0 && h.namesize <= MAX_NAME => h,
                _ => {
                    // Zero padding after the trailer is normal; anything
                    // else is damage.
                    if trailer && d.iter().all(|&b| b == 0) {
                        break;
                    }
                    let complete_header = d.len() >= 110 || self.feed.more();
                    self.note(format!(
                        "no valid header at stream byte {hpos}{}: searching for the next one",
                        if complete_header {
                            ""
                        } else {
                            " (bytes missing)"
                        }
                    ));
                    self.feed.consume(1);
                    if !self.resync(hpos, "damaged header") {
                        break;
                    }
                    continue;
                }
            };
            if trailer {
                // A new archive after the trailer (concatenated, or a later
                // write): keep reading.
                self.note(format!("another archive starts at stream byte {hpos}"));
                trailer = false;
            }
            self.variant.get_or_insert(h.variant);
            self.feed.consume(h.variant.header_len());
            match self.member(h, hpos) {
                (Next::Continue, t) => trailer |= t,
                (Next::Resync, _) => {
                    let at = self.feed.pos();
                    if !self.resync(at, "after damage inside a member") {
                        break;
                    }
                }
                (Next::End, _) => break,
            }
        }
        if !trailer && self.report.complete && !self.stop {
            self.note("no TRAILER!!! entry: the archive is truncated or damaged at its end".into());
        }
    }

    fn resync(&mut self, from: u64, why: &str) -> bool {
        let cancel = || false;
        let found = stream::resync(self.feed, 110, &mut candidate, &cancel);
        let to = self.feed.pos();
        if to > from && self.report.lost_regions.len() < 10000 {
            self.report.lost_regions.push(LostRegion {
                start: from,
                end: to,
                reason: why.into(),
            });
        }
        self.resynced = found;
        if found {
            self.note(format!("resynced at a header at stream byte {to}"));
        }
        found
    }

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

    /// One member after its fixed header; also says whether it was the
    /// trailer.
    fn member(&mut self, h: Header, hpos: u64) -> (Next, bool) {
        let v = h.variant;
        let (name, p) = take(self.feed, h.namesize);
        if let Some(n) = self.after(p, "a name") {
            return (n, false);
        }
        let Some(name) = name else {
            self.note(format!(
                "the name of the entry at stream byte {hpos} is in missing bytes"
            ));
            return (Next::Resync, false);
        };
        let name_end = v.header_len() as u64 + h.namesize;
        let p = stream::skip(self.feed, pad(name_end, v.align()));
        if let Some(n) = self.after(p, "padding") {
            return (n, false);
        }
        let nlen = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        let path = String::from_utf8_lossy(&name[..nlen]).into_owned();
        if path == "TRAILER!!!" {
            let p = stream::skip(self.feed, h.filesize + pad(h.filesize, v.align()));
            return (self.after(p, "the trailer").unwrap_or(Next::Continue), true);
        }
        let kind = kind_of(h.mode);
        let mut m = Member::new(path, kind);
        m.offset = hpos;
        m.resynced = std::mem::replace(&mut self.resynced, false);
        m.mode = h.mode;
        m.uid = h.uid;
        m.gid = h.gid;
        m.mtime = Some(h.mtime as i64);
        if matches!(kind, Kind::CharDevice | Kind::BlockDevice) {
            m.device = Some(h.rdev);
        }
        let key = (h.dev.0, h.dev.1, h.ino);
        let data_pad = pad(h.filesize, v.align());

        if kind == Kind::Symlink {
            if h.filesize > MAX_LINK {
                m.notes.push("symlink target too long (ignored)".into());
                let p = stream::skip(self.feed, h.filesize + data_pad);
                let n = self.after(p, "a symlink target");
                self.push(m);
                return (n.unwrap_or(Next::Continue), false);
            }
            let (t, p) = take(self.feed, h.filesize);
            let n = self.after(p, "a symlink target");
            match t {
                Some(t) => m.link = Some(String::from_utf8_lossy(&t).into_owned()),
                None => {
                    m.notes
                        .push("the symlink target is in missing bytes".into());
                    m.status = crate::Status::Lost;
                }
            }
            if n.is_none() {
                let p = stream::skip(self.feed, data_pad);
                let n2 = self.after(p, "padding");
                self.push(m);
                return (n2.unwrap_or(Next::Continue), false);
            }
            self.push(m);
            return (n.unwrap_or(Next::Continue), false);
        }

        // Hard links.
        if kind == Kind::File && h.nlink > 1 {
            if h.filesize == 0 {
                if let Some(target) = self.seen.get(&key) {
                    m.kind = Kind::Hardlink;
                    m.link = Some(target.clone());
                    self.push(m);
                    return (Next::Continue, false);
                }
                if matches!(v, Variant::Newc | Variant::Crc) {
                    self.deferred.entry(key).or_default().push(m);
                    return (Next::Continue, false);
                }
            } else {
                self.seen.insert(key, m.path.clone());
            }
        }

        m.size = if kind == Kind::File { h.filesize } else { 0 };
        let carries = kind == Kind::File;
        let mut next = None;
        if carries {
            let want = self.sink.begin(&m);
            let mut ss = SumSink {
                inner: &mut *self.sink,
                sum: 0,
                want,
            };
            let n = self.report.members.len() as u64;
            let (p, err) = member_data(self.feed, &mut ss, &mut m, true, &[(0, h.filesize)], n);
            let sum = ss.sum;
            if let Some(e) = err {
                self.note(format!("extraction stopped: {e}"));
                self.stop = true;
                self.report.complete = false;
            }
            if v == Variant::Crc && p == Passed::Complete && m.damaged.is_empty() {
                let ok = sum as u64 == h.check;
                m.checksum_ok = Some(ok);
                if !ok {
                    m.notes.push(format!(
                        "the crc checksum does not match (recorded {:08x}, data {sum:08x})",
                        h.check
                    ));
                }
            }
            next = self.after(p, "member data");
            if next.is_none() {
                let p = stream::skip(self.feed, data_pad);
                next = self.after(p, "padding");
            }
            m.settle();
            self.sink.end(&m);
        } else {
            if h.filesize > 0 {
                let p = stream::skip(self.feed, h.filesize + data_pad);
                next = self.after(p, "member data");
            }
            m.settle();
            self.sink.begin(&m);
            self.sink.end(&m);
        }
        let path = m.path.clone();
        self.report.members.push(m);
        // Earlier empty entries of a newc hard link group.
        if let Some(group) = self.deferred.remove(&key) {
            for mut l in group {
                l.kind = Kind::Hardlink;
                l.link = Some(path.clone());
                self.push(l);
            }
        }
        (next.unwrap_or(Next::Continue), false)
    }

    fn push(&mut self, mut m: Member) {
        if m.status != crate::Status::Lost {
            m.settle();
        }
        self.sink.begin(&m);
        self.sink.end(&m);
        self.report.members.push(m);
    }
}
