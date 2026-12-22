// SPDX-License-Identifier: GPL-3.0-or-later
//! `firmware hash-package`: carve candidate firmware images out of a vendor
//! update package, offline, and hash them. Only generic containers are opened:
//! ZIP, Microsoft Cabinet (uncompressed, MSZIP, LZX), 7z, gzip, PE overlays
//! (data appended to an executable, as self-extracting installers do) and
//! archives embedded in a blob. Everything else is a raw blob, kept as a
//! candidate when its size and content look like a firmware image.
//!
//! Nothing is written unless the caller asks for the carved files; the
//! repository stores only the resulting hashes (docs/DB.md).
//!
//! Every parser is bounded: nesting depth, member count, the size of each
//! unpacked member and the total unpacked bytes are limited, and hostile input
//! yields warnings, never a panic or an unbounded allocation (see the fuzz
//! tests).
//!
//! Provenance: original code. Formats from their public specifications:
//! PKWARE APPNOTE.TXT 6.3 (ZIP, ZIP64), [MS-CAB] Microsoft Cabinet Format,
//! RFC 1951/1952 (DEFLATE, gzip), the Microsoft PE/COFF specification (section
//! table, certificate table). 7z decoding is the `sevenz-rust2` crate; LZX is
//! the `lzxd` crate; DEFLATE is `miniz_oxide`.

mod cab;
mod gzip;
mod pe;
mod sevenz;
mod zip;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Limits and thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Options {
    /// Containers nested deeper than this are listed but not opened.
    pub max_depth: u32,
    /// Leaves smaller than this are not candidates.
    pub min_size: u64,
    /// Largest unpacked member.
    pub max_member: u64,
    /// Total unpacked bytes across the whole package.
    pub max_total: u64,
    /// Most members visited.
    pub max_entries: usize,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            max_depth: 4,
            min_size: 4096,
            max_member: 512 << 20,
            max_total: 2 << 30,
            max_entries: 20_000,
        }
    }
}

/// What a node of the package is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Zip,
    Cab,
    SevenZ,
    Gzip,
    /// A Windows executable (installer, flasher): opened for its overlay and
    /// embedded archives, never a candidate itself.
    Pe,
    /// Data appended after a PE's last section.
    Overlay,
    /// Anything else.
    Blob,
    /// Mostly printable text (readme, script, INF).
    Text,
}

impl Kind {
    fn is_container(self) -> bool {
        matches!(
            self,
            Kind::Zip | Kind::Cab | Kind::SevenZ | Kind::Gzip | Kind::Pe
        )
    }
}

/// One node: the package itself, a member, an overlay or an embedded archive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// `package!member!member`; embedded archives as `@0x1234`.
    pub path: String,
    pub kind: Kind,
    pub size: u64,
    pub sha256: String,
    pub depth: u32,
    /// Kept as a firmware candidate.
    pub candidate: bool,
    /// Why it is (or is not) a candidate.
    pub reasons: Vec<String>,
    /// Shannon entropy in bits per byte (0-8), sampled.
    pub entropy: f32,
}

/// The result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub package: String,
    pub size: u64,
    pub sha256: String,
    pub nodes: Vec<Node>,
    pub warnings: Vec<String>,
    /// The run was stopped (Ctrl-C) before the end.
    pub stopped: bool,
    pub options: Options,
}

impl Report {
    /// The candidates only.
    pub fn candidates(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter().filter(|n| n.candidate)
    }
}

/// A progress event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub path: String,
    pub nodes: usize,
    pub unpacked_bytes: u64,
}

/// A member found inside a container.
pub(crate) struct Member {
    pub name: String,
    pub data: Vec<u8>,
}

/// What a container parser returns: members and warnings.
#[derive(Default)]
pub(crate) struct Opened {
    pub members: Vec<Member>,
    pub warnings: Vec<String>,
}

/// The budget shared by every parser.
pub(crate) struct Budget {
    pub max_member: u64,
    pub left: u64,
    pub entries_left: usize,
}

