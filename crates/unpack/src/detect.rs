// SPDX-License-Identifier: GPL-3.0-or-later
//! What an input is: a compression layer and an archive format.
//!
//! Provenance: original code. Signatures from the public format documents:
//! gzip (RFC 1952 2.3.1: 1F 8B, CM 8), bzip2 (`BZh` + level + the block
//! magic 31 41 59 26 53 59 or the end-of-stream magic 17 72 45 38 50 90, as
//! described in the public bzip2 format write-ups), xz ("The .xz File
//! Format" 1.2.1, 2.1.1.1: FD 37 7A 58 5A 00), zstd (RFC 8878 3.1.1:
//! 28 B5 2F FD), zip (APPNOTE.TXT 4.3.7, 4.3.16: `PK\3\4`, `PK\5\6`), cpio
//! (cpio(5): `070701`, `070702`, `070707`, binary 070707 in either byte
//! order), tar (POSIX ustar: the header checksum) and MTF (Microsoft Tape
//! Format 1.00a, 5.1: a descriptor block type and its header checksum).

use std::collections::VecDeque;
use std::io;

use serde::Serialize;

use crate::input::{Input, Run};
use crate::stream::{Piece, Stream};
use crate::{mtf, tar, zip, Layer, Options};

/// Archive format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// tar (v7, ustar, GNU, pax).
    Tar,
    /// cpio (binary, odc, newc, crc).
    Cpio,
    /// zip.
    Zip,
    /// Microsoft Tape Format (NTBackup, Backup Exec).
    Mtf,
    /// No archive: one compressed file.
    Raw,
}

impl Format {
    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            Format::Tar => "tar",
            Format::Cpio => "cpio",
            Format::Zip => "zip",
            Format::Mtf => "mtf",
            Format::Raw => "raw",
        }
    }

    /// From a name given on the command line.
    pub fn parse(s: &str) -> Option<Format> {
        Some(match s {
            "tar" => Format::Tar,
            "cpio" => Format::Cpio,
            "zip" => Format::Zip,
            "mtf" | "bkf" => Format::Mtf,
            "raw" => Format::Raw,
            _ => return None,
        })
    }
}

/// Compression layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Container {
    /// None.
    None,
    /// gzip (RFC 1952), any number of members.
    Gzip,
    /// bzip2, any number of streams.
    Bzip2,
    /// xz, any number of streams.
    Xz,
    /// zstd, any number of frames.
    Zstd,
}

impl Container {
    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            Container::None => "none",
            Container::Gzip => "gzip",
            Container::Bzip2 => "bzip2",
            Container::Xz => "xz",
            Container::Zstd => "zstd",
        }
    }

    /// File name extension.
    pub fn ext(self) -> &'static str {
        match self {
            Container::None => "",
            Container::Gzip => "gz",
            Container::Bzip2 => "bz2",
            Container::Xz => "xz",
            Container::Zstd => "zst",
        }
    }

    /// From a name given on the command line.
    pub fn parse(s: &str) -> Option<Container> {
        Some(match s {
            "none" => Container::None,
            "gzip" | "gz" => Container::Gzip,
            "bzip2" | "bz2" => Container::Bzip2,
            "xz" => Container::Xz,
            "zstd" | "zst" => Container::Zstd,
            _ => return None,
        })
    }
}

/// What detection found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    /// The compression layer.
    pub container: Container,
    /// The archive format, when there is no layer (or it was clear anyway).
    pub format: Option<Format>,
}

/// A compression layer's magic at the start of `b`.
pub fn container_magic(b: &[u8]) -> Option<Container> {
    if b.len() >= 3 && b[0] == 0x1f && b[1] == 0x8b && b[2] == 8 {
        return Some(Container::Gzip);
    }
    if b.len() >= 10
        && &b[..3] == b"BZh"
        && (b'1'..=b'9').contains(&b[3])
        && (b[4..10] == [0x31, 0x41, 0x59, 0x26, 0x53, 0x59]
            || b[4..10] == [0x17, 0x72, 0x45, 0x38, 0x50, 0x90])
    {
        return Some(Container::Bzip2);
    }
    if b.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0]) {
        return Some(Container::Xz);
    }
    if b.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        return Some(Container::Zstd);
    }
    None
}

/// An archive format's signature at the start of `b`.
pub fn format_magic(b: &[u8]) -> Option<Format> {
    if b.starts_with(b"PK\x03\x04")
        || b.starts_with(b"PK\x05\x06")
        || b.starts_with(b"PK\x07\x08PK\x03\x04")
        || b.starts_with(b"PK00PK\x03\x04")
    {
        return Some(Format::Zip);
    }
    if b.len() >= 6 && (&b[..6] == b"070701" || &b[..6] == b"070702" || &b[..6] == b"070707") {
        return Some(Format::Cpio);
    }
    if b.len() >= 26 && (b[..2] == [0xc7, 0x71] || b[..2] == [0x71, 0xc7]) {
        return Some(Format::Cpio);
    }
    if mtf::known_header_ok(b) {
        return Some(Format::Mtf);
    }
    if b.len() >= 512 && tar::header_ok(&b[..512]) {
        return Some(Format::Tar);
    }
    None
}

fn name_hint(name: &str) -> (Option<Container>, Option<Format>) {
    let n = name.to_ascii_lowercase();
    let c = if n.ends_with(".gz") || n.ends_with(".tgz") || n.ends_with(".taz") {
        Some(Container::Gzip)
    } else if n.ends_with(".bz2") || n.ends_with(".tbz") || n.ends_with(".tbz2") {
        Some(Container::Bzip2)
    } else if n.ends_with(".xz") || n.ends_with(".txz") {
        Some(Container::Xz)
    } else if n.ends_with(".zst") || n.ends_with(".tzst") {
        Some(Container::Zstd)
    } else {
        None
    };
    let f = if n.contains(".tar")
        || n.ends_with(".tgz")
        || n.ends_with(".tbz")
        || n.ends_with(".tbz2")
        || n.ends_with(".txz")
        || n.ends_with(".tzst")
        || n.ends_with(".taz")
    {
        Some(Format::Tar)
    } else if n.contains(".cpio") {
        Some(Format::Cpio)
    } else if n.ends_with(".zip") || n.ends_with(".jar") {
        Some(Format::Zip)
    } else if n.ends_with(".bkf") {
        Some(Format::Mtf)
    } else {
        None
    };
    (c, f)
}

/// Detect the layer and format of `input`.
pub fn detect(input: &Input, opts: &Options) -> Found {
    let head = input.read_prefix(0, 1024).unwrap_or_default();
    if let Some(c) = container_magic(&head) {
        return Found {
            container: c,
            format: None,
        };
    }
    if let Some(f) = format_magic(&head) {
        return Found {
            container: Container::None,
            format: Some(f),
        };
    }
    let (hc, hf) = name_hint(input.name());
    if opts.container.is_none() && head.len() < 64 {
        // The start is missing: trust the name.
        if let Some(c) = hc {
            return Found {
                container: c,
                format: hf,
            };
        }
    }
    if zip::find_eocd(input).is_some() {
        return Found {
            container: Container::None,
            format: Some(Format::Zip),
        };
    }
    if let Some(f) = hf {
        return Found {
            container: hc.unwrap_or(Container::None),
            format: Some(f),
        };
    }
    // Look a little further: a tar header on a 512-byte boundary, a cpio or
    // zip signature, in the first MiB of good data.
    let mut pos = 0u64;
    let mut seen = 0u64;
    while seen < (1 << 20) {
        match input.run_at(pos) {
            Run::End => break,
            Run::Hole { len, .. } => pos += len,
            Run::Data(n) => {
                let k = n.min(1 << 20) as usize;
                let b = input.read_prefix(pos, k).unwrap_or_default();
                if b.is_empty() {
                    break;
                }
                let mut i = ((512 - pos % 512) % 512) as usize;
                while i + 512 <= b.len() {
                    if mtf::known_header_ok(&b[i..i + 512]) {
                        return Found {
                            container: Container::None,
                            format: Some(Format::Mtf),
                        };
                    }
                    if tar::header_ok(&b[i..i + 512]) {
                        return Found {
                            container: Container::None,
                            format: Some(Format::Tar),
                        };
                    }
                    i += 512;
                }
                for w in 0..b.len().saturating_sub(6) {
                    if &b[w..w + 6] == b"070701" || &b[w..w + 6] == b"070702" {
                        return Found {
                            container: Container::None,
                            format: Some(Format::Cpio),
                        };
                    }
                    if &b[w..w + 4] == b"PK\x03\x04" {
                        return Found {
                            container: Container::None,
                            format: Some(Format::Zip),
                        };
                    }
                }
                seen += b.len() as u64;
                pos += b.len() as u64;
            }
        }
    }
    Found {
        container: Container::None,
        format: None,
    }
}

/// A stream with its first pieces read ahead and replayed.
pub struct Replay {
    pre: VecDeque<(Piece, Vec<u8>)>,
    inner: Box<dyn Stream>,
}

impl Stream for Replay {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<Piece> {
        if let Some((p, mut data)) = self.pre.pop_front() {
            if let Piece::Data(_) = p {
                let k = data.len().min(buf.len());
                buf[..k].copy_from_slice(&data[..k]);
                if k < data.len() {
                    let rest = data.split_off(k);
                    self.pre.push_front((Piece::Data(rest.len()), rest));
                }
                return Ok(Piece::Data(k));
            }
            return Ok(p);
        }
        self.inner.read(buf)
    }

    fn src_pos(&self) -> u64 {
        self.inner.src_pos()
    }

    fn layer(&self) -> Layer {
        self.inner.layer()
    }
}

/// Read the start of a decoded stream and decide what it holds; returns the
/// stream (replaying what was read) and the format.
pub fn inner(mut s: Box<dyn Stream>, name: &str) -> (Box<dyn Stream>, Format) {
    let mut pre = VecDeque::new();
    let mut head: Vec<u8> = Vec::new();
    let mut first_is_hole = false;
    let mut buf = vec![0u8; 4096];
    while head.len() < 1024 {
        match s.read(&mut buf) {
            Ok(Piece::Data(n)) => {
                head.extend_from_slice(&buf[..n]);
                pre.push_back((Piece::Data(n), buf[..n].to_vec()));
            }
            Ok(p) => {
                if pre.is_empty() && matches!(p, Piece::Hole { .. }) {
                    first_is_hole = true;
                }
                pre.push_back((p, Vec::new()));
                break;
            }
            Err(_) => break,
        }
    }
    let (_, hint) = name_hint(name);
    let format = if first_is_hole {
        hint.unwrap_or(Format::Tar)
    } else {
        format_magic(&head).unwrap_or(match hint {
            Some(Format::Tar) | Some(Format::Cpio) => hint.unwrap_or(Format::Raw),
            _ => Format::Raw,
        })
    };
    (Box::new(Replay { pre, inner: s }), format)
}