impl Budget {
    /// Reserves `n` bytes for one member, or explains why not.
    pub fn take(&mut self, n: u64) -> Result<(), String> {
        if n > self.max_member {
            return Err(format!(
                "member of {n} bytes exceeds the {} byte limit",
                self.max_member
            ));
        }
        if n > self.left {
            return Err(format!(
                "the total unpacked-size limit is reached ({n} more bytes wanted)"
            ));
        }
        if self.entries_left == 0 {
            return Err("the member-count limit is reached".into());
        }
        self.left -= n;
        self.entries_left -= 1;
        Ok(())
    }
}

pub(crate) fn le16(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}

pub(crate) fn le32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

pub(crate) fn le64(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// CRC-32 (ISO-HDLC, as ZIP and gzip use).
pub(crate) fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *e = c;
        }
        t
    });
    !data.iter().fold(!0u32, |c, &b| {
        t[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8)
    })
}

pub fn sha256_hex(data: &[u8]) -> String {
    let d = Sha256::digest(data);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Shannon entropy of up to 1 MiB sampled evenly.
fn entropy(data: &[u8]) -> f32 {
    if data.is_empty() {
        return 0.0;
    }
    let mut hist = [0u64; 256];
    let step = (data.len() / (1 << 20)).max(1);
    let mut n = 0u64;
    for b in data.iter().step_by(step) {
        hist[usize::from(*b)] += 1;
        n += 1;
    }
    let n = n as f64;
    let h: f64 = hist
        .iter()
        .filter(|c| **c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum();
    h as f32
}

fn is_text(data: &[u8]) -> bool {
    let sample = &data[..data.len().min(64 << 10)];
    if sample.is_empty() {
        return false;
    }
    let printable = sample
        .iter()
        .filter(|&&b| b == b'\n' || b == b'\r' || b == b'\t' || (0x20..0x7f).contains(&b))
        .count();
    printable * 100 >= sample.len() * 95
}

fn detect(data: &[u8]) -> Kind {
    if data.starts_with(b"PK\x03\x04") || data.starts_with(b"PK\x05\x06") {
        Kind::Zip
    } else if cab::looks_like(data) {
        Kind::Cab
    } else if data.starts_with(sevenz::SIGNATURE) {
        Kind::SevenZ
    } else if data.starts_with(&[0x1f, 0x8b, 0x08]) {
        Kind::Gzip
    } else if pe::looks_like(data) {
        Kind::Pe
    } else if is_text(data) {
        Kind::Text
    } else {
        Kind::Blob
    }
}

/// Extensions of files that are documentation, tools or metadata, not images.
const NOT_FIRMWARE: &[&str] = &[
    "txt", "htm", "html", "pdf", "rtf", "doc", "docx", "inf", "cat", "ini", "xml", "json", "sys",
    "dll", "exe", "msi", "ico", "bmp", "png", "jpg", "gif", "chm", "hlp", "cfg", "bat", "cmd",
    "sh", "py", "md", "lnk", "url", "ttf", "mui", "manifest",
];

/// Extensions often used for firmware images.
const FIRMWARE_EXT: &[&str] = &[
    "bin", "fw", "rom", "img", "enc", "dat", "hex", "fwh", "lod", "ufw", "pkg", "cap",
];

fn classify_leaf(
    name: &str,
    kind: Kind,
    data: &[u8],
    ent: f32,
    opts: &Options,
) -> (bool, Vec<String>) {
    let mut reasons = Vec::new();
    let size = data.len() as u64;
    let base = name
        .rsplit(['!', '/', '\\'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    let ext = base
        .rsplit_once('.')
        .map(|(_, e)| e.to_string())
        .unwrap_or_default();
    if kind == Kind::Text {
        return (false, vec!["text".into()]);
    }
    if size < opts.min_size {
        return (false, vec![format!("smaller than {} bytes", opts.min_size)]);
    }
    if NOT_FIRMWARE.contains(&ext.as_str()) {
        return (
            false,
            vec![format!(".{ext} is documentation, a tool or metadata")],
        );
    }
    if data.iter().all(|&b| b == data[0]) {
        return (false, vec!["a single repeated byte (padding)".into()]);
    }
    if size.is_power_of_two() {
        reasons.push("size is a power of two".into());
    } else if size.is_multiple_of(4096) {
        reasons.push("size is a multiple of 4 KiB".into());
    }
    if FIRMWARE_EXT.contains(&ext.as_str()) {
        reasons.push(format!("extension .{ext}"));
    }
    if ["fw", "firm", "rom", "boot", "loader", "image", "flash"]
        .iter()
        .any(|k| base.contains(k))
    {
        reasons.push("the name suggests firmware".into());
    }
    if ent > 7.5 {
        reasons.push(format!(
            "high entropy ({ent:.2} bits/byte): compressed or encrypted"
        ));
    } else if ent < 1.0 {
        reasons.push(format!("low entropy ({ent:.2} bits/byte): mostly padding"));
    }
    if kind == Kind::Overlay {
        reasons.push("data appended to an executable".into());
    }
    if reasons.is_empty() {
        reasons.push("an unrecognised blob".into());
    }
    (true, reasons)
}

struct Walker<'a> {
    /// Keep candidates' bytes (for extraction).
    keep: bool,
    kept: std::collections::HashMap<String, Vec<u8>>,
    opts: Options,
    budget: Budget,
    nodes: Vec<Node>,
    warnings: Vec<String>,
    progress: &'a mut dyn FnMut(&Progress),
    stop: &'a dyn Fn() -> bool,
    stopped: bool,
    unpacked: u64,
}

impl Walker<'_> {
    fn visit(&mut self, path: String, data: &[u8], depth: u32, forced: Option<Kind>) {
        if self.stopped || (self.stop)() {
            self.stopped = true;
            return;
        }
        let kind = forced.unwrap_or_else(|| detect(data));
        let ent = entropy(data);
        let (candidate, mut reasons) = if kind.is_container() {
            (false, vec![format!("{kind:?} container").to_lowercase()])
        } else {
            classify_leaf(&path, kind, data, ent, &self.opts)
        };
        if kind == Kind::Pe {
            reasons = vec!["a Windows executable (installer or flasher), not an image".into()];
        }
        if candidate && self.keep {
            self.kept.insert(path.clone(), data.to_vec());
        }
        self.nodes.push(Node {
            path: path.clone(),
            kind,
            size: data.len() as u64,
            sha256: sha256_hex(data),
            depth,
            candidate,
            reasons,
            entropy: ent,
        });
        (self.progress)(&Progress {
            path: path.clone(),
            nodes: self.nodes.len(),
            unpacked_bytes: self.unpacked,
        });
        if !kind.is_container() {
            if matches!(kind, Kind::Blob | Kind::Overlay) && depth < self.opts.max_depth {
                self.scan_embedded(&path, data, depth);
            }
            return;
        }
        if depth >= self.opts.max_depth {
            self.warnings.push(format!(
                "{path}: nested deeper than {}; not opened",
                self.opts.max_depth
            ));
            return;
        }
        match kind {
            Kind::Pe => {
                let mut sections_end = data.len();
                match pe::overlay(data) {
                    Ok(Some((start, end))) => {
                        sections_end = start;
                        let ov = &data[start..end];
                        if !ov.is_empty() {
                            // The overlay is usually an archive itself; else a
                            // leaf that is scanned for embedded archives.
                            let forced = matches!(detect(ov), Kind::Blob | Kind::Text)
                                .then_some(Kind::Overlay);
                            self.visit(format!("{path}!overlay@{start:#x}"), ov, depth + 1, forced);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => self.warnings.push(format!("{path}: {e}")),
                }
                // Archives embedded in the sections (resources) too.
                self.scan_embedded(&path, &data[..sections_end], depth);
            }
            _ => {
                let opened = match kind {
                    Kind::Zip => zip::open(data, &mut self.budget),
                    Kind::Cab => cab::open(data, &mut self.budget),
                    Kind::SevenZ => sevenz::open(data, &mut self.budget),
                    Kind::Gzip => gzip::open(&path, data, &mut self.budget),
                    _ => Opened::default(),
                };
                for w in opened.warnings {
                    self.warnings.push(format!("{path}: {w}"));
                }
                for m in opened.members {
                    self.unpacked += m.data.len() as u64;
                    let name: String = m
                        .name
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(512)
                        .collect();
                    self.visit(format!("{path}!{name}"), &m.data, depth + 1, None);
                    if self.stopped {
                        return;
                    }
                }
            }
        }
    }

    /// Looks for ZIP, CAB and 7z archives inside a blob (self-extractors,
    /// resources, concatenations) and visits each once.
    fn scan_embedded(&mut self, path: &str, data: &[u8], depth: u32) {
        let mut found = 0usize;
        for (off, len, kind) in embedded(data) {
            if off == 0 && len == data.len() {
                continue;
            }
            found += 1;
            if found > 64 {
                self.warnings.push(format!(
                    "{path}: more than 64 embedded archives; the rest are skipped"
                ));
                break;
            }
            self.visit(
                format!("{path}@{off:#x}"),
                &data[off..off + len],
                depth + 1,
                Some(kind),
            );
            if self.stopped {
                return;
            }
        }
    }
}

/// Archives found inside `data`: (offset, length, kind), non-overlapping.
fn embedded(data: &[u8]) -> Vec<(usize, usize, Kind)> {
    let mut out: Vec<(usize, usize, Kind)> = Vec::new();
    if let Some((s, e)) = zip::embedded_span(data) {
        out.push((s, e - s, Kind::Zip));
    }
    let mut hits = 0;
    for (i, w) in data.windows(4).enumerate() {
        if hits > 4096 {
            break;
        }
        if w == b"MSCF" {
            hits += 1;
            if let Some(len) = cab::span(&data[i..]) {
                out.push((i, len, Kind::Cab));
            }
        } else if w == &sevenz::SIGNATURE[..4] {
            hits += 1;
            if let Some(len) = sevenz::span(&data[i..]) {
                out.push((i, len, Kind::SevenZ));
            }
        }
    }
    out.sort_by_key(|x| (x.0, std::cmp::Reverse(x.1)));
    let mut kept: Vec<(usize, usize, Kind)> = Vec::new();
    for x in out {
        if kept.last().is_some_and(|k| x.0 < k.0 + k.1) {
            continue;
        }
        kept.push(x);
    }
    kept
}

/// Carves `data` (the package named `name`).
pub fn carve(
    name: &str,
    data: &[u8],
    opts: Options,
    progress: &mut dyn FnMut(&Progress),
    stop: &dyn Fn() -> bool,
) -> Report {
    walk(name, data, opts, progress, stop, false).0
}

/// The bytes of every candidate of `data`, by node path (for writing the
/// carved images out).
pub fn candidate_bytes(
    name: &str,
    data: &[u8],
    opts: Options,
) -> std::collections::HashMap<String, Vec<u8>> {
    walk(name, data, opts, &mut |_| {}, &|| false, true).1
}

fn walk(
    name: &str,
    data: &[u8],
    opts: Options,
    progress: &mut dyn FnMut(&Progress),
    stop: &dyn Fn() -> bool,
    keep: bool,
) -> (Report, std::collections::HashMap<String, Vec<u8>>) {
    let mut w = Walker {
        keep,
        kept: std::collections::HashMap::new(),
        opts,
        budget: Budget {
            max_member: opts.max_member,
            left: opts.max_total,
            entries_left: opts.max_entries,
        },
        nodes: Vec::new(),
        warnings: Vec::new(),
        progress,
        stop,
        stopped: false,
        unpacked: 0,
    };
    w.visit(name.to_string(), data, 0, None);
    let kept = std::mem::take(&mut w.kept);
    (
        Report {
            package: name.to_string(),
            size: data.len() as u64,
            sha256: sha256_hex(data),
            nodes: w.nodes,
            warnings: w.warnings,
            stopped: w.stopped,
            options: opts,
        },
        kept,
    )
}

#[cfg(test)]
pub(crate) mod tests;
